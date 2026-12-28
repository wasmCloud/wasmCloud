//! This module is primarily concerned with converting an [`UnresolvedWorkload`] into a [`ResolvedWorkload`] by
//! resolving all components and their dependencies.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::{Deref, DerefMut},
    path::PathBuf,
    sync::Arc,
};

use crate::{plugin::WitInterfaces, sockets::loopback};
use anyhow::{bail, ensure};
use tokio::{sync::RwLock, task::JoinHandle};
use tracing::{Instrument, debug, error, info, instrument, trace, warn};
use wasmtime::component::{
    Component, InstancePre, Linker, LinkerInstance, ResourceAny, ResourceType, types::ComponentItem,
};
use wasmtime::error::Context as _;
use wasmtime_wasi::p2::bindings::CommandPre;

#[cfg(feature = "wasi-tls")]
use crate::engine::ctx::SharedTlsProvider;
#[cfg(feature = "host-component-plugins")]
use crate::engine::linked_call::{ServiceExportCall, types_are_ephemeral_safe};
use crate::{
    engine::{
        ctx::SharedCtx,
        dispatch::{DispatchTarget, INGRESS_BACKLOG, ServiceCalls, ServiceClaim},
        instance_pool::{self, InstancePolicy, InstancePool},
        linked_call::{
            ComponentCtxTemplate, EphemeralCallMode, EphemeralLinkedCall, LinkedExportInvocation,
            LinkedTarget, func_is_bridge_safe, func_is_companion_safe, func_is_ephemeral_safe,
            invoke_linked_async_export, invoke_linked_sync_export, new_store_from_templates,
        },
        volumes::{ResolvedVolumeMount, resolve_component_volume_mounts_in_map},
    },
    plugin::HostPlugin,
    types::{LocalResources, VolumeMount},
    wit::{WitInterface, WitWorld},
};

/// One function of an interface a host component plugin imports, named and
/// typed as the plugin's own component type declares it. The types are what
/// [`ResolvedWorkload::external_export_invocations`] classifies to decide how a
/// call's arguments and results cross the store boundary.
#[cfg(feature = "host-component-plugins")]
pub(crate) struct ExternalCallFunc<'a> {
    pub(crate) name: &'a str,
    pub(crate) param_tys: &'a [wasmtime::component::types::Type],
    pub(crate) result_tys: &'a [wasmtime::component::types::Type],
}

/// What [`ResolvedWorkload::item_exporting`] found about the one item it was
/// asked about: whether that item exports an interface a host component plugin
/// imports, and how to address the export.
#[cfg(feature = "host-component-plugins")]
pub(crate) enum ItemExport {
    /// A component exports it.
    Component {
        /// The component's manifest name, for the tie-break when two of them
        /// export the same interface.
        name: Arc<str>,
        /// The component's own name for the export, which is what addresses it
        /// on the instance. Not necessarily the plugin's name for the import:
        /// matching tolerates one side omitting the version, so a plugin whose
        /// package is unversioned can be satisfied by a versioned export. The
        /// matched name has to travel with the answer, or looking the export up
        /// by the plugin's name misses it.
        export: Arc<str>,
    },
    /// The workload's long-lived service exports it. Reached by routing into
    /// the instance already running, the way inbound HTTP and messaging are —
    /// never by instantiating a second copy, whose state would not be the one
    /// the service has been accumulating.
    Service {
        /// The service's own name for the export, as for a component.
        export: Arc<str>,
    },
    /// Neither — this item bound to the plugin for a capability it imports.
    None,
}

/// The item's own name for the export serving `interface`, if it has one.
///
/// Not the plugin's name for the import: the two agree except where matching
/// tolerated a version on one side only, and addressing the export on an
/// instance needs the name the item actually used.
#[cfg(feature = "host-component-plugins")]
fn export_named(
    exports: Option<Vec<(String, ComponentItem)>>,
    interface: &WitInterface,
) -> Option<Arc<str>> {
    exports?
        .into_iter()
        .find(|(name, _)| WitInterface::from(name.as_str()).contains(interface))
        .map(|(name, _)| Arc::from(name))
}

/// Type alias for tracking bound plugins with their matched interfaces during binding.
/// Tuple: (plugin, matched_interfaces, component_ids)
type BoundPluginWithInterfaces = (
    Arc<dyn HostPlugin + 'static>,
    HashSet<WitInterface>,
    Vec<String>,
);

fn plugin_bound_instance_names(interface: &WitInterface) -> Vec<String> {
    if let Some(name) = &interface.name {
        return vec![name.clone()];
    }
    if interface.interfaces.is_empty() {
        return vec![interface.instance()];
    }
    interface
        .interfaces
        .iter()
        .map(|name| {
            let base = format!("{}:{}/{name}", interface.namespace, interface.package);
            match &interface.version {
                Some(version) => format!("{base}@{version}"),
                None => base,
            }
        })
        .collect()
}

fn should_link_component_import(
    import_name: &str,
    plugin_bound_instances: &HashSet<String>,
) -> bool {
    // Binding records the names an item actually imports (see
    // `WorkloadMetadata::plugin_bound_import_names`), so an exact match is
    // the whole question.
    !plugin_bound_instances.contains(import_name)
}

/// How many components other than `item_id` export every interface of
/// `imported` at exactly its version: the exporters the link step's export
/// map (see [`build_export_map`]) would find for the import's name.
fn sibling_exporters(
    imported: &WitInterface,
    item_id: &str,
    component_worlds: &[(Arc<str>, Arc<str>, WitWorld)],
) -> usize {
    component_worlds
        .iter()
        .filter(|(id, _, world)| id.as_ref() != item_id && exports_exactly(world, imported))
        .count()
}

/// Whether `world` exports every interface of `imported` at exactly its
/// version.
fn exports_exactly(world: &WitWorld, imported: &WitInterface) -> bool {
    imported.interfaces.iter().all(|interface| {
        world.exports.iter().any(|ex| {
            ex.namespace == imported.namespace
                && ex.package == imported.package
                && ex.version == imported.version
                && ex.interfaces.contains(interface)
        })
    })
}

/// Metadata associated with components and services within a workload.
#[derive(Clone)]
pub struct WorkloadMetadata {
    pub(crate) shared_store_components: HashSet<Arc<str>>,
    /// The unique identifier for this component
    pub(crate) id: Arc<str>,
    /// The unique identifier for the workload this component belongs to
    pub(crate) workload_id: Arc<str>,
    /// The name of the workload this component belongs to
    workload_name: Arc<str>,
    /// The namespace of the workload this component belongs to
    workload_namespace: Arc<str>,
    /// The actual wasmtime [`Component`] that can be instantiated
    component: Component,
    /// Whether a store of this component may need a GC heap, as the engine
    /// read off its source; `true`, the safe answer, until the engine says.
    pub(crate) may_use_gc: bool,
    /// The component's linker and the link built from it; see [`LinkState`].
    link: LinkState,
    /// The volume mounts requested by this component
    pub(crate) volume_mounts: Vec<(PathBuf, VolumeMount)>,
    /// Pinned directory handles with guest mount names and permissions.
    pub(crate) resolved_volume_mounts: Vec<ResolvedVolumeMount>,
    /// The local resources requested by this component
    pub(crate) local_resources: LocalResources,
    /// The plugins available to this component
    pub(crate) plugins: Option<HashMap<&'static str, Arc<dyn HostPlugin + Send + Sync>>>,
    /// `plugins` as every store built for this component reaches them, cast
    /// once here and shared, rather than collected into a map of each store's
    /// own. Kept in step with `plugins` by [`Self::add_plugin`] and
    /// [`Self::with_plugins`].
    pub(crate) store_plugins: Option<Arc<crate::engine::ctx::StorePlugins>>,
    /// Workload loopback
    pub(crate) loopback: Arc<std::sync::Mutex<loopback::Network>>,
    /// The host-level half of this component's socket policy: enforcement mode,
    /// address ranges, whether the host-loopback door is open at all, the
    /// host's port table, and the connection budget. Installed by the engine
    /// from [`crate::engine::Engine`]'s configuration; the workload-level half
    /// (`allowedHosts`, `allowedHostLoopbackPorts`) comes from `local_resources`.
    pub(crate) socket_policy: Arc<crate::sockets::policy::SocketPolicy>,
    /// The host-wide guest memory budget every store built for this component
    /// draws on. Installed by the engine alongside `socket_policy`; the
    /// [`Default`] here is an unmetered budget, so a metadata built outside an
    /// engine is neither charged nor limited.
    pub(crate) guest_memory: Arc<crate::engine::guest_memory::GuestMemoryBudget>,
    /// What every store built for this component is configured with, from
    /// the engine. [`Default`] here is wasmtime's own defaults.
    pub(crate) store_settings: crate::engine::store_settings::StoreSettings,
    pub(crate) initial_fibers: u32,
    /// The remediation hints this workload deploy has already logged. One set
    /// is shared by every component of a deploy, so a redeploy starts fresh.
    pub(crate) trap_hints: Arc<crate::engine::trap_remediation::TrapHints>,
    /// The teardown flag of the run this component belongs to (see
    /// [`ResolvedWorkload::begin_teardown`]). Stores built for the run refuse
    /// egress once it is set.
    pub(crate) run_released: Arc<std::sync::atomic::AtomicBool>,
    /// Linked component ids
    linked_components: HashSet<Arc<str>>,
    /// Workload annotations
    pub(crate) annotations: Arc<HashMap<String, String>>,
    /// The controller the workload belongs to, which grants name it by.
    pub(crate) owner: Option<crate::types::WorkloadOwner>,
    /// Top-level imports already supplied by host plugins.
    plugin_bound_instances: HashSet<String>,
    /// Keeps the engine reusing this compile for any workload that loads the
    /// same digest while this one runs (see [`super::LiveCompile`]).
    pub(crate) compiled: Option<Arc<super::LiveCompile>>,
}

/// The component's linker, cached link, and write access in one state.
#[derive(Clone)]
enum LinkState {
    /// Binding and linking are under way.
    ///
    /// - `linker` is the engine's shared base until something writes to it,
    ///   and a copy of its own from then on (`written`).
    /// - `pre` is the link, kept once a caller asks for it; a write forgets it.
    Open {
        linker: Arc<Linker<SharedCtx>>,
        pre: std::sync::OnceLock<InstancePre<SharedCtx>>,
        written: bool,
    },
    /// Resolved, and nothing ever wrote to the linker:
    /// it is still the engine's shared base, so dropping it would free nothing.
    /// The link is made on first use, as before sealing.
    Shared {
        linker: Arc<Linker<SharedCtx>>,
        pre: std::sync::OnceLock<InstancePre<SharedCtx>>,
    },
    /// Resolved and linked: the linker copy is gone, and the link stands.
    Linked(InstancePre<SharedCtx>),
    /// Resolved without a link (an import nothing satisfied).
    /// Only wasmtime's error is kept, rendered, so each use repeats it.
    Unlinked(Arc<str>),
}

/// Kubernetes annotation set by the runtime-operator for the parent WorkloadDeployment.
pub const WORKLOAD_DEPLOYMENT_ANNOTATION: &str = "runtime.wasmcloud.dev/workload-deployment";
/// Kubernetes annotation set by the runtime-operator for the parent WorkloadDaemonSet.
pub const WORKLOAD_DAEMONSET_ANNOTATION: &str = "runtime.wasmcloud.dev/workload-daemonset";
/// Kubernetes annotation set by the runtime-operator for the parent WorkloadReplicaSet.
pub const WORKLOAD_REPLICASET_ANNOTATION: &str = "runtime.wasmcloud.dev/workload-replicaset-name";
/// Alternate WorkloadReplicaSet annotation key.
pub const WORKLOAD_REPLICASET_LEGACY_ANNOTATION: &str = "runtime.wasmcloud.dev/workload-replicaset";
/// Standard Kubernetes application name annotation.
pub const K8S_APP_NAME_ANNOTATION: &str = "app.kubernetes.io/name";

fn annotation<'a>(annotations: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    annotations
        .get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The name the orchestrator gave the workload's replicas: its deployment's,
/// else its daemonset's, else its replicaset's, if the annotations name one.
fn replica_group(annotations: &HashMap<String, String>) -> Option<&str> {
    annotation(annotations, WORKLOAD_DEPLOYMENT_ANNOTATION)
        .or_else(|| annotation(annotations, WORKLOAD_DAEMONSET_ANNOTATION))
        .or_else(|| annotation(annotations, WORKLOAD_REPLICASET_ANNOTATION))
        .or_else(|| annotation(annotations, WORKLOAD_REPLICASET_LEGACY_ANNOTATION))
}

/// The workload's name across replicas: [`replica_group`], else its
/// application name annotation, else `name`.
pub(crate) fn stable_name<'a>(annotations: &'a HashMap<String, String>, name: &'a str) -> &'a str {
    replica_group(annotations)
        .or_else(|| annotation(annotations, K8S_APP_NAME_ANNOTATION))
        .unwrap_or(name)
}

impl WorkloadMetadata {
    async fn resolve_volume_mounts(&mut self) -> anyhow::Result<()> {
        let mut resolved = Vec::with_capacity(self.volume_mounts.len());
        for (host_path, mount) in &self.volume_mounts {
            resolved.push(ResolvedVolumeMount::from_mount(host_path, mount).await?);
        }
        self.resolved_volume_mounts = resolved;
        Ok(())
    }

    /// Returns the unique identifier for this component.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the ID of the workload this component belongs to.
    pub fn workload_id(&self) -> &str {
        &self.workload_id
    }

    /// Returns the name of the workload this component belongs to.
    pub fn workload_name(&self) -> &str {
        &self.workload_name
    }

    /// Returns the stable workload name across replicas, if a deployment,
    /// daemonset or replicaset annotation was supplied by the orchestrator.
    /// Falls back to `workload_name`.
    ///
    /// It groups replicas, as into a queue group, and is no authority: any
    /// workload can carry the annotations it reads. Match grants on
    /// [`Self::workload_owner`].
    pub fn stable_workload_name(&self) -> &str {
        stable_name(&self.annotations, &self.workload_name)
    }

    /// The controller the workload belongs to, as its control plane verified
    /// it, or `None` when it was not told one.
    pub fn workload_owner(&self) -> Option<&crate::types::WorkloadOwner> {
        self.owner.as_ref()
    }

    /// Returns the workload's annotations.
    pub fn annotations(&self) -> &HashMap<String, String> {
        &self.annotations
    }

    /// Returns the namespace of the workload this component belongs to.
    pub fn workload_namespace(&self) -> &str {
        &self.workload_namespace
    }

    /// Returns a reference to the wasmtime engine used to compile this component.
    pub fn engine(&self) -> &wasmtime::Engine {
        self.component.engine()
    }

    /// Returns the mutable linker before workload resolution.
    ///
    /// Copies the shared base on first write and invalidates the cached link.
    /// Plugins bind in [`HostPlugin::on_workload_item_bind`], before resolution.
    ///
    /// # Errors
    ///
    /// Returns an error if workload resolution has sealed the linker.
    pub fn linker(&mut self) -> anyhow::Result<&mut Linker<SharedCtx>> {
        let LinkState::Open {
            linker,
            pre,
            written,
        } = &mut self.link
        else {
            bail!(
                "linker for component {} in workload {} is sealed; plugins must bind in \
                 on_workload_item_bind, before resolution",
                self.id,
                self.workload_id,
            );
        };
        *pre = std::sync::OnceLock::new();
        *written = true;
        Ok(Arc::make_mut(linker))
    }

    /// Whether workload resolution has sealed the linker against writes.
    pub fn is_sealed(&self) -> bool {
        !matches!(self.link, LinkState::Open { .. })
    }

    /// The link, for both component invocations and service starts:
    /// kept once made, and forgotten by a write before sealing.
    fn linked_pre(&self) -> wasmtime::Result<InstancePre<SharedCtx>> {
        match &self.link {
            LinkState::Open { linker, pre, .. } | LinkState::Shared { linker, pre } => {
                if let Some(kept) = pre.get() {
                    return Ok(kept.clone());
                }
                let linked = linker.instantiate_pre(&self.component)?;
                // Losing a race to another caller leaves the same answer stored.
                let _ = pre.set(linked.clone());
                Ok(linked)
            }
            LinkState::Linked(kept) => Ok(kept.clone()),
            LinkState::Unlinked(error) => Err(wasmtime::format_err!("{error}")),
        }
    }

    /// Seal the linker against further writes.
    ///
    /// - **Nothing wrote to the linker:** it is still the engine's shared base,
    ///   so it is kept, and the link is made on first use, as before.
    ///   Dropping it would free nothing.
    /// - **Something wrote to it:** the component holds a copy of the base,
    ///   every WASI and `wasi:http` definition included: about 140 KiB,
    ///   against the ~10 KiB the rest of an idle workload costs.
    ///   The [`InstancePre`] keeps only what this component imports,
    ///   so the link is made here and the copy let go.
    /// - **It does not link** (an import nothing satisfied):
    ///   only the error is kept, so each use repeats it,
    ///   and the workload still runs, as it did before sealing.
    ///
    /// Returns whether a linker copy was let go for a kept link.
    pub(crate) fn seal_linker(&mut self) -> bool {
        let LinkState::Open {
            linker,
            pre,
            written,
        } = &self.link
        else {
            return matches!(self.link, LinkState::Linked(_));
        };
        if !written {
            self.link = LinkState::Shared {
                linker: Arc::clone(linker),
                pre: pre.clone(),
            };
            return false;
        }
        self.link = match self.linked_pre() {
            Ok(linked) => LinkState::Linked(linked),
            Err(error) => {
                tracing::warn!(
                    workload_id = %self.workload_id,
                    component_id = %self.id,
                    error = format!("{error:#}"),
                    "component does not link; every call to it will fail with this error"
                );
                LinkState::Unlinked(format!("{error:#}").into())
            }
        };
        matches!(self.link, LinkState::Linked(_))
    }

    /// Reopen a host-linked WASI interface for a declared plugin override.
    ///
    /// Use this from [`HostPlugin::on_workload_item_bind`] after declaring the
    /// interface in [`HostPlugin::wasi_overrides`]. Name one interface with a
    /// version, such as `wasi:clocks/monotonic-clock@0.2.0`.
    ///
    /// Resolves compatible revisions to the exact instance the host registered,
    /// preserving every function and resource the plugin does not redefine.
    /// Calling `linker()?.instance(...)` with a different revision creates a
    /// separate instance: it neither overrides the host's newer name nor
    /// inherits the host's remaining definitions.
    pub fn wasi_override_instance(
        &mut self,
        interface: &str,
    ) -> anyhow::Result<LinkerInstance<'_, SharedCtx>> {
        let interface = WitInterface::from(interface);
        ensure!(
            interface.is_host_builtin() && interface.interfaces.len() == 1,
            "a WASI override must name one host-linked interface at a supported version"
        );
        let requested = interface
            .version
            .as_ref()
            .context("a WASI override requires an explicit version to select WASIp2 or WASIp3")?;
        let version = super::WASI_LINKER_VERSIONS
            .into_iter()
            .find(|linked| crate::wit::versions_compatible(Some(requested), Some(linked)))
            .context("unsupported WASI override version")?;
        let name = interface
            .interfaces
            .iter()
            .next()
            .context("missing WASI interface name")?;
        let instance = format!("wasi:{}/{name}@{version}", interface.package);
        Ok(self.linker()?.instance(&instance)?)
    }

    /// Returns a reference to the wasmtime [`Component`].
    pub fn component(&self) -> &Component {
        &self.component
    }

    /// Returns a reference to component local resources.
    pub fn local_resources(&self) -> &LocalResources {
        &self.local_resources
    }

    /// Returns a reference to the plugins associated with this component.
    pub fn plugins(&self) -> &Option<HashMap<&'static str, Arc<dyn HostPlugin + Send + Sync>>> {
        &self.plugins
    }

    /// Adds a [`HostPlugin`] to the component.
    pub fn add_plugin(&mut self, id: &'static str, plugin: Arc<dyn HostPlugin + Send + Sync>) {
        if let Some(ref mut plugins) = self.plugins {
            plugins.insert(id, plugin);
        } else {
            let mut plugins = HashMap::new();
            plugins.insert(id, plugin);
            self.plugins = Some(plugins);
        }
        self.store_plugins = self.plugins.as_ref().map(crate::engine::ctx::store_plugins);
    }

    /// Replaces all plugins for this component with the provided set.
    pub fn with_plugins(
        &mut self,
        plugins: HashMap<&'static str, Arc<dyn HostPlugin + Send + Sync>>,
    ) {
        self.store_plugins = Some(crate::engine::ctx::store_plugins(&plugins));
        self.plugins = Some(plugins);
    }

    /// Extracts the [`ComponentItem::ComponentInstance`]s that the component exports.
    pub fn component_exports(&self) -> anyhow::Result<Vec<(String, ComponentItem)>> {
        Ok(self
            .component
            .component_type()
            .exports(self.component.engine())
            .map(|(name, item)| (name, item.ty))
            .filter_map(|(name, item)| {
                if matches!(item, ComponentItem::ComponentInstance(_)) {
                    Some((name.to_string(), item))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>())
    }

    pub fn uses_wasi_http(&self) -> bool {
        crate::engine::uses_wasi_http(&self.component)
    }

    pub fn imports_wasi_http(&self) -> bool {
        crate::engine::imports_wasi_http(&self.component)
    }

    pub fn exports_wasi_http(&self) -> bool {
        crate::engine::exports_wasi_http(&self.component)
    }

    /// Returns whether this component targets WASIP3.
    pub fn targets_p3(&self) -> bool {
        crate::engine::targets_wasip3(&self.component)
    }

    /// The import names a plugin holds once it binds `entry` here.
    ///
    /// A labelled entry is held by its label alone, whatever it names. An
    /// unlabelled entry naming interfaces is held by its own names. Beyond
    /// those, an unlabelled entry is held by the names this item actually
    /// imports it under, matched the way binding matched them (same package
    /// at a compatible version), because the entry's name carries the entry's
    /// version (or none) while the import carries the component's own.
    ///
    /// An import is held under its own name only if `plugin_world` provides
    /// it at that version, and not if exactly one sibling exports it and this
    /// item does not: the link step resolves that import to the sibling, as
    /// it does on its own. An entry naming a package and no interface binds
    /// the whole package (see [`WitWorld::uses`]), whatever part of it the
    /// plugin serves, so it is held by these import names only.
    fn plugin_bound_import_names(
        &self,
        entry: &WitInterface,
        plugin_world: &WitWorld,
        component_worlds: &[(Arc<str>, Arc<str>, WitWorld)],
    ) -> Vec<String> {
        let package_wide = entry.interfaces.is_empty();
        let mut names = if package_wide && entry.name.is_none() {
            Vec::new()
        } else {
            plugin_bound_instance_names(entry)
        };
        if entry.name.is_some() {
            return names;
        }

        let own_world = self.world();
        let imports = self
            .component
            .component_type()
            .imports(self.component.engine())
            .filter(|(name, item)| {
                item.implements.is_none()
                    && matches!(item.ty, ComponentItem::ComponentInstance(_))
                    && name.contains(':')
                    && name.contains('/')
            })
            .map(|(name, _)| name.to_string())
            .collect::<Vec<_>>();
        for name in imports {
            let imported = WitInterface::from(name.as_str());
            if !entry.same_package(&imported) {
                continue;
            }
            // The plugin's world states what it serves in `imports` (see
            // [`WitWorld::provides`]); an interface it only calls on a
            // workload, or a version it does not serve, is not its to hold.
            // This relies on a plugin's `on_workload_item_bind` linking what
            // its world provides: a held import is skipped by both the
            // ambiguity check and the link step, so one the plugin does not
            // define is left to fail at instantiation.
            if !plugin_world.provides(&imported) {
                continue;
            }
            // The export map the link step resolves from counts every
            // component, this one included, so a lone sibling exporter is
            // only unambiguous while this item does not export it too.
            let sibling_serves = sibling_exporters(&imported, &self.id, component_worlds) == 1
                && !exports_exactly(&own_world, &imported);
            let held = !sibling_serves
                && (package_wide
                    || imported
                        .interfaces
                        .iter()
                        .all(|interface| entry.interfaces.contains(interface)));
            if held && !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// Computes and returns the [`WitWorld`] of this component.
    pub fn world(&self) -> WitWorld {
        let mut imports = HashMap::new();
        let mut exports = HashMap::new();

        // Iterate over imports, merging interfaces when namespace:package@version matches
        for (import_name, import_item) in self
            .component
            .component_type()
            .imports(self.component.engine())
        {
            if let ComponentItem::ComponentInstance(_) = &import_item.ty {
                // An `(implements <id>)` import carries the real interface
                // identity in its `implements` annotation; the import name is
                // the multiplex label (e.g. `team-a`). Build the interface from
                // the annotation and record the label as the routing `name` so
                // it lines up with a named host interface. A plain import uses
                // its name as the identity directly.
                let interface = match import_item.implements {
                    Some(implements_id) => {
                        let mut iface = WitInterface::from(implements_id);
                        iface.name = Some(import_name.to_string());
                        iface
                    }
                    None => WitInterface::from(import_name),
                };
                let k = interface.instance();
                imports
                    .entry(k)
                    .and_modify(|existing: &mut WitInterface| {
                        existing.merge(&interface);
                    })
                    .or_insert(interface);
            } else {
                debug!(
                    import_name,
                    "imported item is not a component instance, skipping"
                );
            }
        }

        // Iterate over exports, merging interfaces when namespace:package@version matches
        for (export_name, export_item) in self
            .component
            .component_type()
            .exports(self.component.engine())
        {
            if let ComponentItem::ComponentInstance(_) = export_item.ty {
                let interface = WitInterface::from(export_name);
                let k = interface.instance();
                exports
                    .entry(k)
                    .and_modify(|existing: &mut WitInterface| {
                        existing.merge(&interface);
                    })
                    .or_insert(interface);
            } else {
                debug!(
                    export_name,
                    "exported item is not a component instance, skipping"
                );
            }
        }

        WitWorld {
            imports: imports.into_values().collect(),
            exports: exports.into_values().collect(),
        }
    }
}

/// A [`WorkloadService`] is a component that is part of a workload that
/// runs once, either to completion or for the duration of the workload lifecycle.
#[derive(Clone)]
pub struct WorkloadService {
    /// The [`WorkloadMetadata`] for this service
    pub(crate) metadata: WorkloadMetadata,
    /// The maximum number of restarts for this service
    max_restarts: u64,
    /// The [`JoinHandle`] for the running service
    handle: Option<Arc<JoinHandle<()>>>,
}

impl WorkloadService {
    /// Create a new [`WorkloadService`] with the given workload ID,
    /// wasmtime [`Component`], [`Linker`], volume mounts, and instance limits.
    ///
    /// `volume_mounts` are trusted: they are opened as given, refusing only
    /// kernel filesystems, without the engine's `hostPath` policy.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workload_id: impl Into<Arc<str>>,
        workload_name: impl Into<Arc<str>>,
        workload_namespace: impl Into<Arc<str>>,
        component: Component,
        linker: impl Into<Arc<Linker<SharedCtx>>>,
        volume_mounts: Vec<(PathBuf, VolumeMount)>,
        local_resources: LocalResources,
        max_restarts: u64,
        loopback: Arc<std::sync::Mutex<loopback::Network>>,
    ) -> Self {
        Self {
            metadata: WorkloadMetadata {
                shared_store_components: HashSet::new(),
                id: crate::ids::now_v7().to_string().into(),
                workload_id: workload_id.into(),
                workload_name: workload_name.into(),
                workload_namespace: workload_namespace.into(),
                component,
                may_use_gc: true,
                link: LinkState::Open {
                    linker: linker.into(),
                    pre: std::sync::OnceLock::new(),
                    written: false,
                },
                volume_mounts,
                resolved_volume_mounts: Vec::new(),
                local_resources,
                plugins: None,
                store_plugins: None,
                loopback,
                socket_policy: Arc::default(),
                guest_memory: Arc::default(),
                store_settings: Default::default(),
                initial_fibers: crate::host::trigger_service::SERVICE_FIBERS,
                trap_hints: Arc::default(),
                run_released: Arc::default(),
                linked_components: Default::default(),
                annotations: Arc::default(),
                owner: None,
                plugin_bound_instances: Default::default(),
                compiled: None,
            },
            handle: None,
            max_restarts,
        }
    }

    /// Attach workload annotations.
    pub fn with_annotations(
        mut self,
        annotations: impl Into<Arc<HashMap<String, String>>>,
    ) -> Self {
        self.metadata.annotations = annotations.into();
        self
    }

    /// Attach the controller the workload belongs to.
    pub fn with_owner(mut self, owner: Option<crate::types::WorkloadOwner>) -> Self {
        self.metadata.owner = owner;
        self
    }

    /// Share the workload deploy's trap hints with this component.
    pub(crate) fn with_trap_hints(
        mut self,
        hints: &Arc<crate::engine::trap_remediation::TrapHints>,
    ) -> Self {
        self.metadata.trap_hints = Arc::clone(hints);
        self
    }

    /// Pre-instantiate the component to prepare for execution.
    ///
    /// Reuses the linked component the service keeps once it is sealed (see
    /// [`WorkloadMetadata::is_sealed`]), so service restarts do not need to
    /// retain a linker copy.
    pub fn pre_instantiate(&self) -> anyhow::Result<CommandPre<SharedCtx>> {
        let command = CommandPre::new(self.metadata.linked_pre()?)?;
        Ok(command)
    }

    /// Pre-instantiate the component for P3 execution using the same cached
    /// link as [`Self::pre_instantiate`].
    pub fn pre_instantiate_p3(
        &self,
    ) -> anyhow::Result<wasmtime_wasi::p3::bindings::CommandPre<SharedCtx>> {
        let command = wasmtime_wasi::p3::bindings::CommandPre::new(self.metadata.linked_pre()?)?;
        Ok(command)
    }

    /// Pre-instantiate the raw component, leaving binding-view construction
    /// (e.g. both cli `Command` and http `Service`) to the caller. Used when a
    /// p3 service also serves HTTP and must drive both exports on one instance.
    pub fn pre_instantiate_raw(
        &self,
    ) -> anyhow::Result<wasmtime::component::InstancePre<SharedCtx>> {
        Ok(self.metadata.linked_pre()?)
    }

    /// Whether or not the service is currently running.
    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }
}

/// A [`WorkloadComponent`] is a component that is part of a workload.
///
/// It contains the actual [`Component`] that can be instantiated,
/// the [`Linker`] for creating stores and instances, the available
/// [`VolumeMount`]s to be passed as filesystem preopens, and the
/// full list of [`HostPlugin`]s that the component depends on.
#[derive(Clone)]
pub struct WorkloadComponent {
    /// Component name
    ///
    /// This is the name used for `(implements <name>)` imports.
    name: ComponentName,
    /// The [`WorkloadMetadata`] for this component
    pub(crate) metadata: WorkloadMetadata,
    /// Instances kept warm between ephemeral linked calls. Shared by every
    /// clone of this component, so all importers draw on the one warm set.
    pub(crate) instances: Arc<InstancePool>,
}

impl WorkloadComponent {
    /// Create a new [`WorkloadComponent`] with the given workload ID,
    /// wasmtime [`Component`], [`Linker`], volume mounts, and instance limits.
    ///
    /// `volume_mounts` are trusted: they are opened as given, refusing only
    /// kernel filesystems, without the engine's `hostPath` policy.
    ///
    /// `instances` is what the component asked for by way of instance reuse.
    /// [`InstancePolicy::Ephemeral`] keeps the default behavior of a fresh
    /// store per call; [`InstancePolicy::Warm`] parks instances between calls
    /// so guest state survives them.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workload_id: impl Into<Arc<str>>,
        workload_name: impl Into<Arc<str>>,
        workload_namespace: impl Into<Arc<str>>,
        component_name: impl Into<Arc<str>>,
        component: Component,
        linker: impl Into<Arc<Linker<SharedCtx>>>,
        volume_mounts: Vec<(PathBuf, VolumeMount)>,
        local_resources: LocalResources,
        loopback: Arc<std::sync::Mutex<loopback::Network>>,
        instances: InstancePolicy,
    ) -> Self {
        Self {
            metadata: WorkloadMetadata {
                shared_store_components: HashSet::new(),
                id: crate::ids::now_v7().to_string().into(),
                workload_id: workload_id.into(),
                workload_name: workload_name.into(),
                workload_namespace: workload_namespace.into(),
                component,
                may_use_gc: true,
                link: LinkState::Open {
                    linker: linker.into(),
                    pre: std::sync::OnceLock::new(),
                    written: false,
                },
                volume_mounts,
                resolved_volume_mounts: Vec::new(),
                local_resources,
                plugins: None,
                store_plugins: None,
                loopback,
                socket_policy: Arc::default(),
                guest_memory: Arc::default(),
                store_settings: Default::default(),
                initial_fibers: match &instances {
                    InstancePolicy::Ephemeral => super::store_settings::DEFAULT_MAX_FIBERS,
                    InstancePolicy::Warm {
                        max_concurrency, ..
                    } => {
                        u32::try_from(max_concurrency.get().saturating_add(16)).unwrap_or(u32::MAX)
                    }
                },
                trap_hints: Arc::default(),
                run_released: Arc::default(),
                linked_components: Default::default(),
                annotations: Arc::default(),
                owner: None,
                plugin_bound_instances: Default::default(),
                compiled: None,
            },
            name: component_name.into(),
            instances: Arc::new(InstancePool::new(instances)),
        }
    }

    /// Attach workload annotations.
    pub fn with_annotations(
        mut self,
        annotations: impl Into<Arc<HashMap<String, String>>>,
    ) -> Self {
        self.metadata.annotations = annotations.into();
        self
    }

    /// Attach the controller the workload belongs to.
    pub fn with_owner(mut self, owner: Option<crate::types::WorkloadOwner>) -> Self {
        self.metadata.owner = owner;
        self
    }

    /// Share the workload deploy's trap hints with this component.
    pub(crate) fn with_trap_hints(
        mut self,
        hints: &Arc<crate::engine::trap_remediation::TrapHints>,
    ) -> Self {
        self.metadata.trap_hints = Arc::clone(hints);
        self
    }

    /// Pre-instantiate the component to prepare for instantiation. The same
    /// as [`Self::pre_instantiate_ref`]; both names are kept.
    pub fn pre_instantiate(&self) -> wasmtime::Result<InstancePre<SharedCtx>> {
        self.pre_instantiate_ref()
    }

    /// The component's kept link, ready to instantiate.
    ///
    /// Linked once and reused: a request store or dispatch asks for this every
    /// time, and checking every import against the linker per request is work
    /// whose answer cannot change while nothing takes the linker mutably
    /// (see [`WorkloadMetadata::linker`], which forgets it). Once the workload
    /// is resolved the link is sealed, and the linker gone if the component
    /// linked (see [`WorkloadMetadata::is_sealed`]).
    pub fn pre_instantiate_ref(&self) -> wasmtime::Result<InstancePre<SharedCtx>> {
        self.metadata.linked_pre()
    }

    pub fn metadata(&self) -> &WorkloadMetadata {
        &self.metadata
    }

    /// Component name, as written in the manifest.
    ///
    /// This is the name an `(implements <name>)` import routes by, not
    /// [`Self::id`], which is a runtime UUID.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Represents an item within a workload, such as a component or a service.
#[derive(Debug)]
pub enum WorkloadItem<'a> {
    Component(&'a mut WorkloadComponent),
    Service(&'a mut WorkloadService),
}

impl<'a> WorkloadItem<'a> {
    /// Returns true if the item is a component.
    pub fn is_component(&self) -> bool {
        matches!(self, WorkloadItem::Component(_))
    }

    /// Returns true if the item is a service.
    pub fn is_service(&self) -> bool {
        matches!(self, WorkloadItem::Service(_))
    }
}

impl<'a> Deref for WorkloadItem<'a> {
    type Target = WorkloadMetadata;

    fn deref(&self) -> &Self::Target {
        match self {
            WorkloadItem::Component(component) => component,
            WorkloadItem::Service(service) => service,
        }
    }
}

impl<'a> DerefMut for WorkloadItem<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            WorkloadItem::Component(component) => component,
            WorkloadItem::Service(service) => service,
        }
    }
}

impl std::fmt::Debug for WorkloadComponent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkloadComponent")
            .field("id", &self.metadata.id.as_ref())
            .field("workload_id", &self.metadata.workload_id.as_ref())
            .field("volume_mounts", &self.metadata.volume_mounts)
            .field("has_warm_instances", &self.instances.warms_instances())
            .finish()
    }
}

impl std::fmt::Debug for WorkloadService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkloadService")
            .field("id", &self.metadata.id.as_ref())
            .field("workload_name", &self.metadata.workload_name.as_ref())
            .field(
                "workload_namespace",
                &self.metadata.workload_namespace.as_ref(),
            )
            .field("workload_id", &self.metadata.workload_id.as_ref())
            .field("volume_mounts", &self.metadata.volume_mounts)
            .field("is_running", &self.is_running())
            .finish()
    }
}

impl Deref for WorkloadComponent {
    type Target = WorkloadMetadata;

    fn deref(&self) -> &Self::Target {
        &self.metadata
    }
}

impl DerefMut for WorkloadComponent {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.metadata
    }
}

impl Deref for WorkloadService {
    type Target = WorkloadMetadata;

    fn deref(&self) -> &Self::Target {
        &self.metadata
    }
}

impl DerefMut for WorkloadService {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.metadata
    }
}

/// Closes a workload's published ports when dropped. Moved into the task that
/// runs the service, so the ports close once the service has exited for good,
/// whether it finished, ran out of restarts, or was aborted by teardown.
struct ClosePublishedPortsOnExit(Arc<std::sync::Mutex<Vec<crate::host::ports::PublishedPort>>>);

impl Drop for ClosePublishedPortsOnExit {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// A fully resolved workload ready for execution.
///
/// A `ResolvedWorkload` contains all components that have been validated,
/// bound to plugins, and had their dependencies resolved. This is the final
/// state of a workload before execution.
#[derive(Clone)]
pub struct ResolvedWorkload {
    /// Engine-local adapters shared by linking and every store built for this workload.
    stream_payloads: Arc<super::stream_payload::StreamPayloads>,
    /// The unique identifier of the workload, supplied by whoever starts it
    id: Arc<str>,
    /// The name of the workload
    name: Arc<str>,
    /// The namespace of the workload
    namespace: Arc<str>,
    /// All components in the workload. Behind a `RwLock` because resolving
    /// writes to them (binding and linking, then sealing each linker) while
    /// the cleanup snapshot shares them; resolved, they are only read.
    components: Arc<RwLock<BTreeMap<Arc<str>, Box<WorkloadComponent>>>>,
    /// How many entries `components` holds, which never changes once resolved.
    component_count: usize,
    /// The HTTP handler for outgoing HTTP requests. See
    /// [`crate::host::http::live_handler`] for why this is weak and how the
    /// two kinds of caller differ.
    http_handler: crate::host::HostRef,
    /// The meter of the host running this workload, stamped onto every store
    /// built for it. Reaches the engine the same way `http_handler` does,
    /// because a store has no other way back to the host that owns it.
    invocation: crate::observability::InvocationMeter,
    /// An optional service component that runs once to completion or for the duration of the workload
    ///
    /// Shared so workload clones reuse the service metadata and cached link.
    /// The few writes after resolution go through `Arc::make_mut`,
    /// so a clone taken earlier keeps what it saw, as a by-value copy did.
    service: Option<Arc<WorkloadService>>,
    /// The ingress plugin-dispatched calls reach the service on, once one has
    /// claimed it as a [`DispatchTarget`]. Present whether or not the workload
    /// has a service — an unclaimed one costs a lock and an empty option.
    service_calls: Arc<ServiceCalls>,
    #[cfg(feature = "host-component-plugins")]
    callback_group: Arc<std::sync::Mutex<Option<super::companion::CompanionGroupOwner>>>,
    /// Set when the workload is being torn down. A [`DispatchTarget`] outlives
    /// the workload it names — a plugin holds one until it is unbound, and is
    /// unbound only after teardown has begun — so a dispatch already on its way
    /// checks this rather than instantiating into a workload that is going away.
    released: Arc<std::sync::atomic::AtomicBool>,
    /// The requested host [`WitInterface`]s to resolve this workload
    /// Shared, because a resolved workload is cloned per request and per
    /// plugin binding and never changes these.
    host_interfaces: Arc<Vec<WitInterface>>,
    /// Native bindings retained after a successful start so a cancelled stop
    /// can resume the same per-plugin teardown journal.
    teardown_bindings: Arc<[PendingBinding]>,
    /// Every plugin bound to this workload, in bind order, with exactly the
    /// interfaces its `on_workload_bind` received. [`Self::unbind_all_plugins`]
    /// hands each the same set back, once per workload.
    plugin_bindings: Arc<[PendingBinding]>,
    /// TLS provider override for `wasi:tls` client connections in this workload.
    #[cfg(feature = "wasi-tls")]
    tls_provider: Option<SharedTlsProvider>,
    /// Where this workload's `emptyDir` volumes live; removed on release.
    scratch: Option<Arc<crate::engine::scratch::ScratchDir>>,
    /// Real ports the host published for this workload's service. Shared by
    /// every clone and emptied by [`Self::begin_teardown`], so stopping the
    /// workload closes the listeners and releases their reservations even
    /// while a plugin still holds a clone.
    published_ports: Arc<std::sync::Mutex<Vec<crate::host::ports::PublishedPort>>>,
}

impl std::fmt::Debug for ResolvedWorkload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("ResolvedWorkload");
        s.field("id", &self.id)
            .field("name", &self.name)
            .field("namespace", &self.namespace)
            .field("host_interfaces", &self.host_interfaces)
            .field("has_service", &self.service.is_some())
            .field("component_count", &self.component_count);
        #[cfg(feature = "wasi-tls")]
        s.field("tls_provider", &self.tls_provider.is_some());
        s.finish_non_exhaustive()
    }
}

/// Everything needed to rebuild a p3 service's store (plain `cli/run` or
/// trigger service), captured by its supervisor so each incarnation gets a
/// FRESH store: after a guest trap the old store can no longer enter ANY
/// component instance ("cannot enter component instance"), so reusing it would
/// leave every restarted incarnation permanently broken.
struct ServiceStoreRecipe {
    engine: wasmtime::Engine,
    stream_payloads: Arc<super::stream_payload::StreamPayloads>,
    /// Weak, like the workload's own; the supervisor holds this recipe for as
    /// long as the service runs.
    http_handler: crate::host::HostRef,
    active_template: ComponentCtxTemplate,
    linked_templates: Vec<ComponentCtxTemplate>,
    linked_instances: Vec<(Arc<str>, wasmtime::component::InstancePre<SharedCtx>)>,
    /// Stamped onto every incarnation's store, so a restart is measured like
    /// the start was. `None` on a host that measures nothing.
    metering: Option<(
        crate::observability::WorkloadIdentity,
        crate::observability::InvocationMeter,
    )>,
}

impl ServiceStoreRecipe {
    /// Build a fresh service store. Always a service store: the flag it passes
    /// is what lets `cli/run` bind its loopback socket, and every store built
    /// from this recipe is an incarnation of a service that may want one.
    async fn build(&self) -> anyhow::Result<wasmtime::Store<SharedCtx>> {
        let store = new_store_from_templates(
            &self.engine,
            &self.stream_payloads,
            &self.http_handler,
            &self.active_template,
            &self.linked_templates,
            &self.linked_instances,
            true,
        )
        .await?;
        // Every store a call is measured on has to be stamped, this one
        // included: a trigger service's deliveries are recorded through the
        // store they run on, and its messaging attributes are built by the
        // plugin rather than from the stamp — so an unstamped store loses
        // fully attributed data points rather than empty ones.
        if let Some((identity, invocation)) = &self.metering {
            store
                .data()
                .executed
                .set_identity(identity.clone(), invocation.clone());
        }
        Ok(store)
    }
}

/// Build a trigger service's host-invoked ingresses, returning them alongside the
/// paired senders to register with the host-side HTTP/messaging ingresses. Called
/// once per incarnation (start and each restart) so a restarted service gets fresh
/// channels whose senders replace the stale registrations.
///
/// The plugin-dispatch ingress is built the same way, but its sender is swapped
/// inside [`ServiceCalls`] rather than returned: dispatchers hold the ingress
/// itself, so a restart replaces the channel under them with nothing to
/// re-register.
#[allow(clippy::type_complexity)]
fn build_trigger_ingresses(
    serves_http: bool,
    serves_messaging: bool,
    service_calls: &ServiceCalls,
) -> (
    Vec<crate::host::trigger_service::Ingress>,
    Option<tokio::sync::mpsc::Sender<crate::host::http::ServiceHttpJob>>,
    Option<tokio::sync::mpsc::Sender<crate::host::trigger_service::MessagingJob>>,
) {
    let mut ingresses = Vec::new();
    if let Some(rx) = service_calls.next_incarnation() {
        ingresses.push(crate::host::trigger_service::Ingress::Guest(rx));
    }
    let http_tx = serves_http.then(|| {
        let (tx, rx) = tokio::sync::mpsc::channel(INGRESS_BACKLOG);
        ingresses.push(crate::host::trigger_service::Ingress::Http(rx));
        tx
    });
    let messaging_tx = serves_messaging.then(|| {
        let (tx, rx) = tokio::sync::mpsc::channel(INGRESS_BACKLOG);
        ingresses.push(crate::host::trigger_service::Ingress::Messaging(rx));
        tx
    });
    (ingresses, http_tx, messaging_tx)
}

/// Pause before the first retry of a restarted trigger service whose ingresses
/// could not be re-registered. Each consecutive refusal waits one step longer,
/// up to [`REREGISTRATION_BACKOFF_MAX`], so a host that refuses for a moment
/// gets that moment instead of the budget being spent in a tight loop.
const REREGISTRATION_BACKOFF_STEP: std::time::Duration = std::time::Duration::from_millis(200);
/// Upper bound on the pause between re-registration attempts.
const REREGISTRATION_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// How long to wait after the `refusals`-th consecutive refused
/// re-registration before trying again.
fn reregistration_backoff(refusals: u32) -> std::time::Duration {
    REREGISTRATION_BACKOFF_STEP
        .saturating_mul(refusals)
        .min(REREGISTRATION_BACKOFF_MAX)
}

/// What a restart needs to register its service's ingresses again.
struct ServiceIngressRegistration {
    http_handler: Arc<dyn crate::host::http::HostHandler>,
    workload_id: Arc<str>,
    workload_name: Arc<str>,
    workload_namespace: Arc<str>,
    ingress_routes: Vec<crate::host::http::IngressRoute>,
    /// The workload's teardown flag (see [`ResolvedWorkload::begin_teardown`]).
    released: Arc<std::sync::atomic::AtomicBool>,
}

/// How registering a restarted service's ingresses ended.
enum Reregistration {
    /// Every ingress is registered: the service may run again.
    Registered,
    /// The host refused an ingress, so this restart cannot serve what the
    /// service was started with. The attempt counts against the restart
    /// budget, as a fault would.
    Refused(anyhow::Error),
    /// The workload began teardown meanwhile: the service must not run again.
    Released,
}

impl ServiceIngressRegistration {
    /// Register a restarted service's ingresses, then undo that if the workload
    /// began teardown meanwhile.
    ///
    /// Ingresses register in the order the first start registers them, and the
    /// first one refused ends the attempt, as it ends the first start. Any that
    /// registered before it are not unbound: their receivers are dropped with
    /// the attempt, which closes them, and the next attempt replaces them with
    /// fresh channels.
    ///
    /// Teardown sets `released` before it unbinds the workload. So if this reads
    /// it unset after registering, teardown's unbind comes later and removes this
    /// registration. If it reads it set, teardown's unbind may already be done,
    /// so this unbinds the workload itself rather than leaving a stopped workload
    /// routed. An unbind is idempotent, so doing both is harmless.
    ///
    /// Must run to completion, as a task of its own: abort the service between
    /// registering and checking `released`, and a registration that landed after
    /// teardown's unbind would stay.
    async fn reregister(
        self,
        http_tx: Option<tokio::sync::mpsc::Sender<crate::host::http::ServiceHttpJob>>,
        messaging_tx: Option<tokio::sync::mpsc::Sender<crate::host::trigger_service::MessagingJob>>,
    ) -> Reregistration {
        let Self {
            http_handler,
            workload_id,
            workload_name,
            workload_namespace,
            ingress_routes,
            released,
        } = self;
        let registered = async {
            if let Some(http_tx) = http_tx {
                http_handler
                    .on_service_http_resolved(&workload_id, &ingress_routes, http_tx)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("failed to re-register service HTTP handler: {e:#}")
                    })?;
            }
            if let Some(messaging_tx) = messaging_tx {
                http_handler
                    .on_trigger_service_messaging_resolved(&workload_id, messaging_tx)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "failed to re-register trigger service messaging handler: {e:#}"
                        )
                    })?;
            }
            anyhow::Ok(())
        }
        .await;
        if !released.load(std::sync::atomic::Ordering::SeqCst) {
            return match registered {
                Ok(()) => Reregistration::Registered,
                Err(e) => Reregistration::Refused(e),
            };
        }
        debug!(
            workload.id = %workload_id,
            "workload began teardown during a service restart; unbinding its ingresses again"
        );
        if let Err(e) = http_handler.on_workload_unbind(&workload_id).await {
            warn!(
                workload.id = %workload_id,
                workload.namespace = %workload_namespace,
                workload.name = %workload_name,
                err = %e,
                "failed to unbind a service re-registered during teardown"
            );
        }
        Reregistration::Released
    }
}

impl ResolvedWorkload {
    /// Executes the service, if present, and returns whether it was run.
    #[instrument(name="execute_service", skip_all, fields(workload.id = self.id.as_ref(), workload.name = self.name.as_ref(), workload.namespace = self.namespace.as_ref()))]
    pub(crate) async fn execute_service(&mut self) -> anyhow::Result<Option<Arc<JoinHandle<()>>>> {
        // Which ingresses the service runs with is settled here, so a plugin
        // claiming it as a dispatch target from now on is refused rather than
        // handed a channel nothing would ever serve.
        self.service_calls.mark_started();
        if self
            .service
            .as_ref()
            .is_some_and(|s| s.metadata.targets_p3())
        {
            // A p3 service that also serves something the host delivers to it —
            // a host-invoked handler export (today `wasi:http/handler`), or
            // calls a plugin dispatches to it — co-drives that with `cli/run`
            // on one instance (see the `trigger service` module).
            if self.service_calls.claimed()
                || self.service.as_ref().is_some_and(|s| {
                    crate::engine::exports_wasi_http(&s.metadata.component)
                        || crate::engine::exports_messaging_handler(&s.metadata.component)
                })
            {
                return self.execute_trigger_service().await;
            }
            return self.execute_service_p3().await;
        }

        let Some(service) = self.service.as_ref() else {
            return Ok(None);
        };
        let pre = service.pre_instantiate()?;
        let mut max_restarts = service.max_restarts;
        self.resolve_service_volume_mounts().await?;
        // Re-borrow after resolving volume mounts, which needs `&mut self`
        let Some(service) = self.service.as_ref() else {
            bail!("service unexpectedly missing during execution");
        };
        let recipe = self.service_store_recipe(&service.metadata).await?;
        let mut store = recipe.build().await?;
        let mut instance = pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| crate::engine::pool_usage::explain_instantiate_failure(store.data(), e))?;
        // Closes the published ports when the service is done for good,
        // so a client is refused rather than accepted and then reset.
        let close_ports = ClosePublishedPortsOnExit(Arc::clone(&self.published_ports));
        let handle = tokio::spawn(async move {
            let _close_ports = close_ports;
            loop {
                match instance.wasi_cli_run().call_run(&mut store).await {
                    Ok(Ok(())) => {
                        info!("service exited successfully");
                        break;
                    }
                    Ok(Err(())) => error!(retries = max_restarts, "service exited with error"),
                    Err(e) => {
                        error!(err = ?e, retries = max_restarts, "service execution failed");
                        crate::engine::trap_remediation::note_guest_fault(store.data(), &e);
                    }
                }
                if max_restarts == 0 {
                    warn!("max restarts reached, service will not be restarted");
                    break;
                }
                max_restarts = max_restarts.saturating_sub(1);
                store = match recipe.build().await {
                    Ok(fresh) => fresh,
                    Err(e) => {
                        error!(err = ?e, "failed to rebuild service store; giving up");
                        break;
                    }
                };
                instance = match pre.instantiate_async(&mut store).await.map_err(|e| {
                    crate::engine::pool_usage::explain_instantiate_failure(store.data(), e)
                }) {
                    Ok(instance) => instance,
                    Err(e) => {
                        error!(err = ?e, "failed to instantiate service; giving up");
                        break;
                    }
                };
            }
        });

        let handle = Arc::new(handle);
        if let Some(s) = self.service_mut() {
            s.handle = Some(Arc::clone(&handle));
        }
        Ok(Some(handle))
    }

    /// Execute a service using P3 (wasi:cli@0.3) CommandPre.
    async fn execute_service_p3(&mut self) -> anyhow::Result<Option<Arc<JoinHandle<()>>>> {
        let service = match self.service.as_ref() {
            Some(s) => Some((
                anyhow::Context::with_context(s.pre_instantiate_p3(), || {
                    format!(
                        "failed to pre-instantiate the P3 service of workload '{}/{}'",
                        s.metadata.workload_namespace(),
                        s.metadata.workload_name()
                    )
                })?,
                s.max_restarts,
            )),
            None => None,
        };

        if let Some((pre, mut max_restarts)) = service {
            self.resolve_service_volume_mounts().await?;
            // Capture the store recipe so each restarted incarnation gets a
            // FRESH store: a trapped store cannot re-enter any component
            // instance, so reuse after a fault would leave every restart
            // permanently broken (and even a clean restart would accumulate
            // stale instances in a reused store).
            let recipe = {
                let Some(service) = self.service.as_ref() else {
                    bail!("service unexpectedly missing during execution");
                };
                self.service_store_recipe(&service.metadata).await?
            };
            let mut store = recipe.build().await?;
            let mut instance = pre
                .instantiate_async(&mut store)
                .await
                .map_err(|e| {
                    crate::engine::pool_usage::explain_instantiate_failure(store.data(), e)
                })
                .context("failed to instantiate P3 service")?;
            // Closes the published ports when the service is done for good,
            // so a client is refused rather than accepted and then reset.
            let close_ports = ClosePublishedPortsOnExit(Arc::clone(&self.published_ports));
            let handle = tokio::spawn(async move {
                let _close_ports = close_ports;
                loop {
                    let result = store
                        .run_concurrent(async move |accessor| {
                            instance.wasi_cli_run().call_run(accessor).await
                        })
                        .await;
                    match result {
                        Ok(Ok(Ok(()))) => {
                            info!("P3 service exited successfully");
                            break;
                        }
                        Ok(Ok(Err(()))) => {
                            error!(retries = max_restarts, "P3 service exited with error");
                            if max_restarts == 0 {
                                warn!("max restarts reached, P3 service will not be restarted");
                                break;
                            }
                        }
                        Ok(Err(e)) | Err(e) => {
                            // `?e`, not `%e`: a trap's message is in the cause
                            // chain, which `Display` leaves out.
                            error!(err = ?e, retries = max_restarts, "P3 service execution failed");
                            crate::engine::trap_remediation::note_guest_fault(store.data(), &e);
                            if max_restarts == 0 {
                                warn!("max restarts reached, P3 service will not be restarted");
                                break;
                            }
                        }
                    }
                    max_restarts = max_restarts.saturating_sub(1);
                    match recipe.build().await {
                        Ok(fresh) => store = fresh,
                        Err(e) => {
                            error!(err = %e, "failed to rebuild P3 service store; giving up");
                            break;
                        }
                    }
                    instance = match pre.instantiate_async(&mut store).await.map_err(|e| {
                        crate::engine::pool_usage::explain_instantiate_failure(store.data(), e)
                    }) {
                        Ok(instance) => instance,
                        Err(e) => {
                            error!(err = ?e, "failed to instantiate P3 service; giving up");
                            break;
                        }
                    };
                }
            });

            let handle = Arc::new(handle);
            if let Some(s) = self.service_mut() {
                s.handle = Some(Arc::clone(&handle));
            }
            Ok(Some(handle))
        } else {
            Ok(None)
        }
    }

    /// Execute a p3 service that also exports a host-invoked handler (today
    /// `wasi:http/handler` and `wasmcloud:messaging`): one instance co-drives
    /// `cli/run` and the handler under a single `run_concurrent` (see
    /// [`crate::host::trigger_service`]). The service runs in its own
    /// long-lived store.
    /// `is_service = true` lets the `cli/run` side bind its loopback socket.
    async fn execute_trigger_service(&mut self) -> anyhow::Result<Option<Arc<JoinHandle<()>>>> {
        let Some(service) = self.service.as_ref() else {
            return Ok(None);
        };
        let pre = service.pre_instantiate_raw()?;
        let (serves_http, serves_messaging, max_restarts) = (
            crate::engine::exports_wasi_http(&service.metadata.component),
            crate::engine::exports_messaging_handler(&service.metadata.component),
            service.max_restarts,
        );
        self.resolve_service_volume_mounts().await?;

        // Capture the store recipe so the supervisor below can rebuild a FRESH
        // store per incarnation: a trapped store cannot re-enter any component
        // instance, so a restart must never reuse it.
        let recipe = {
            let Some(service) = self.service.as_ref() else {
                bail!("service unexpectedly missing during execution");
            };
            self.service_store_recipe(&service.metadata).await?
        };
        let mut store = recipe.build().await?;
        let http_handler = self.http_handler.clone();
        let workload_id: Arc<str> = Arc::from(self.id());
        // Carried for the supervisor's own logs: the id alone does not say
        // which workload's service a restart decision is about.
        let workload_name: Arc<str> = self.name.clone();
        let workload_namespace: Arc<str> = self.namespace.clone();
        // The ingress routes this service serves HTTP on, derived once from the
        // workload's declared interfaces. Passed to every HTTP registration
        // (the first below and each restart re-registration in the supervisor)
        // so a hostname-keyed router can resolve requests to this service.
        let ingress_routes = crate::host::http::http_ingress_routes(self.host_interfaces())?;
        // Set by teardown before it aborts the service and unbinds it, so a
        // restart that re-registers just as the workload stops can tell.
        let released = Arc::clone(&self.released);

        // Build the first incarnation's host-invoked ingresses. Each paired sender
        // is registered with its host-side ingress (the HTTP server, the messaging
        // subscriber), which then delivers to this live instance instead of
        // instantiating a component per request/message. The first registration is
        // synchronous (before the driver spawns) so a delivery immediately after
        // start finds the handler; restarts re-register from inside the supervisor.
        // What a failing `cli/run` costs this service. A service the host only
        // *dispatches* to would, without that ingress, run as a plain p3
        // service — where a `cli/run` error ends the incarnation and spends a
        // restart. Keep that: which plugins a workload binds must not change
        // what its `maxRestarts` means. A service whose handler exports are the
        // point keeps the standing behavior, where the handlers go on serving.
        let cli_run_error = if serves_http || serves_messaging {
            crate::host::trigger_service::CliRunError::Logged
        } else {
            crate::host::trigger_service::CliRunError::Fatal
        };
        let service_calls = Arc::clone(&self.service_calls);
        let (ingresses, http_tx, messaging_tx) =
            build_trigger_ingresses(serves_http, serves_messaging, &service_calls);
        let first = crate::host::trigger_service::PreparedTriggerDriver::instantiate(
            &mut store, &pre, ingresses,
        )
        .await?;
        if let Some(http_tx) = http_tx {
            self.http_handler()?
                .on_service_http_resolved(self.id(), &ingress_routes, http_tx)
                .await
                .map_err(|e| anyhow::anyhow!("failed to register service HTTP handler: {e:#}"))?;
        }
        if let Some(messaging_tx) = messaging_tx {
            self.http_handler()?
                .on_trigger_service_messaging_resolved(self.id(), messaging_tx)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("failed to register trigger service messaging handler: {e:#}")
                })?;
        }

        // Each restart gets a fresh store and replaces the ingress senders.
        let needs_handler = serves_http || serves_messaging;
        // Closes the published ports when the service is done for good,
        // so a client is refused rather than accepted and then reset.
        let close_ports = ClosePublishedPortsOnExit(Arc::clone(&self.published_ports));
        let handle = tokio::spawn(async move {
            let _close_ports = close_ports;
            let mut first = Some(first);
            let mut restarts = max_restarts;
            // Consecutive restarts the host refused to re-register, which
            // paces the next attempt.
            let mut refusals = 0u32;
            loop {
                let result = match first.take() {
                    Some(first) => first.run(&mut store, cli_run_error).await,
                    None => {
                        let (ingresses, http_tx, messaging_tx) =
                            build_trigger_ingresses(serves_http, serves_messaging, &service_calls);
                        // A service with ingresses cannot come back without a
                        // handler to re-register them with. One the host merely
                        // dispatches to has none, and restarts either way.
                        if needs_handler {
                            let Some(http_handler) = http_handler.handler() else {
                                error!(
                                    workload.id = %workload_id,
                                    workload.namespace = %workload_namespace,
                                    workload.name = %workload_name,
                                    "host HTTP handler is no longer available; \
                                     not restarting this workload's service"
                                );
                                break;
                            };
                            // On a task of its own, so aborting this service
                            // cannot stop a re-registration half way, after
                            // its routes are in but before it has checked
                            // whether teardown has already unbound them.
                            let reregistered = tokio::spawn(
                                ServiceIngressRegistration {
                                    http_handler,
                                    workload_id: Arc::clone(&workload_id),
                                    workload_name: Arc::clone(&workload_name),
                                    workload_namespace: Arc::clone(&workload_namespace),
                                    ingress_routes: ingress_routes.clone(),
                                    released: Arc::clone(&released),
                                }
                                .reregister(http_tx, messaging_tx),
                            )
                            .await;
                            match reregistered {
                                Ok(Reregistration::Registered) => refusals = 0,
                                // A refused ingress would leave the service
                                // running without it, or, when it was the
                                // only one, end the service as if it had
                                // exited. Neither is what the restart was
                                // for, so the attempt is spent as a failed
                                // restart and retried while budget remains.
                                Ok(Reregistration::Refused(e)) => {
                                    // Dropping this attempt's receivers closes
                                    // any ingress it did register; the next
                                    // attempt registers fresh channels. Its
                                    // store was never instantiated, so the
                                    // next attempt can still use it.
                                    drop(ingresses);
                                    if restarts == 0 {
                                        error!(
                                            workload.id = %workload_id,
                                            workload.namespace = %workload_namespace,
                                            workload.name = %workload_name,
                                            err = %e,
                                            "trigger service could not re-register its \
                                             ingresses; max restarts reached"
                                        );
                                        break;
                                    }
                                    refusals = refusals.saturating_add(1);
                                    let backoff = reregistration_backoff(refusals);
                                    warn!(
                                        workload.id = %workload_id,
                                        workload.namespace = %workload_namespace,
                                        workload.name = %workload_name,
                                        err = %e,
                                        retries = restarts,
                                        backoff_ms = backoff.as_millis() as u64,
                                        "trigger service could not re-register its \
                                         ingresses; retrying after backoff"
                                    );
                                    restarts = restarts.saturating_sub(1);
                                    tokio::time::sleep(backoff).await;
                                    continue;
                                }
                                // Teardown began, or the registration task
                                // did not finish: there is nothing to restart
                                // into.
                                Ok(Reregistration::Released) | Err(_) => break,
                            }
                        }
                        crate::host::trigger_service::run_trigger_driver(
                            &mut store,
                            &pre,
                            ingresses,
                            cli_run_error,
                        )
                        .await
                    }
                };
                match result {
                    Ok(()) => {
                        info!("trigger service exited");
                        break;
                    }
                    Err(e) if restarts == 0 => {
                        error!(
                            err = %format_args!("{e:#}"),
                            "trigger service faulted; max restarts reached"
                        );
                        break;
                    }
                    Err(e) => {
                        warn!(
                            err = %format_args!("{e:#}"),
                            retries = restarts,
                            "trigger service faulted; restarting"
                        );
                        restarts = restarts.saturating_sub(1);
                        // The faulted store cannot re-enter any component
                        // instance; the next incarnation needs a fresh one.
                        match recipe.build().await {
                            Ok(fresh) => store = fresh,
                            Err(e) => {
                                error!(
                                    err = %format_args!("{e:#}"),
                                    "failed to rebuild trigger service store; giving up"
                                );
                                break;
                            }
                        }
                    }
                }
            }
        });

        let handle = Arc::new(handle);
        if let Some(s) = self.service_mut() {
            s.handle = Some(Arc::clone(&handle));
        }
        Ok(Some(handle))
    }

    /// The workload's virtual network, if it has a service to own one.
    ///
    /// Shared by the service and every component, which is what lets a
    /// component dial its service on `127.0.0.1`.
    pub(crate) fn service_loopback(&self) -> Option<Arc<std::sync::Mutex<loopback::Network>>> {
        self.service
            .as_ref()
            .map(|svc| Arc::clone(&svc.metadata.loopback))
    }

    /// Hand the workload the real listeners the host published for it, so they
    /// close when it is torn down.
    pub(crate) fn set_published_ports(&self, ports: Vec<crate::host::ports::PublishedPort>) {
        *self
            .published_ports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ports;
    }

    /// Close the real listeners published for this workload without waiting
    /// for their sockets to close. Idempotent.
    pub(crate) fn close_published_ports(&self) {
        self.published_ports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Close the real listeners published for this workload, returning once
    /// their sockets are closed so a replacement can bind the same ports.
    pub(crate) async fn close_published_ports_and_wait(&self) {
        let ports = std::mem::take(
            &mut *self
                .published_ports
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        crate::host::ports::close_all(ports).await;
    }

    /// Remove this workload's `emptyDir` volumes. Called on release, not left
    /// to whichever clone of this workload happens to drop last.
    pub(crate) async fn remove_scratch(&self) {
        if let Some(scratch) = &self.scratch {
            scratch.remove_on_blocking_pool().await;
        }
    }

    /// Let go of everything this workload is running, as the first step of
    /// tearing it down (see [`WorkloadResources::release`] and
    /// [`Self::release_unjournaled`], the two teardown paths).
    ///
    /// Dispatch stops here rather than when the plugins are unbound: a plugin
    /// still holding a [`DispatchTarget`] must not build — or park — an
    /// instance in a workload that is going away.
    pub(crate) fn begin_teardown(&self) {
        self.released
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Stop the published listeners accepting before the service stops, so
        // a client is refused instead of waiting out a readiness window the
        // stopping service can never meet. The async teardown paths then wait
        // for the sockets to close.
        for port in self
            .published_ports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            port.abort();
        }
        // Close the dispatch ingress too, so a plugin mid-delivery to the
        // service is told now rather than waiting on a reply from a driver that
        // is about to be aborted.
        #[cfg(feature = "host-component-plugins")]
        self.callback_group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.service_calls.shutdown();
        self.stop_service();
    }

    /// Unbind plugins and HTTP, then remove the scratch; a failed unbind is logged, not retried.
    /// Keep the workload id reserved over the call; see [`crate::host::HostApi::workload_stop`].
    pub(crate) async fn release_unjournaled(&self) {
        self.begin_teardown();
        self.close_published_ports_and_wait().await;
        if let Err(e) = self.unbind_all_plugins().await {
            warn!(
                workload_id = %self.id,
                error = ?e,
                "error unbinding plugins during teardown, continuing"
            );
        }
        self.remove_scratch().await;
    }

    /// The service, for one of the few writes after resolution. Copies it
    /// first when a clone of this workload shares it, so that clone keeps
    /// what it saw, as it did when the service was held by value.
    fn service_mut(&mut self) -> Option<&mut WorkloadService> {
        self.service.as_mut().map(Arc::make_mut)
    }

    /// Aborts the running service [`JoinHandle`] if it exists.
    fn stop_service(&self) {
        if let Some(service) = &self.service
            && let Some(handle) = &service.handle
        {
            handle.abort();
            debug!(
                workload_id = self.id.as_ref(),
                "service for workload aborted"
            );
        }
    }

    /// Access the resolved components and their metadata.
    ///
    /// The map remains writable for metadata updates, but resolution seals
    /// each linker: [`WorkloadMetadata::linker`] then returns an error.
    /// Adding or removing components after resolution is unsupported: the
    /// component count and bindings are settled when the workload is resolved.
    pub fn components(&self) -> Arc<RwLock<BTreeMap<Arc<str>, Box<WorkloadComponent>>>> {
        self.components.clone()
    }

    pub fn host_interfaces(&self) -> &Vec<WitInterface> {
        &self.host_interfaces
    }

    async fn resolve_component_volume_mounts(
        &self,
        component_ids: &[Arc<str>],
    ) -> anyhow::Result<()> {
        resolve_component_volume_mounts_in_map(&self.components, component_ids).await
    }

    async fn resolve_service_volume_mounts(&mut self) -> anyhow::Result<()> {
        let linked_component_ids = self
            .service
            .as_ref()
            .map(|service| {
                service
                    .metadata
                    .linked_components
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.resolve_component_volume_mounts(&linked_component_ids)
            .await?;
        if let Some(service) = self.service_mut()
            && service.metadata.resolved_volume_mounts.is_empty()
            && !service.metadata.volume_mounts.is_empty()
        {
            service.metadata.resolve_volume_mounts().await?;
        }
        Ok(())
    }

    fn component_ctx_template(&self, metadata: &WorkloadMetadata) -> ComponentCtxTemplate {
        #[cfg(feature = "wasi-tls")]
        {
            crate::engine::linked_call::component_ctx_template_from_metadata_with_tls(
                metadata,
                self.tls_provider.clone(),
            )
        }
        #[cfg(not(feature = "wasi-tls"))]
        {
            crate::engine::linked_call::component_ctx_template_from_metadata(metadata)
        }
    }

    #[instrument(name="link_components", skip_all, fields(workload.id = self.id.as_ref(), workload.name = self.name.as_ref(), workload.namespace = self.namespace.as_ref()))]
    async fn link_components(&mut self) -> anyhow::Result<()> {
        // Collect each component's exported component-instance interfaces.
        let mut component_exports: Vec<(ComponentExporter, Vec<String>)> = Vec::new();
        for c in self.components.read().await.values() {
            let mut names = Vec::new();
            for (name, item) in c.component_exports()? {
                // TODO(#11): It's probably a good idea to skip registering wasi@0.2 interfaces
                if name == "wasmcloud:wash/plugin" || name.starts_with("wasmcloud:wash/plugin@") {
                    trace!(name, "skipping internal plugin export");
                    continue;
                }
                if let ComponentItem::ComponentInstance(_) = item {
                    names.push(name);
                } else {
                    warn!(name, "exported item is not a component instance, skipping");
                }
            }
            component_exports.push((
                ComponentExporter {
                    name: Arc::from(c.name()),
                    id: Arc::from(c.id()),
                },
                names,
            ));
        }

        // Build the export→component map for intra-workload linking. An
        // interface exported by more than one component is left out of the map
        // and tracked as ambiguous; it only causes an error if a component
        // actually imports it (host-invoked exports such as
        // `wasmcloud:messaging/handler` or `wasi:http/incoming-handler` are
        // consumed by host plugins, never imported intra-workload, so multiple
        // exporters are fine).
        let exports = build_export_map(&component_exports);

        self.resolve_workload_imports(&exports).await?;

        Ok(())
    }

    /// This function plugs a components imports with the exports of other components
    /// that are already loaded in the plugin system.
    ///
    /// Components are processed in topological order based on their inter-component
    /// dependencies. This ensures that when a component imports from another component,
    /// the exporting component has already had its imports resolved and can be
    /// pre-instantiated.
    async fn resolve_workload_imports(&mut self, exports: &ExportMaps) -> anyhow::Result<()> {
        // Build a dependency graph: for each component, track which other components it imports from
        let mut dependencies: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();

        {
            let components = self.components.read().await;
            for (component_id, component) in components.iter() {
                let mut deps = HashSet::new();
                let ty = component.metadata.component.component_type();
                for (import_name, import_item) in ty.imports(component.metadata.component.engine())
                {
                    if !matches!(import_item.ty, ComponentItem::ComponentInstance(_)) {
                        continue;
                    }
                    let (interface, label) = resolve_import(import_name, import_item.implements);
                    // An import a plugin already bound is the host's (see
                    // `served_within_workload`): the link step skips it, so it
                    // has no exporter to depend on or disambiguate. `bind_plugins`
                    // has run by now, so this is the same answer the link step
                    // reaches through `should_link_component_import`; recording
                    // an edge here anyway would order the graph around a link
                    // that never happens, and can manufacture a false
                    // circular-dependency bail.
                    if !should_link_component_import(
                        import_name,
                        &component.metadata.plugin_bound_instances,
                    ) {
                        if exports.ambiguous.contains(interface) {
                            debug!(
                                component_id = %component_id,
                                import = import_name,
                                interface,
                                "a plugin holds this import, so the sibling components \
                                 that export the interface are not considered for it"
                            );
                        }
                        continue;
                    }
                    match label {
                        // For labeled imports without a labeled exporter, we
                        // record no dependency, as resolution will happen
                        // against the host.
                        //
                        // If the import is labeled and has a matching
                        // exporter, then we must record the exporter as a
                        // dependency.
                        Some(l) => {
                            if let Some((labelled, _)) =
                                labelled_exporter(&exports.exporters, interface, l)?
                                && labelled != component_id
                            {
                                deps.insert(labelled.clone());
                            }
                        }
                        None => {
                            // An interface exported by multiple components can't be
                            // resolved to a single provider for an intra-workload
                            // import: that's the genuine ambiguity the link check
                            // guards against.
                            if exports.ambiguous.contains(interface) {
                                anyhow::bail!(
                                    "component '{component_id}' imports interface \
                                     '{interface}', which is exported by multiple \
                                     components in the workload; cannot disambiguate the \
                                     provider. Import it under an `(implements ..)` label \
                                     naming the component to use."
                                );
                            }
                            if let Some(exporter_id) = exports.unambiguous.get(interface)
                                && exporter_id != component_id
                            {
                                // This import is provided by another component in the workload
                                deps.insert(exporter_id.clone());
                            }
                        }
                    }
                }
                dependencies.insert(component_id.clone(), deps);
            }
        }

        // Topologically sort components: components with no dependencies (or dependencies
        // already processed) come first. This ensures that when we process a component
        // that imports from another component, the exporter has already been resolved.
        let sorted_component_ids = anyhow::Context::context(
            topological_sort_components(&dependencies),
            "failed to determine component processing order - possible circular dependency",
        )?;

        trace!(
            order = ?sorted_component_ids.iter().map(|id| id.as_ref()).collect::<Vec<_>>(),
            "processing components in topological order"
        );

        let companion_components = self.find_companion_components(exports).await?;
        let mut resolved_links: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();

        for component_id in sorted_component_ids {
            // In order to have mutable access to both the workload component and components that need
            // to be instantiated as "plugins" during linking, we remove and re-add the component to the list.
            let mut workload_component = {
                self.components
                    .write()
                    .await
                    .remove(&component_id)
                    .context("component not found during import resolution")?
            };

            let component = workload_component.metadata.component.clone();
            let plugin_bound_instances = workload_component.metadata.plugin_bound_instances.clone();
            let res = match self
                .resolve_component_imports(
                    &component,
                    &mut workload_component.metadata,
                    exports,
                    &plugin_bound_instances,
                    Some(component_id.as_ref()),
                    &companion_components,
                )
                .await
            {
                Ok(direct_links) => {
                    let linked_components = expand_link_closure(&direct_links, &resolved_links);
                    workload_component.linked_components = linked_components;
                    Ok(())
                }
                Err(err) => Err(err),
            };

            let linked_components = workload_component.linked_components.clone();
            let workload_component_id = workload_component.metadata.id.clone();

            self.components
                .write()
                .await
                .insert(workload_component.metadata.id.clone(), workload_component);
            resolved_links.insert(workload_component_id, linked_components);
            // Propagate any errors encountered during import resolution
            res?;
        }

        if let Some(mut shared) = self.service.take() {
            let service = Arc::make_mut(&mut shared);
            let component = service.metadata.component.clone();
            let plugin_bound_instances = service.metadata.plugin_bound_instances.clone();
            let res = match self
                .resolve_component_imports(
                    &component,
                    &mut service.metadata,
                    exports,
                    &plugin_bound_instances,
                    None,
                    &companion_components,
                )
                .await
            {
                Ok(direct_links) => {
                    let linked_components = expand_link_closure(&direct_links, &resolved_links);
                    service.metadata.linked_components = linked_components;
                    Ok(())
                }
                Err(err) => Err(err),
            };

            self.service = Some(shared);

            // Propagate any errors encountered during import resolution
            res?;
        }

        Ok(())
    }

    /// Identifies callee components that must run in a companion store, for one
    /// of two reasons:
    ///
    /// - A component or service imports a non-ephemeral sync function (e.g. a
    ///   guest resource constructor/method or handle-bearing sync call) from
    ///   them.
    /// - An importer in a workload without a service calls both plain sync
    ///   functions and async functions carrying streams or futures. The first
    ///   would run in a store of their own and the second in the caller's, so
    ///   state set through one would be missing from the other.
    ///
    /// Refuses a callee that needs a companion and has a function that one
    /// cannot serve.
    ///
    /// In a workload without a service, a callee whose plain sync functions are
    /// mixed with either kind is also retained: a plain call leaves no handle
    /// to keep the companion, and the state it set, until the next call.
    async fn find_companion_components(
        &self,
        exports: &ExportMaps,
    ) -> anyhow::Result<CompanionComponents> {
        let mut companions = CompanionComponents::default();
        // The first function of each callee that a companion could not serve.
        let mut unsupported: HashMap<Arc<str>, String> = HashMap::new();
        let is_service_workload = self.service.is_some();
        let components = self.components.read().await;

        let mut scan = |component: &wasmtime::component::Component,
                        plugin_bound_instances: &HashSet<String>,
                        importer_id: Option<&str>|
         -> anyhow::Result<()> {
            let engine = component.engine();
            let mut routes: HashMap<Arc<str>, SplitRoutes> = HashMap::new();
            for (import_name, import_item) in component.component_type().imports(engine) {
                let ComponentItem::ComponentInstance(import_instance_ty) = import_item.ty else {
                    continue;
                };
                if !should_link_component_import(import_name, plugin_bound_instances) {
                    continue;
                }
                let (interface, label) = resolve_import(import_name, import_item.implements);
                let resolved = match label {
                    Some(l) => labelled_exporter(&exports.exporters, interface, l)?
                        .map(|(id, _)| id.clone()),
                    None => exports.unambiguous.get(interface).cloned(),
                };
                let Some(exporter_id) = resolved else {
                    continue;
                };
                if importer_id.is_some_and(|self_id| self_id == exporter_id.as_ref()) {
                    continue;
                }
                let split = routes.entry(exporter_id.clone()).or_default();
                for (func_name, export_ty) in import_instance_ty.exports(engine) {
                    let ComponentItem::ComponentFunc(func_ty) = export_ty.ty else {
                        continue;
                    };
                    if !func_is_companion_safe(&func_ty, &self.stream_payloads) {
                        unsupported
                            .entry(exporter_id.clone())
                            .or_insert_with(|| format!("{interface}#{func_name}"));
                    }
                    let plain = func_is_ephemeral_safe(&func_ty);
                    let resource = func_ty
                        .params()
                        .any(|(_, ty)| super::value::carries_resource(&ty))
                        || func_ty
                            .results()
                            .any(|ty| super::value::carries_resource(&ty));
                    if resource || (!func_ty.async_() && !plain) {
                        companions.hosted.insert(exporter_id.clone());
                        split.hosted = true;
                    } else if plain {
                        split.sync_plain |= !func_ty.async_();
                    } else if func_is_bridge_safe(&func_ty, &self.stream_payloads) {
                        split.async_bridged = true;
                    } else {
                        split.async_pinned = true;
                    }
                }
            }
            // In a service workload both kinds of call already run ephemerally.
            if is_service_workload {
                return Ok(());
            }
            for (exporter_id, split) in routes {
                if !split.sync_plain {
                    continue;
                }
                if split.hosted || (split.async_bridged && !split.async_pinned) {
                    companions.retained.insert(exporter_id);
                } else if split.async_pinned {
                    // Its payloads cannot leave the caller's store, so neither
                    // can the calls that carry them.
                    warn!(
                        component_id = exporter_id.as_ref(),
                        "linked component mixes synchronous functions with async functions whose \
                         stream or future payloads are not registered; the two run in separate \
                         instances and do not share state"
                    );
                }
            }
            Ok(())
        };

        for (id, wc) in components.iter() {
            scan(
                wc.metadata
                    .compiled
                    .as_ref()
                    .map_or(&wc.metadata.component, |c| c.compiled.component()),
                &wc.metadata.plugin_bound_instances,
                Some(id.as_ref()),
            )?;
        }
        if let Some(service) = self.service.as_ref() {
            scan(
                service
                    .metadata
                    .compiled
                    .as_ref()
                    .map_or(&service.metadata.component, |c| c.compiled.component()),
                &service.metadata.plugin_bound_instances,
                None,
            )?;
        }
        // A companion serves every call to its callee, so one function it cannot
        // serve would deploy and then fail each time it is called.
        for (id, function) in &unsupported {
            if companions.hosted.contains(id) {
                let name = components.get(id).map_or(id.as_ref(), |c| c.name());
                bail!(
                    "component '{name}' runs in a store of its own, because another component \
                     passes it resources or calls it synchronously with a stream or future, but \
                     {function} carries a stream or future payload that cannot cross stores; \
                     register the payload with Engine::stream_payloads().register, or export \
                     that function from a separate component"
                );
            }
        }
        // Sharing state is no reason to move a callee another component uses in
        // a way a companion cannot serve.
        companions
            .retained
            .retain(|id| !unsupported.contains_key(id));
        // One instance per callee in a group, so retention wins over leasing.
        let retained = companions.retained.iter().cloned().collect::<Vec<_>>();
        companions.hosted.extend(retained);
        Ok(companions)
    }

    async fn resolve_component_imports(
        &self,
        component: &wasmtime::component::Component,
        // Its linker is taken mutably only to link an import another component
        // exports: taking it copies the engine's shared one.
        metadata: &mut WorkloadMetadata,
        exports: &ExportMaps,
        plugin_bound_instances: &HashSet<String>,
        // The importer's own id. A component resolving an import to ITSELF is a
        // no-op rather than a lookup failure: it has already been removed from
        // the component map by the time the exporter is fetched below, so the
        // fetch would `bail!` with a UUID in it. This applies to the unlabelled
        // path too, where it turns that hard deploy failure into a silent skip
        // to host - which is what the unlabelled case meant all along.
        importer_id: Option<&str>,
        companion_components: &CompanionComponents,
    ) -> anyhow::Result<HashSet<Arc<str>>> {
        let mut linked_components = HashSet::new();
        let mut shared_store_components = HashSet::new();
        let ty = component.component_type();
        let imports: Vec<_> = ty.imports(component.engine()).collect();
        // While linking its own imports the service is temporarily taken out of
        // self.service. Both its direct and transitive async calls need the bridge.
        let is_service_workload = importer_id.is_none() || self.service.is_some();

        for (import_name, import_item) in imports.into_iter() {
            match import_item.ty {
                ComponentItem::ComponentInstance(import_instance_ty) => {
                    trace!(name = import_name, "processing component instance import");
                    if !should_link_component_import(import_name, plugin_bound_instances) {
                        trace!(
                            name = import_name,
                            "host plugin already bound import, skipping"
                        );
                        continue;
                    }
                    let (interface, label) = resolve_import(import_name, import_item.implements);
                    let mut all_components = self.components.write().await;
                    let (
                        plugin_component,
                        instance_idx,
                        plugin_component_id,
                        nested_linked_component_ids,
                        plugin_engine,
                    ) = {
                        // A labelled import resolves ONLY through its label. It
                        // must not fall back to the unlabelled single-exporter
                        // route: a label that names no component here is one the
                        // operator meant for a host interface, and quietly
                        // handing it a guest component instead is the kind of
                        // wrong that deploys.
                        let resolved = match label {
                            Some(l) => labelled_exporter(&exports.exporters, interface, l)?
                                .map(|(id, export_name)| (id.clone(), export_name.to_string())),
                            None => exports
                                .unambiguous
                                .get(interface)
                                .map(|id| (id.clone(), interface.to_string())),
                        }
                        .filter(|(exporter, _)| Some(exporter.as_ref()) != importer_id);
                        let Some((exporter_component, export_name)) = resolved else {
                            // Import not provided by another component in the workload.
                            // This is expected for host-provided interfaces (e.g. wasi:*).
                            // If it's not host-provided, linking will fail later with a
                            // clear error from wasmtime.
                            if label.is_some() {
                                // A label naming nothing is the case that deploys and then
                                // fails at instantiation - the failure this routing exists
                                // to remove - so it is worth more than a debug line. Log
                                // the interface too: the label alone is the one string
                                // that does not say what was wanted.
                                warn!(
                                    label = import_name,
                                    interface,
                                    "`(implements ..)` label names no component in this \
                                     workload exporting the interface; assuming \
                                     host-provided"
                                );
                            } else {
                                debug!(
                                    name = import_name,
                                    interface,
                                    "import not found in component exports, assuming host-provided"
                                );
                            }
                            continue;
                        };
                        let nested_linked_component_ids = {
                            let Some(exporter_workload_component) =
                                all_components.get(&exporter_component)
                            else {
                                anyhow::bail!(
                                    "exporting component '{exporter_component}' for import '{import_name}' not found"
                                );
                            };
                            exporter_workload_component
                                .metadata
                                .linked_components
                                .iter()
                                .cloned()
                                .collect::<Vec<_>>()
                        };
                        let Some(plugin_component) = all_components.get_mut(&exporter_component)
                        else {
                            anyhow::bail!(
                                "exporting component '{exporter_component}' for import '{import_name}' not found"
                            );
                        };
                        let plugin_component_id = plugin_component.id.clone();
                        let plugin_engine = plugin_component.metadata.engine().clone();
                        // The exporter uses its own interface name. The importer
                        // linker uses the raw import label.
                        let Some((ComponentItem::ComponentInstance(_), idx)) = plugin_component
                            .metadata
                            .component
                            .get_export(None, &export_name)
                        else {
                            trace!(
                                name = import_name,
                                interface, "skipping non-instance import"
                            );
                            continue;
                        };
                        (
                            plugin_component,
                            idx,
                            plugin_component_id,
                            nested_linked_component_ids,
                            plugin_engine,
                        )
                    };
                    trace!(name = import_name, index = ?instance_idx, "found import at index");

                    // Preinstantiate the plugin instance so we can use it later
                    let pre = plugin_component.pre_instantiate().map_err(|e| {
                        e.context("failed to pre-instantiate during component linking")
                    })?;

                    let mut linker_instance = match metadata.linker()?.instance(import_name) {
                        Ok(i) => i,
                        Err(e) => {
                            trace!(name = import_name, error = %e, "error finding instance in linker, skipping");
                            continue;
                        }
                    };

                    for (export_name, export_ty) in
                        import_instance_ty.exports(plugin_component.metadata.component.engine())
                    {
                        match export_ty.ty {
                            ComponentItem::ComponentFunc(func_ty) => {
                                let (item, func_idx) = match plugin_component
                                    .metadata
                                    .component
                                    .get_export(Some(&instance_idx), export_name)
                                {
                                    Some(res) => res,
                                    None => {
                                        trace!(
                                            name = import_name,
                                            fn_name = export_name,
                                            "failed to get export index, skipping"
                                        );
                                        continue;
                                    }
                                };
                                ensure!(
                                    matches!(item, ComponentItem::ComponentFunc(..)),
                                    "expected function export, found other"
                                );
                                trace!(
                                    name = import_name,
                                    fn_name = export_name,
                                    "linking function import"
                                );
                                let export_is_async = func_ty.async_();
                                // Without a companion, plain-value calls (sync and
                                // async alike) run ephemerally, so stateless
                                // components scale to zero even when called from
                                // a long-lived service. In a service workload,
                                // an async call carrying only relocatable
                                // `stream<T>`/`future<T>` handles also runs
                                // ephemerally — its args/results are relocated
                                // (see `relocate`) rather than copied — so a
                                // stream-carrying backend call can't pin or freeze
                                // the service store.
                                let is_companion =
                                    companion_components.hosted.contains(&plugin_component_id);
                                let plain_safe = func_is_ephemeral_safe(&func_ty);
                                let relocate = !plain_safe
                                    && export_is_async
                                    && is_service_workload
                                    && func_is_bridge_safe(&func_ty, &self.stream_payloads);
                                let make_ephemeral_call = |mode| {
                                    Arc::new(EphemeralLinkedCall {
                                        pre: pre.clone(),
                                        invocation: self.invocation.clone(),
                                        engine: plugin_engine.clone(),
                                        stream_payloads: self.stream_payloads.clone(),
                                        http_handler: self.http_handler.clone(),
                                        components: Arc::downgrade(&self.components),
                                        active_component_id: plugin_component_id.clone(),
                                        linked_component_ids: nested_linked_component_ids.clone(),
                                        #[cfg(feature = "wasi-tls")]
                                        tls_provider: self.tls_provider.clone(),
                                        mode,
                                    })
                                };
                                let target = if is_companion {
                                    LinkedTarget::Companion(Arc::new(
                                        crate::engine::companion::CompanionTarget {
                                            callback_group: None,
                                            call: make_ephemeral_call(
                                                EphemeralCallMode::PlainValue,
                                            ),
                                            param_tys: func_ty.params().map(|(_, ty)| ty).collect(),
                                            result_tys: func_ty.results().collect(),
                                            retain: companion_components
                                                .retained
                                                .contains(&plugin_component_id),
                                        },
                                    ))
                                } else if plain_safe || relocate {
                                    let mode = if relocate {
                                        EphemeralCallMode::Relocated {
                                            param_tys: func_ty.params().map(|(_, ty)| ty).collect(),
                                            result_tys: func_ty.results().collect(),
                                        }
                                    } else {
                                        EphemeralCallMode::PlainValue
                                    };
                                    LinkedTarget::Ephemeral(make_ephemeral_call(mode))
                                } else {
                                    LinkedTarget::SharedStore
                                };

                                let inv = LinkedExportInvocation {
                                    import_name: import_name.into(),
                                    export_name: export_name.into(),
                                    plugin_component_id: plugin_component.id.clone(),
                                    func_idx,
                                    param_tys: Arc::default(),
                                    target,
                                    is_cli_run: WitInterface::from(interface).is_cli_run(),
                                };

                                if matches!(&inv.target, LinkedTarget::SharedStore) {
                                    shared_store_components.insert(inv.plugin_component_id.clone());
                                }
                                linked_components.insert(inv.plugin_component_id.clone());

                                let export_name = inv.export_name.clone();
                                if export_is_async {
                                    linker_instance
                                        .func_new_concurrent(
                                            export_name.as_ref(),
                                            move |accessor, func_ty, params, results| {
                                                let inv = inv.for_caller(&func_ty);
                                                Box::pin(async move {
                                                    invoke_linked_async_export(
                                                        accessor, params, results, &inv,
                                                    )
                                                    .await
                                                })
                                            },
                                        )
                                        .map_err(|e| {
                                            e.context("failed to create concurrent func")
                                        })?;
                                } else {
                                    linker_instance
                                        .func_new_async(
                                            export_name.as_ref(),
                                            move |store, func_ty, params, results| {
                                                let inv = inv.for_caller(&func_ty);
                                                Box::new(async move {
                                                    invoke_linked_sync_export(
                                                        store, params, results, &inv,
                                                    )
                                                    .await
                                                })
                                            },
                                        )
                                        .map_err(|e| {
                                            e.context("failed to wrap sync func in async func")
                                        })?;
                                }
                            }
                            ComponentItem::Resource(resource_ty) => {
                                let (item, _idx) = match plugin_component
                                    .metadata
                                    .component
                                    .get_export(Some(&instance_idx), export_name)
                                {
                                    Some(res) => res,
                                    None => {
                                        trace!(
                                            name = import_name,
                                            resource = export_name,
                                            "failed to get resource index, skipping"
                                        );
                                        continue;
                                    }
                                };
                                let ComponentItem::Resource(_) = item else {
                                    trace!(
                                        name = import_name,
                                        resource = export_name,
                                        "expected resource export, found non-resource, skipping"
                                    );
                                    continue;
                                };

                                // TODO: This should be a comparison of the ComponentItem to the
                                // host resource type, but for some reason the comparison fails.
                                if export_name == "output-stream"
                                    || export_name == "input-stream"
                                    || export_name == "pollable"
                                    || export_name == "tcp-socket"
                                    || export_name == "incoming-value-async-body"
                                {
                                    trace!(
                                        name = import_name,
                                        resource = export_name,
                                        "skipping stream link as it is a host resource type"
                                    );
                                    continue;
                                }

                                trace!(name = import_name, resource = export_name, ty = ?resource_ty, "linking resource import");

                                let is_companion_resource =
                                    companion_components.hosted.contains(&plugin_component_id)
                                        || nested_linked_component_ids
                                            .iter()
                                            .any(|id| companion_components.hosted.contains(id));
                                let resource_res = if is_companion_resource {
                                    super::companion::link_resource(
                                        &mut linker_instance,
                                        export_name,
                                    )
                                } else {
                                    linker_instance.resource(
                                        export_name,
                                        ResourceType::host::<ResourceAny>(),
                                        |_, _| Ok(()),
                                    )
                                };
                                resource_res
                                    .map_err(|e| {
                                        e.context(format!(
                                            "failed to define resource import: {import_name}.{export_name}"
                                        ))
                                    })
                                    .unwrap_or_else(|e| {
                                        trace!(name = import_name, resource = export_name, error = %e, "error defining resource import, skipping");
                                    });
                            }
                            _ => {
                                trace!(
                                    name = import_name,
                                    fn_name = export_name,
                                    "skipping non-function non-resource import"
                                );
                                continue;
                            }
                        }
                    }
                }
                ComponentItem::Resource(resource_ty) => {
                    trace!(
                        name = import_name,
                        ty = ?resource_ty,
                        "component import is a resource, which is not supported in this context. skipping."
                    );
                }
                _ => continue,
            }
        }

        metadata.shared_store_components = shared_store_components;
        Ok(linked_components)
    }

    /// Gets the unique identifier of the workload
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The host-side handler this workload's ingress registers with (the HTTP
    /// server / trigger-service messaging registry). Lets a host plugin (e.g.
    /// the messaging subscriber) deliver an inbound message to a long-lived
    /// trigger-service instance instead of instantiating a component per
    /// message.
    ///
    /// Held weakly, so this fails once the host that owns the handler is gone.
    /// For a caller that would rather skip than fail, see
    /// [`Self::try_http_handler`].
    pub fn http_handler(&self) -> anyhow::Result<Arc<dyn crate::host::http::HostHandler>> {
        self.try_http_handler()
            .ok_or_else(|| anyhow::anyhow!("host HTTP handler is no longer available"))
    }

    /// [`Self::http_handler`] for a path that has something else to do when the
    /// host is gone — a message still deliverable to a component of its own,
    /// say. No error is built for an answer the caller only branches on.
    pub fn try_http_handler(&self) -> Option<Arc<dyn crate::host::http::HostHandler>> {
        self.http_handler.handler()
    }

    /// Gets the name of the workload
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Gets the namespace of the workload
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Id of this workload's long-lived service, if it has one. A plugin is
    /// handed item ids without being told which kind each is; this is how one
    /// tells the service apart from a component.
    pub fn service_id(&self) -> Option<&str> {
        self.service.as_ref().map(|s| s.id())
    }

    /// Returns the number of components in this workload.
    /// Does not include the service component if one is defined.
    ///
    /// Read without the components lock: the set is fixed once resolved, and
    /// the host heartbeat asks every running workload for it.
    pub fn component_count(&self) -> usize {
        self.component_count
    }

    /// Reserve room for the active component and its linked call graph.
    /// Callees that run ephemerally still need headroom while the caller is
    /// active, even though `new_store` does not instantiate them eagerly.
    /// Resolve this once when a trigger binds, under the store metadata lock.
    pub(crate) async fn admit_store(
        &self,
        component_id: &str,
        pool: &super::pool_share::PoolShare,
    ) -> anyhow::Result<super::pool_share::PoolCost> {
        let components = self.components.read().await;
        let component = components
            .get(component_id)
            .context("component ID not found in workload")?;
        let mut instantiated = Vec::with_capacity(component.metadata.linked_components.len() + 1);
        instantiated.push(component.metadata.component());
        let mut may_use_gc = component.metadata.may_use_gc;
        for linked_id in &component.metadata.linked_components {
            let linked = components
                .get(linked_id)
                .with_context(|| format!("linked component '{linked_id}' not found in workload"))?;
            instantiated.push(linked.metadata.component());
            may_use_gc |= linked.metadata.may_use_gc;
        }
        pool.admit_store(instantiated, may_use_gc)
    }

    /// A store for `component_id`, with the components it links to, stamped
    /// with whose execution it runs.
    ///
    /// Built under one read lock: `pre_instantiate_ref` needs only read
    /// access, so concurrent callers don't serialize on a write lock, and
    /// nothing is retained past the returned store.
    ///
    /// The stamp is what lets the epoch callback credit `guest.execution.total`
    /// without a call to hang the number on — the only correct instrument for a
    /// store several calls share. See
    /// [`crate::engine::abandon::GuestExecution`].
    ///
    /// This is the raw store, and a store of its own is what the component asked
    /// *not* to have when it set `poolSize`. A host plugin calling into a
    /// workload should go through [`Self::dispatch_target`] instead, which
    /// serves the call on a warm instance where there is one — and reaches the
    /// workload's service, which has no store to build at all.
    pub async fn new_store(
        &self,
        component_id: &str,
    ) -> anyhow::Result<wasmtime::Store<SharedCtx>> {
        self.new_store_as(component_id, None).await
    }

    /// [`Self::new_store`] for a caller that resolved the component's
    /// [`Self::component_identity`] once, where it registered the route or
    /// subscription, so a request pays neither the read lock nor the
    /// allocations of looking it up again.
    pub(crate) async fn new_store_as(
        &self,
        component_id: &str,
        identity: Option<&crate::observability::WorkloadIdentity>,
    ) -> anyhow::Result<wasmtime::Store<SharedCtx>> {
        let (engine, active_template, linked_templates, mut linked_instances) = {
            let components = self.components.read().await;
            let component = components
                .get(component_id)
                .context("component ID not found in workload")?;
            let metadata = &component.metadata;
            let active_template = self.component_ctx_template(metadata);
            let mut linked_templates = Vec::with_capacity(metadata.linked_components.len());
            let mut linked_instances = Vec::with_capacity(metadata.linked_components.len());
            for linked_id in &metadata.linked_components {
                let linked = components.get(linked_id).with_context(|| {
                    format!("linked component '{linked_id}' not found in workload")
                })?;
                linked_templates.push(self.component_ctx_template(&linked.metadata));
                linked_instances.push((linked_id.clone(), linked.pre_instantiate_ref()?));
            }
            (
                metadata.engine().clone(),
                active_template,
                linked_templates,
                linked_instances,
            )
        };
        let shared = super::linked_call::shared_store_links(&active_template, &linked_templates);
        linked_instances.retain(|(id, _)| shared.contains(id));
        let store = new_store_from_templates(
            &engine,
            &self.stream_payloads,
            &self.http_handler,
            &active_template,
            &linked_templates,
            &linked_instances,
            false,
        )
        .await?;
        // This host's own meter, not a process-wide one: the read lock and the
        // allocations below are on the hot path of the p2 HTTP path, which
        // builds a store per request, and of the per-message messaging paths.
        // A host asked to measure nothing must not pay for them because some
        // other host in the process measures.
        if self.invocation.is_enabled() {
            let identity = match identity {
                Some(identity) => identity.clone(),
                None => self.component_identity(component_id).await,
            };
            store
                .data()
                .executed
                .set_identity(identity, self.invocation.clone());
        }
        Ok(store)
    }

    /// The pool a request store for `component_id` may be parked in, or `None`
    /// when it must be built and dropped per request.
    ///
    /// The component's linked components are instantiated into the same store
    /// by [`Self::new_store`] and live exactly as long as it does, so they have
    /// to have opted in too — see [`instance_pool::poolable`].
    /// Guest calls `component_id` may have in flight at once, as it declared
    /// them. One for an unknown component, or one that keeps no instances.
    ///
    /// The outbound HTTP pool sizes itself off this: a component's concurrent
    /// outbound requests scale with the calls it runs at once.
    pub(crate) async fn call_concurrency(&self, component_id: &str) -> usize {
        self.components
            .read()
            .await
            .get(component_id)
            .map_or(1, |component| component.instances.call_concurrency())
    }

    /// The manifest identity an item's guest-execution measurements carry.
    ///
    /// Manifest names throughout, never the ids — see
    /// [`crate::observability::WorkloadIdentity`] for why. Resolve it once
    /// where a subscription or a route is set up rather than per call: the
    /// name costs a read lock, and it cannot change under a resolved workload.
    pub async fn component_identity(
        &self,
        item_id: &str,
    ) -> crate::observability::WorkloadIdentity {
        // The workload's service is bound as an item like any component and its
        // id arrives here the same way, but it lives outside the component map
        // — so answer for it explicitly rather than letting the lookup miss.
        // Every messaging delivery to a trigger service passes a service id,
        // so a miss here is the steady state for those workloads, not a race.
        // `service` is the name `wasmcloud:messaging`'s admission counter uses
        // for the same item, so the two metrics agree.
        if let Some(service) = &self.service
            && service.id() == item_id
        {
            return crate::observability::WorkloadIdentity::new(
                self.namespace(),
                self.name(),
                "service",
            );
        }
        let name = self
            .components
            .read()
            .await
            .get(item_id)
            .map(|component| Arc::<str>::from(component.name()));
        crate::observability::WorkloadIdentity::new(
            self.namespace(),
            self.name(),
            // Neither a live component nor the service: an item being torn
            // down. The call that raced it still has to be measured under
            // something.
            name.as_deref().unwrap_or("unknown"),
        )
    }

    /// Whether this workload is being torn down, and so must take no more
    /// dispatched calls.
    pub(crate) fn released(&self) -> bool {
        self.released.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolve one of this workload's items — a component, or its service — as
    /// something a host plugin can dispatch work to.
    ///
    /// This is how a plugin that drives an external event stream reaches the
    /// workload's guest code: it resolves a target for each item it was told
    /// about, from [`HostPlugin::on_workload_resolved`], and dispatches through
    /// it for as long as the workload runs. Where the call ends up running —
    /// a warm instance, a store built for it, or the running service — is the
    /// host's to decide; see [`crate::engine::dispatch`].
    ///
    /// `plugin` is the dispatcher's own [`HostPlugin::id`], which names it in
    /// the guest-execution metrics its calls produce. It is `'static` because a
    /// plugin id is fixed for the life of the build, and the attribute would
    /// otherwise be a dimension traffic could invent.
    ///
    /// # What it changes for a service
    ///
    /// A claimed service is run with an ingress for those calls, so it outlives
    /// its own `cli/run`: a push-mode handler whose `run` returns — or which has
    /// no long-running work at all — stays up to keep receiving. Its restart
    /// budget still means what the workload said it means, though: a `cli/run`
    /// that *fails* ends the incarnation and spends one restart, exactly as it
    /// would without any of this.
    ///
    /// # Errors
    ///
    /// - the workload has no such item, or
    /// - the item is a service that cannot serve dispatched calls: a p2 service
    ///   has no concurrent driver to run one alongside its `cli/run`, and a
    ///   service already running cannot have an ingress added to it — which is
    ///   why this belongs in `on_workload_resolved`, before the workload
    ///   starts.
    ///
    /// [`HostPlugin::on_workload_resolved`]: crate::plugin::HostPlugin::on_workload_resolved
    pub async fn dispatch_target(
        &self,
        item_id: &str,
        plugin: &'static str,
    ) -> anyhow::Result<DispatchTarget> {
        DispatchTarget::resolve(self, item_id, plugin).await
    }

    /// Whether `item_id` names this workload's service rather than one of its
    /// components.
    ///
    /// Says nothing about whether that service *can* serve dispatched calls —
    /// see [`Self::service_can_dispatch`], which the callers ask separately
    /// because they answer a refusal differently.
    pub(crate) fn is_service_item(&self, item_id: &str) -> bool {
        self.service.as_ref().is_some_and(|s| s.id() == item_id)
    }

    /// Claim this workload's service as a dispatch target, refusing when it
    /// could never serve one. The claim keeps the service's ingress in place
    /// (see [`ServiceClaim`]); dropping or releasing it before the service
    /// starts takes the ingress back.
    pub(crate) fn claim_service_dispatch(&self) -> anyhow::Result<ServiceClaim> {
        self.service_can_dispatch()?;
        self.service_calls.claim()
    }

    /// Whether this workload's service could serve a call dispatched to it.
    ///
    /// A p2 service drives `wasi:cli/run` and nothing else: it has no
    /// concurrent driver for a call to run alongside that, so there is nowhere
    /// to deliver one. Asking for such a target is an error; *finding* one while
    /// binding a plugin is not, and leaves the workload deploying without that
    /// route.
    pub(crate) fn service_can_dispatch(&self) -> anyhow::Result<()> {
        let service = self
            .service
            .as_ref()
            .context("workload has no service to dispatch to")?;
        ensure!(
            service.metadata.targets_p3(),
            "workload '{}' runs a p2 service, which drives `wasi:cli/run` alone and cannot serve \
             a call dispatched to it; a service a plugin calls into must target wasip3",
            self.id
        );
        Ok(())
    }

    /// What dispatching to `component_id` needs, resolved once: this workload's
    /// own key for it (so a caller holding one does not keep a second copy of
    /// the id), the component's kept link, and the warm set
    /// its calls run on.
    ///
    /// All three under one read lock, so a dispatch takes none: what they answer
    /// is settled when the workload resolves (see
    /// [`WorkloadComponent::pre_instantiate_ref`] and [`instance_pool::poolable`]).
    pub(crate) async fn component_dispatch(
        &self,
        component_id: &str,
    ) -> anyhow::Result<(Arc<str>, InstancePre<SharedCtx>, Option<Arc<InstancePool>>)> {
        let components = self.components.read().await;
        let (id, component) = components.get_key_value(component_id).with_context(|| {
            format!(
                "workload '{}' has no item '{component_id}' to dispatch to",
                self.id
            )
        })?;
        let pre = component.pre_instantiate_ref().with_context(|| {
            format!("component '{component_id}' cannot be pre-instantiated to dispatch to")
        })?;
        let pool = instance_pool::poolable(
            &components,
            component_id,
            &component.metadata.linked_components,
        );
        Ok((Arc::clone(id), pre, pool))
    }

    pub(crate) async fn instance_pool_for_component(
        &self,
        component_id: &str,
    ) -> Option<Arc<InstancePool>> {
        let components = self.components.read().await;
        let component = components.get(component_id)?;
        instance_pool::poolable(
            &components,
            component_id,
            &component.metadata.linked_components,
        )
    }

    /// The instance policy that actually applies to `component_id`'s stores:
    /// [`InstancePolicy::Ephemeral`] unless it *and every component linked
    /// into its store* opted into pooling — the same rule
    /// [`Self::instance_pool_for_component`] applies, for the same reason: a
    /// store holds the whole linked set, so keeping it warm keeps all of them
    /// warm.
    ///
    /// For a plugin that has to keep a warm set of its own rather than
    /// dispatching through [`Self::dispatch_target`] — the `wasmcloud:nats`
    /// subscriber's JetStream deliveries, whose call carries a typed `resource`
    /// handle that is an index into the very store table it must run in, so its
    /// argument cannot exist before the store is chosen. Anything that *can*
    /// take the dispatch path should, and get the pool itself rather than only
    /// the numbers describing it.
    pub async fn warm_instance_policy(&self, component_id: &str) -> InstancePolicy {
        match self.instance_pool_for_component(component_id).await {
            Some(pool) => pool.policy(),
            None => InstancePolicy::Ephemeral,
        }
    }

    /// The identity a service's store runs under.
    ///
    /// Named `service` rather than by a component name it does not have — the
    /// same name `wasmcloud:messaging`'s admission counter gives it, so the two
    /// metrics join. A component's store is stamped by [`Self::new_store`],
    /// which resolves its real manifest name.
    fn service_identity(
        &self,
        metadata: &WorkloadMetadata,
    ) -> crate::observability::WorkloadIdentity {
        crate::observability::WorkloadIdentity::new(
            metadata.workload_namespace(),
            metadata.workload_name(),
            "service",
        )
    }

    /// Capture everything needed to (re)build this service's store, so the
    /// trigger-service supervisor can construct a fresh store per incarnation
    /// without borrowing `self`.
    async fn service_store_recipe(
        &self,
        metadata: &WorkloadMetadata,
    ) -> anyhow::Result<ServiceStoreRecipe> {
        let linked_component_ids = metadata
            .linked_components
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let linked_metadata = {
            let components = self.components.read().await;
            linked_component_ids
                .iter()
                .map(|linked_component_id| {
                    components
                        .get(linked_component_id)
                        .map(|component| component.metadata.clone())
                        .with_context(|| {
                            format!("linked component '{linked_component_id}' not found")
                        })
                })
                .collect::<wasmtime::Result<Vec<_>>>()?
        };
        let active_template = self.component_ctx_template(metadata);
        let linked_templates = linked_metadata
            .iter()
            .map(|metadata| self.component_ctx_template(metadata))
            .collect::<Vec<_>>();
        let mut linked_instances = Vec::with_capacity(linked_component_ids.len());
        for linked_component_id in &linked_component_ids {
            linked_instances.push((
                linked_component_id.clone(),
                self.instantiate_pre(linked_component_id.as_ref()).await?,
            ));
        }

        let shared = super::linked_call::shared_store_links(&active_template, &linked_templates);
        linked_instances.retain(|(id, _)| shared.contains(id));
        Ok(ServiceStoreRecipe {
            engine: metadata.engine().clone(),
            stream_payloads: self.stream_payloads.clone(),
            http_handler: self.http_handler.clone(),
            active_template,
            linked_templates,
            linked_instances,
            metering: self
                .invocation
                .is_enabled()
                .then(|| (self.service_identity(metadata), self.invocation.clone())),
        })
    }

    /// Seal component and service linkers after their imports are resolved
    /// (see [`WorkloadMetadata::seal_linker`]), then point `cleanup` at the
    /// sealed workload. Components share their lock with the snapshot, but
    /// linking may have copied the service, so the snapshot taken before
    /// would otherwise keep the old copy's open linker.
    async fn seal_linkers(&mut self, cleanup: Option<&WorkloadResources>) {
        let mut components = self.components.write().await;
        let sealed = components
            .values_mut()
            .map(|component| component.metadata.seal_linker())
            .filter(|sealed| *sealed)
            .count();
        trace!(sealed, total = components.len(), "sealed component linkers");
        drop(components);
        if let Some(service) = &mut self.service {
            let sealed = Arc::make_mut(service).metadata.seal_linker();
            trace!(sealed, "sealed service linker");
        }
        if let Some(cleanup) = cleanup {
            cleanup.resolved(self);
        }
    }

    /// The kept link for `component_id`, ready to instantiate into a store
    /// the caller owns.
    ///
    /// Only a *component* has one: the workload's service is already
    /// instantiated, so a plugin that would call into either goes through
    /// [`Self::dispatch_target`], which covers both and keeps warm instances in
    /// play.
    pub async fn instantiate_pre(
        &self,
        component_id: &str,
    ) -> anyhow::Result<wasmtime::component::InstancePre<SharedCtx>> {
        // A read lock: the link is kept, so reading it needs only `&self`,
        // and a write lock here would serialize every request and dispatch.
        let components = self.components.read().await;
        let component = components
            .get(component_id)
            .context("component ID not found in workload")?;
        Ok(component.pre_instantiate_ref()?)
    }

    /// Which item of the workload exports `interface` — what a host component
    /// plugin checks before claiming one as the item serving an interface it
    /// imports.
    #[cfg(feature = "host-component-plugins")]
    pub(crate) async fn item_exporting(
        &self,
        item_id: &str,
        interface: &WitInterface,
    ) -> ItemExport {
        let exports = |world: &WitWorld| world.exports.iter().any(|e| e.contains(interface));
        // A workload's long-lived service is bound as an item like any
        // component, and `bind_plugins` hands its id here the same way, but it
        // lives outside the component map — so check it explicitly rather than
        // letting the lookup below miss and read as "exports nothing".
        if let Some(service) = &self.service
            && service.id() == item_id
        {
            if !exports(&service.world()) {
                return ItemExport::None;
            }
            return match export_named(service.component_exports().ok(), interface) {
                Some(export) => ItemExport::Service { export },
                // The world says it serves this and the component does not name
                // it so: a version the two spell differently, or exports that
                // would not parse. Loudly, because everything downstream reads
                // the same as a service that simply does not export it — the
                // workload deploys healthy and every call naming it fails with
                // nothing to connect that to the service.
                None => {
                    tracing::warn!(
                        workload_id = %self.id,
                        service = item_id,
                        %interface,
                        "the workload\'s service declares this interface but exports no \
                         instance matching it; deploying without that route"
                    );
                    ItemExport::None
                }
            };
        }
        let components = self.components.read().await;
        let Some(component) = components.get(item_id) else {
            return ItemExport::None;
        };
        let Some(export) = export_named(component.component_exports().ok(), interface) else {
            return ItemExport::None;
        };
        ItemExport::Component {
            name: Arc::from(component.name()),
            export,
        }
    }

    /// Build the invocations a host component plugin uses to call `interface`
    /// on `component_id`'s export — the reverse of the capability direction,
    /// where the plugin serves what a workload imports.
    ///
    /// A plugin runs in a store of its own, so such a call can never share one
    /// with the callee: arguments and results always move across the boundary.
    /// A component is called in a store of its own — one of its warm instances,
    /// or one built for the call — and the workload's service on the instance
    /// it already runs as.
    ///
    /// Binding validates each requested export. Resource-bearing callbacks share
    /// the workload's companion directory so a plugin can return a handle to
    /// its owning instance across calls.
    #[cfg(feature = "host-component-plugins")]
    pub(crate) async fn external_export_invocations(
        &self,
        component_id: &str,
        interface: &str,
        funcs: &[ExternalCallFunc<'_>],
    ) -> anyhow::Result<BTreeMap<Arc<str>, LinkedExportInvocation>> {
        let (component, engine, linked_component_ids) = {
            let components = self.components.read().await;
            let component = components
                .get(component_id)
                .context("component ID not found in workload")?;
            (
                component.metadata.component.clone(),
                component.metadata.engine().clone(),
                component
                    .metadata
                    .linked_components
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        let Some((ComponentItem::ComponentInstance(_), instance_idx)) =
            component.get_export(None, interface)
        else {
            bail!("component '{component_id}' does not export {interface}");
        };
        // Taken after the read guard above is dropped: this needs the write lock.
        let pre = self.instantiate_pre(component_id).await?;
        let component_id: Arc<str> = Arc::from(component_id);

        let has_resource_exports =
            component
                .component_type()
                .exports(component.engine())
                .any(|(_, export)| {
                    let ComponentItem::ComponentInstance(interface) = export.ty else {
                        return false;
                    };
                    interface.exports(component.engine()).any(|(_, item)| {
                        matches!(
                            item.ty,
                            ComponentItem::ComponentFunc(func)
                                if func.params().any(|(_, ty)| super::value::carries_resource(&ty))
                                    || func.results().any(|ty| super::value::carries_resource(&ty))
                        )
                    })
                });
        let mut invocations = BTreeMap::new();
        for func in funcs {
            let Some((ComponentItem::ComponentFunc(_), func_idx)) =
                component.get_export(Some(&instance_idx), func.name)
            else {
                bail!(
                    "component '{component_id}' exports {interface} but not {}, which a host \
                     component plugin imports; the workload's copy of the interface disagrees \
                     with the plugin's",
                    func.name
                );
            };
            if !super::linked_call::types_are_callback_safe(func.param_tys, &self.stream_payloads)
                || !super::linked_call::types_are_callback_safe(
                    func.result_tys,
                    &self.stream_payloads,
                )
            {
                bail!(
                    "{interface}#{} carries a handle type that cannot cross stores; \
                     register custom stream/future payloads with \
                     Engine::stream_payloads().register",
                    func.name
                );
            }
            let mode = if types_are_ephemeral_safe(func.param_tys)
                && types_are_ephemeral_safe(func.result_tys)
            {
                EphemeralCallMode::PlainValue
            } else {
                EphemeralCallMode::Relocated {
                    param_tys: func.param_tys.into(),
                    result_tys: func.result_tys.into(),
                }
            };
            let call = Arc::new(EphemeralLinkedCall {
                pre: pre.clone(),
                invocation: self.invocation.clone(),
                engine: engine.clone(),
                stream_payloads: self.stream_payloads.clone(),
                http_handler: self.http_handler.clone(),
                components: Arc::downgrade(&self.components),
                active_component_id: Arc::clone(&component_id),
                linked_component_ids: linked_component_ids.clone(),
                #[cfg(feature = "wasi-tls")]
                tls_provider: self.tls_provider.clone(),
                mode,
            });
            let target = if !has_resource_exports
                && super::linked_call::types_are_bridge_safe(func.param_tys, &self.stream_payloads)
                && super::linked_call::types_are_bridge_safe(func.result_tys, &self.stream_payloads)
            {
                LinkedTarget::Ephemeral(call)
            } else {
                let groups = self
                    .callback_group
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let group = groups
                    .as_ref()
                    .context("workload stopped during callback binding")?;
                LinkedTarget::Companion(Arc::new(super::companion::CompanionTarget {
                    call,
                    callback_group: Some(Arc::downgrade(group.group())),
                    param_tys: func.param_tys.into(),
                    result_tys: func.result_tys.into(),
                    retain: false,
                }))
            };
            invocations.insert(
                Arc::from(func.name),
                LinkedExportInvocation {
                    import_name: Arc::from(interface),
                    export_name: Arc::from(func.name),
                    plugin_component_id: Arc::clone(&component_id),
                    func_idx,
                    param_tys: Arc::default(),
                    is_cli_run: WitInterface::from(interface).is_cli_run(),
                    target,
                },
            );
        }
        Ok(invocations)
    }

    /// [`Self::external_export_invocations`] for the workload's service.
    ///
    /// The service already runs; a call reaches it over the ingress `claim`
    /// holds open, on the instance driving `cli/run`, so there is no store to
    /// build and no `InstancePre` to instantiate.
    ///
    /// The caller brings the claim rather than one being taken here, because the
    /// claim is what makes the service run with an ingress at all: a caller that
    /// resolves these invocations and then discards them — a plugin routing to a
    /// component instead — must be able to take that back.
    ///
    /// Resource proxies keep the service's identity across callbacks. The
    /// running service processes destructor requests between calls.
    #[cfg(feature = "host-component-plugins")]
    pub(crate) fn service_export_invocations(
        &self,
        claim: &ServiceClaim,
        interface: &str,
        funcs: &[ExternalCallFunc<'_>],
    ) -> anyhow::Result<BTreeMap<Arc<str>, LinkedExportInvocation>> {
        // No `service_can_dispatch` check here: holding a claim is proof of it,
        // since `claim_service_dispatch` refuses to mint one otherwise.
        let service = self
            .service
            .as_ref()
            .context("workload has no service to call into")?;
        let component = &service.metadata.component;
        let Some((ComponentItem::ComponentInstance(_), instance_idx)) =
            component.get_export(None, interface)
        else {
            bail!("the workload's service does not export {interface}");
        };
        let service_id: Arc<str> = Arc::from(service.id());
        let service_identity =
            crate::observability::WorkloadIdentity::new(self.namespace(), self.name(), "service");

        let mut invocations = BTreeMap::new();
        for func in funcs {
            let Some((ComponentItem::ComponentFunc(_), func_idx)) =
                component.get_export(Some(&instance_idx), func.name)
            else {
                bail!(
                    "the workload's service exports {interface} but not {}, which a host \
                     component plugin imports; the workload's copy of the interface disagrees \
                     with the plugin's",
                    func.name
                );
            };
            if !super::linked_call::types_are_callback_safe(func.param_tys, &self.stream_payloads)
                || !super::linked_call::types_are_callback_safe(
                    func.result_tys,
                    &self.stream_payloads,
                )
            {
                bail!(
                    "{interface}#{} carries a handle type that cannot cross stores; \
                     register custom stream/future payloads with \
                     Engine::stream_payloads().register",
                    func.name
                );
            }
            let plain = types_are_ephemeral_safe(func.param_tys)
                && types_are_ephemeral_safe(func.result_tys);
            invocations.insert(
                Arc::from(func.name),
                LinkedExportInvocation {
                    import_name: Arc::from(interface),
                    export_name: Arc::from(func.name),
                    plugin_component_id: Arc::clone(&service_id),
                    func_idx,
                    param_tys: Arc::default(),
                    is_cli_run: false,
                    target: LinkedTarget::Service(Arc::new(ServiceExportCall {
                        calls: Arc::clone(claim.calls()),
                        components: Arc::downgrade(&self.components),
                        param_tys: func.param_tys.into(),
                        result_tys: func.result_tys.into(),
                        plain,
                        attributes: service_identity
                            .attributes("linked", &format!("{interface}#{}", func.name)),
                    })),
                },
            );
        }
        Ok(invocations)
    }

    /// Unbind every plugin bound to this workload, once each, with the
    /// interfaces it was bound with.
    ///
    /// This should be called when stopping a workload to ensure proper cleanup
    /// of plugin resources. Errors from individual plugin unbind operations are
    /// logged but do not prevent the overall unbind from completing.
    #[instrument(name="unbind_all_plugins", skip_all, fields(workload.id = self.id.as_ref(), workload.name = self.name.as_ref()))]
    pub async fn unbind_all_plugins(&self) -> anyhow::Result<()> {
        trace!(
            workload_id = self.id.as_ref(),
            workload_name = self.name.as_ref(),
            "unbinding all plugins from workload"
        );

        for component in self.components.read().await.values() {
            // Warm instances hold guest resources (sockets, open files) for as
            // long as they stay parked, so release them with the rest of the
            // workload's teardown, and close the pool against a call that is
            // building one right now. Calls still in flight own their own
            // stores and are unaffected.
            component.instances.close();
        }

        // Newest first, the reverse of bind order, as a failed bind rolls back.
        for (plugin, interfaces) in self.plugin_bindings.iter().rev() {
            trace!(
                plugin_id = plugin.id(),
                workload_id = self.id.as_ref(),
                "unbinding plugin from workload"
            );
            if let Err(e) = plugin
                .on_workload_unbind(self.id(), WitInterfaces::new(interfaces))
                .await
            {
                warn!(
                    plugin_id = plugin.id(),
                    workload_id = self.id.as_ref(),
                    error = ?e,
                    "failed to unbind plugin from workload, continuing cleanup"
                );
            }
        }

        // Once per workload, whatever it exports: a workload that only sends
        // HTTP still holds egress state (pooled connections, TLS sessions,
        // connection permits) to release. A handler that is already gone has
        // nothing left to unbind from, so teardown treats that as done.
        if let Some(http_handler) = self.http_handler.handler()
            && let Err(e) = http_handler.on_workload_unbind(self.id()).await
        {
            warn!(
                workload_id = self.id.as_ref(),
                error = ?e,
                "failed to unbind HTTP handler from workload, continuing cleanup"
            );
        }

        // A trigger service registered its HTTP/messaging handlers at start
        // (`execute_trigger_service`); drop those registrations on stop so it no
        // longer receives host-invoked deliveries on a torn-down instance.
        if self.service.is_some()
            && let Some(http_handler) = self.http_handler.handler()
        {
            if let Err(e) = http_handler.on_service_http_unbind(self.id()).await {
                tracing::error!(workload.id = %self.id(), err = %e, "failed to unbind service HTTP handler, continuing");
            }
            if let Err(e) = http_handler
                .on_trigger_service_messaging_unbind(self.id())
                .await
            {
                tracing::error!(workload.id = %self.id(), err = %e, "failed to unbind trigger service messaging handler, continuing");
            }
        }

        Ok(())
    }
}

/// An unresolved workload that has been initialized but not yet bound to plugins.
///
/// An `UnresolvedWorkload` represents a workload that has been validated and compiled
/// but has not yet been bound to host plugins or had its dependencies resolved.
/// This is an intermediate state in the workload lifecycle before becoming a
/// [`ResolvedWorkload`] that can be executed.
///
/// # Lifecycle
///
/// 1. **Creation**: Built from a [`Workload`] specification via [`Engine::initialize_workload`]
/// 2. **Plugin Binding**: Components are bound to required host plugins
/// 3. **Resolution**: Dependencies are resolved and the workload becomes [`ResolvedWorkload`]
/// 4. **Execution**: The resolved workload can create component instances and handle requests
///
/// # Plugin Resolution
///
/// During resolution, the workload will:
/// - Match required interfaces with available plugins
/// - Configure component linkers with plugin implementations
/// - Validate that all dependencies can be satisfied
/// - Create the final executable workload representation
pub struct UnresolvedWorkload {
    /// Preserved through resolution so signature checks and stores use the same adapters.
    stream_payloads: Arc<super::stream_payload::StreamPayloads>,
    /// The unique identifier of the workload, supplied by whoever starts it
    id: Arc<str>,
    /// The name of the workload
    name: Arc<str>,
    /// The namespace of the workload
    namespace: Arc<str>,
    /// The requested host [`WitInterface`]s to resolve this workload
    host_interfaces: Vec<WitInterface>,
    /// The [`WorkloadService`] associated with this workload, if any
    service: Option<WorkloadService>,
    /// All [`WorkloadComponent`]s in the workload.
    ///
    /// Boxed because a `BTreeMap` allocates its first leaf with room for
    /// eleven entries: unboxed, a workload of one component paid for eleven
    /// (several KiB) for as long as it ran.
    components: BTreeMap<Arc<str>, Box<WorkloadComponent>>,
    /// Component IDs in manifest order. Used to pick the first in the manifest
    /// whenever the host can dispatch an export to only one component
    component_order: Vec<Arc<str>>,
    /// TLS provider override for `wasi:tls` client connections in this workload.
    #[cfg(feature = "wasi-tls")]
    tls_provider: Option<SharedTlsProvider>,
    /// Whether the engine links `wasi:tls`, so that the host serves a
    /// `wasi:tls` entry itself. See [`host_links`].
    wasi_tls: bool,
    /// Where this workload's `emptyDir` volumes live, if it has any.
    scratch: Option<Arc<crate::engine::scratch::ScratchDir>>,
    /// The name the orchestrator gave its replicas, if any. See
    /// [`replica_group`].
    replica_group: Option<Arc<str>>,
    /// What the last successful bind bound, carried into
    /// [`ResolvedWorkload::plugin_bindings`].
    plugin_bindings: Vec<PendingBinding>,
    /// The controller it belongs to, which owner-qualified grants match.
    owner: Option<crate::types::WorkloadOwner>,
    /// Plugin-backed `secrets:` entries whose values this workload receives
    /// through its `wasmcloud:secrets` imports.
    plugin_secrets: Vec<crate::plugin::PluginSecretFrom>,
}

type PendingBinding = (Arc<dyn HostPlugin>, HashSet<WitInterface>);

/// Resources a native workload has acquired, recorded before each binding await.
/// The host retains this journal when a start or stop is cancelled, until teardown
/// succeeds; a later stop can retry a failed cleanup without reusing its ID.
#[derive(Clone, Default)]
pub(crate) struct WorkloadResources {
    state: Arc<std::sync::Mutex<WorkloadResourceState>>,
    release_lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingHttpUnbind {
    Workload,
    ServiceHttp,
    ServiceMessaging,
}

#[derive(Clone, Default)]
struct WorkloadResourceState {
    bindings: Vec<Option<PendingBinding>>,
    resolved: Option<ResolvedWorkload>,
    http_unbinds: Vec<PendingHttpUnbind>,
    /// Pending until removed; kept apart from `resolved`, which goes once HTTP
    /// is unbound.
    scratch: Option<Arc<crate::engine::scratch::ScratchDir>>,
}

impl WorkloadResources {
    pub(crate) fn commit(&self, workload: &mut ResolvedWorkload) {
        workload.teardown_bindings = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bindings
            .iter()
            .flatten()
            .cloned()
            .collect();
    }

    pub(crate) fn for_teardown(workload: &ResolvedWorkload) -> Self {
        let resources = Self::default();
        for (plugin, interfaces) in workload.teardown_bindings.iter() {
            resources.binding(Arc::clone(plugin), interfaces.clone());
        }
        resources.resolved(workload);
        resources
    }

    fn binding(&self, plugin: Arc<dyn HostPlugin>, interfaces: HashSet<WitInterface>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bindings
            .push(Some((plugin, interfaces)));
    }

    pub(crate) fn resolved(&self, workload: &ResolvedWorkload) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.resolved = Some(workload.clone());
        state.scratch = workload.scratch.clone();
        state.http_unbinds = vec![PendingHttpUnbind::Workload];
        if workload.service.is_some() {
            state.http_unbinds.extend([
                PendingHttpUnbind::ServiceHttp,
                PendingHttpUnbind::ServiceMessaging,
            ]);
        }
    }

    pub(crate) async fn release(&self, workload_id: &str) -> anyhow::Result<()> {
        // Record each successful step before another await, so failed or
        // cancelled cleanup resumes without repeating completed callbacks.
        let _release = self.release_lock.lock().await;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut failure = None;
        // Taken, so this copy is gone before the scratch removal below: a live
        // workload holds its volumes open, and Windows cannot remove them.
        if let Some(resolved) = state.resolved.take() {
            resolved.begin_teardown();
            resolved.close_published_ports_and_wait().await;
            for component in resolved.components.read().await.values() {
                component.instances.close();
            }
            if let Some(handler) = resolved.http_handler.handler() {
                // Each hook tolerates an ID that was never registered.
                for step in state.http_unbinds {
                    let result = match step {
                        PendingHttpUnbind::Workload => {
                            handler.on_workload_unbind(workload_id).await
                        }
                        PendingHttpUnbind::ServiceHttp => {
                            handler.on_service_http_unbind(workload_id).await
                        }
                        PendingHttpUnbind::ServiceMessaging => {
                            handler
                                .on_trigger_service_messaging_unbind(workload_id)
                                .await
                        }
                    };
                    match result {
                        Ok(()) => self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .http_unbinds
                            .retain(|pending| *pending != step),
                        Err(error) => failure = Some(error),
                    }
                }
            } else {
                self.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .http_unbinds
                    .clear();
            }
            let mut pending = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.http_unbinds.is_empty() {
                pending.resolved = None;
            }
        }
        for (index, binding) in state.bindings.iter().enumerate().rev() {
            let Some((plugin, interfaces)) = binding else {
                continue;
            };
            match plugin
                .on_workload_unbind(workload_id, WitInterfaces::new(interfaces))
                .await
            {
                Ok(()) => {
                    if let Some(pending) = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .bindings
                        .get_mut(index)
                    {
                        *pending = None;
                    }
                }
                Err(error) => {
                    warn!(plugin_id = plugin.id(), workload_id, %error, "cancelled workload cleanup failed");
                    failure = Some(error);
                }
            }
        }
        // Last, once HTTP is unbound: a live route still serves from it. A
        // failed removal stays pending for a retry; it does not fail the stop.
        let http_unbound = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .http_unbinds
            .is_empty();
        if http_unbound
            && let Some(scratch) = &state.scratch
            && scratch.remove_on_blocking_pool().await
        {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .scratch = None;
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl UnresolvedWorkload {
    /// Creates a new unresolved workload from its constituent parts.
    ///
    /// # Arguments
    /// * `id` - Unique identifier for this workload instance
    /// * `name` - Human-readable name of the workload
    /// * `namespace` - Namespace for workload organization
    /// * `engine` - The WebAssembly engine for compilation and execution
    /// * `service` - Optional long-running service component
    /// * `components` - Iterator of components that make up this workload
    /// * `host_interfaces` - Required WIT interfaces that must be provided by host plugins
    ///
    /// # Returns
    /// A new `UnresolvedWorkload` ready for plugin binding and resolution.
    pub fn new(
        id: impl Into<Arc<str>>,
        name: impl Into<Arc<str>>,
        namespace: impl Into<Arc<str>>,
        service: Option<WorkloadService>,
        components: impl IntoIterator<Item = WorkloadComponent>,
        host_interfaces: Vec<WitInterface>,
    ) -> Self {
        let mut component_order = Vec::new();
        Self {
            stream_payloads: Arc::default(),
            id: id.into(),
            name: name.into(),
            namespace: namespace.into(),
            service,
            components: components
                .into_iter()
                .map(|c| {
                    let id: Arc<str> = Arc::from(c.id());
                    component_order.push(id.clone());
                    (id, Box::new(c))
                })
                .collect(),
            component_order,
            host_interfaces,
            #[cfg(feature = "wasi-tls")]
            tls_provider: None,
            // `EngineBuilder`'s default. `Engine::initialize_workload` sets the
            // engine's own; a workload built directly sets it with
            // `with_wasi_tls`.
            wasi_tls: false,
            scratch: None,
            replica_group: None,
            plugin_bindings: Vec::new(),
            owner: None,
            plugin_secrets: Vec::new(),
        }
    }

    /// Use the engine's stream/future payload adapters for linking and store construction.
    ///
    /// [`super::Engine::initialize_workload`] sets this automatically. When building
    /// a workload directly, pass a clone of [`super::Engine::stream_payloads`].
    /// Register payload types before resolving the workload or loading plugins.
    pub fn with_stream_payloads(
        mut self,
        stream_payloads: Arc<super::stream_payload::StreamPayloads>,
    ) -> Self {
        self.stream_payloads = stream_payloads;
        self
    }

    pub(crate) fn with_scratch(
        mut self,
        scratch: Option<Arc<crate::engine::scratch::ScratchDir>>,
    ) -> Self {
        self.scratch = scratch;
        self
    }

    /// Whether the engine this workload runs on links `wasi:tls`, which
    /// decides whether the host or a plugin serves a declared `wasi:tls`
    /// interface.
    ///
    /// [`super::Engine::initialize_workload`] sets this automatically. It is
    /// off by default, as on an [`EngineBuilder`](super::EngineBuilder), so a
    /// workload built directly for an engine that links `wasi:tls` (through
    /// `with_wasi_tls(true)` or a TLS provider) must pass `true` here.
    pub fn with_wasi_tls(mut self, enabled: bool) -> Self {
        self.wasi_tls = enabled;
        self
    }

    /// Take the name the orchestrator gave its replicas from `annotations`.
    /// See [`replica_group`].
    pub(crate) fn with_annotations(mut self, annotations: &HashMap<String, String>) -> Self {
        self.replica_group = replica_group(annotations).map(Arc::from);
        self
    }

    /// Record the controller the workload belongs to.
    pub(crate) fn with_owner(mut self, owner: Option<crate::types::WorkloadOwner>) -> Self {
        self.owner = owner;
        self
    }

    /// Record the plugin-backed `secrets:` entries this workload references.
    pub(crate) fn with_plugin_secrets(
        mut self,
        plugin_secrets: Vec<crate::plugin::PluginSecretFrom>,
    ) -> Self {
        self.plugin_secrets = plugin_secrets;
        self
    }

    /// The name it keeps across replicas, what a plugin secret's grant by name
    /// matches: the orchestrator's for its replicas, else its own. A grant
    /// that names an owner's kind matches the owner instead.
    pub fn grant_name(&self) -> &str {
        self.replica_group.as_deref().unwrap_or(&self.name)
    }

    /// Iterates the workload's components in manifest order.
    fn components_in_manifest_order(&self) -> impl Iterator<Item = &WorkloadComponent> {
        self.component_order
            .iter()
            .filter_map(|id| self.components.get(id).map(|c| &**c))
    }

    /// Picks the component that serves a host-dispatched export. Used
    /// whenever the host can route an export to only one component
    /// per workload (e.g. the `wasi:http` entrypoint). When several
    /// components carry the export, a warning will be logged.
    fn select_exporter(
        &self,
        export: &str,
        exports: impl Fn(&WorkloadComponent) -> bool,
    ) -> Option<&WorkloadComponent> {
        let mut exporters = self.components_in_manifest_order().filter(|c| exports(c));
        let selected = exporters.next()?;
        let ignored: Vec<&str> = exporters.map(|c| c.name()).collect();
        if !ignored.is_empty() {
            warn!(
                export,
                selected = selected.name(),
                ?ignored,
                "multiple components carry an export the host dispatches to only one component; routing to the first in manifest order and ignoring the rest"
            );
        }
        Some(selected)
    }

    /// Override the TLS provider used for `wasi:tls` client connections in this workload.
    ///
    /// Use this to plug in an alternative TLS backend, install a custom root
    /// certificate store (corporate CAs, certificate pinning), or integrate
    /// with HSM-backed key material.
    #[cfg(feature = "wasi-tls")]
    pub fn with_tls_provider(mut self, provider: SharedTlsProvider) -> Self {
        self.tls_provider = Some(provider);
        self
    }

    /// Apply an optional TLS provider override. No-op when `None`.
    #[cfg(feature = "wasi-tls")]
    pub fn maybe_with_tls_provider(self, provider: Option<SharedTlsProvider>) -> Self {
        match provider {
            Some(p) => self.with_tls_provider(p),
            None => self,
        }
    }

    /// Removes and returns the component `id`, if present.
    ///
    /// Used by the host-component-plugin loader, which represents a loading
    /// plugin's own native-capability imports as a synthetic single-component
    /// workload purely to reuse `bind_plugins`'s matching/rollback logic, then
    /// recovers the (now-linked) component this way instead of exposing the
    /// backing map.
    #[cfg(feature = "host-component-plugins")]
    pub(crate) fn take_component(&mut self, id: &str) -> Option<WorkloadComponent> {
        self.components.remove(id).map(|c| *c)
    }

    /// Bind this workload to the host plugins based on the requested
    /// interfaces. Returns a list of plugins and the component IDs they were bound to.
    #[allow(clippy::type_complexity)]
    pub async fn bind_plugins(
        &mut self,
        plugins: &HashMap<&'static str, Arc<dyn HostPlugin + 'static>>,
        plugin_bindings: &crate::plugin::PluginBindings,
    ) -> anyhow::Result<Vec<(Arc<dyn HostPlugin + 'static>, Vec<String>)>> {
        self.bind_plugins_for_start(plugins, plugin_bindings, None)
            .await
    }

    #[allow(clippy::type_complexity)]
    #[instrument(name = "bind_plugins", skip_all)]
    async fn bind_plugins_for_start(
        &mut self,
        plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
        plugin_bindings: &crate::plugin::PluginBindings,
        cleanup: Option<&WorkloadResources>,
    ) -> anyhow::Result<Vec<(Arc<dyn HostPlugin>, Vec<String>)>> {
        // Before anything binds, so there is nothing to unbind: two plugins
        // overriding one WASI interface is a host misconfiguration.
        crate::plugin::check_wasi_overrides(plugins, self.wasi_tls)?;
        // Track bound plugins with their matched interfaces for cleanup on failure
        let mut bound_plugins_with_interfaces: Vec<BoundPluginWithInterfaces> = Vec::new();
        let mut bound_plugins: Vec<(Arc<dyn HostPlugin + 'static>, Vec<String>)> = Vec::new();
        // Whether any plugin bound a `wasmcloud:secrets` interface for this
        // workload, receiving its `plugin_secrets`.
        let mut workload_secrets_bound = false;

        // Collect all component's required (unmatched) host interfaces
        // This tracks which interfaces each component still needs to be bound
        let mut unmatched_interfaces: HashMap<IdFlavor, HashSet<WitInterface>> = HashMap::new();
        let mut host_interfaces = {
            // filter out Plugins fulfilled by host. `handler` is the unified
            // WASI P3 http interface (covers both incoming and outgoing);
            // `incoming-handler`/`outgoing-handler` are its P2 equivalents.
            let http_iface =
                WitInterface::from("wasi:http/incoming-handler,outgoing-handler,handler");
            self.host_interfaces
                .iter()
                .filter(|wit_interface| !http_iface.contains(wit_interface))
                .cloned()
                .collect::<Vec<_>>()
        };

        trace!(host_interfaces = ?host_interfaces, "determining missing guest interfaces");

        // A workload serves itself before the host does. Every component's world
        // up front, so an interface one component imports and another exports can
        // be recognised as already answered from inside the workload — see
        // [`served_within_workload`].
        let component_worlds: Vec<(Arc<str>, Arc<str>, WitWorld)> = self
            .components
            .iter()
            .map(|(id, component)| (id.clone(), Arc::from(component.name()), component.world()))
            .collect();

        let service_world = self.service.as_ref().map(|service| service.world());

        if !self.plugin_secrets.is_empty() {
            synthesize_workload_secrets_interfaces(
                &mut host_interfaces,
                service_world.as_ref(),
                &component_worlds,
            );
        }

        // A component named after a declared `hostInterfaces` label shadows it.
        // The host wins (see `served_within_workload`), but the manifest reads
        // as though the component should serve that label. Only worth saying
        // when something actually imports under the label: a component that
        // merely exports a host-served interface is the ordinary case, and is
        // how the host reaches into a workload at all.
        for entry in &host_interfaces {
            let Some(label) = entry.name.as_deref() else {
                continue;
            };
            // An entry naming no interface matches every interface of its
            // package and never routes in-workload, so nothing can shadow it.
            if entry.interfaces.is_empty() {
                continue;
            }
            let shadowed = component_worlds
                .iter()
                .any(|(_, name, world)| name.as_ref() == label && exports_any_of(entry, world));
            let imported = component_worlds
                .iter()
                .any(|(_, _, world)| imports_under_label(entry, world, label))
                || service_world
                    .as_ref()
                    .is_some_and(|world| imports_under_label(entry, world, label));
            if shadowed && imported {
                warn!(
                    label,
                    "a component shares the name of an `(implements ..)` label declared \
                     under `hostInterfaces`; the host serves that label"
                );
            }
        }

        if let Some((service, world)) = self.service.as_ref().zip(service_world.as_ref()) {
            trace!(?world, "comparing service world to host interfaces");
            // An entry this item uses any of, not every name on it: the entry
            // covers what the whole workload uses (see [`WitWorld::uses`]).
            let required_interfaces: HashSet<WitInterface> = host_interfaces
                .iter()
                .filter(|wit_interface| world.uses(wit_interface))
                .filter(|wit_interface| !served_by_host(wit_interface, world, self.wasi_tls))
                .filter(|wit_interface| {
                    !served_within_workload(wit_interface, service.id(), world, &component_worlds)
                })
                .cloned()
                .collect();

            if !required_interfaces.is_empty() {
                unmatched_interfaces.insert(
                    IdFlavor::Service(Arc::from(service.id())),
                    required_interfaces,
                );
            }
        }

        for (id, _name, world) in &component_worlds {
            trace!(?world, "comparing component world to host interfaces");
            let required_interfaces: HashSet<WitInterface> = host_interfaces
                .iter()
                .filter(|wit_interface| world.uses(wit_interface))
                .filter(|wit_interface| !served_by_host(wit_interface, world, self.wasi_tls))
                .filter(|wit_interface| {
                    !served_within_workload(wit_interface, id, world, &component_worlds)
                })
                .cloned()
                .collect();

            if !required_interfaces.is_empty() {
                unmatched_interfaces.insert(IdFlavor::Component(id.clone()), required_interfaces);
            }
        }

        // A plugin that overrides WASI interfaces (see
        // [`HostPlugin::wasi_overrides`]) is required by every workload item that
        // imports one of them, for each `hostInterfaces` entry the plugin
        // serves. The entry is what opts the workload in; the matching below
        // then binds it like any other required interface.
        for (plugin_id, p) in plugins.iter() {
            let overrides = p.wasi_overrides();
            if overrides.imports.is_empty() {
                continue;
            }
            let world = p.world();
            for entry in &host_interfaces {
                if !world.includes_bidirectional(entry) || !p.claims(entry) {
                    continue;
                }
                if let Some((service, world)) = self.service.as_ref().zip(service_world.as_ref())
                    && overrides.imports.iter().any(|o| world.uses(o))
                {
                    unmatched_interfaces
                        .entry(IdFlavor::Service(Arc::from(service.id())))
                        .or_default()
                        .insert(entry.clone());
                }
                for (id, _name, component_world) in &component_worlds {
                    if !overrides.imports.iter().any(|o| component_world.uses(o)) {
                        continue;
                    }
                    trace!(
                        plugin_id,
                        interface = %entry,
                        component_id = id.as_ref(),
                        "component imports a WASI interface the plugin overrides; requiring the plugin"
                    );
                    unmatched_interfaces
                        .entry(IdFlavor::Component(id.clone()))
                        .or_default()
                        .insert(entry.clone());
                }
            }
        }

        // Every required host interface below must bind for the deployment to
        // succeed.

        // Entries the spec declares that no workload item uses. No item links
        // them, but declaring one still asks for the plugin serving it, so that
        // plugin gets the workload-level `on_workload_bind`,
        // `on_workload_resolved` and `on_workload_unbind`, and no
        // `on_workload_item_bind`. Built-in WASI packages are the host's, not a
        // plugin's, and an entry some item already requires (a WASI override's,
        // say) binds through that item.
        let mut declared_only: HashSet<WitInterface> = host_interfaces
            .iter()
            .filter(|entry| entry.name.is_some() || !host_links(entry, self.wasi_tls))
            .filter(|entry| {
                !service_world
                    .iter()
                    .chain(component_worlds.iter().map(|(_, _, world)| world))
                    .any(|world| world.uses(entry))
            })
            .filter(|entry| {
                !unmatched_interfaces
                    .values()
                    .any(|required| required.contains(*entry))
            })
            .cloned()
            .collect();

        trace!(
            ?unmatched_interfaces,
            ?declared_only,
            "resolving unmatched interfaces"
        );

        let plugin_worlds: Vec<(&'static str, WitWorld)> =
            plugins.iter().map(|(id, p)| (*id, p.world())).collect();
        // Iterate through each plugin first, then check every component for matching worlds.
        //
        // In plugin-id order, not `HashMap` order: where two plugins both match
        // an interface the first one reached claims it, because a matched
        // interface leaves `unmatched_interfaces` once its item bind succeeds.
        // Leaving that to hash iteration makes the same manifest bind
        // differently across process restarts — and with a plugin that *calls*
        // an interface rather than serving it, one of those outcomes fails the
        // deploy. A deterministic order at least makes the result reproducible.
        // Plugins that override WASI bind after the rest, so that nothing binds
        // over a redefinition and shadowing is on only while they bind.
        let mut plugins_in_order: Vec<(&&'static str, &Arc<dyn HostPlugin>)> =
            plugins.iter().collect();
        plugins_in_order.sort_by_key(|(id, p)| (!p.wasi_overrides().imports.is_empty(), **id));
        // Resolve plain-import routes before any plugin binds, keeping
        // compatible entries together: see [`plain_default_routes`].
        let plain_routes = plain_default_routes(plugins, plugin_bindings, &host_interfaces);
        // The plugin that bound each entry, and the items it bound it for, so
        // the duplicate-provider check runs once per entry after binding.
        let mut claimed: HashMap<WitInterface, (&'static str, Vec<String>)> = HashMap::new();
        for (plugin_id, p) in plugins_in_order {
            let plugin_interfaces = p.world();
            trace!(plugin_id = plugin_id, plugin_interfaces = ?plugin_interfaces, "checking plugin interfaces");

            // Whether this plugin takes `wit_interface`, by the same routing
            // rules whether a workload item uses the entry or only the spec
            // declares it.
            let plugin_matches = |wit_interface: &WitInterface| -> bool {
                plugin_qualifies(
                    plugins,
                    plugin_bindings,
                    &plain_routes,
                    plugin_id,
                    p,
                    &plugin_interfaces,
                    wit_interface,
                )
            };

            // Collect bindings for this plugin across all components
            let mut plugin_component_bindings = Vec::new();

            // Check each component to see if this plugin matches any of their required interfaces
            for (component_id, required_interfaces) in unmatched_interfaces.iter() {
                // Find interfaces that this plugin can satisfy for this component
                let matching_interfaces: HashSet<WitInterface> = required_interfaces
                    .iter()
                    .filter(|wit_interface| plugin_matches(wit_interface))
                    .cloned()
                    .collect();

                if !matching_interfaces.is_empty() {
                    plugin_component_bindings.push((component_id.clone(), matching_interfaces));
                }
            }

            let declared_matches: HashSet<WitInterface> = declared_only
                .iter()
                .filter(|wit_interface| plugin_matches(wit_interface))
                .cloned()
                .collect();

            // If this plugin matches any components or spec-only entries, bind it
            if !plugin_component_bindings.is_empty() || !declared_matches.is_empty() {
                // The operator's declaration for this plugin, applied before
                // any of it reaches the plugin, so `on_workload_bind` and
                // `on_workload_item_bind` see the same resolved map and no
                // plugin has to know the policy exists. The pre-resolution
                // interfaces stay in `plugin_component_bindings`: they are what
                // `unmatched_interfaces` is keyed by.
                //
                // Resolution is keyed by binding name across the *whole*
                // workload, not per component: one label is one binding — one
                // connection, one grant — however many entries or components a
                // manifest splits it across.
                let declared = plugin_bindings.for_plugin(plugin_id);
                let schema = p.binding_schema();
                let narrows =
                    |key: &str, host: &str, workload: &str| p.narrows(key, host, workload);
                let requested_interfaces: HashSet<WitInterface> = plugin_component_bindings
                    .iter()
                    .flat_map(|(_, interfaces)| interfaces.clone())
                    .chain(declared_matches.iter().cloned())
                    .collect();
                let requesting = crate::plugin::RequestingWorkload {
                    id: self.id().to_string(),
                    name: self.grant_name().to_string(),
                    namespace: self.namespace().to_string(),
                    owner: self.owner.clone(),
                };
                // The secrets a workload names become workload-origin config on
                // its `wasmcloud-secrets` component/service bindings (not
                // spec-only entries), so the policy below judges them as it
                // would a value the manifest wrote.
                let binds_workload_secrets = !self.plugin_secrets.is_empty()
                    && p.serves_workload_secret_handles()
                    && plugin_component_bindings.iter().any(|(_, interfaces)| {
                        interfaces.iter().any(crate::plugin::is_wasmcloud_secrets)
                    });
                let requested_interfaces = if binds_workload_secrets {
                    match crate::plugin::resolve_workload_secrets(
                        plugins,
                        plugin_bindings,
                        plugin_id,
                        &requesting,
                        &self.plugin_secrets,
                        requested_interfaces,
                        &schema,
                    )
                    .await
                    {
                        Ok(resolved) => resolved,
                        Err(e) => {
                            unbind_all(
                                self.id(),
                                &bound_plugins_with_interfaces,
                                "plugin secret",
                                cleanup,
                            )
                            .await;
                            bail!(e.context(format!(
                                "workload {} cannot bind plugin '{plugin_id}'",
                                self.id()
                            )))
                        }
                    }
                } else {
                    requested_interfaces
                };
                // Plugin-backed secrets become operator config before the
                // policy runs, so it judges them like any other host key. The
                // plugin checked those layers at host start without the values,
                // so it checks the entry and the named bindings this bind
                // filled again; the unnamed binding's layer is checked by the
                // plugin's own bind, as it is without secrets. From here on an
                // error may quote a value or follow from a secret withheld from
                // this workload, so each goes through `explain`.
                let filled = crate::plugin::resolve_plugin_secrets(
                    plugins,
                    &requesting,
                    declared,
                    &requested_interfaces,
                    &schema,
                )
                .await
                .and_then(|filled| {
                    if let Some(refilled) = &filled.refilled {
                        p.validate_bindings(&filled.set.only_bindings(refilled))
                            .map_err(|e| {
                                filled
                                    .errors
                                    .explain(e)
                                    .context("invalid `host.plugins` declaration")
                            })?;
                    }
                    Ok(filled)
                });
                let (declared, bind_errors) = match filled {
                    Ok(filled) => (filled.set, filled.errors),
                    Err(e) => {
                        unbind_all(
                            self.id(),
                            &bound_plugins_with_interfaces,
                            "plugin secret",
                            cleanup,
                        )
                        .await;
                        bail!(e.context(format!(
                            "workload {} cannot bind plugin '{plugin_id}'",
                            self.id()
                        )))
                    }
                };
                let resolved_by_name =
                    match declared.resolve_by_name(&requested_interfaces, &schema, &narrows) {
                        Ok(resolved) => resolved,
                        Err(e) => {
                            let e = bind_errors.explain(e);
                            unbind_all(
                                self.id(),
                                &bound_plugins_with_interfaces,
                                "binding policy",
                                cleanup,
                            )
                            .await;
                            bail!(e.context(format!(
                                "workload {} cannot bind plugin '{plugin_id}'",
                                self.id()
                            )))
                        }
                    };

                let resolved_component_bindings: Vec<HashSet<WitInterface>> =
                    plugin_component_bindings
                        .iter()
                        .map(|(_, interfaces)| {
                            declared.apply_resolved(interfaces, &resolved_by_name)
                        })
                        .collect();

                // Collect all unique interfaces across all component bindings
                // and spec-only entries for on_workload_bind
                let plugin_matched_interfaces: HashSet<WitInterface> = resolved_component_bindings
                    .iter()
                    .flat_map(Clone::clone)
                    .chain(declared.apply_resolved(&declared_matches, &resolved_by_name))
                    .collect();

                // A name selects one backend of a package, so two bindings for
                // one package need two backends to route between. A plugin
                // serving a single instance has one, and collapsing them into
                // it delivers one binding's configuration under both names.
                // The operator declaring names under the plugin's
                // `host.plugins` entry says it routes them, whatever it
                // reports on its own. That declaration cannot authorize an
                // undeclared label to share a restricted unnamed backend,
                // including when Warn permits resolution to proceed.
                let declares_names = declared.named_binding_names().next().is_some();
                let restricts_unnamed = declared.unnamed_binding_restricts(&schema);
                let mut ns_pkg_bindings: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
                for iface in &plugin_matched_interfaces {
                    let binding =
                        crate::plugin::binding_of(plugin_id, iface.name.as_deref()).unwrap_or("");
                    ns_pkg_bindings
                        .entry((iface.namespace.as_str(), iface.package.as_str()))
                        .or_default()
                        .insert(binding);
                }
                for ((ns, pkg), bindings) in ns_pkg_bindings {
                    let routes_names = p.supports_named_instances()
                        || (declares_names
                            && (!restricts_unnamed
                                || bindings
                                    .iter()
                                    .all(|name| declared.permits_binding_name(name, &schema))));
                    if bindings.len() > 1 && !routes_names {
                        let named: Vec<&str> =
                            bindings.iter().copied().filter(|b| !b.is_empty()).collect();
                        // Plugins bind in id order, so earlier ones are already
                        // holding state — a connection, a subscription — for a
                        // workload that is not going to deploy.
                        unbind_all(
                            self.id(),
                            &bound_plugins_with_interfaces,
                            "binding policy",
                            cleanup,
                        )
                        .await;
                        bail!(
                            "plugin '{plugin_id}' does not support named instances, but the \
                             workload declares {} bindings for {ns}:{pkg} (named: {}). Each \
                             name routes to its own backend and this plugin serves one, so \
                             give those entries a single binding, or register a plugin that \
                             implements supports_named_instances().",
                            bindings.len(),
                            named.join(", "),
                        );
                    }
                }

                debug!(
                    plugin_id = plugin_id,
                    interfaces = ?plugin_matched_interfaces,
                    "binding plugin to workload"
                );

                let bind_span = tracing::span!(
                    tracing::Level::INFO,
                    "plugin_on_workload_bind",
                    plugin_id = plugin_id,
                );

                // Call on_workload_bind with the workload and all matched interfaces
                if let Some(cleanup) = cleanup {
                    cleanup.binding(Arc::clone(p), plugin_matched_interfaces.clone());
                }
                if let Err(e) = p
                    .on_workload_bind(self, WitInterfaces::new(&plugin_matched_interfaces))
                    .instrument(bind_span)
                    .await
                {
                    let e = bind_errors.explain(e);
                    tracing::error!(
                        plugin_id = plugin_id,
                        err = ?e,
                        "failed to bind plugin to workload"
                    );
                    // Clean up plugin that just failed first.
                    if cleanup.is_none()
                        && let Err(cleanup_err) = p
                            .on_workload_unbind(
                                self.id(),
                                WitInterfaces::new(&plugin_matched_interfaces),
                            )
                            .await
                    {
                        warn!(
                            plugin_id = plugin_id,
                            error = ?cleanup_err,
                            "failed to cleanup partially bound plugin after bind failure"
                        );
                    }
                    unbind_all(
                        self.id(),
                        &bound_plugins_with_interfaces,
                        "bind failure",
                        cleanup,
                    )
                    .await;
                    bail!(e)
                }

                // Collect component IDs for this plugin
                let mut plugin_component_ids = Vec::new();

                // Now bind each component, with the resolved config the
                // policy produced and the original interfaces to strike off
                // `unmatched_interfaces`.
                for ((id, requested_interfaces), matching_interfaces) in plugin_component_bindings
                    .into_iter()
                    .zip(resolved_component_bindings)
                {
                    let mut workload_item = match &id {
                        IdFlavor::Component(component_id) => WorkloadItem::Component(
                            self.components
                                .get_mut(component_id)
                                .context("component not found during plugin binding")?,
                        ),
                        IdFlavor::Service(_) => {
                            WorkloadItem::Service(self.service.as_mut().ok_or_else(|| {
                                anyhow::anyhow!("Infallible. Service was presented before")
                            })?)
                        }
                    };

                    debug!(
                        plugin_id = plugin_id,
                        component_id = workload_item.id(),
                        interfaces = ?matching_interfaces,
                        "binding plugin to workload item"
                    );

                    let item_bind_span = tracing::span!(
                        tracing::Level::INFO,
                        "plugin_on_workload_item_bind",
                        plugin_id = plugin_id,
                    );
                    // A WASI override redefines names the host already linked; the
                    // linker allows that only for the duration of this bind.
                    let overrides = p.wasi_overrides();
                    let overriding = !overrides.imports.is_empty();
                    let bound = async {
                        if overriding {
                            #[cfg(feature = "wasm_component_model_implements")]
                            if workload_item.plugins().as_ref().is_some_and(|plugins| {
                                plugins.contains_key(
                                    crate::plugin::wasmcloud_broker::WASMCLOUD_BROKER_ID,
                                )
                            }) {
                                crate::plugin::wasmcloud_broker::check_overrides(&overrides)?;
                            }
                            workload_item.linker()?.allow_shadowing(true);
                        }
                        let bound = p
                            .on_workload_item_bind(
                                &mut workload_item,
                                WitInterfaces::new(&matching_interfaces),
                            )
                            .instrument(item_bind_span)
                            .await;
                        if overriding {
                            workload_item.linker()?.allow_shadowing(false);
                        }
                        bound
                    }
                    .await;
                    if let Err(e) = bound {
                        let e = bind_errors.explain(e);
                        tracing::error!(
                            plugin_id = plugin_id,
                            component_id = workload_item.id(),
                            err = ?e,
                            "failed to bind workload item to plugin"
                        );
                        // This plugin's own on_workload_bind succeeded, so it can hold a state until unbind.
                        // Go ahead and unbind immediately before the completed plugins.
                        if cleanup.is_none()
                            && let Err(cleanup_err) = p
                                .on_workload_unbind(
                                    self.id(),
                                    WitInterfaces::new(&plugin_matched_interfaces),
                                )
                                .await
                        {
                            warn!(
                                plugin_id = plugin_id,
                                error = ?cleanup_err,
                                "failed to cleanup partially bound plugin after item bind failure"
                            );
                        }
                        unbind_all(
                            self.id(),
                            &bound_plugins_with_interfaces,
                            "component bind failure",
                            cleanup,
                        )
                        .await;
                        bail!(e)
                    } else {
                        trace!(
                            plugin_id = plugin_id,
                            component_id = workload_item.id(),
                            "successfully bound plugin to component"
                        );
                        workload_item.add_plugin(plugin_id, p.clone());
                        let plugin_world = p.world();
                        let bound_names: Vec<String> = matching_interfaces
                            .iter()
                            .flat_map(|interface| {
                                workload_item.plugin_bound_import_names(
                                    interface,
                                    &plugin_world,
                                    &component_worlds,
                                )
                            })
                            .collect();
                        workload_item.plugin_bound_instances.extend(bound_names);
                        plugin_component_ids.push(workload_item.id().to_string());

                        // Remove matched interfaces from unmatched set
                        if let Some(unmatched) = unmatched_interfaces.get_mut(&id) {
                            for interface in requested_interfaces.iter() {
                                unmatched.remove(interface);
                            }
                        }

                        for interface in requested_interfaces.iter() {
                            claimed
                                .entry(interface.clone())
                                .or_insert_with(|| (*plugin_id, Vec::new()))
                                .1
                                .push(workload_item.id().to_string());
                        }
                    }
                }

                // The first plugin to bind a spec-only entry claims it, as an
                // item's bind claims an interface it uses.
                for interface in &declared_matches {
                    declared_only.remove(interface);
                    claimed
                        .entry(interface.clone())
                        .or_insert_with(|| (*plugin_id, Vec::new()));
                }

                if binds_workload_secrets {
                    workload_secrets_bound = true;
                }
                // Add this plugin with all its bound component IDs
                bound_plugins.push((p.clone(), plugin_component_ids.clone()));
                bound_plugins_with_interfaces.push((
                    p.clone(),
                    plugin_matched_interfaces,
                    plugin_component_ids,
                ));
            }
        }

        // After binding, so an import a plugin bound is not warned about, and
        // before the unmatched check, so a refused workload is warned about too.
        let service_item =
            self.service
                .as_ref()
                .zip(service_world.as_ref())
                .map(|(service, world)| {
                    (
                        service.id(),
                        world,
                        &service.metadata.plugin_bound_instances,
                    )
                });
        let component_items = component_worlds.iter().filter_map(|(id, _, world)| {
            let component = self.components.get(id)?;
            Some((
                id.as_ref(),
                world,
                &component.metadata.plugin_bound_instances,
            ))
        });
        warn_disabled_capabilities(
            &self.id,
            service_item.into_iter().chain(component_items),
            plugins,
            self.wasi_tls,
        );

        // A workload naming plugin secrets with no `wasmcloud-secrets` binding
        // would receive none of them.
        if !self.plugin_secrets.is_empty() && !workload_secrets_bound {
            unbind_all(
                self.id(),
                &bound_plugins_with_interfaces,
                "unbound plugin secret",
                cleanup,
            )
            .await;
            let imports_secrets = service_world
                .iter()
                .chain(component_worlds.iter().map(|(_, _, world)| world))
                .any(|world| {
                    world.imports.iter().any(|import| {
                        crate::plugin::is_wasmcloud_secrets(import)
                            && match import.name {
                                None => import.interfaces.contains("store"),
                                Some(_) => import.interfaces.contains("secret"),
                            }
                    })
                });
            if imports_secrets {
                bail!(
                    "workload {} names plugin secrets, but the built-in `wasmcloud-secrets` \
                     plugin did not bind its `wasmcloud:secrets` imports, so nothing would \
                     receive them",
                    self.id()
                )
            }
            bail!(
                "workload {} names plugin secrets, but none of its components import \
                 `wasmcloud:secrets/store` or a labeled `wasmcloud:secrets/secret`, so nothing \
                 would receive them",
                self.id()
            )
        }

        // Check if all required interfaces were matched
        for (component_id, unmatched) in unmatched_interfaces.iter() {
            if unmatched.iter().any(|entry| !asks_for_a_run_caller(entry)) {
                tracing::error!(
                    component_id = component_id.as_ref(),
                    interfaces = ?unmatched,
                    "no plugins found for requested interfaces"
                );
                unbind_all(
                    self.id(),
                    &bound_plugins_with_interfaces,
                    "unmatched interfaces",
                    cleanup,
                )
                .await;
                bail!(
                    "workload component {component_id} requested interfaces that are not available on this host: {unmatched:?}",
                )
            }
        }

        // One report per entry another plugin would also have served, asked
        // once per entry and only for a workload that binds.
        let mut reports = Vec::new();
        for (interface, (selected, components)) in claimed {
            // Only a plugin other than the selected one that serves the entry
            // can be reported, and most entries have none; this only spares
            // them the routing questions.
            if !plugin_worlds
                .iter()
                .any(|(id, world)| *id != selected && serves(world, &interface))
            {
                continue;
            }
            let ignored: Vec<&str> = providers_for(
                plugins,
                plugin_bindings,
                &plain_routes,
                &plugin_worlds,
                &interface,
            )
            .into_iter()
            .filter(|other| *other != selected)
            .collect();
            if !ignored.is_empty() {
                reports.push((interface, selected, ignored, components));
            }
        }
        // Sorted, so a manifest logs the same lines in the same order on
        // every start.
        reports.sort_by(|a, b| {
            crate::plugin::entry_order(&a.0).cmp(&crate::plugin::entry_order(&b.0))
        });
        for (interface, selected, ignored, mut components) in reports {
            components.sort_unstable();
            components.dedup();
            warn!(
                workload_id = self.id(),
                interface = %interface,
                selected,
                ?ignored,
                ?components,
                "multiple plugins serve an interface this workload uses; binding the \
                 selected plugin and ignoring the rest. Remove the plugins you do not \
                 want, or route the import to the one you do: label it with that plugin's \
                 id or with a binding declared only under that plugin's `host.plugins` \
                 entry, and give an unlabeled import a default route on one plugin only. \
                 This becomes an error in the next minor release"
            );
        }

        self.plugin_bindings = bound_plugins_with_interfaces
            .into_iter()
            .map(|(plugin, interfaces, _)| (plugin, interfaces))
            .collect();
        Ok(bound_plugins)
    }

    /// Resolves the workload by binding it to host plugins and creating the final executable workload.
    ///
    /// This method performs the final resolution step that transforms an unresolved workload
    /// into a [`ResolvedWorkload`] ready for execution. It:
    ///
    /// 1. Binds components to matching host plugins based on required interfaces
    /// 2. Configures component linkers with plugin implementations
    /// 3. Validates that all component dependencies are satisfied
    /// 4. Creates the final resolved workload representation
    /// 5. Notifies plugins that the workload has been resolved
    ///
    /// # Arguments
    /// * `plugins` - Optional map of available host plugins for binding
    ///
    /// # Returns
    /// A [`ResolvedWorkload`] ready for component instantiation and execution.
    ///
    /// # Errors
    /// Returns an error if:
    /// - Required interfaces cannot be satisfied by available plugins
    /// - Plugin binding fails
    /// - Component linking fails
    /// - Plugin notification fails
    pub async fn resolve(
        self,
        plugins: Option<&HashMap<&'static str, Arc<dyn HostPlugin + 'static>>>,
        plugin_bindings: &crate::plugin::PluginBindings,
        host: &crate::host::HostRef,
        meters: &crate::observability::Meters,
    ) -> anyhow::Result<ResolvedWorkload> {
        self.resolve_for_start(plugins, plugin_bindings, host, meters, None)
            .await
    }

    #[instrument(name="resolve_workload", skip_all, fields(workload.id = self.id.as_ref(), workload.name = self.name.as_ref(), workload.namespace = self.namespace.as_ref()))]
    pub(crate) async fn resolve_for_start(
        mut self,
        plugins: Option<&HashMap<&'static str, Arc<dyn HostPlugin>>>,
        plugin_bindings: &crate::plugin::PluginBindings,
        host: &crate::host::HostRef,
        meters: &crate::observability::Meters,
        cleanup: Option<&WorkloadResources>,
    ) -> anyhow::Result<ResolvedWorkload> {
        // One flag per run, shared with every store the run builds. Guest code
        // still running after teardown must not egress as a later run that
        // holds this workload id with other credentials.
        let released: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        for component in self.components.values_mut() {
            component.metadata.run_released = Arc::clone(&released);
        }
        if let Some(service) = self.service.as_mut() {
            service.metadata.run_released = Arc::clone(&released);
        }

        // Bind to plugins
        let bound_plugins = if let Some(plugins) = plugins {
            trace!("binding plugins to workload");
            self.bind_plugins_for_start(plugins, plugin_bindings, cleanup)
                .await?
        } else {
            Vec::new()
        };

        let incoming_http_component = {
            match self
                .host_interfaces
                .iter()
                .any(|hi| hi.is_incoming_http_handler())
            {
                // http was not part of the requested interfaces
                false => None,
                // find first component in the manifest to serve the wasi:http export, if any
                true => self
                    .select_exporter("wasi:http", |c| c.exports_wasi_http())
                    .map(|c| c.id().to_string()),
            }
        };

        // Resolve the workload
        let mut resolved_workload = ResolvedWorkload {
            stream_payloads: self.stream_payloads,
            id: self.id.clone(),
            name: self.name.clone(),
            namespace: self.namespace.clone(),
            component_count: self.components.len(),
            components: Arc::new(RwLock::new(self.components)),
            service: self.service.map(Arc::new),
            service_calls: Arc::default(),
            #[cfg(feature = "host-component-plugins")]
            callback_group: Arc::new(std::sync::Mutex::new(Some(
                super::companion::CompanionGroupOwner::new(Arc::new(
                    super::companion::CompanionGroup::with_max_fibers(
                        crate::host::trigger_service::SERVICE_FIBERS,
                    ),
                )),
            ))),
            released,
            host_interfaces: Arc::new(self.host_interfaces),
            teardown_bindings: Arc::default(),
            plugin_bindings: self.plugin_bindings.into(),
            http_handler: host.clone(),
            invocation: meters.invocation.clone(),
            #[cfg(feature = "wasi-tls")]
            tls_provider: self.tls_provider,
            scratch: self.scratch,
            published_ports: Arc::default(),
        };

        // Link components before plugin resolution
        if let Some(cleanup) = cleanup {
            cleanup.resolved(&resolved_workload);
        }
        if let Err(e) = resolved_workload.link_components().await {
            // If linking fails, unbind all plugins before returning the error
            warn!(
                error = ?e,
                "failed to link components, unbinding all plugins"
            );
            if cleanup.is_none() {
                resolved_workload.release_unjournaled().await;
            }
            bail!(e);
        }

        // Canonicalize component volume mounts up front so bad paths fail at
        // deploy time, not on first request (the service resolves its own).
        let all_component_ids: Vec<Arc<str>> = resolved_workload
            .components
            .read()
            .await
            .keys()
            .cloned()
            .collect();
        if let Err(e) = resolved_workload
            .resolve_component_volume_mounts(&all_component_ids)
            .await
        {
            // Same rollback as the linking failure above: plugins are already
            // bound at this point, so a bad hostPath would otherwise leave
            // their state — a live NATS connection among it — registered
            // against a workload that never deploys.
            warn!(
                error = ?e,
                "failed to resolve component volume mounts, unbinding all plugins"
            );
            if cleanup.is_none() {
                resolved_workload.release_unjournaled().await;
            }
            bail!(e);
        }

        // Binding and linking are done, including the service's sibling
        // imports. Keep the links before notifying plugins, so their
        // `instantiate_pre` finds them already kept.
        resolved_workload.seal_linkers(cleanup).await;

        // Notify plugins of the resolved workload
        for (plugin, component_ids) in bound_plugins.iter() {
            debug!(
                plugin_id = plugin.id(),
                component_count = component_ids.len(),
                "notifying plugin of resolved workload"
            );
            // Call on_workload_resolved for each component this plugin is bound
            // to. A plugin bound only for entries no item uses is told once,
            // with the workload's id in place of a component's.
            let workload_id = [resolved_workload.id().to_string()];
            let targets = if component_ids.is_empty() {
                &workload_id[..]
            } else {
                &component_ids[..]
            };
            for component_id in targets {
                if let Err(e) = plugin
                    .on_workload_resolved(&resolved_workload, component_id.as_str())
                    .await
                {
                    // If we fail to notify a plugin, unbind all plugins that were already bound
                    warn!(
                        plugin_id = plugin.id(),
                        component_id,
                        error = ?e,
                        "failed to notify plugin of resolved workload, unbinding all plugins"
                    );
                    if cleanup.is_none() {
                        resolved_workload.release_unjournaled().await;
                    }
                    bail!(e);
                }
            }
        }

        if let Some(component_id) = incoming_http_component
            && let Some(http_handler) = host.handler()
            && let Err(e) = http_handler
                .on_workload_resolved(&resolved_workload, &component_id)
                .await
        {
            warn!(
                component_id = component_id,
                error = ?e,
                "failed to notify HTTP handler of resolved workload, unbinding all plugins"
            );
            if cleanup.is_none() {
                resolved_workload.release_unjournaled().await;
            }
            bail!(e);
        }

        Ok(resolved_workload)
    }

    /// Gets the unique identifier of the workload
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Gets the name of the workload
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Gets the namespace of the workload
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Id of this workload's service, if it has one.
    pub fn service_id(&self) -> Option<Arc<str>> {
        self.service.as_ref().map(|s| Arc::from(s.id()))
    }

    /// Ids of this workload's components, in sorted order. Excludes the
    /// service — see [`Self::service_id`].
    pub fn component_ids(&self) -> Vec<Arc<str>> {
        self.components.keys().cloned().collect()
    }

    /// Retrieves the interface configuration for a given WIT interface, if it exists.
    pub fn interface_config(&self, interface: &WitInterface) -> Option<&crate::wit::Config> {
        self.host_interfaces
            .iter()
            .find(|i| i.contains(interface))
            .map(|i| &i.config)
    }
}

/// A component's manifest `name`: what an `(implements <name>)` import is
/// written against.
type ComponentName = Arc<str>;

/// A component's runtime id: what the workload's component map is keyed by.
type ComponentId = Arc<str>;

/// One component that exports an interface. Both halves are needed: an
/// `(implements ..)` label matches the `name`, and linking needs the `id`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ComponentExporter {
    name: ComponentName,
    id: ComponentId,
}

/// Callees that linked calls reach in a companion store.
#[derive(Default)]
struct CompanionComponents {
    /// Every such callee.
    hosted: HashSet<Arc<str>>,
    /// Those kept for the life of the root store.
    retained: HashSet<Arc<str>>,
}

/// Where one importer's calls to one callee would run without a companion.
#[derive(Default)]
struct SplitRoutes {
    /// A plain sync function, which runs in a store of its own.
    sync_plain: bool,
    /// A function that only a companion can serve.
    hosted: bool,
    /// An async function in the caller's store that a companion could serve.
    async_bridged: bool,
    /// An async function only the caller's store can serve.
    async_pinned: bool,
}

/// What [`build_export_map`] returns.
struct ExportMaps {
    /// Interface -> the one component exporting it. An interface exported by
    /// more than one component is absent here and listed in
    /// [`Self::ambiguous`] instead.
    unambiguous: HashMap<String, ComponentId>,
    /// Interfaces exported by more than one component.
    ambiguous: HashSet<String>,
    /// Every exporter of every interface, so an `(implements ..)` label can
    /// still choose among them after [`Self::unambiguous`] has dropped it.
    exporters: HashMap<String, Vec<ComponentExporter>>,
}

/// Builds the export->component map used to wire intra-workload component
/// imports. An interface exported by exactly one component is registered for
/// linking; an interface exported by more than one component is "ambiguous",
/// left out of [`ExportMaps::unambiguous`] and listed in
/// [`ExportMaps::ambiguous`] instead.
///
/// Ambiguity is not an error on its own: host-invoked exports (e.g.
/// `wasmcloud:messaging/handler`, `wasi:http/incoming-handler`) are consumed
/// by host plugins and never imported by another component, so multiple
/// exporters are expected. The importer side ([`resolve_workload_imports`])
/// errors only if a component actually imports an ambiguous interface.
fn build_export_map(component_exports: &[(ComponentExporter, Vec<String>)]) -> ExportMaps {
    let mut unambiguous: HashMap<String, ComponentId> = HashMap::new();
    let mut ambiguous: HashSet<String> = HashSet::new();
    // Every exporter of every interface, kept whole. `unambiguous` collapses
    // to nothing the moment two components export the same interface, which is
    // exactly the case an `(implements ..)` label exists to resolve — so the
    // label has to be able to look past that collapse to the candidates.
    let mut exporters: HashMap<String, Vec<ComponentExporter>> = HashMap::new();

    for (exporter, names) in component_exports {
        let component_id = &exporter.id;
        for name in names {
            exporters
                .entry(name.clone())
                .or_default()
                .push(exporter.clone());
            if ambiguous.contains(name) {
                continue;
            }
            if unambiguous.remove(name).is_some() {
                // A second exporter for this interface: mark it ambiguous.
                trace!(
                    name,
                    "interface exported by multiple components; deferring to import side"
                );
                ambiguous.insert(name.clone());
            } else {
                trace!(name, "registering component export for linking");
                unambiguous.insert(name.clone(), component_id.clone());
            }
        }
    }

    ExportMaps {
        unambiguous,
        ambiguous,
        exporters,
    }
}

/// What an intra-workload import resolves to: the interface being asked for,
/// and the `(implements ..)` label if the import carried one.
///
/// A plain import names its interface directly. A labelled import names the
/// LABEL, and carries the interface identity in its `implements` annotation —
/// so reading the import name alone asks the export map for "feed-a" when the
/// map is keyed by "example:feeds/reader@0.1.0", and misses.
fn resolve_import<'a>(
    import_name: &'a str,
    implements: Option<&'a str>,
) -> (&'a str, Option<&'a str>) {
    match implements {
        Some(interface) => (interface, Some(import_name)),
        None => (import_name, None),
    }
}

/// The component and export name a labelled import routes to.
/// Compatible versions can use different import and export names.
///
/// This mirrors the rule already used for host interfaces, where a label
/// matching a registered plugin id routes straight to that plugin because "the
/// id IS the routing key". The component analogue is the same shape and needs
/// no manifest change. An operator-declared binding tier can layer on top later
/// exactly as `declaring_plugins` does for plugins, without disturbing this.
fn labelled_exporter<'a>(
    exporters: &'a HashMap<String, Vec<ComponentExporter>>,
    interface: &str,
    label: &str,
) -> anyhow::Result<Option<(&'a Arc<str>, &'a str)>> {
    let mut candidates: Vec<_> = exporters
        .get_key_value(interface)
        .into_iter()
        .flat_map(|(name, entries)| entries.iter().map(move |entry| (entry, name.as_str())))
        .filter(|(entry, _)| entry.name.as_ref() == label)
        .collect();
    if candidates.is_empty() {
        let imported = WitInterface::from(interface);
        candidates = exporters
            .iter()
            .filter(|(name, _)| WitInterface::from(name.as_str()).contains(&imported))
            .flat_map(|(name, entries)| entries.iter().map(move |entry| (entry, name.as_str())))
            .filter(|(entry, _)| entry.name.as_ref() == label)
            .collect();
    }
    let mut matches = candidates.iter();
    let first = matches.next();
    if first.is_some() && matches.next().is_some() {
        // A label must select one compatible export.
        anyhow::bail!(
            "`(implements {label})` is ambiguous: {} compatible exports named '{label}' \
             provide '{interface}'. A named import must select one export.",
            candidates.len()
        );
    }
    Ok(first.map(|(entry, name)| (&entry.id, *name)))
}

/// Whether the workload answers `entry` for `item_id` out of its own
/// components, so the host is never asked for it: `item_id` imports every one of
/// the entry's interfaces, and each is exported by exactly one *other* component
/// of the same workload.
///
/// Such an import is wired component-to-component by
/// [`ResolvedWorkload::link_components`]. Keeping it away from plugin matching
/// is what makes the workload's own component win, because whoever matches first
/// installs the shim: plugins bind before components are linked, and a plugin
/// that claimed the interface leaves the intra-workload link with nowhere to go
/// — the linker instance is already defined, the link is skipped, and calls
/// silently leave the workload for the plugin.
///
/// Only the *importing* side is filtered. A component that exports the interface
/// keeps the entry, because an export is also how the host reaches into a
/// workload — a `wasi:http` handler, a messaging handler, an interface a host
/// component plugin calls — and where an import points is a separate question
/// from whether the host may call an export.
///
/// Exactly one other exporter, OR several where the importing component names
/// one of them in an `(implements ..)` label. Two unlabelled exporters are the
/// ambiguity [`build_export_map`] declines to resolve, and leaving those to a
/// plugin keeps a workload that deploys today deploying.
///
/// A label the operator declared under `hostInterfaces` is the exception to
/// that exception: it belongs to the host even when a component shares the
/// name. Declaring the label is an explicit statement about routing; a
/// component happening to be named the same thing is not. Without this a
/// component would outrank a declared label and capture traffic the manifest
/// asked the host to serve, which is both a regression against what deploys
/// today and a way for a guest to answer for the host. Zero exporters is
/// unchanged.
/// Whether `world` exports an interface this entry names.
fn exports_any_of(entry: &WitInterface, world: &WitWorld) -> bool {
    entry.interfaces.iter().any(|interface| {
        world
            .exports
            .iter()
            .any(|ex| entry.same_package(ex) && ex.interfaces.contains(interface))
    })
}

/// Whether `world` imports an interface this entry names, under `label`.
fn imports_under_label(entry: &WitInterface, world: &WitWorld, label: &str) -> bool {
    world.imports.iter().any(|im| {
        im.name.as_deref() == Some(label)
            && entry.same_package(im)
            && entry.interfaces.iter().any(|i| im.interfaces.contains(i))
    })
}

fn served_within_workload(
    entry: &WitInterface,
    item_id: &str,
    item_world: &WitWorld,
    component_worlds: &[(Arc<str>, Arc<str>, WitWorld)],
) -> bool {
    // An entry naming no interface matches every interface of its package, so
    // there is nothing specific to have found a provider for.
    if entry.interfaces.is_empty() {
        return false;
    }
    // An item exporting any of the entry's interfaces keeps the entry, so the
    // host can reach that export.
    if exports_any_of(entry, item_world) {
        return false;
    }
    // Of the names left, only the ones this item imports are its to answer: the
    // entry covers what the whole workload uses (see [`WitWorld::uses`]).
    let imported = entry.interfaces.iter().filter(|interface| {
        item_world
            .imports
            .iter()
            .any(|im| entry.same_package(im) && im.interfaces.contains(*interface))
    });

    let mut imports_any = false;
    for interface in imported {
        imports_any = true;
        // Names, not ids: the label is written against the manifest name while
        // the map is keyed by a per-component UUID. Comparing a label to an id
        // is never true, which is what made the first version of this inert.
        let exporter_names: Vec<&str> = component_worlds
            .iter()
            .filter(|(id, _, world)| {
                id.as_ref() != item_id
                    && world
                        .exports
                        .iter()
                        .any(|ex| entry.same_package(ex) && ex.interfaces.contains(interface))
            })
            .map(|(_, name, _)| name.as_ref())
            .collect();
        // EVERY import of this interface has to be answered inside the
        // workload, not merely one of them. This function returns one verdict
        // per ENTRY, while an item may import the same interface more than
        // once: a label naming a sibling alongside a label meant for a host
        // plugin. Asking whether *any* import is served in-workload lets the
        // sibling label speak for the plugin label too, the entry is dropped
        // from `unmatched_interfaces`, the plugin never binds, and the plugin
        // label is left with no provider anywhere.
        //
        // A labelled import is answered only by a label naming an exporter; an
        // unlabelled one only by a single unambiguous exporter, since several
        // is the ambiguity `build_export_map` declines to resolve. Anything
        // else still needs the host, so the entry stays available to plugins.
        //
        // Honouring the label here as well as at link time is what keeps a
        // plugin from claiming an interface a sibling is meant to serve: the
        // linker instance would already be defined, the link would be skipped,
        // and the calls would quietly leave the workload.
        let every_import_answered = item_world
            .imports
            .iter()
            .filter(|im| entry.same_package(im) && im.interfaces.contains(interface))
            .all(|im| match im.name.as_deref() {
                // A label the operator declared under `hostInterfaces` belongs
                // to the host, even when a component happens to share the name.
                // Declaring the label is an explicit statement about routing;
                // a component being named the same thing is not. Without this,
                // the component silently captures traffic the manifest asked
                // the host to serve, and the manifest still reads as correct.
                //
                // Returning false here keeps the entry in
                // `unmatched_interfaces`, so a plugin binds it and the label
                // lands in `plugin_bound_instances`, which is what makes
                // `should_link_component_import` decline to link the sibling.
                Some(label) if entry.name.as_deref() == Some(label) => false,
                Some(label) => exporter_names.contains(&label),
                None => exporter_names.len() == 1,
            });
        if !every_import_answered {
            return false;
        }
    }
    imports_any
}

/// Synthesize `wasmcloud:secrets` host interfaces for any `wasmcloud:secrets`
/// imports declared by the workload's components or service that are not
/// already present in `host_interfaces`, so a workload using `plugin_secrets`
/// does not have to repeat its components' `wasmcloud:secrets` imports under
/// `hostInterfaces`.
fn synthesize_workload_secrets_interfaces(
    host_interfaces: &mut Vec<WitInterface>,
    service_world: Option<&WitWorld>,
    component_worlds: &[(Arc<str>, Arc<str>, WitWorld)],
) {
    let mut synthesized: Vec<WitInterface> = Vec::new();
    for world in service_world
        .into_iter()
        .chain(component_worlds.iter().map(|(_, _, world)| world))
    {
        for import in &world.imports {
            if !crate::plugin::is_wasmcloud_secrets(import) {
                continue;
            }
            let receives_secrets = match import.name {
                None => import.interfaces.contains("store"),
                Some(_) => import.interfaces.contains("secret"),
            };
            if !receives_secrets {
                continue;
            }
            let already_declared = host_interfaces.iter().any(|existing| {
                existing.same_package(import)
                    && existing.name == import.name
                    && (existing.interfaces.is_empty()
                        || import
                            .interfaces
                            .iter()
                            .all(|iface| existing.interfaces.contains(iface)))
            });
            if already_declared {
                continue;
            }
            let candidate = WitInterface {
                namespace: import.namespace.clone(),
                package: import.package.clone(),
                interfaces: import.interfaces.clone(),
                version: import.version.clone(),
                config: Default::default(),
                name: import.name.clone(),
            };
            if let Some(existing) = synthesized
                .iter_mut()
                .find(|entry| entry.name == candidate.name && entry.version == candidate.version)
            {
                existing.interfaces.extend(candidate.interfaces);
            } else {
                synthesized.push(candidate);
            }
        }
    }
    host_interfaces.extend(synthesized);
}

/// Whether the host links everything `world` uses of an unnamed WASI base
/// `entry` itself. Judged by the versions and labels `world` actually uses,
/// since an entry may pin a different compatible version or none, and the host
/// only defines the plain instance.
///
/// An entry naming only `wasi:cli/run` is never the host's: a component
/// exports `run`, so declaring it asks for whichever plugin calls into that
/// export (see [`asks_for_a_run_caller`]).
fn served_by_host(entry: &WitInterface, world: &WitWorld, wasi_tls: bool) -> bool {
    entry.name.is_none()
        && host_links(entry, wasi_tls)
        && !asks_for_a_run_caller(entry)
        && world
            .imports
            .iter()
            .chain(&world.exports)
            .filter(|used| {
                entry.same_package(used)
                    && (entry.interfaces.is_empty()
                        || entry.interfaces.iter().any(|i| used.interfaces.contains(i)))
            })
            .all(|used| used.name.is_none() && host_links(used, wasi_tls))
}

/// Whether the host links `interface` itself: a WASI base package, counting
/// `wasi:tls` only when the engine links it (`wasi_tls`). An engine with it
/// off leaves a `wasi:tls` entry to plugins, so one nothing serves goes
/// unmatched, as any other unserved entry does.
fn host_links(interface: &WitInterface, wasi_tls: bool) -> bool {
    interface.is_host_builtin() && (wasi_tls || interface.package != "tls")
}

/// Warns about each workload item importing a host capability this host has
/// turned off with nothing else serving it (see [`unserved_disabled_imports`]).
/// Like any import nothing serves, it leaves the item unlinked rather than
/// refusing the workload, so every call into a component fails and a service
/// fails to start; without this the error never names the setting to change.
///
/// Runs on every start, so a workload with several replicas logs it once
/// for each.
fn warn_disabled_capabilities<'a>(
    workload_id: &str,
    items: impl IntoIterator<Item = DisabledCapabilityItem<'a>>,
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    wasi_tls: bool,
) {
    let items: Vec<DisabledCapabilityItem<'a>> = items.into_iter().collect();
    for (item, package, enable) in unserved_disabled_imports(&items, plugins, wasi_tls) {
        warn!(
            workload_id,
            item,
            "imports wasi:{package}, which this host has not enabled, so the item \
             does not link: every call into it fails, and a service fails to start; \
             {enable}"
        );
    }
}

/// A workload item as [`unserved_disabled_imports`] reads it: its id, its
/// world, and the import names plugins bound for it
/// (`WorkloadMetadata::plugin_bound_instances`).
type DisabledCapabilityItem<'a> = (&'a str, &'a WitWorld, &'a HashSet<String>);

/// Each item importing a host capability this host has turned off, at a
/// version enabling it would link, that neither a plugin bound for it nor
/// another item of the workload exports: the item, the WASI package, and how
/// to turn it on.
fn unserved_disabled_imports<'a>(
    items: &[DisabledCapabilityItem<'a>],
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    wasi_tls: bool,
) -> Vec<(&'a str, &'static str, &'static str)> {
    // WebGPU is off where `wash` has the flag to turn it on and the flag did
    // not register the built-in plugin.
    #[cfg(all(
        feature = "wasi-webgpu",
        not(target_os = "windows"),
        not(target_arch = "s390x")
    ))]
    let webgpu_off = !plugins.contains_key(crate::plugin::wasi_webgpu::WASI_WEBGPU_ID);
    #[cfg(not(all(
        feature = "wasi-webgpu",
        not(target_os = "windows"),
        not(target_arch = "s390x")
    )))]
    let webgpu_off = {
        let _ = plugins;
        false
    };
    struct Capability {
        package: &'static str,
        off: bool,
        /// Whether enabling the capability would link an import: a `wasi:tls`
        /// version the host does not link stays unlinked with the flag on,
        /// so the flag is no answer.
        enabling_links: fn(&WitInterface) -> bool,
        enable: &'static str,
    }
    let capabilities = [
        Capability {
            package: "tls",
            off: !wasi_tls,
            enabling_links: WitInterface::is_host_builtin,
            enable: "start the host with `--wasi-tls` (`dev.wasi_tls` for `wash dev`, \
                     `wasiTls.enabled` on a Helm host group)",
        },
        Capability {
            package: "webgpu",
            off: webgpu_off,
            enabling_links: |_| true,
            enable: "start the host with `--wasi-webgpu` (`dev.wasi_webgpu` for `wash dev`, \
                     `webgpu.enabled` on a Helm host group)",
        },
    ];
    let is_package = |interface: &WitInterface, package: &str| {
        interface.namespace == "wasi" && interface.package == package
    };

    let mut unserved = Vec::new();
    for Capability {
        package,
        off,
        enabling_links,
        enable,
    } in capabilities
    {
        if !off {
            continue;
        }
        for (item, world, plugin_bound) in items {
            let unbound = world.imports.iter().any(|import| {
                is_package(import, package)
                    && enabling_links(import)
                    && plugin_bound_instance_names(import)
                        .iter()
                        .any(|name| !plugin_bound.contains(name))
            });
            if !unbound {
                continue;
            }
            let served_within = items.iter().any(|(other, other_world, _)| {
                other != item
                    && other_world
                        .exports
                        .iter()
                        .any(|export| is_package(export, package))
            });
            if !served_within {
                unserved.push((*item, package, enable));
            }
        }
    }
    unserved
}

/// Whether `entry` is an unnamed `wasi:cli/run` entry alone, which binds a
/// plugin that runs the component exporting it. With no such plugin loaded the
/// entry is left unmatched and the workload still deploys: nothing calls that
/// `run`, as before plugins could. A labeled entry names a specific binding, so
/// it still fails if unmatched.
fn asks_for_a_run_caller(entry: &WitInterface) -> bool {
    entry.name.is_none() && entry.interfaces.len() == 1 && entry.is_cli_run()
}

/// Unbind every plugin already bound for `workload_id`, newest first.
///
/// The rollback every bind failure performs: without it a plugin that bound
/// successfully keeps tracking a workload that never deploys. Cleanup errors
/// are logged rather than returned — the caller is already failing, and the
/// error it has is the one worth reporting.
async fn unbind_all(
    workload_id: &str,
    bound: &[BoundPluginWithInterfaces],
    reason: &str,
    cleanup: Option<&WorkloadResources>,
) {
    // Native starts roll back through their guard's journal, which records
    // completed steps. Other callers perform their rollback here.
    if cleanup.is_some() {
        return;
    }
    for (plugin, interfaces, _) in bound.iter().rev() {
        debug!(
            plugin_id = plugin.id(),
            reason, "calling on_workload_unbind for cleanup"
        );
        if let Err(cleanup_err) = plugin
            .on_workload_unbind(workload_id, WitInterfaces::new(interfaces))
            .await
        {
            warn!(
                plugin_id = plugin.id(),
                reason,
                error = ?cleanup_err,
                "failed to cleanup plugin after bind failure"
            );
        }
    }
}

/// The plugins that serve `wit_interface` for this workload and compete for
/// it, sorted by id: those [`plugin_qualifies`] lets bind it, plus every
/// plugin holding the routing claim that settled it. Two plugins declaring the
/// entry's label under `host.plugins`, or both holding the default route for a
/// plain import, are as much a tie as two plugins with no routing at all: only
/// the first binds, and the rest are passed over.
///
/// A provider also has to serve part of the entry itself (see [`serves`]),
/// a filter the bind loop does not apply: there a plugin that only calls
/// into an entry, as a messaging plugin calls `handler`, may still bind it.
/// Such a plugin is not counted here, so if it binds an entry that another
/// plugin serves, the report names it as selected and the server as ignored.
fn providers_for(
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin + 'static>>,
    plugin_bindings: &crate::plugin::PluginBindings,
    plain_routes: &HashMap<&WitInterface, Vec<&'static str>>,
    plugin_worlds: &[(&'static str, WitWorld)],
    wit_interface: &WitInterface,
) -> Vec<&'static str> {
    // Every plugin holding the entry's routing claim, from the same routing
    // the bind used. A label naming a plugin id picks that one plugin, so it
    // never ties.
    let claimants: Vec<&'static str> = match wit_interface.name.as_deref() {
        Some(label) if plugins.contains_key(label) => Vec::new(),
        Some(label) => declaring_plugins(plugins, plugin_bindings, label, wit_interface).collect(),
        None => plain_routes.get(wit_interface).cloned().unwrap_or_default(),
    };
    let mut ids: Vec<&'static str> = plugin_worlds
        .iter()
        .filter(|(id, world)| {
            serves(world, wit_interface)
                && (claimants.contains(id)
                    || plugins.get(id).is_some_and(|p| {
                        plugin_qualifies(
                            plugins,
                            plugin_bindings,
                            plain_routes,
                            id,
                            p,
                            world,
                            wit_interface,
                        )
                    }))
        })
        .map(|(id, _)| *id)
        .collect();
    ids.sort_unstable();
    ids
}

/// Whether `world` serves part of `wit_interface` itself: it imports one of
/// the interfaces the entry names, or any interface of its package for an
/// entry naming none. [`plugin_qualifies`] already requires the world to cover
/// the whole entry in either direction, so a messaging plugin that serves
/// `consumer` and calls `handler` provides `consumer,handler`, while a plugin
/// that only calls into the entry does not.
fn serves(world: &WitWorld, wit_interface: &WitInterface) -> bool {
    world.imports.iter().any(|im| {
        wit_interface.same_package(im)
            && (wit_interface.interfaces.is_empty()
                || wit_interface
                    .interfaces
                    .iter()
                    .any(|interface| im.interfaces.contains(interface)))
    })
}

/// Whether plugin `plugin_id` takes `wit_interface` under the binding rules:
/// a binding named for a plugin id goes to that plugin; otherwise the plugin
/// must serve and claim the entry, then an `(implements ..)` label goes to
/// the plugin whose `host.plugins` entry declares it (failing that, one that
/// supports named instances), and a plain import goes to the plugin holding
/// the workload's default route for it (failing that, one that serves it
/// plainly). The bind loop and [`providers_for`] both ask this, so the
/// duplicate-plugin warning follows the same routing as the bind; see
/// [`providers_for`] for the plugins it counts beyond this.
#[allow(clippy::too_many_arguments)]
fn plugin_qualifies(
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin + 'static>>,
    plugin_bindings: &crate::plugin::PluginBindings,
    plain_routes: &HashMap<&WitInterface, Vec<&'static str>>,
    plugin_id: &str,
    p: &Arc<dyn HostPlugin>,
    plugin_interfaces: &WitWorld,
    wit_interface: &WitInterface,
) -> bool {
    if let Some(name) = &wit_interface.name
        && plugins.contains_key(name.as_str())
    {
        return name.as_str() == plugin_id
            && plugin_interfaces.includes_bidirectional(wit_interface)
            && p.claims(wit_interface);
    }

    if !(plugin_interfaces.includes_bidirectional(wit_interface) && p.claims(wit_interface)) {
        return false;
    }

    let defer_to_other = if let Some(label) = wit_interface.name.as_deref() {
        match declaring_plugins(plugins, plugin_bindings, label, wit_interface).next() {
            Some(owner) => owner != plugin_id,
            None => {
                !p.supports_named_instances()
                    && other_plugin_serves(plugins, plugin_id, wit_interface, true)
            }
        }
    } else {
        match plain_routes
            .get(wit_interface)
            .and_then(|owners| owners.first())
        {
            Some(owner) => *owner != plugin_id,
            None => {
                p.defers_unnamed_instances()
                    && other_plugin_serves(plugins, plugin_id, wit_interface, false)
            }
        }
    };
    !defer_to_other
}

/// Returns whether some *other* registered plugin (not `self_id`) can take
/// `iface` off this one's hands: with `want_named`, one that supports named
/// instances; without, one that serves plain imports itself rather than
/// deferring them ([`HostPlugin::defers_unnamed_instances`]).
///
/// A plugin that would refuse `iface` via [`HostPlugin::claims`] is not a
/// deferral target: deferring to it would leave the interface bound by nobody.
fn other_plugin_serves(
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin + 'static>>,
    self_id: &str,
    iface: &WitInterface,
    want_named: bool,
) -> bool {
    plugins.iter().any(|(id, q)| {
        *id != self_id
            && (if want_named {
                q.supports_named_instances()
            } else {
                !q.defers_unnamed_instances()
            })
            && q.world().includes_bidirectional(iface)
            && q.claims(iface)
    })
}

/// The plugins whose `host.plugins` entry declares `label` and that serve
/// `iface`, lowest id first, so the first is a stable answer. An operator's
/// declaration is the routing key: it beats id order and whatever the plugins
/// report for named-instance support. Any after the first are passed over.
fn declaring_plugins<'a>(
    plugins: &'a HashMap<&'static str, Arc<dyn HostPlugin + 'static>>,
    plugin_bindings: &'a crate::plugin::PluginBindings,
    label: &'a str,
    iface: &'a WitInterface,
) -> impl Iterator<Item = &'static str> + 'a {
    plugin_bindings.plugin_ids().filter_map(move |id| {
        let (id, q) = plugins.get_key_value(id)?;
        let declares = plugin_bindings
            .for_plugin(id)
            .binding_names()
            .any(|name| name == label);
        (declares && q.world().includes_bidirectional(iface) && q.claims(iface)).then_some(*id)
    })
}

/// For each package with a plain (unlabeled) entry, the plugins holding the
/// workload's default route for it, lowest id first: the first takes the
/// entry, and any others are passed over. The plain import's counterpart of
/// [`declaring_plugins`]: a route somebody declared beats id order and every
/// plugin's [`HostPlugin::defers_unnamed_instances`]. See
/// [`HostPlugin::routes_unnamed_instance`].
///
/// Shared by compatible entries of a package. A plugin links a package's plain
/// instances as one set (`store`, `atomics` and `batch` together), so two plain
/// entries of one package bound to two plugins would define the same instances
/// twice. If any plain entry of a package routes to a plugin, every plain entry
/// of that package that it can serve goes there. Incompatible versions retain
/// their own routing.
fn plain_default_routes<'e>(
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin + 'static>>,
    plugin_bindings: &crate::plugin::PluginBindings,
    entries: &'e [WitInterface],
) -> HashMap<&'e WitInterface, Vec<&'static str>> {
    let plain: Vec<&WitInterface> = entries.iter().filter(|e| e.name.is_none()).collect();
    if plain.is_empty() {
        return HashMap::new();
    }
    let mut candidates: Vec<(&&'static str, &Arc<dyn HostPlugin>)> = plugins.iter().collect();
    candidates.sort_unstable_by_key(|(id, _)| **id);
    let mut routes = HashMap::new();
    for entry in &plain {
        let siblings = || plain.iter().filter(|s| s.same_package(entry));
        let owners: Vec<&'static str> = candidates
            .iter()
            .filter(|(id, q)| {
                let world = q.world();
                if !world.includes_bidirectional(entry) || !q.claims(entry) {
                    return false;
                }
                let declared = plugin_bindings.for_plugin(id);
                siblings().any(|s| {
                    world.includes_bidirectional(s)
                        && q.claims(s)
                        && q.routes_unnamed_instance(s, &declared)
                })
            })
            .map(|(id, _)| **id)
            .collect();
        if !owners.is_empty() {
            routes.insert(*entry, owners);
        }
    }
    routes
}

/// Topologically sort components (Kahn's algorithm) so exporters come before
/// importers, a component's linker must be fully configured before anything
/// that imports from it is pre-instantiated. Errors on a dependency cycle.
fn topological_sort_components(
    dependencies: &HashMap<Arc<str>, HashSet<Arc<str>>>,
) -> anyhow::Result<Vec<Arc<str>>> {
    // Build in-degree map: count how many dependencies each component has
    // (only counting dependencies on other components within this workload)
    let mut in_degree: HashMap<Arc<str>, usize> = HashMap::new();

    for (component_id, deps) in dependencies {
        // Count only dependencies that are part of this workload
        let dep_count = deps
            .iter()
            .filter(|d| dependencies.contains_key(*d))
            .count();
        in_degree.insert(component_id.clone(), dep_count);
    }

    // Start with components that have no dependencies (in-degree == 0)
    // Sort for deterministic ordering
    let mut queue: Vec<Arc<str>> = in_degree
        .iter()
        .filter(|&(_, degree)| *degree == 0)
        .map(|(id, _)| id.clone())
        .collect();
    queue.sort();

    let mut result = Vec::with_capacity(dependencies.len());

    while let Some(component_id) = queue.pop() {
        result.push(component_id.clone());

        // Find components that depend on this one and decrease their in-degree
        for (other_id, deps) in dependencies {
            if deps.contains(&component_id)
                && let Some(degree) = in_degree.get_mut(other_id)
            {
                *degree = degree.saturating_sub(1);
                if *degree == 0 && !result.contains(other_id) {
                    queue.push(other_id.clone());
                    // Re-sort to maintain determinism
                    queue.sort();
                }
            }
        }
    }

    // Check for circular dependencies
    if result.len() != dependencies.len() {
        let unprocessed: Vec<_> = dependencies
            .keys()
            .filter(|id| !result.contains(id))
            .map(|id| id.as_ref())
            .collect();
        bail!("circular dependency detected among components: {unprocessed:?}");
    }

    Ok(result)
}

/// Expand `direct_links` into the full transitive closure. One hop suffices
/// because components are processed in topological order, so each
/// `resolved_links[dep]` already holds that dep's complete closure.
fn expand_link_closure(
    direct_links: &HashSet<Arc<str>>,
    resolved_links: &HashMap<Arc<str>, HashSet<Arc<str>>>,
) -> HashSet<Arc<str>> {
    let mut linked_components = direct_links.clone();
    for linked_component_id in direct_links {
        if let Some(nested_links) = resolved_links.get(linked_component_id) {
            linked_components.extend(nested_links.iter().cloned());
        }
    }
    linked_components
}

// Helper enum to differentiate between component and service IDs
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum IdFlavor {
    Component(Arc<str>),
    Service(Arc<str>),
}

impl AsRef<str> for IdFlavor {
    fn as_ref(&self) -> &str {
        match self {
            IdFlavor::Component(id) => id.as_ref(),
            IdFlavor::Service(id) => id.as_ref(),
        }
    }
}

impl std::fmt::Display for IdFlavor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdFlavor::Component(id) => write!(f, "Component({id})"),
            IdFlavor::Service(id) => write!(f, "Service({id})"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn plugin_bound_instances_match_linker_import_names() {
        let plain = WitInterface::from("wasi:keyvalue/store,atomics@0.2.0");
        assert_eq!(
            plugin_bound_instance_names(&plain)
                .into_iter()
                .collect::<HashSet<_>>(),
            HashSet::from([
                "wasi:keyvalue/store@0.2.0".to_string(),
                "wasi:keyvalue/atomics@0.2.0".to_string(),
            ])
        );

        let mut named = plain;
        named.name = Some("primary".to_string());
        assert_eq!(plugin_bound_instance_names(&named), vec!["primary"]);
    }

    #[test]
    fn plugin_bound_import_is_not_linked_again() {
        let interface = WitInterface::from("test:marker/api@1.0.0");
        let bound = plugin_bound_instance_names(&interface)
            .into_iter()
            .collect::<HashSet<_>>();
        assert!(!should_link_component_import(
            "test:marker/api@1.0.0",
            &bound
        ));
        assert!(should_link_component_import("test:other/api@1.0.0", &bound));
    }

    #[test]
    fn asks_for_a_run_caller_matches_only_unnamed_single_run_entry() {
        let plain = WitInterface::from("wasi:cli/run@0.3.2");
        assert!(asks_for_a_run_caller(&plain));

        let mut labeled = plain;
        labeled.name = Some("cron".to_string());
        assert!(!asks_for_a_run_caller(&labeled));

        let combined = WitInterface::from("wasi:cli/run,exit@0.3.2");
        assert!(!asks_for_a_run_caller(&combined));
    }
    use crate::plugin::HostPlugin;
    use crate::wit::{WitInterface, WitWorld};
    use async_trait::async_trait;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use wasmtime::component::{Component, Linker};

    /// Records a single plugin method call for testing callback order and parameters.
    #[derive(Debug, Clone)]
    struct CallRecord {
        #[allow(unused)]
        plugin_id: String,
        method: String,
        component_id: Option<String>,
        interfaces: Vec<String>,
    }

    /// Mock plugin implementation for testing workload binding behavior.
    /// Tracks all method calls and counts for verification of callback order and frequency.
    struct MockPlugin {
        id: &'static str,
        world: WitWorld,
        call_records: Arc<Mutex<Vec<CallRecord>>>,
        on_workload_bind_count: Arc<AtomicUsize>,
        on_workload_item_bind_count: Arc<AtomicUsize>,
        on_workload_resolved_count: Arc<AtomicUsize>,
        named_instance_support: bool,
        /// Serves labeled and unlabeled imports off one backend, so it never
        /// defers a plain import to a single-backend plugin.
        serves_unnamed_too: bool,
        /// Takes a plain import when the operator declared its unnamed
        /// binding, the way a sync multiplexer holds a default route.
        routes_declared_unnamed: bool,
        /// Minimum version this plugin will claim, mirroring a plugin whose
        /// `world()` cannot express the constraint. `None` claims everything.
        claims_from: Option<semver::Version>,
        /// Keys this plugin declares host-owned in code.
        host_owned: Vec<&'static str>,
        /// Every interface handed to `on_workload_bind` /
        /// `on_workload_item_bind`, with the config the plugin actually saw.
        bound_interfaces: Arc<Mutex<Vec<WitInterface>>>,
        /// WASI interfaces this plugin claims to redefine.
        wasi_overrides: WitWorld,
        /// Serves plugin-backed `secrets:` entries naming this plugin.
        secret_source: Option<Arc<dyn crate::plugin::HostSecretSource>>,
    }

    impl MockPlugin {
        /// Creates a new mock plugin with the specified interfaces it can import/export.
        fn new(id: &'static str, imports: Vec<WitInterface>, exports: Vec<WitInterface>) -> Self {
            Self {
                id,
                world: WitWorld {
                    imports: imports.into_iter().collect(),
                    exports: exports.into_iter().collect(),
                },
                call_records: Arc::new(Mutex::new(Vec::new())),
                on_workload_bind_count: Arc::new(AtomicUsize::new(0)),
                on_workload_item_bind_count: Arc::new(AtomicUsize::new(0)),
                on_workload_resolved_count: Arc::new(AtomicUsize::new(0)),
                named_instance_support: false,
                serves_unnamed_too: false,
                routes_declared_unnamed: false,
                claims_from: None,
                host_owned: Vec::new(),
                bound_interfaces: Arc::new(Mutex::new(Vec::new())),
                wasi_overrides: WitWorld::default(),
                secret_source: None,
            }
        }

        /// Serve plugin secrets through `source`, the way a component plugin
        /// exporting `wasmcloud:host/secret-source` does.
        fn serving_secrets(mut self, source: Arc<dyn crate::plugin::HostSecretSource>) -> Self {
            self.secret_source = Some(source);
            self
        }
        /// Declare that this plugin redefines `interfaces` (a WASI entry such
        /// as `wasi:filesystem/preopens,types@0.2.0`), the way a plugin
        /// shaping a filesystem view does.
        fn overriding(mut self, interfaces: &str) -> Self {
            self.wasi_overrides
                .imports
                .insert(WitInterface::from(interfaces));
            self
        }

        /// Declare `keys` host-owned in code, the way a real plugin's
        /// `binding_schema()` does.
        fn owning(mut self, keys: &[&'static str]) -> Self {
            self.host_owned = keys.to_vec();
            self
        }

        /// The config this plugin saw for `binding`, from whichever callback
        /// ran first.
        fn seen_config(&self, binding: Option<&str>) -> crate::wit::Config {
            self.bound_interfaces
                .lock()
                .unwrap()
                .iter()
                .find(|i| i.name.as_deref() == binding)
                .unwrap_or_else(|| panic!("plugin never saw a binding named {binding:?}"))
                .config
                .clone()
        }

        fn with_named_instance_support(mut self) -> Self {
            self.named_instance_support = true;
            self
        }

        /// Serves labeled and unlabeled imports off one backend, the way a host
        /// component plugin does, so it never defers a plain import.
        fn serving_unnamed_too(mut self) -> Self {
            self.serves_unnamed_too = true;
            self
        }

        /// Take a plain import whose unnamed binding the operator declared on
        /// this plugin, the way a sync multiplexer holds a default route.
        fn routing_declared_unnamed(mut self) -> Self {
            self.routes_declared_unnamed = true;
            self
        }

        /// Claim only interfaces pinning a version at or above `min`, the way
        /// the async messaging multiplexer claims only `>= 0.3.0`.
        fn claiming_from(mut self, min: &str) -> Self {
            self.claims_from = Some(semver::Version::parse(min).unwrap());
            self
        }

        /// Returns the number of times the specified method was called.
        fn get_call_count(&self, method: &str) -> usize {
            match method {
                "on_workload_bind" => self.on_workload_bind_count.load(Ordering::SeqCst),
                "on_workload_item_bind" => self.on_workload_item_bind_count.load(Ordering::SeqCst),
                "on_workload_resolved" => self.on_workload_resolved_count.load(Ordering::SeqCst),
                _ => 0,
            }
        }

        /// Returns all recorded method calls in chronological order.
        fn get_call_records(&self) -> Vec<CallRecord> {
            self.call_records.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl HostPlugin for MockPlugin {
        fn id(&self) -> &'static str {
            self.id
        }

        fn world(&self) -> WitWorld {
            self.world.clone()
        }

        fn supports_named_instances(&self) -> bool {
            self.named_instance_support
        }

        fn defers_unnamed_instances(&self) -> bool {
            self.named_instance_support && !self.serves_unnamed_too
        }

        fn routes_unnamed_instance(
            &self,
            _interface: &WitInterface,
            declared: &crate::plugin::PluginBindingSet,
        ) -> bool {
            self.routes_declared_unnamed
                && declared
                    .binding_names()
                    .any(|name| name == crate::plugin::bindings::UNNAMED_BINDING)
        }

        fn claims(&self, interface: &WitInterface) -> bool {
            match &self.claims_from {
                Some(min) => interface.version.as_ref().is_some_and(|v| v >= min),
                None => true,
            }
        }

        fn wasi_overrides(&self) -> WitWorld {
            self.wasi_overrides.clone()
        }

        fn binding_schema(&self) -> crate::plugin::BindingSchema {
            crate::plugin::BindingSchema::with_host_owned_keys(&self.host_owned)
        }

        fn secret_source(&self) -> Option<Arc<dyn crate::plugin::HostSecretSource>> {
            self.secret_source.clone()
        }

        async fn on_workload_bind(
            &self,
            _workload: &UnresolvedWorkload,
            interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            self.on_workload_bind_count.fetch_add(1, Ordering::SeqCst);
            self.bound_interfaces
                .lock()
                .unwrap()
                .extend(interfaces.iter().cloned());
            self.call_records.lock().unwrap().push(CallRecord {
                plugin_id: self.id.to_string(),
                method: "on_workload_bind".to_string(),
                component_id: None,
                interfaces: interfaces.iter().map(|i| i.to_string()).collect(),
            });
            Ok(())
        }

        async fn on_workload_item_bind<'a>(
            &self,
            item: &mut WorkloadItem<'a>,
            interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            self.on_workload_item_bind_count
                .fetch_add(1, Ordering::SeqCst);
            self.bound_interfaces
                .lock()
                .unwrap()
                .extend(interfaces.iter().cloned());
            self.call_records.lock().unwrap().push(CallRecord {
                plugin_id: self.id.to_string(),
                method: "on_workload_item_bind".to_string(),
                component_id: Some(item.id().to_string()),
                interfaces: interfaces.iter().map(|i| i.to_string()).collect(),
            });
            Ok(())
        }

        async fn on_workload_unbind(
            &self,
            workload_id: &str,
            interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            self.call_records.lock().unwrap().push(CallRecord {
                plugin_id: self.id.to_string(),
                method: "on_workload_unbind".to_string(),
                component_id: Some(workload_id.to_string()),
                interfaces: interfaces.iter().map(|i| i.to_string()).collect(),
            });
            Ok(())
        }

        async fn on_workload_resolved(
            &self,
            _workload: &ResolvedWorkload,
            component_id: &str,
        ) -> anyhow::Result<()> {
            self.on_workload_resolved_count
                .fetch_add(1, Ordering::SeqCst);
            self.call_records.lock().unwrap().push(CallRecord {
                plugin_id: self.id.to_string(),
                method: "on_workload_resolved".to_string(),
                component_id: Some(component_id.to_string()),
                interfaces: Vec::new(),
            });
            Ok(())
        }
    }

    struct RetriedHttpCleanup {
        workload_unbinds: AtomicUsize,
        service_http_unbinds: AtomicUsize,
        messaging_unbinds: AtomicUsize,
        service_http_entered: tokio::sync::Notify,
        service_http_gate: tokio::sync::Semaphore,
        fail_service_http: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl crate::host::http::HostHandler for RetriedHttpCleanup {
        fn egress(&self) -> &dyn crate::host::http::HostEgress {
            &crate::host::http::NullServer {}
        }

        async fn start(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn stop(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn port(&self) -> u16 {
            0
        }

        async fn on_workload_resolved(
            &self,
            _workload: &ResolvedWorkload,
            _component_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_workload_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
            anyhow::ensure!(
                self.workload_unbinds.fetch_add(1, Ordering::SeqCst) == 0,
                "workload already unbound"
            );
            Ok(())
        }

        async fn on_service_http_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
            self.service_http_unbinds.fetch_add(1, Ordering::SeqCst);
            self.service_http_entered.notify_one();
            let permit = self.service_http_gate.acquire().await?;
            permit.forget();
            anyhow::ensure!(
                !self.fail_service_http.swap(false, Ordering::SeqCst),
                "service HTTP cleanup failed once"
            );
            Ok(())
        }

        async fn on_trigger_service_messaging_unbind(
            &self,
            _workload_id: &str,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(
                self.messaging_unbinds.fetch_add(1, Ordering::SeqCst) == 0,
                "messaging already unbound"
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn start_cleanup_retries_only_unfinished_http_hooks() -> anyhow::Result<()> {
        for cancel in [false, true] {
            let handler = Arc::new(RetriedHttpCleanup {
                workload_unbinds: AtomicUsize::new(0),
                service_http_unbinds: AtomicUsize::new(0),
                messaging_unbinds: AtomicUsize::new(0),
                service_http_entered: tokio::sync::Notify::new(),
                service_http_gate: tokio::sync::Semaphore::new(if cancel { 0 } else { 2 }),
                fail_service_http: std::sync::atomic::AtomicBool::new(!cancel),
            });
            let engine = wasmtime::Engine::default();
            let service = WorkloadService::new(
                "http-cleanup",
                "http-cleanup",
                "test",
                Component::new(&engine, wat::parse_str("(component)")?)?,
                Linker::new(&engine),
                vec![],
                LocalResources::default(),
                0,
                Arc::default(),
            );
            let host_handler: Arc<dyn crate::host::http::HostHandler> = handler.clone();
            let resolved = UnresolvedWorkload::new(
                "http-cleanup",
                "http-cleanup",
                "test",
                Some(service),
                [],
                vec![],
            )
            .resolve(
                None,
                &crate::plugin::PluginBindings::default(),
                &crate::host::HostRef::from_handler(&host_handler),
                &crate::observability::Meters::default(),
            )
            .await?;
            let resources = WorkloadResources::default();
            resources.resolved(&resolved);
            if cancel {
                let task = tokio::spawn({
                    let resources = resources.clone();
                    async move { resources.release("http-cleanup").await }
                });
                tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    handler.service_http_entered.notified(),
                )
                .await?;
                assert_eq!(handler.workload_unbinds.load(Ordering::SeqCst), 1);
                task.abort();
                assert!(task.await.is_err());
                handler.service_http_gate.add_permits(1);
            } else {
                assert!(resources.release("http-cleanup").await.is_err());
                assert_eq!(handler.messaging_unbinds.load(Ordering::SeqCst), 1);
            }
            resources.release("http-cleanup").await?;
            resources.release("http-cleanup").await?;
            assert_eq!(handler.workload_unbinds.load(Ordering::SeqCst), 1);
            assert_eq!(handler.service_http_unbinds.load(Ordering::SeqCst), 2);
            assert_eq!(handler.messaging_unbinds.load(Ordering::SeqCst), 1);
        }
        Ok(())
    }

    /// Load a test fixture wasm file at runtime rather than compile time.
    /// This avoids requiring fixture wasm files during `cargo build` — they're
    /// only needed when tests actually run.
    fn load_fixture(name: &str) -> Vec<u8> {
        let path = format!("{}/tests/wasm/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {path} not found: {e}"))
    }

    fn http_counter_wasm() -> Vec<u8> {
        load_fixture("http_counter.wasm")
    }

    fn messaging_handler_wasm() -> Vec<u8> {
        load_fixture("messaging_handler.wasm")
    }

    fn service_wasm() -> Vec<u8> {
        load_fixture("cpu_usage_service.wasm")
    }
    /// Creates a test component using the http_counter fixture.
    /// This provides a real component with actual WIT interface imports.
    fn create_test_component(id: &str) -> WorkloadComponent {
        let engine = wasmtime::Engine::default();
        let linker = Linker::new(&engine);

        // Use the actual http_counter fixture component
        let wasm = http_counter_wasm();
        let component = Component::new(&engine, &wasm).unwrap();

        let local_resources = LocalResources::default();

        WorkloadComponent::new(
            format!("workload-{id}"),
            format!("test-workload-{id}"),
            "test-namespace".to_string(),
            "test-component".to_string(),
            component,
            linker,
            Vec::new(),
            local_resources,
            Arc::default(),
            InstancePolicy::Ephemeral,
        )
    }

    /// A component built from WAT, so a test can state an exact import/export
    /// shape rather than take whatever a fixture happens to have.
    fn component_from_wat(id: &str, wat: &str) -> WorkloadComponent {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();

        let engine = wasmtime::Engine::default();
        let linker = Linker::new(&engine);
        let wasm = wat::parse_str(wat).expect("failed to parse WAT");
        let component = Component::new(&engine, &wasm).expect("failed to compile");

        WorkloadComponent::new(
            "workload-local-first".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            id.to_string(),
            component,
            linker,
            Vec::new(),
            LocalResources::default(),
            Arc::default(),
            InstancePolicy::Ephemeral,
        )
    }

    const MARKER: &str = "test:probe/marker@0.1.0";

    /// The linked component is kept once asked for, and forgotten whenever the
    /// linker is taken mutably, so a link added afterwards is never missed.
    #[test]
    fn pre_instantiate_ref_is_kept_until_the_linker_changes() -> anyhow::Result<()> {
        let mut component = component_from_wat(
            "pre",
            r#"(component
                 (import "test:pre/iface" (instance (export "f" (func))))
               )"#,
        );
        assert!(
            component.pre_instantiate_ref().is_err(),
            "the import is not linked yet"
        );
        assert!(!kept_link(&component), "a failure is not kept");

        component
            .metadata
            .linker()?
            .instance("test:pre/iface")
            .unwrap()
            .func_wrap("f", |_, (): ()| Ok(()))
            .unwrap();
        component.pre_instantiate_ref().unwrap();
        assert!(kept_link(&component));
        component.pre_instantiate_ref().unwrap();

        component.metadata.linker()?;
        assert!(!kept_link(&component));
        Ok(())
    }

    /// Components share the linker they start from until one is written to;
    /// the write lands on a copy of that one component's own.
    #[test]
    fn a_shared_linker_is_copied_only_when_written() -> anyhow::Result<()> {
        let mut a = component_from_wat(
            "a",
            r#"(component
                (import "test:cow/iface" (instance $iface
                    (export "f" (func (result u32)))))
                (alias export $iface "f" (func $f))
                (core func $f (canon lower (func $f)))
                (core module $forward
                    (import "host" "f" (func $f (result i32)))
                    (func (export "call") (result i32) call $f))
                (core instance $forward (instantiate $forward
                    (with "host" (instance (export "f" (func $f))))))
                (func (export "call") (result u32)
                    (canon lift (core func $forward "call")))
            )"#,
        );
        let shared = Arc::clone(linker_of(&a));
        let mut b = a.clone();
        assert!(Arc::ptr_eq(linker_of(&a), linker_of(&b)));
        assert!(a.pre_instantiate_ref().is_err());

        b.metadata
            .linker()?
            .instance("test:cow/iface")
            .unwrap()
            .func_wrap("f", |_, (): ()| Ok((2_u32,)))
            .unwrap();
        assert!(b.pre_instantiate_ref().is_ok());
        assert!(
            a.pre_instantiate_ref().is_err(),
            "binding one component must not satisfy another component's import"
        );
        assert!(
            shared.instantiate_pre(a.metadata.component()).is_err(),
            "the shared base must not inherit a component's binding"
        );
        assert!(!Arc::ptr_eq(linker_of(&a), linker_of(&b)));
        assert!(
            Arc::ptr_eq(linker_of(&a), &shared),
            "the component not written to keeps the shared linker"
        );
        a.metadata
            .linker()?
            .instance("test:cow/iface")
            .unwrap()
            .func_wrap("f", |_, (): ()| Ok((1_u32,)))
            .unwrap();
        assert!(
            !Arc::ptr_eq(linker_of(&a), &shared),
            "taking it mutably while shared copies it"
        );

        let call = |component: &WorkloadComponent| {
            let ctx = crate::engine::ctx::Ctx::builder("cow", component.id()).build();
            let mut store = wasmtime::Store::new(component.metadata.engine(), SharedCtx::new(ctx));
            let instance = component
                .pre_instantiate_ref()
                .unwrap()
                .instantiate(&mut store)
                .unwrap();
            let func = instance
                .get_typed_func::<(), (u32,)>(&mut store, "call")
                .unwrap();
            let (value,) = func.call(&mut store, ()).unwrap();
            value
        };
        assert_eq!(call(&a), 1);
        assert_eq!(call(&b), 2, "the first component's binding must survive");
        assert!(shared.instantiate_pre(a.metadata.component()).is_err());
        Ok(())
    }

    fn marker_importer(id: &str) -> WorkloadComponent {
        component_from_wat(
            id,
            &format!(r#"(component (import "{MARKER}" (instance)))"#),
        )
    }

    /// Sealing keeps the linked component, frees the linker copy the binding
    /// made, and turns a late write into a refusal; a component that does not
    /// link is sealed the same way, keeping only its error.
    #[test]
    fn sealing_frees_the_linker_copy_and_keeps_the_link() -> anyhow::Result<()> {
        let mut a = component_from_wat(
            "a",
            r#"(component
                (import "test:cow/iface" (instance $iface
                    (export "f" (func (result u32)))))
                (alias export $iface "f" (func $f))
                (core func $f (canon lower (func $f)))
                (core module $forward
                    (import "host" "f" (func $f (result i32)))
                    (func (export "call") (result i32) call $f))
                (core instance $forward (instantiate $forward
                    (with "host" (instance (export "f" (func $f))))))
                (func (export "call") (result u32)
                    (canon lift (core func $forward "call")))
            )"#,
        );
        let call = |component: &WorkloadComponent| {
            let ctx = crate::engine::ctx::Ctx::builder("seal", component.id()).build();
            let mut store = wasmtime::Store::new(component.metadata.engine(), SharedCtx::new(ctx));
            let instance = component
                .pre_instantiate_ref()
                .unwrap()
                .instantiate(&mut store)
                .unwrap();
            let func = instance
                .get_typed_func::<(), (u32,)>(&mut store, "call")
                .unwrap();
            let (value,) = func.call(&mut store, ()).unwrap();
            value
        };

        a.metadata
            .linker()?
            .instance("test:cow/iface")
            .unwrap()
            .func_wrap("f", |_, (): ()| Ok((3_u32,)))
            .unwrap();
        let copy = Arc::downgrade(linker_of(&a));
        assert!(a.metadata.seal_linker());
        assert!(a.metadata.is_sealed());
        assert!(
            matches!(a.metadata.link, LinkState::Linked(_)),
            "the linker is let go"
        );
        assert!(
            copy.upgrade().is_none(),
            "the linker copy is freed once the link is kept"
        );
        assert!(kept_link(&a));
        assert_eq!(call(&a), 3);
        assert_eq!(call(&a), 3, "the kept link survives use");

        let error = a
            .metadata
            .linker()
            .err()
            .expect("sealed linker must reject writes");
        assert!(error.to_string().contains("sealed"));
        assert!(error.to_string().contains(a.id()));
        assert!(error.to_string().contains(a.metadata.workload_id()));
        assert!(kept_link(&a));
        assert_eq!(call(&a), 3, "a rejected write preserves the kept link");

        assert!(a.metadata.seal_linker(), "sealing again is a no-op");

        // A component that does not link is sealed all the same, keeps the
        // error it failed with, and refuses late writes like its siblings.
        // Something wrote to its linker, so there is a copy to let go.
        let mut unlinked = component_from_wat(
            "unlinked",
            r#"(component
                 (import "test:pre/iface" (instance (export "f" (func))))
               )"#,
        );
        unlinked
            .metadata
            .linker()?
            .instance("test:other/iface")
            .unwrap();
        let before = unlinked
            .pre_instantiate_ref()
            .err()
            .expect("missing import must fail before sealing");
        assert!(!unlinked.metadata.seal_linker());
        assert!(unlinked.metadata.is_sealed());
        assert!(matches!(unlinked.metadata.link, LinkState::Unlinked(_)));
        let after = unlinked
            .pre_instantiate_ref()
            .err()
            .expect("missing import must still fail after sealing");
        assert_eq!(
            format!("{after:#}"),
            format!("{before:#}"),
            "wasmtime's own error, as before"
        );
        assert!(unlinked.metadata.linker().is_err());
        assert!(
            !unlinked.metadata.seal_linker(),
            "sealing again still has no link"
        );
        Ok(())
    }

    /// A component nothing wrote to still shares the engine's linker, so
    /// sealing keeps it, makes no link, and frees nothing; the link is made on
    /// first use, as before sealing.
    #[test]
    fn sealing_an_untouched_component_keeps_the_shared_linker_and_links_lazily() {
        let mut untouched = component_from_wat(
            "untouched",
            r#"(component
                (core module $m (func (export "f")))
                (core instance (instantiate $m)))"#,
        );
        let shared = Arc::clone(linker_of(&untouched));
        assert!(!untouched.metadata.seal_linker(), "no copy to let go");
        assert!(untouched.metadata.is_sealed());
        assert!(untouched.metadata.linker().is_err());
        match &untouched.metadata.link {
            LinkState::Shared { linker, pre } => {
                assert!(Arc::ptr_eq(linker, &shared), "the shared linker is kept");
                assert!(pre.get().is_none(), "sealing made no link");
            }
            _ => panic!("an untouched component seals as shared"),
        }
        untouched.pre_instantiate_ref().unwrap();
        assert!(kept_link(&untouched), "the first use links it");
        assert!(untouched.metadata.linker().is_err());
    }

    /// The linker a component holds, for the tests that watch it being
    /// shared, copied and let go.
    fn linker_of(component: &WorkloadComponent) -> &Arc<Linker<SharedCtx>> {
        open_linker_of(&component.metadata)
    }

    fn open_linker_of(metadata: &WorkloadMetadata) -> &Arc<Linker<SharedCtx>> {
        match &metadata.link {
            LinkState::Open { linker, .. } => linker,
            LinkState::Shared { .. } | LinkState::Linked(_) | LinkState::Unlinked(_) => {
                panic!("an unsealed component keeps its linker")
            }
        }
    }

    #[tokio::test]
    async fn services_share_engine_linkers_without_sharing_bindings() -> anyhow::Result<()> {
        let engine = crate::engine::Engine::builder()
            .with_pooling_allocator(false)
            .without_max_process_memory()
            .build()?;
        let mut previous_base = None;
        for http_import in ["", r#"(import "wasi:http/types@0.2.0" (instance))"#] {
            let bytes = bytes::Bytes::from(wat::parse_str(format!(
                r#"(component
                    {http_import}
                    (import "test:service/probe" (instance (export "probe" (func))))
                    (instance $run)
                    (export "wasi:cli/run@0.2.0" (instance $run)))"#,
            ))?);
            let input = crate::types::Workload {
                owner: None,
                plugin_secrets: Vec::new(),
                name: "shared-linker".into(),
                namespace: "test".into(),
                annotations: Default::default(),
                service: Some(crate::types::Service {
                    bytes: bytes.clone(),
                    digest: None,
                    local_resources: Default::default(),
                    max_restarts: 0,
                    ports: Vec::new(),
                }),
                components: vec![crate::types::Component {
                    name: "component".into(),
                    bytes,
                    ..Default::default()
                }],
                host_interfaces: vec![],
                volumes: vec![],
            };
            let mut first = engine.initialize_workload("first", input.clone()).await?;
            let second = engine.clone().initialize_workload("second", input).await?;
            let mut service = first.service.take().unwrap();
            let sibling = second.service.as_ref().unwrap();
            let component = first.components.values().next().unwrap();
            let shared = Arc::clone(open_linker_of(&service.metadata));
            assert!(Arc::ptr_eq(&shared, open_linker_of(&sibling.metadata)));
            assert!(Arc::ptr_eq(&shared, linker_of(component)));
            assert!(service.pre_instantiate_raw().is_err());

            service
                .metadata
                .linker()?
                .instance("test:service/probe")?
                .func_wrap("probe", |_, (): ()| Ok(()))?;
            service.pre_instantiate_raw()?;
            assert!(sibling.pre_instantiate_raw().is_err());
            assert!(component.pre_instantiate_ref().is_err());
            assert!(!Arc::ptr_eq(&shared, open_linker_of(&service.metadata)));
            assert!(Arc::ptr_eq(&shared, open_linker_of(&sibling.metadata)));
            assert!(Arc::ptr_eq(&shared, linker_of(component)));
            if let Some(previous) = previous_base {
                assert!(
                    !Arc::ptr_eq(&previous, &shared),
                    "HTTP bindings must have a separate base from WASI-only bindings"
                );
            }
            previous_base = Some(shared);
        }
        Ok(())
    }

    /// Whether a link is kept: cached while open, or standing once sealed.
    fn kept_link(component: &WorkloadComponent) -> bool {
        match &component.metadata.link {
            LinkState::Open { pre, .. } | LinkState::Shared { pre, .. } => pre.get().is_some(),
            LinkState::Linked(_) => true,
            LinkState::Unlinked(_) => false,
        }
    }

    #[tokio::test]
    async fn sealing_service_linkers_preserves_sibling_imports() -> anyhow::Result<()> {
        for with_cleanup in [false, true] {
            let engine = wasmtime::Engine::default();
            let service = WorkloadService::new(
                "sealed-service",
                "sealed-service",
                "test",
                Component::new(
                    &engine,
                    wat::parse_str(
                        r#"(component
                            (import "test:service/probe" (instance (export "probe" (func)))))"#,
                    )?,
                )?,
                Linker::new(&engine),
                vec![],
                LocalResources::default(),
                1,
                Arc::default(),
            );
            let original_linker = Arc::downgrade(open_linker_of(&service.metadata));
            let callee = WorkloadComponent::new(
                "sealed-service",
                "sealed-service",
                "test",
                "callee",
                Component::new(
                    &engine,
                    wat::parse_str(
                        r#"(component
                            (core module $m (func (export "probe")))
                            (core instance $m (instantiate $m))
                            (func $probe (canon lift (core func $m "probe")))
                            (instance $api (export "probe" (func $probe)))
                            (export "test:service/probe" (instance $api)))"#,
                    )?,
                )?,
                Linker::new(&engine),
                vec![],
                LocalResources::default(),
                Arc::default(),
                InstancePolicy::Ephemeral,
            );
            let callee_id = Arc::clone(&callee.metadata.id);
            // Linking writes the callee's export into the importer's linker, so
            // it holds a copy that sealing lets go; `broken` also imports
            // something nothing provides, so it seals without a link.
            let sibling = |id: &str, extra: &str| -> anyhow::Result<WorkloadComponent> {
                Ok(WorkloadComponent::new(
                    "sealed-service",
                    "sealed-service",
                    "test",
                    id,
                    Component::new(
                        &engine,
                        wat::parse_str(format!(
                            r#"(component
                                (import "test:service/probe" (instance (export "probe" (func))))
                                {extra})"#
                        ))?,
                    )?,
                    Linker::new(&engine),
                    vec![],
                    LocalResources::default(),
                    Arc::default(),
                    InstancePolicy::Ephemeral,
                ))
            };
            let importer = sibling("importer", "")?;
            let importer_linker = Arc::downgrade(open_linker_of(&importer.metadata));
            let importer_id = Arc::clone(&importer.metadata.id);
            let broken = sibling(
                "broken",
                r#"(import "test:missing/iface" (instance (export "f" (func))))"#,
            )?;
            let broken_id = Arc::clone(&broken.metadata.id);
            let cleanup = with_cleanup.then(WorkloadResources::default);
            let resolved = UnresolvedWorkload::new(
                "sealed-service",
                "sealed-service",
                "test",
                Some(service),
                [callee, importer, broken],
                vec![],
            )
            .resolve_for_start(
                None,
                &Default::default(),
                &crate::host::HostRef::detached(),
                &Default::default(),
                cleanup.as_ref(),
            )
            .await?;
            let service = resolved.service.as_ref().unwrap();
            assert!(service.metadata.is_sealed());
            assert_eq!(
                service.metadata.linked_components,
                HashSet::from([Arc::clone(&callee_id)])
            );
            service.pre_instantiate_raw()?;
            assert!(original_linker.upgrade().is_none());
            {
                let components = resolved.components();
                let components = components.read().await;
                assert!(
                    matches!(
                        components[&callee_id].metadata.link,
                        LinkState::Shared { .. }
                    ),
                    "nothing wrote to the callee's linker"
                );
                assert!(
                    matches!(components[&importer_id].metadata.link, LinkState::Linked(_)),
                    "the importer's link is kept"
                );
                assert!(
                    importer_linker.upgrade().is_none(),
                    "and its linker copy freed"
                );
                assert!(
                    matches!(components[&broken_id].metadata.link, LinkState::Unlinked(_)),
                    "a component that does not link still resolves, keeping its error"
                );
            }
            if let Some(cleanup) = cleanup {
                let state = cleanup.state.lock().unwrap();
                let saved = state.resolved.as_ref().unwrap().service.as_ref().unwrap();
                assert!(
                    Arc::ptr_eq(service, saved),
                    "cleanup must keep the sealed service"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn sealing_service_linkers_preserves_repeated_starts() -> anyhow::Result<()> {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();

        for p3 in [false, true] {
            let mut config = wasmtime::Config::new();
            config.wasm_component_model_async(true);
            let engine = wasmtime::Engine::new(&config)?;
            let (run, lift, version) = if p3 {
                (
                    r#"(core func $return (canon task.return (result (result))))
                       (core module $m
                         (import "host" "probe" (func $probe))
                         (import "host" "return" (func $return (param i32)))
                         (func (export "run") (result i32)
                           call $probe i32.const 0 call $return i32.const 0)
                         (func (export "callback") (param i32 i32 i32) (result i32)
                           unreachable))
                       (core instance $m (instantiate $m (with "host" (instance
                         (export "probe" (func $probe)) (export "return" (func $return))))))"#,
                    r#"(func $run async (result (result)) (canon lift (core func $m "run")
                         async (callback (core func $m "callback"))))"#,
                    "0.3.0",
                )
            } else {
                (
                    r#"(core module $m
                         (import "host" "probe" (func $probe))
                         (func (export "run") (result i32) call $probe i32.const 0))
                       (core instance $m (instantiate $m (with "host" (instance
                         (export "probe" (func $probe))))))"#,
                    r#"(func $run (result (result)) (canon lift (core func $m "run")))"#,
                    "0.2.0",
                )
            };
            let wasm = wat::parse_str(format!(
                r#"(component
                     (import "test:service/probe" (instance $host (export "probe" (func))))
                     (alias export $host "probe" (func $probe))
                     (core func $probe (canon lower (func $probe)))
                     {run}
                     {lift}
                     (instance $cli (export "run" (func $run)))
                     (export "wasi:cli/run@{version}" (instance $cli)))"#
            ))?;
            let mut service = WorkloadService::new(
                "sealed-service",
                "sealed-service",
                "test",
                Component::new(&engine, wasm)?,
                Linker::new(&engine),
                vec![],
                LocalResources::default(),
                1,
                Arc::default(),
            );
            let calls = Arc::new(AtomicUsize::new(0));
            service
                .metadata
                .linker()?
                .instance("test:service/probe")?
                .func_wrap("probe", {
                    let calls = Arc::clone(&calls);
                    move |_, (): ()| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                })?;
            // Populate the cache before resolution too; sealing must preserve it.
            service.pre_instantiate_raw()?;
            let copy = Arc::downgrade(open_linker_of(&service.metadata));
            let cleanup = WorkloadResources::default();
            let mut resolved = UnresolvedWorkload::new(
                "sealed-service",
                "sealed-service",
                "test",
                Some(service),
                [],
                vec![],
            )
            .resolve_for_start(
                None,
                &Default::default(),
                &crate::host::HostRef::detached(),
                &Default::default(),
                Some(&cleanup),
            )
            .await?;
            assert!(
                copy.upgrade().is_none(),
                "service and cleanup must release the linker"
            );
            let service = resolved.service_mut().unwrap();
            assert!(service.metadata.linker().is_err());
            for start in 1..=2 {
                let ctx = crate::engine::ctx::Ctx::builder("sealed-service", service.id()).build();
                let mut store = wasmtime::Store::new(&engine, SharedCtx::new(ctx));
                // Both the raw view (used by trigger services) and typed command
                // views must keep working after the linker is gone.
                service
                    .pre_instantiate_raw()?
                    .instantiate_async(&mut store)
                    .await?;
                if p3 {
                    let command = service
                        .pre_instantiate_p3()?
                        .instantiate_async(&mut store)
                        .await?;
                    let result = store
                        .run_concurrent(async |accessor| {
                            command.wasi_cli_run().call_run(accessor).await
                        })
                        .await??;
                    assert_eq!(result, Ok(()));
                } else {
                    let command = service
                        .pre_instantiate()?
                        .instantiate_async(&mut store)
                        .await?;
                    assert_eq!(command.wasi_cli_run().call_run(&mut store).await?, Ok(()));
                }
                assert_eq!(calls.load(Ordering::SeqCst), start);
            }
        }
        Ok(())
    }

    fn marker_exporter(id: &str) -> WorkloadComponent {
        component_from_wat(
            id,
            &format!(r#"(component (instance $marker) (export "{MARKER}" (instance $marker)))"#),
        )
    }

    /// A MARKER exporter with a function in it, so a link to it is recorded
    /// in the importer's `linked_components` (an empty instance links nothing).
    fn func_marker_exporter(name: &str) -> WorkloadComponent {
        implements_component_from_wat(
            name,
            &format!(
                r#"(component
                    (core module $m (func (export "f")))
                    (core instance $i (instantiate $m))
                    (func $f (canon lift (core func $i "f")))
                    (instance $marker (export "f" (func $f)))
                    (export "{MARKER}" (instance $marker)))"#
            ),
        )
    }

    /// An importer of MARKER's function, once per name in `names`: MARKER
    /// itself is the unlabelled import, anything else is a label.
    fn func_marker_importer(name: &str, names: &[&str]) -> WorkloadComponent {
        let imports = names
            .iter()
            .map(|n| match *n {
                MARKER => format!(r#"(import "{MARKER}" (instance (export "f" (func))))"#),
                l => format!(
                    r#"(import "{l}" (implements "{MARKER}") (instance (export "f" (func))))"#
                ),
            })
            .collect::<Vec<_>>()
            .join(" ");
        implements_component_from_wat(name, &format!("(component {imports})"))
    }

    fn marker_workload(components: Vec<WorkloadComponent>) -> UnresolvedWorkload {
        UnresolvedWorkload::new(
            "local-first".to_string(),
            "local-first".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![WitInterface::from(MARKER)],
        )
    }

    #[tokio::test]
    async fn engine_hostcall_fuel_reaches_component_and_service_metadata() {
        let engine = crate::engine::Engine::builder()
            .with_pooling_allocator(false)
            .without_max_process_memory()
            .with_hostcall_fuel(std::num::NonZeroUsize::new(4096).unwrap())
            .build()
            .unwrap();
        let bytes = bytes::Bytes::from(wat::parse_str("(component)").unwrap());
        // A service is refused unless it exports an interface with `run`.
        let service = bytes::Bytes::from(
            wat::parse_str(
                r#"(component
                  (core module $m (func (export "run")))
                  (core instance $i (instantiate $m))
                  (func $run (canon lift (core func $i "run")))
                  (instance $cli (export "run" (func $run)))
                  (export "wasi:cli/run@0.2.0" (instance $cli)))"#,
            )
            .unwrap(),
        );
        let unresolved = engine
            .initialize_workload(
                "hostcall-fuel",
                crate::types::Workload {
                    owner: None,
                    plugin_secrets: Vec::new(),
                    namespace: "ns".into(),
                    name: "hostcall-fuel".into(),
                    annotations: Default::default(),
                    service: Some(crate::types::Service {
                        bytes: service,
                        digest: None,
                        local_resources: Default::default(),
                        max_restarts: 0,
                        ports: Vec::new(),
                    }),
                    components: vec![crate::types::Component {
                        name: "component".into(),
                        bytes,
                        ..Default::default()
                    }],
                    host_interfaces: vec![],
                    volumes: vec![],
                },
            )
            .await
            .unwrap();
        assert_eq!(unresolved.components.len(), 1);
        for component in unresolved.components.values() {
            assert_eq!(
                component.metadata.store_settings.hostcall_fuel,
                Some(std::num::NonZeroUsize::new(4096).unwrap())
            );
        }
        assert_eq!(
            unresolved
                .service
                .as_ref()
                .unwrap()
                .metadata
                .store_settings
                .hostcall_fuel,
            Some(std::num::NonZeroUsize::new(4096).unwrap())
        );
    }

    fn marker_plugin() -> HashMap<&'static str, Arc<dyn HostPlugin>> {
        let plugin = Arc::new(MockPlugin::new(
            "marker-plugin",
            vec![],
            vec![WitInterface::from(MARKER)],
        ));
        HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)])
    }

    /// Every component id `bind_plugins` reported as bound. Ids are fresh
    /// UUIDs, so a test compares against the ones it captured, not the names it
    /// gave.
    fn bound_component_ids(
        bound: &[(Arc<dyn HostPlugin + 'static>, Vec<String>)],
    ) -> HashSet<String> {
        bound
            .iter()
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect()
    }

    /// A workload serves itself first: an interface one component imports and
    /// another exports is linked component-to-component, so the importer is not
    /// bound to the plugin that also offers it. Whoever matches installs the
    /// shim, and plugins match before components are linked — so without this
    /// the plugin would take the import and the sibling's export would go
    /// unused, silently.
    #[tokio::test]
    async fn a_sibling_export_wins_over_a_plugin() {
        let importer = marker_importer("importer");
        let exporter = marker_exporter("exporter");
        let importer_id = importer.id().to_string();
        let exporter_id = exporter.id().to_string();

        let mut workload = marker_workload(vec![importer, exporter]);
        let bound = workload
            .bind_plugins(&marker_plugin(), &crate::plugin::PluginBindings::new())
            .await
            .unwrap();
        let bound_ids = bound_component_ids(&bound);

        assert!(
            !bound_ids.contains(&importer_id),
            "the importer should link to its sibling, not bind the plugin"
        );
        assert!(
            bound_ids.contains(&exporter_id),
            "the exporter still binds, because an export is how a host reaches into a workload"
        );
    }

    /// The control: with no sibling exporting it, the same import binds the
    /// plugin as before. Without this the test above would pass for a workload
    /// that simply never matched anything.
    #[tokio::test]
    async fn a_lone_importer_still_binds_the_plugin() {
        let importer = marker_importer("importer");
        let importer_id = importer.id().to_string();

        let mut workload = marker_workload(vec![importer]);
        let bound = workload
            .bind_plugins(&marker_plugin(), &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert!(
            bound_component_ids(&bound).contains(&importer_id),
            "with nothing in the workload exporting it, the plugin serves the import"
        );
    }

    /// A plugin that overrides a WASI interface (a filesystem view, say) binds
    /// to the components that import that interface, as soon as the
    /// workload's `hostInterfaces` names what the plugin serves. A component
    /// not using the interface, or a workload without the entry, is untouched.
    #[tokio::test]
    async fn a_wasi_override_binds_the_components_that_use_the_interface() {
        let fs_user = component_from_wat(
            "fs-user",
            r#"(component (import "wasi:filesystem/types@0.2.12" (instance)))"#,
        );
        let plain = component_from_wat("plain", "(component)");
        let fs_user_id = fs_user.id().to_string();
        let plain_id = plain.id().to_string();
        let plugin = Arc::new(
            MockPlugin::new("view-plugin", vec![WitInterface::from(MARKER)], vec![])
                .overriding("wasi:filesystem/preopens,types@0.2.0"),
        );
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);

        let mut workload = marker_workload(vec![fs_user, plain]);
        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();
        let bound_ids = bound_component_ids(&bound);
        assert!(
            bound_ids.contains(&fs_user_id),
            "imports the overridden interface"
        );
        assert!(
            !bound_ids.contains(&plain_id),
            "imports nothing the plugin changes"
        );
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 1);

        let fs_user = component_from_wat(
            "fs-user",
            r#"(component (import "wasi:filesystem/types@0.2.12" (instance)))"#,
        );
        let mut workload = UnresolvedWorkload::new(
            "local-first".to_string(),
            "local-first".to_string(),
            "test-namespace".to_string(),
            None,
            vec![fs_user],
            vec![],
        );
        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();
        assert!(bound.is_empty(), "no entry, no binding");
    }

    /// The broker denies a managed component's egress on its linker, so a WASI
    /// override binding after it must not redefine `wasi:http` egress or
    /// `wasi:sockets` there. Other overrides still bind.
    #[cfg(feature = "wasm_component_model_implements")]
    #[tokio::test]
    async fn a_broker_managed_component_refuses_conflicting_wasi_overrides() {
        const BROKER_MARKER: &str = "test:probe/broker@0.1.0";
        async fn bind(overrides: &str) -> anyhow::Result<()> {
            let component = component_from_wat(
                "managed",
                r#"(component
                     (import "test:probe/broker@0.1.0" (instance))
                     (import "wasi:http/client@0.3.0" (instance))
                     (import "wasi:filesystem/types@0.2.12" (instance))
                   )"#,
            );
            let broker = Arc::new(MockPlugin::new(
                crate::plugin::wasmcloud_broker::WASMCLOUD_BROKER_ID,
                vec![WitInterface::from(BROKER_MARKER)],
                vec![],
            ));
            let view = Arc::new(
                MockPlugin::new("view-plugin", vec![WitInterface::from(MARKER)], vec![])
                    .overriding(overrides),
            );
            let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> = HashMap::from([
                (broker.id(), broker as Arc<dyn HostPlugin>),
                (view.id(), view as Arc<dyn HostPlugin>),
            ]);
            let mut workload = UnresolvedWorkload::new(
                "local-first".to_string(),
                "local-first".to_string(),
                "test-namespace".to_string(),
                None,
                vec![component],
                vec![
                    WitInterface::from(MARKER),
                    WitInterface::from(BROKER_MARKER),
                ],
            );
            workload
                .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
                .await
                .map(drop)
        }

        let refused = bind("wasi:http/client@0.3.0")
            .await
            .expect_err("an egress override on a managed component binds");
        assert!(
            format!("{refused:#}").contains("conflicts with broker-managed egress"),
            "{refused:#}"
        );
        bind("wasi:filesystem/preopens,types@0.2.0")
            .await
            .expect("an override outside egress binds");
    }

    #[tokio::test]
    async fn a_sealed_linker_failure_rolls_back_the_override_plugin() -> anyhow::Result<()> {
        let mut component = component_from_wat(
            "fs-user",
            r#"(component (import "wasi:filesystem/types@0.2.12" (instance)))"#,
        );
        component.metadata.seal_linker();
        let plugin = Arc::new(
            MockPlugin::new("view-plugin", vec![WitInterface::from(MARKER)], vec![])
                .overriding("wasi:filesystem/preopens,types@0.2.0"),
        );
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);
        let mut workload = marker_workload(vec![component]);

        let error = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .err()
            .context("binding a sealed linker unexpectedly succeeded")?;

        assert!(error.to_string().contains("sealed"));
        let methods = plugin
            .get_call_records()
            .into_iter()
            .map(|record| record.method)
            .collect::<Vec<_>>();
        assert_eq!(methods, ["on_workload_bind", "on_workload_unbind"]);
        Ok(())
    }

    /// Two plugins redefining one WASI interface cannot both take effect, so
    /// the host refuses them before anything binds, naming both.
    #[tokio::test]
    async fn two_plugins_overriding_one_wasi_interface_are_refused() {
        let a = Arc::new(
            MockPlugin::new("view-a", vec![WitInterface::from(MARKER)], vec![])
                .overriding("wasi:filesystem/types@0.2.0"),
        );
        let b = Arc::new(
            MockPlugin::new(
                "view-b",
                vec![WitInterface::from("other:pkg/iface")],
                vec![],
            )
            .overriding("wasi:filesystem/preopens,types@0.2.0"),
        );
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> = plugin_map(&[&a, &b]);
        let error = crate::plugin::check_wasi_overrides(&plugins, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("view-a") && error.contains("view-b"),
            "{error}"
        );
        assert!(error.contains("wasi:filesystem"), "{error}");

        let mut workload = marker_workload(vec![marker_importer("importer")]);
        let refused = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await;
        assert!(refused.is_err(), "binding refuses the pair too");
        assert_eq!(a.get_call_count("on_workload_item_bind"), 0);
        assert_eq!(b.get_call_count("on_workload_item_bind"), 0);

        // Different versions of one package are different interfaces.
        let c = Arc::new(
            MockPlugin::new(
                "view-c",
                vec![WitInterface::from("other:pkg/iface")],
                vec![],
            )
            .overriding("wasi:filesystem/types@0.3.0"),
        );
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> = HashMap::from([
            (a.id(), a.clone() as Arc<dyn HostPlugin>),
            (c.id(), c as Arc<dyn HostPlugin>),
        ]);
        crate::plugin::check_wasi_overrides(&plugins, false).unwrap();
    }

    /// With `wasi:tls` off the host has no instance to override, so a plugin
    /// declaring one is refused, naming the flag, before it can bind a
    /// partial `wasi:tls` in its place.
    #[cfg(feature = "wasi-tls")]
    #[tokio::test]
    async fn a_wasi_tls_override_needs_the_engine_to_link_it() {
        let tls = Arc::new(
            MockPlugin::new("tls-view", vec![WitInterface::from(MARKER)], vec![])
                .overriding("wasi:tls/client@0.3.0-draft"),
        );
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(tls.id(), tls.clone() as Arc<dyn HostPlugin>)]);

        let error = crate::plugin::check_wasi_overrides(&plugins, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("tls-view") && error.contains("--wasi-tls"),
            "{error}"
        );
        let mut workload = marker_workload(vec![marker_importer("importer")]);
        let refused = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await;
        assert!(refused.is_err(), "binding refuses it too");
        assert_eq!(tls.get_call_count("on_workload_item_bind"), 0);

        crate::plugin::check_wasi_overrides(&plugins, true).unwrap();
    }

    /// Two components exporting the same interface is the ambiguity
    /// `build_export_map` declines to resolve, so the import is left to the
    /// plugin rather than failing a workload that deploys today.
    #[tokio::test]
    async fn two_sibling_exporters_leave_the_import_to_the_plugin() {
        let importer = marker_importer("importer");
        let importer_id = importer.id().to_string();

        let mut workload = marker_workload(vec![
            importer,
            marker_exporter("exporter-a"),
            marker_exporter("exporter-b"),
        ]);
        let bound = workload
            .bind_plugins(&marker_plugin(), &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert!(
            bound_component_ids(&bound).contains(&importer_id),
            "an ambiguous sibling export is not a provider, so the plugin keeps the import"
        );
    }

    async fn resolve_marker_workload(
        workload: UnresolvedWorkload,
        plugins: Option<&HashMap<&'static str, Arc<dyn HostPlugin>>>,
    ) -> anyhow::Result<ResolvedWorkload> {
        let http_handler: Arc<dyn crate::host::http::HostHandler> =
            Arc::new(crate::host::http::NullServer::default());
        workload
            .resolve(
                plugins,
                &crate::plugin::PluginBindings::new(),
                &crate::host::HostRef::from_handler(&http_handler),
                &crate::observability::Meters::new(crate::observability::MeterKind::Off),
            )
            .await
    }

    /// The rest of the path above: once the plugin holds the import, the two
    /// sibling exporters have nothing left to disambiguate for that importer,
    /// so the workload resolves, and the importer links to neither sibling.
    #[tokio::test]
    async fn a_plugin_bound_import_is_not_ambiguous() {
        let importer = func_marker_importer("importer", &[MARKER]);
        let importer_id: Arc<str> = Arc::from(importer.id());
        let exporter_a = func_marker_exporter("exporter-a");
        let exporter_b = func_marker_exporter("exporter-b");
        let exporter_ids: HashSet<Arc<str>> = [exporter_a.id(), exporter_b.id()]
            .into_iter()
            .map(Arc::from)
            .collect();

        let workload = marker_workload(vec![importer, exporter_a, exporter_b]);
        let resolved = resolve_marker_workload(workload, Some(&marker_plugin()))
            .await
            .expect("the plugin serves the import, so the sibling exports are not ambiguous");

        let components = resolved.components();
        let components = components.read().await;
        let importer = components.get(&importer_id).expect("importer is resolved");
        assert!(
            importer.metadata.plugin_bound_instances.contains(MARKER),
            "the plugin holds the import"
        );
        assert!(
            importer.linked_components.is_disjoint(&exporter_ids),
            "a plugin-bound import must not also link to a sibling exporter"
        );
    }

    /// The control: with no plugin serving it, an unlabelled import of an
    /// interface two siblings export is still refused as ambiguous.
    #[tokio::test]
    async fn an_unbound_import_of_two_sibling_exports_is_still_ambiguous() {
        let workload = marker_workload(vec![
            marker_importer("importer"),
            marker_exporter("exporter-a"),
            marker_exporter("exporter-b"),
        ]);
        let Err(err) = resolve_marker_workload(workload, None).await else {
            panic!("two sibling exporters and no plugin is ambiguous");
        };
        assert!(
            format!("{err:#}").contains("exported by multiple components"),
            "unexpected error: {err:#}"
        );
    }

    /// The other half of the guard: a plugin-bound unlabelled import records no
    /// dependency edge either, even toward a single unambiguous exporter. Each
    /// component here exports one interface of the entry, so it keeps the
    /// entry and the plugin binds both of its imports; neither is linked, so
    /// the A->B and B->A edges main records are a false circular dependency.
    #[tokio::test]
    async fn plugin_bound_unlabelled_imports_record_no_dependency_edge() {
        const X: &str = "test:probe/x@0.1.0";
        const Y: &str = "test:probe/y@0.1.0";
        let a = component_from_wat(
            "a",
            &format!(
                r#"(component (import "{X}" (instance)) (instance $y) (export "{Y}" (instance $y)))"#
            ),
        );
        let b = component_from_wat(
            "b",
            &format!(
                r#"(component (import "{Y}" (instance)) (instance $x) (export "{X}" (instance $x)))"#
            ),
        );
        let entry = WitInterface::from("test:probe/x,y@0.1.0");
        let workload = UnresolvedWorkload::new(
            "cycle".to_string(),
            "cycle".to_string(),
            "test-namespace".to_string(),
            None,
            vec![a, b],
            vec![entry.clone()],
        );
        let plugin = Arc::new(MockPlugin::new("xy-plugin", vec![entry], vec![]));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);
        let resolved = resolve_marker_workload(workload, Some(&plugins)).await;
        assert!(
            resolved.is_ok(),
            "both imports are the plugin's, so there is no cycle: {:#}",
            resolved.err().unwrap()
        );
    }

    /// A workload that both publishes and handles names both interfaces on its
    /// one unnamed `wasmcloud:messaging` entry, which is the only shape a
    /// manifest can give a package. Each component uses half of it and both
    /// bind the messaging plugin, so the publisher gets `consumer` in its
    /// linker and the handler's export is subscribed.
    ///
    /// Uses the real plugin, whose world is the split this turns on: `consumer`
    /// and `types` served, `handler` called back on the workload.
    #[tokio::test]
    async fn a_publisher_and_a_handler_share_one_messaging_entry() {
        let publisher = component_from_wat(
            "publisher",
            r#"(component (import "wasmcloud:messaging/consumer@0.2.0" (instance)))"#,
        );
        let handler = component_from_wat(
            "handler",
            r#"(component
                 (instance $handler)
                 (export "wasmcloud:messaging/handler@0.2.0" (instance $handler)))"#,
        );
        let publisher_id = publisher.id().to_string();
        let handler_id = handler.id().to_string();

        let plugin =
            Arc::new(crate::plugin::wasmcloud_messaging::in_memory::InMemoryMessaging::new());
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);

        let mut workload = UnresolvedWorkload::new(
            "messaging",
            "messaging",
            "test-namespace",
            None,
            vec![publisher, handler],
            vec![WitInterface::from(
                "wasmcloud:messaging/consumer,handler,types@0.2.0",
            )],
        );
        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .expect("both halves of the entry are served");
        let bound_ids = bound_component_ids(&bound);

        assert!(
            bound_ids.contains(&publisher_id),
            "the publisher needs `consumer` in its linker"
        );
        assert!(
            bound_ids.contains(&handler_id),
            "nothing subscribes the handler's export unless the plugin binds it"
        );
    }

    /// A component importing a subset of an entry — the ordinary shape of a
    /// multi-component workload, since one entry covers them all — binds the
    /// plugin serving that entry.
    #[tokio::test]
    async fn a_component_using_part_of_an_entry_still_binds() {
        const PROBE: &str = "test:probe/alpha,beta@0.1.0";

        let both = component_from_wat(
            "both",
            r#"(component
                 (import "test:probe/alpha@0.1.0" (instance))
                 (import "test:probe/beta@0.1.0" (instance)))"#,
        );
        let alpha_only = component_from_wat(
            "alpha-only",
            r#"(component (import "test:probe/alpha@0.1.0" (instance)))"#,
        );
        let both_id = both.id().to_string();
        let alpha_only_id = alpha_only.id().to_string();

        let plugin = Arc::new(MockPlugin::new(
            "probe-plugin",
            vec![WitInterface::from(PROBE)],
            vec![],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);

        let mut workload = UnresolvedWorkload::new(
            "subset",
            "subset",
            "test-namespace",
            None,
            vec![both, alpha_only],
            vec![WitInterface::from(PROBE)],
        );
        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();
        let bound_ids = bound_component_ids(&bound);

        assert!(bound_ids.contains(&both_id));
        assert!(
            bound_ids.contains(&alpha_only_id),
            "a component importing one interface of the entry still needs the plugin serving it"
        );
    }

    /// A workload still serves itself first when the entry names more than the
    /// importer uses: the interfaces an item imports are the ones a sibling can
    /// answer for it, so the link survives and the plugin does not install a
    /// shim over it. The sibling that *exports* the interface still binds,
    /// because an export is how the host reaches into a workload.
    #[tokio::test]
    async fn a_sibling_export_still_wins_for_part_of_an_entry() {
        const PROBE: &str = "test:probe/alpha,beta@0.1.0";

        let importer = component_from_wat(
            "importer",
            r#"(component (import "test:probe/alpha@0.1.0" (instance)))"#,
        );
        let exporter = component_from_wat(
            "exporter",
            r#"(component
                 (instance $alpha)
                 (export "test:probe/alpha@0.1.0" (instance $alpha)))"#,
        );
        let importer_id = importer.id().to_string();
        let exporter_id = exporter.id().to_string();

        let plugin = Arc::new(MockPlugin::new(
            "probe-plugin",
            vec![WitInterface::from(PROBE)],
            vec![],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);

        let mut workload = UnresolvedWorkload::new(
            "subset",
            "subset",
            "test-namespace",
            None,
            vec![importer, exporter],
            vec![WitInterface::from(PROBE)],
        );
        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();
        let bound_ids = bound_component_ids(&bound);

        assert!(
            !bound_ids.contains(&importer_id),
            "the importer links to its sibling, so the plugin must not take its import"
        );
        assert!(bound_ids.contains(&exporter_id));
    }

    /// An item that exports one of the entry's interfaces binds the plugin even
    /// when a sibling answers its imports: an export is how the host reaches
    /// into a workload, which is a separate question from where imports point.
    #[tokio::test]
    async fn an_exporter_binds_even_when_a_sibling_answers_its_imports() {
        const PROBE: &str = "test:probe/alpha,beta@0.1.0";

        let both_ways = component_from_wat(
            "both-ways",
            r#"(component
                 (import "test:probe/alpha@0.1.0" (instance))
                 (instance $beta)
                 (export "test:probe/beta@0.1.0" (instance $beta)))"#,
        );
        let exporter = component_from_wat(
            "exporter",
            r#"(component
                 (instance $alpha)
                 (export "test:probe/alpha@0.1.0" (instance $alpha)))"#,
        );
        let both_ways_id = both_ways.id().to_string();

        let plugin = Arc::new(MockPlugin::new(
            "probe-plugin",
            vec![WitInterface::from(PROBE)],
            vec![],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);

        let mut workload = UnresolvedWorkload::new(
            "subset",
            "subset",
            "test-namespace",
            None,
            vec![both_ways, exporter],
            vec![WitInterface::from(PROBE)],
        );
        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert!(
            bound_component_ids(&bound).contains(&both_ways_id),
            "nothing else can reach the export this component serves"
        );
    }

    /// The provider side keeps asking for the whole entry: a plugin serving
    /// part of one must not claim it, or the rest is left bound by nobody —
    /// here the interface goes unmatched and the workload is refused, rather
    /// than deploying with an import nothing serves.
    #[tokio::test]
    async fn a_plugin_serving_part_of_an_entry_does_not_claim_it() {
        let importer = component_from_wat(
            "importer",
            r#"(component
                 (import "test:probe/alpha@0.1.0" (instance))
                 (import "test:probe/beta@0.1.0" (instance)))"#,
        );

        let plugin = Arc::new(MockPlugin::new(
            "alpha-only-plugin",
            vec![WitInterface::from("test:probe/alpha@0.1.0")],
            vec![],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);

        let mut workload = UnresolvedWorkload::new(
            "subset",
            "subset",
            "test-namespace",
            None,
            vec![importer],
            vec![WitInterface::from("test:probe/alpha,beta@0.1.0")],
        );
        let err = match workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
        {
            Ok(_) => panic!("a partially served entry has no provider"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains("not available on this host"),
            "expected an unmatched-interface refusal, got: {err}"
        );
    }

    /// A declared `wasi:tls` entry is the host's only on an engine linking
    /// it. Otherwise it goes unmatched like any entry nothing serves, so the
    /// workload is refused at deploy rather than failing at its first call.
    #[cfg(feature = "wasi-tls")]
    #[tokio::test]
    async fn a_declared_wasi_tls_entry_needs_the_engine_to_link_it() {
        const TLS: &str = "wasi:tls/client@0.3.0-draft";
        let workload = |wasi_tls| {
            UnresolvedWorkload::new(
                "tls",
                "tls",
                "test-namespace",
                None,
                vec![component_from_wat(
                    "importer",
                    &format!(r#"(component (import "{TLS}" (instance)))"#),
                )],
                vec![WitInterface::from(TLS)],
            )
            .with_wasi_tls(wasi_tls)
        };
        let bindings = crate::plugin::PluginBindings::new();

        let err = match workload(false)
            .bind_plugins(&HashMap::new(), &bindings)
            .await
        {
            Ok(_) => panic!("wasi:tls is not the host's while the engine leaves it off"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains("not available on this host"),
            "expected an unmatched-interface refusal, got: {err}"
        );

        workload(true)
            .bind_plugins(&HashMap::new(), &bindings)
            .await
            .expect("the host serves wasi:tls when the engine links it");
    }

    /// Only an import of a turned-off capability that nothing else serves is
    /// warned about: not when the host links it, a plugin bound it, or another
    /// item of the workload exports it. A plugin that is registered but did
    /// not bind the import does not count, and a `wasi:tls` version the host
    /// would not link with the flag on is not told to turn the flag on.
    #[cfg(feature = "wasi-tls")]
    #[test]
    fn only_unserved_imports_of_disabled_capabilities_are_warned_about() {
        let tls = WitInterface::from("wasi:tls/client@0.3.0-draft");
        let world_with = |imports: &[&str], exports: &[&str]| WitWorld {
            imports: imports.iter().map(|i| WitInterface::from(*i)).collect(),
            exports: exports.iter().map(|e| WitInterface::from(*e)).collect(),
        };
        let importer = world_with(&["wasi:tls/client@0.3.0-draft"], &[]);
        let exporter = world_with(&[], &["wasi:tls/client@0.3.0-draft"]);
        let old_draft = world_with(&["wasi:tls/client@0.2.0-draft"], &[]);
        let none_bound = HashSet::new();
        let tls_bound = HashSet::from(["wasi:tls/client@0.3.0-draft".to_string()]);
        let no_plugins = HashMap::new();
        let tls_of = |unserved: Vec<(&str, &str, &str)>| -> Vec<String> {
            unserved
                .into_iter()
                .filter(|(_, package, enable)| *package == "tls" && enable.contains("--wasi-tls"))
                .map(|(item, ..)| item.to_string())
                .collect()
        };

        assert_eq!(
            tls_of(unserved_disabled_imports(
                &[("a", &importer, &none_bound)],
                &no_plugins,
                false
            )),
            ["a"]
        );
        assert!(
            tls_of(unserved_disabled_imports(
                &[("a", &importer, &none_bound)],
                &no_plugins,
                true
            ))
            .is_empty(),
            "the host links it"
        );
        assert!(
            tls_of(unserved_disabled_imports(
                &[("a", &importer, &none_bound), ("b", &exporter, &none_bound)],
                &no_plugins,
                false
            ))
            .is_empty(),
            "another item exports it"
        );
        assert!(
            tls_of(unserved_disabled_imports(
                &[("a", &importer, &tls_bound)],
                &no_plugins,
                false
            ))
            .is_empty(),
            "a plugin bound it"
        );

        let plugin = Arc::new(MockPlugin::new("tls-plugin", vec![tls], vec![]));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);
        assert_eq!(
            tls_of(unserved_disabled_imports(
                &[("a", &importer, &none_bound)],
                &plugins,
                false
            )),
            ["a"],
            "a plugin that did not bind it does not serve it"
        );
        assert!(
            tls_of(unserved_disabled_imports(
                &[("a", &old_draft, &none_bound)],
                &no_plugins,
                false
            ))
            .is_empty(),
            "the flag would not link this version"
        );
    }

    /// With `--wasi-webgpu` the built-in plugin is registered, so an import
    /// it did not bind is not told to turn on a flag that is already on.
    #[cfg(all(
        feature = "wasi-webgpu",
        not(target_os = "windows"),
        not(target_arch = "s390x")
    ))]
    #[test]
    fn webgpu_is_off_only_without_the_built_in_plugin() {
        let importer = WitWorld {
            imports: HashSet::from([WitInterface::from("wasi:webgpu/webgpu")]),
            ..Default::default()
        };
        let none_bound = HashSet::new();
        let webgpu_of = |plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>| {
            unserved_disabled_imports(&[("a", &importer, &none_bound)], plugins, true)
                .into_iter()
                .filter(|(_, package, _)| *package == "webgpu")
                .count()
        };
        assert_eq!(webgpu_of(&HashMap::new()), 1);
        let built_in = Arc::new(MockPlugin::new(
            crate::plugin::wasi_webgpu::WASI_WEBGPU_ID,
            vec![],
            vec![],
        ));
        assert_eq!(
            webgpu_of(&HashMap::from([(
                built_in.id(),
                built_in as Arc<dyn HostPlugin>
            )])),
            0
        );
    }

    /// Which half of the bind a [`RollbackPlugin`] refuses.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FailAt {
        WorkloadBind,
        ItemBind,
    }

    /// A plugin that counts its own `on_workload_unbind` and can refuse either half of the bind. Whatever
    /// a real plugin opened on the way in is released through that callback, so the count is what says whether a failure rolled itself back.
    struct RollbackPlugin {
        fail_at: Option<FailAt>,
        unbinds: Arc<AtomicUsize>,
    }

    impl RollbackPlugin {
        fn new(fail_at: Option<FailAt>) -> Self {
            Self {
                fail_at,
                unbinds: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn unbind_count(&self) -> usize {
            self.unbinds.load(Ordering::SeqCst)
        }

        fn registered(self: &Arc<Self>) -> HashMap<&'static str, Arc<dyn HostPlugin>> {
            HashMap::from([(self.id(), self.clone() as Arc<dyn HostPlugin>)])
        }
    }

    #[async_trait]
    impl HostPlugin for RollbackPlugin {
        fn id(&self) -> &'static str {
            "rollback-plugin"
        }

        fn world(&self) -> WitWorld {
            WitWorld {
                imports: HashSet::new(),
                exports: HashSet::from([WitInterface::from(MARKER)]),
            }
        }

        async fn on_workload_bind(
            &self,
            _workload: &UnresolvedWorkload,
            _interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            match self.fail_at {
                Some(FailAt::WorkloadBind) => bail!("refusing the workload bind"),
                _ => Ok(()),
            }
        }

        async fn on_workload_item_bind<'a>(
            &self,
            _item: &mut WorkloadItem<'a>,
            _interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            match self.fail_at {
                Some(FailAt::ItemBind) => bail!("refusing the item bind"),
                _ => Ok(()),
            }
        }

        async fn on_workload_unbind(
            &self,
            _workload_id: &str,
            _interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            self.unbinds.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A bind can get partway through before it errors, and the plugin that
    /// failed is in no rollback list — it is added only once every one of its
    /// items is bound. So the failure path unbinds it itself, or a connection
    /// opened on the way in outlives the deploy that never happened.
    #[tokio::test]
    async fn a_failed_workload_bind_rolls_itself_back() {
        let plugin = Arc::new(RollbackPlugin::new(Some(FailAt::WorkloadBind)));
        let mut workload = marker_workload(vec![marker_importer("importer")]);

        assert!(
            workload
                .bind_plugins(&plugin.registered(), &crate::plugin::PluginBindings::new())
                .await
                .is_err(),
            "the plugin refused its bind"
        );

        assert_eq!(
            plugin.unbind_count(),
            1,
            "the plugin that failed its bind must be unbound exactly once"
        );
    }

    /// The item bind is worse still: `on_workload_bind` already succeeded, so
    /// the plugin is certainly holding state by the time an item is refused.
    #[tokio::test]
    async fn a_failed_item_bind_rolls_itself_back() {
        let plugin = Arc::new(RollbackPlugin::new(Some(FailAt::ItemBind)));
        let mut workload = marker_workload(vec![marker_importer("importer")]);

        assert!(
            workload
                .bind_plugins(&plugin.registered(), &crate::plugin::PluginBindings::new())
                .await
                .is_err(),
            "the plugin refused its item bind"
        );

        assert_eq!(
            plugin.unbind_count(),
            1,
            "the plugin that failed its item bind must be unbound exactly once"
        );
    }

    /// Every step of `resolve` after the plugins are bound owes them a
    /// rollback, volume-mount canonicalization included: a hostPath that does
    /// not exist is a deploy-time failure like any other, and the plugins it
    /// leaves behind keep tracking a workload that never runs.
    #[tokio::test]
    async fn a_bad_volume_mount_unbinds_the_plugins() {
        let mut importer = marker_importer("importer");
        importer.metadata.volume_mounts = vec![(
            PathBuf::from("/definitely/not/a/directory/on/this/host"),
            VolumeMount {
                name: "data".to_string(),
                mount_path: "/data".to_string(),
                read_only: true,
            },
        )];

        let plugin = Arc::new(RollbackPlugin::new(None));
        let workload = marker_workload(vec![importer]);
        // Bound, not a temporary: the resolved workload keeps only a `Weak`.
        let http_handler: Arc<dyn crate::host::http::HostHandler> =
            Arc::new(crate::host::http::NullServer::default());

        workload
            .resolve(
                Some(&plugin.registered()),
                &crate::plugin::PluginBindings::new(),
                &crate::host::HostRef::from_handler(&http_handler),
                &crate::observability::Meters::new(crate::observability::MeterKind::Off),
            )
            .await
            .expect_err("the volume mount cannot be canonicalized");

        assert_eq!(
            plugin.unbind_count(),
            1,
            "a plugin bound before the failing step must be unbound"
        );
    }

    const OTHER: &str = "test:probe/other@0.1.0";

    /// Resolve `workload` against `plugins`, keeping the HTTP handler the
    /// resolved workload only holds weakly.
    async fn resolve_with(
        workload: UnresolvedWorkload,
        plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    ) -> (ResolvedWorkload, Arc<dyn crate::host::http::HostHandler>) {
        let http_handler: Arc<dyn crate::host::http::HostHandler> =
            Arc::new(crate::host::http::NullServer::default());
        let resolved = workload
            .resolve(
                Some(plugins),
                &crate::plugin::PluginBindings::new(),
                &crate::host::HostRef::from_handler(&http_handler),
                &crate::observability::Meters::new(crate::observability::MeterKind::Off),
            )
            .await
            .expect("the workload resolves");
        (resolved, http_handler)
    }

    fn plugin_map(plugins: &[&Arc<MockPlugin>]) -> HashMap<&'static str, Arc<dyn HostPlugin>> {
        plugins
            .iter()
            .map(|plugin| (plugin.id(), Arc::clone(plugin) as Arc<dyn HostPlugin>))
            .collect()
    }

    /// The interfaces of each `method` call this plugin recorded, sorted.
    fn recorded(plugin: &MockPlugin, method: &str) -> Vec<Vec<String>> {
        plugin
            .get_call_records()
            .into_iter()
            .filter(|record| record.method == method)
            .map(|record| {
                let mut interfaces = record.interfaces;
                interfaces.sort();
                interfaces
            })
            .collect()
    }

    /// A `hostInterfaces` entry no component imports still binds the plugin
    /// serving it at the workload level. It is told the workload resolved,
    /// once and under the workload's id, and stopping the workload unbinds
    /// it. No component links the interface, so no item bind runs.
    #[tokio::test]
    async fn a_declared_interface_no_component_imports_binds_and_unbinds_the_plugin() {
        let plugin = Arc::new(MockPlugin::new(
            "marker-plugin",
            vec![WitInterface::from(MARKER)],
            vec![],
        ));
        let workload = marker_workload(vec![component_from_wat("plain", "(component)")]);

        let (resolved, _http) = resolve_with(workload, &plugin_map(&[&plugin])).await;

        assert_eq!(plugin.get_call_count("on_workload_bind"), 1);
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 0);
        let resolved_for: Vec<Option<String>> = plugin
            .get_call_records()
            .into_iter()
            .filter(|record| record.method == "on_workload_resolved")
            .map(|record| record.component_id)
            .collect();
        assert_eq!(resolved_for, [Some(resolved.id().to_string())]);

        resolved.unbind_all_plugins().await.unwrap();
        assert_eq!(
            recorded(&plugin, "on_workload_unbind"),
            recorded(&plugin, "on_workload_bind"),
        );
    }

    /// A plugin serving one entry a component imports and one nobody uses is
    /// bound with both, and unbound with both.
    #[tokio::test]
    async fn a_plugin_serving_used_and_declared_entries_unbinds_both() {
        let plugin = Arc::new(MockPlugin::new(
            "marker-plugin",
            vec![WitInterface::from(MARKER), WitInterface::from(OTHER)],
            vec![],
        ));
        let workload = UnresolvedWorkload::new(
            "mixed".to_string(),
            "mixed".to_string(),
            "test-namespace".to_string(),
            None,
            vec![marker_importer("importer")],
            vec![WitInterface::from(MARKER), WitInterface::from(OTHER)],
        );

        let (resolved, _http) = resolve_with(workload, &plugin_map(&[&plugin])).await;

        let bound = recorded(&plugin, "on_workload_bind");
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].len(), 2, "bound with both entries: {bound:?}");
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 1);

        resolved.unbind_all_plugins().await.unwrap();
        assert_eq!(recorded(&plugin, "on_workload_unbind"), bound);
    }

    /// A plugin bound to several components is unbound once per workload.
    #[tokio::test]
    async fn a_plugin_shared_by_components_unbinds_once() {
        let plugin = Arc::new(MockPlugin::new(
            "marker-plugin",
            vec![WitInterface::from(MARKER)],
            vec![],
        ));
        let workload = marker_workload(vec![marker_importer("a"), marker_importer("b")]);

        let (resolved, _http) = resolve_with(workload, &plugin_map(&[&plugin])).await;
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 2);

        resolved.unbind_all_plugins().await.unwrap();
        assert_eq!(recorded(&plugin, "on_workload_unbind").len(), 1);
    }

    /// Two plugins serving one entry nobody uses: the first in id order binds
    /// it, as it would for an imported entry, and the other is left alone.
    #[tokio::test]
    async fn the_first_plugin_claims_a_declared_interface() {
        let first = Arc::new(MockPlugin::new(
            "a-plugin",
            vec![WitInterface::from(MARKER)],
            vec![],
        ));
        let second = Arc::new(MockPlugin::new(
            "b-plugin",
            vec![WitInterface::from(MARKER)],
            vec![],
        ));
        let mut workload = marker_workload(vec![component_from_wat("plain", "(component)")]);

        workload
            .bind_plugins(
                &plugin_map(&[&first, &second]),
                &crate::plugin::PluginBindings::new(),
            )
            .await
            .unwrap();

        assert_eq!(first.get_call_count("on_workload_bind"), 1);
        assert_eq!(second.get_call_count("on_workload_bind"), 0);
    }

    /// An entry a WASI override makes a component require binds through that
    /// component only. Whichever plugin claims it gets an item bind with it,
    /// and no plugin is bound for it at the workload level alone.
    #[tokio::test]
    async fn an_override_entry_is_not_also_bound_at_the_workload_level() {
        let fs_user = component_from_wat(
            "fs-user",
            r#"(component (import "wasi:filesystem/types@0.2.12" (instance)))"#,
        );
        let regular = Arc::new(MockPlugin::new(
            "a-regular",
            vec![WitInterface::from(MARKER)],
            vec![],
        ));
        let overriding = Arc::new(
            MockPlugin::new("view-plugin", vec![WitInterface::from(MARKER)], vec![])
                .overriding("wasi:filesystem/preopens,types@0.2.0"),
        );
        let mut workload = marker_workload(vec![fs_user]);

        workload
            .bind_plugins(
                &plugin_map(&[&regular, &overriding]),
                &crate::plugin::PluginBindings::new(),
            )
            .await
            .unwrap();

        let item_binds = regular.get_call_count("on_workload_item_bind")
            + overriding.get_call_count("on_workload_item_bind");
        assert_eq!(item_binds, 1, "the entry binds through the component once");
        for plugin in [&regular, &overriding] {
            assert_eq!(
                plugin.get_call_count("on_workload_bind"),
                plugin.get_call_count("on_workload_item_bind"),
                "{} has no workload-level-only bind",
                plugin.id()
            );
        }
    }

    /// An entry no component imports and no plugin serves is not an error:
    /// nothing links it, so the workload has nothing missing. A plugin serving
    /// something else is not bound for it.
    #[tokio::test]
    async fn a_declared_interface_no_plugin_serves_is_ignored() {
        let unrelated = Arc::new(MockPlugin::new(
            "other-plugin",
            vec![WitInterface::from(OTHER)],
            vec![],
        ));
        let mut workload = marker_workload(vec![component_from_wat("plain", "(component)")]);
        let bound = workload
            .bind_plugins(
                &plugin_map(&[&unrelated]),
                &crate::plugin::PluginBindings::new(),
            )
            .await
            .unwrap();
        assert!(bound.is_empty());
        assert_eq!(unrelated.get_call_count("on_workload_bind"), 0);
    }

    /// A host-dispatched export (like the `wasi:http` entrypoint) must go to
    /// the first exporting component in manifest orderå.
    #[test]
    fn select_exporter_follows_manifest_order() {
        // Enough components that an unordered scan almost never matches.
        let components: Vec<WorkloadComponent> = (0..8)
            .map(|i| create_test_component(&format!("component{i}")))
            .collect();
        let expected: Vec<Arc<str>> = components.iter().map(|c| Arc::from(c.id())).collect();

        let workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![WitInterface::from("wasi:http/incoming-handler")],
        );

        assert_eq!(
            workload.component_order, expected,
            "component_order must preserve manifest order"
        );
        let order: Vec<Arc<str>> = workload
            .components_in_manifest_order()
            .map(|c| Arc::from(c.id()))
            .collect();
        assert_eq!(order, expected);

        // All eight components export wasi:http; the first must win.
        let selected = workload
            .select_exporter("wasi:http", |c| c.exports_wasi_http())
            .map(|c| Arc::<str>::from(c.id()));
        assert_eq!(selected.as_ref(), expected.first());

        // A predicate nothing matches selects nobody.
        assert!(workload.select_exporter("wasi:none", |_| false).is_none());
    }

    fn create_test_messaging_component(id: &str) -> WorkloadComponent {
        let engine = wasmtime::Engine::default();
        let linker = Linker::new(&engine);

        let wasm = messaging_handler_wasm();
        let component = Component::new(&engine, &wasm).unwrap();

        let local_resources = LocalResources::default();

        WorkloadComponent::new(
            format!("workload-{id}"),
            format!("test-workload-{id}"),
            "test-namespace".to_string(),
            "test-component".to_string(),
            component,
            linker,
            Vec::new(),
            local_resources,
            Arc::default(),
            InstancePolicy::Ephemeral,
        )
    }

    fn create_test_service_component(id: &str) -> WorkloadService {
        let engine = wasmtime::Engine::default();
        let linker = Linker::new(&engine);

        let wasm = service_wasm();
        let component = Component::new(&engine, &wasm).unwrap();

        let local_resources = LocalResources::default();

        WorkloadService::new(
            format!("workload-{id}"),
            format!("test-workload-{id}"),
            "test-namespace".to_string(),
            component,
            linker,
            Vec::new(),
            local_resources,
            3,
            Arc::default(),
        )
    }

    /// Every built-in plugin must actually bind the interface it advertises in its
    /// `world()`. The bind hooks pick which interfaces to serve by matching
    /// namespace / package / interface-name strings against the requested set, so a
    /// wrong literal (a package typo, or a config key passed where an interface name
    /// is expected) makes the plugin silently no-op instead of registering its host
    /// functions. This guards that whole class of regression: feed each plugin an
    /// interface it is designed to serve, then assert the first bind registers host
    /// functions. Because a second bind of the same interface on the same linker
    /// conflicts, a plugin that no-op'd (never touched the linker) is caught by the
    /// second bind wrongly succeeding.
    #[cfg(all(
        feature = "wasmcloud-postgres",
        feature = "wasi-blobstore",
        feature = "wasi-keyvalue"
    ))]
    #[tokio::test]
    async fn builtin_plugins_bind_their_declared_interfaces() {
        use crate::plugin::wasi_blobstore::{FilesystemBlobstore, InMemoryBlobstore};
        use crate::plugin::wasi_keyvalue::InMemoryKeyValue;
        use crate::plugin::wasmcloud_postgres::WasmcloudPostgres;
        // wasmcloud:postgres carries the target database as interface config, not as
        // an interface name; the plugin reads it after matching on package.
        let mut postgres_iface =
            WitInterface::from("wasmcloud:postgres/types,query,prepared@0.1.1-draft");
        postgres_iface
            .config
            .insert("database".to_string(), "testdb".to_string());
        let blobstore_iface =
            WitInterface::from("wasi:blobstore/blobstore,container,types@0.2.0-draft");
        let keyvalue_iface = WitInterface::from("wasi:keyvalue/store,atomics,batch@0.2.0-draft");
        let cases: Vec<(Arc<dyn HostPlugin>, WitInterface)> = vec![
            (
                Arc::new(
                    WasmcloudPostgres::new(
                        &url::Url::parse("postgres://user:pass@localhost:5432/db").unwrap(),
                    )
                    .unwrap(),
                ) as Arc<dyn HostPlugin>,
                postgres_iface,
            ),
            (
                Arc::new(FilesystemBlobstore::new(std::env::temp_dir())) as Arc<dyn HostPlugin>,
                blobstore_iface.clone(),
            ),
            (
                Arc::new(InMemoryBlobstore::new(None)) as Arc<dyn HostPlugin>,
                blobstore_iface,
            ),
            (
                Arc::new(InMemoryKeyValue::new()) as Arc<dyn HostPlugin>,
                keyvalue_iface,
            ),
        ];
        // A minimal empty component is enough: the bind hooks only mutate the linker.
        let build_component = || {
            let engine = wasmtime::Engine::default();
            let linker = Linker::new(&engine);
            // Minimal empty component: magic "\0asm" + component version + layer.
            let component =
                Component::new(&engine, [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00]).unwrap();
            WorkloadComponent::new(
                "workload-bind".to_string(),
                "test-workload-bind".to_string(),
                "test-namespace".to_string(),
                "test-component".to_string(),
                component,
                linker,
                Vec::new(),
                LocalResources::default(),
                Arc::default(),
                InstancePolicy::Ephemeral,
            )
        };
        for (plugin, iface) in cases {
            let id = plugin.id();
            let set: HashSet<WitInterface> = std::iter::once(iface).collect();
            let mut component = build_component();
            let mut item = WorkloadItem::Component(&mut component);
            plugin
                .on_workload_item_bind(&mut item, WitInterfaces::new(&set))
                .await
                .unwrap_or_else(|e| {
                    panic!("plugin `{id}` failed to bind its declared interface: {e}")
                });
            // The first bind registered the plugin's host functions, so binding the
            // same interface again on the same linker must conflict. If the plugin
            // silently no-op'd (e.g. a matcher typo), it never touched the linker and
            // this second bind wrongly succeeds.
            let rebind = plugin
                .on_workload_item_bind(&mut item, WitInterfaces::new(&set))
                .await;
            assert!(
                rebind.is_err(),
                "plugin `{id}` silently no-op'd on its declared interface instead of \
                     registering host functions"
            );
        }
    }

    /// Build a one-component workload asking for `interfaces`.
    fn workload_requesting(interfaces: Vec<WitInterface>) -> UnresolvedWorkload {
        UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            interfaces,
        )
    }

    fn kv_iface(name: Option<&str>, config: &[(&str, &str)]) -> WitInterface {
        let mut iface = WitInterface::from("wasi:keyvalue/store");
        iface.name = name.map(str::to_string);
        iface.config = config
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        iface
    }

    /// The operator's declaration reaches the plugin as the interface's config,
    /// on both `on_workload_bind` and `on_workload_item_bind` — a plugin never
    /// sees the workload's raw map, so it cannot accidentally read around the
    /// policy.
    #[tokio::test]
    async fn test_operator_bindings_reach_the_plugin_as_interface_config() {
        let plugin = Arc::new(
            MockPlugin::new("kv", vec![], vec![kv_iface(None, &[])])
                .with_named_instance_support()
                .owning(&["url"]),
        );
        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let bindings = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("kv")
                .with_base([("url".to_string(), "redis://host:6379".to_string())].into())
                .with_binding(
                    "cache",
                    [("bucket".to_string(), "cache".to_string())].into(),
                ),
        );

        let mut workload =
            workload_requesting(vec![kv_iface(Some("cache"), &[("timeout-ms", "500")])]);
        workload.bind_plugins(&plugins, &bindings).await.unwrap();

        let seen = plugin.seen_config(Some("cache"));
        assert_eq!(seen["url"], "redis://host:6379");
        assert_eq!(seen["bucket"], "cache");
        assert_eq!(seen["timeout-ms"], "500");
        assert_eq!(
            plugin.get_call_count("on_workload_item_bind"),
            1,
            "the item bind must still run against the resolved interface"
        );
    }

    /// Answers every key with `secret-for:<key>`.
    struct EchoSecrets;

    #[async_trait]
    impl crate::plugin::HostSecretSource for EchoSecrets {
        async fn resolve(
            &self,
            request: crate::plugin::SecretRequest,
        ) -> Result<
            BTreeMap<crate::plugin::SecretKey, crate::plugin::SecretValue>,
            crate::plugin::SecretSourceError,
        > {
            Ok(request
                .keys
                .into_iter()
                .map(|k| {
                    let value = crate::plugin::SecretValue::new(format!("secret-for:{k}"));
                    (k, value)
                })
                .collect())
        }
    }

    /// A kv plugin owning `url`, a secrets plugin, and a `cache` binding whose
    /// `url` comes from the secrets plugin.
    fn kv_with_plugin_secret() -> (
        Arc<MockPlugin>,
        HashMap<&'static str, Arc<dyn HostPlugin>>,
        crate::plugin::PluginBindings,
    ) {
        let kv = Arc::new(
            MockPlugin::new("kv", vec![], vec![kv_iface(None, &[])])
                .with_named_instance_support()
                .owning(&["url"]),
        );
        let secrets = Arc::new(
            MockPlugin::new("vault", vec![], vec![]).serving_secrets(Arc::new(EchoSecrets)),
        );
        let plugins = HashMap::from([
            (kv.id(), kv.clone() as Arc<dyn HostPlugin>),
            (secrets.id(), secrets as Arc<dyn HostPlugin>),
        ]);
        let bindings = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("kv")
                .with_binding("cache", Default::default())
                .with_binding_secrets(
                    "cache",
                    HashMap::from([(
                        "url".to_string(),
                        crate::plugin::PluginSecretRef {
                            source: "cache-db".into(),
                            plugin: "vault".into(),
                            key: "kv-url".into(),
                            grant: crate::plugin::WorkloadGrant::All,
                        },
                    )]),
                ),
        );
        (kv, plugins, bindings)
    }

    /// A plugin secret reaches the consuming plugin as resolved config.
    #[tokio::test]
    async fn test_a_plugin_secret_reaches_the_plugin_as_config() {
        let (kv, plugins, bindings) = kv_with_plugin_secret();
        let mut workload = workload_requesting(vec![kv_iface(Some("cache"), &[])]);
        workload.bind_plugins(&plugins, &bindings).await.unwrap();
        assert_eq!(kv.seen_config(Some("cache"))["url"], "secret-for:kv-url");
    }

    /// A plugin secret is operator config by the time the policy runs, so
    /// `deny` refuses a workload that sets the same key.
    #[tokio::test]
    async fn test_deny_refuses_a_workload_overriding_a_plugin_secret() {
        let (kv, plugins, bindings) = kv_with_plugin_secret();
        let mut workload =
            workload_requesting(vec![kv_iface(Some("cache"), &[("url", "redis://guest")])]);
        let err = match workload.bind_plugins(&plugins, &bindings).await {
            Ok(_) => panic!("binding should have been refused"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("`url`"), "got: {err}");
        assert_eq!(kv.get_call_count("on_workload_bind"), 0);
    }

    /// Under `deny`, a workload writing a host-owned key fails the deploy — and
    /// every plugin bound before it is unbound, the same as any other bind
    /// failure.
    #[tokio::test]
    async fn test_deny_refuses_a_workload_owned_key_and_rolls_back() {
        let logger = Arc::new(MockPlugin::new(
            "aaa-logger",
            vec![],
            vec![WitInterface::from("wasi:logging/logging")],
        ));
        let kv = Arc::new(
            MockPlugin::new("kv", vec![], vec![kv_iface(None, &[])])
                .with_named_instance_support()
                .owning(&["url"]),
        );
        let mut plugins = HashMap::new();
        plugins.insert(logger.id(), logger.clone() as Arc<dyn HostPlugin>);
        plugins.insert(kv.id(), kv.clone() as Arc<dyn HostPlugin>);

        let bindings = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("kv")
                .with_binding(
                    "cache",
                    [("bucket".to_string(), "cache".to_string())].into(),
                )
                .with_workload_config(crate::plugin::WorkloadConfigPolicy::Deny),
        );

        let mut workload = workload_requesting(vec![
            WitInterface::from("wasi:logging/logging"),
            kv_iface(Some("cache"), &[("url", "redis://guest:6379")]),
        ]);
        let err = match workload.bind_plugins(&plugins, &bindings).await {
            Ok(_) => panic!("binding should have been refused"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("`url`"), "got: {err}");

        // `aaa-logger` sorts first, so it bound before `kv` refused.
        assert_eq!(logger.get_call_count("on_workload_bind"), 1);
        let unbound = logger
            .get_call_records()
            .iter()
            .filter(|r| r.method == "on_workload_unbind")
            .count();
        assert_eq!(unbound, 1, "the already-bound plugin must be rolled back");
    }

    /// Under `deny`, a name the operator never declared is refused rather than
    /// silently taking the base config.
    #[tokio::test]
    async fn test_deny_refuses_an_undeclared_binding_name() {
        let plugin = Arc::new(
            MockPlugin::new("kv", vec![], vec![kv_iface(None, &[])]).with_named_instance_support(),
        );
        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let bindings = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("kv")
                .with_binding("cache", Default::default())
                .with_workload_config(crate::plugin::WorkloadConfigPolicy::Deny),
        );

        let mut workload = workload_requesting(vec![kv_iface(Some("sessions"), &[])]);
        let err = match workload.bind_plugins(&plugins, &bindings).await {
            Ok(_) => panic!("binding should have been refused"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("`sessions`"), "got: {err}");
        assert_eq!(plugin.get_call_count("on_workload_bind"), 0);
    }

    /// A named binding whose `name` matches a registered plugin id routes
    /// exclusively to that plugin — not to a different plugin that also
    /// serves the same raw interface, and without either plugin needing
    /// `supports_named_instances()`. This routing axis (e.g. a workload
    /// picking a specific `wasmcloud:secrets` backend by plugin id) is
    /// distinct from the `(implements ..)` multiplexer.
    #[tokio::test]
    async fn test_named_binding_routes_to_plugin_by_id() {
        let iface = WitInterface::from("wasi:blobstore/container");

        let default_plugin = Arc::new(MockPlugin::new(
            "blobstore-default",
            vec![],
            vec![iface.clone()],
        ));
        let custom_plugin = Arc::new(MockPlugin::new(
            "blobstore-custom",
            vec![],
            vec![iface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(
            default_plugin.id(),
            default_plugin.clone() as Arc<dyn HostPlugin>,
        );
        plugins.insert(
            custom_plugin.id(),
            custom_plugin.clone() as Arc<dyn HostPlugin>,
        );

        let mut named_iface = iface.clone();
        named_iface.name = Some("blobstore-custom".to_string());

        let components = vec![create_test_component("component1")];
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![named_iface],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(
            custom_plugin.get_call_count("on_workload_bind"),
            1,
            "the plugin registered under the requested name must be bound"
        );
        assert_eq!(
            default_plugin.get_call_count("on_workload_bind"),
            0,
            "a different plugin that also serves the raw interface must NOT be bound \
             when the binding names a specific plugin id"
        );
        assert_eq!(bound_plugins.len(), 1);
        assert_eq!(bound_plugins[0].0.id(), "blobstore-custom");
    }

    /// A named binding whose `name` does NOT match any registered plugin id
    /// falls through to the existing world-matching path unchanged (e.g. an
    /// `(implements ..)` multiplex label) — the id-routing check is
    /// additive, not a replacement.
    #[tokio::test]
    async fn test_named_binding_falls_through_when_name_is_not_a_plugin_id() {
        let iface = WitInterface::from("wasi:blobstore/container");
        let plugin = Arc::new(
            MockPlugin::new("blobstore-plugin", vec![], vec![iface.clone()])
                .with_named_instance_support(),
        );

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let mut named_iface = iface.clone();
        named_iface.name = Some("team-a".to_string());

        let components = vec![create_test_component("component1")];
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![named_iface],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(
            plugin.get_call_count("on_workload_bind"),
            1,
            "a name with no matching plugin id must still resolve via world-matching"
        );
        assert_eq!(bound_plugins.len(), 1);
    }

    /// Two plugins serve one namespace:package at different revisions, the way
    /// the sync and async `wasmcloud:messaging` multiplexers do. An entry that
    /// pins NO version world-matches both — a versionless entry is compatible
    /// with any version — so the one that refuses it via `claims` must leave it
    /// for the other rather than claiming it and binding nothing.
    ///
    /// Both are `(implements ..)`-capable, so the named/unnamed deferral does
    /// not separate them; `claims` is the only thing that does. The interface is
    /// blobstore rather than messaging only because it has to be one the
    /// `http_counter.wasm` fixture actually imports.
    #[tokio::test]
    async fn test_unclaimed_interface_falls_through_to_another_plugin() {
        let iface = WitInterface::from("wasi:blobstore/container");

        // Sorts FIRST, so it is offered every interface before the other plugin
        // — which is exactly the case that used to strand a versionless entry.
        let newer = Arc::new(
            MockPlugin::new("blobstore-a-newer", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .claiming_from("0.3.0"),
        );
        let older = Arc::new(
            MockPlugin::new("blobstore-b-older", vec![iface.clone()], vec![])
                .with_named_instance_support(),
        );

        let mut plugins = HashMap::new();
        plugins.insert(newer.id(), newer.clone() as Arc<dyn HostPlugin>);
        plugins.insert(older.id(), older.clone() as Arc<dyn HostPlugin>);

        let mut versionless = iface.clone();
        versionless.name = Some("team-a".to_string());

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![versionless],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(
            newer.get_call_count("on_workload_bind"),
            0,
            "a plugin that refuses an interface must not claim it"
        );
        assert_eq!(
            older.get_call_count("on_workload_item_bind"),
            1,
            "the refused interface must reach the plugin that will serve it"
        );
        assert_eq!(bound_plugins.len(), 1);
        assert_eq!(bound_plugins[0].0.id(), "blobstore-b-older");
    }

    /// The other half of the pair: an entry that DOES pin a claimed version goes
    /// to the claiming plugin, so refusing versionless entries has not simply
    /// disabled it. `0.2.0-draft` is the version the fixture imports; the
    /// refusing plugin here claims from below it.
    #[tokio::test]
    async fn test_claimed_interface_binds_the_claiming_plugin() {
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        let newer = Arc::new(
            MockPlugin::new("blobstore-a-newer", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .claiming_from("0.1.0"),
        );
        let older = Arc::new(
            MockPlugin::new("blobstore-b-older", vec![iface.clone()], vec![])
                .with_named_instance_support(),
        );

        let mut plugins = HashMap::new();
        plugins.insert(newer.id(), newer.clone() as Arc<dyn HostPlugin>);
        plugins.insert(older.id(), older.clone() as Arc<dyn HostPlugin>);

        let mut versioned = iface.clone();
        versioned.name = Some("team-a".to_string());

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![versioned],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(bound_plugins.len(), 1);
        assert_eq!(bound_plugins[0].0.id(), "blobstore-a-newer");
    }

    /// Helper mirroring what `bind_plugins` builds before it asks who provides
    /// what, so a test can call `providers_for` the way the deploy path does.
    fn worlds_of(
        plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    ) -> Vec<(&'static str, WitWorld)> {
        plugins.iter().map(|(id, p)| (*id, p.world())).collect()
    }

    /// Two plugins that both serve the same entry are a genuine tie: nothing in
    /// the world match, `claims`, or the named/unnamed deferrals separates them,
    /// so the binding loop takes whichever comes first in its plugin order, and
    /// a rename can change which one that is. Both have to come back as
    /// providers so the report can name the one that was passed over.
    #[test]
    fn two_plain_plugins_serving_one_interface_are_both_providers() {
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        let first = Arc::new(MockPlugin::new("blobstore-b", vec![iface.clone()], vec![]));
        let second = Arc::new(MockPlugin::new("blobstore-a", vec![iface.clone()], vec![]));

        let mut plugins = HashMap::new();
        plugins.insert(first.id(), first.clone() as Arc<dyn HostPlugin>);
        plugins.insert(second.id(), second.clone() as Arc<dyn HostPlugin>);

        let providers = providers_for(
            &plugins,
            &crate::plugin::PluginBindings::new(),
            &HashMap::new(),
            &worlds_of(&plugins),
            &iface,
        );

        assert_eq!(
            providers,
            vec!["blobstore-a", "blobstore-b"],
            "both plugins serve the entry, listed in id order"
        );
    }

    /// The report is a warning, not a refusal: a workload two plugins can both
    /// serve still deploys, bound to the lower plugin id. The operator is told
    /// which plugin was passed over and can uninstall it or give the
    /// component's import a label; the host keeps working meanwhile.
    #[tokio::test]
    async fn a_duplicated_interface_still_binds_the_first_plugin() {
        let (logs, _guard) = crate::captured_logs::capture(tracing::Level::WARN);
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        let first = Arc::new(MockPlugin::new("blobstore-b", vec![iface.clone()], vec![]));
        let second = Arc::new(MockPlugin::new("blobstore-a", vec![iface.clone()], vec![]));

        let mut plugins = HashMap::new();
        plugins.insert(first.id(), first.clone() as Arc<dyn HostPlugin>);
        plugins.insert(second.id(), second.clone() as Arc<dyn HostPlugin>);

        let component = create_test_component("component1");
        let component_id = component.id().to_string();
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![component],
            vec![iface],
        );

        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .expect("a duplicated interface is reported, not refused");

        let bound_ids: Vec<&str> = bound.iter().map(|(p, _)| p.id()).collect();
        assert_eq!(bound_ids, vec!["blobstore-a"], "the lower plugin id binds");
        let logged = logs.text();
        assert!(
            logged.contains("multiple plugins serve an interface"),
            "the duplicate is reported: {logged}"
        );
        assert!(
            logged.contains(r#"ignored=["blobstore-b"]"#),
            "the report names the plugin that was passed over: {logged}"
        );
        assert!(
            logged.contains(&format!(r#"components=["{component_id}"]"#)),
            "the report names the component that imports the entry: {logged}"
        );
    }

    /// Two components importing one duplicated entry get a single report,
    /// and it lists both of them.
    #[tokio::test]
    async fn a_duplicated_interface_is_reported_once_for_all_its_components() {
        let (logs, _guard) = crate::captured_logs::capture(tracing::Level::WARN);
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        let first = Arc::new(MockPlugin::new("blobstore-b", vec![iface.clone()], vec![]));
        let second = Arc::new(MockPlugin::new("blobstore-a", vec![iface.clone()], vec![]));

        let mut plugins = HashMap::new();
        plugins.insert(first.id(), first.clone() as Arc<dyn HostPlugin>);
        plugins.insert(second.id(), second.clone() as Arc<dyn HostPlugin>);

        let one = create_test_component("component1");
        let two = create_test_component("component2");
        let (one_id, two_id) = (one.id().to_string(), two.id().to_string());

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![one, two],
            vec![iface],
        );

        workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .expect("a duplicated interface is reported, not refused");

        let logged = logs.text();
        assert_eq!(
            logged
                .matches("multiple plugins serve an interface")
                .count(),
            1,
            "one report per entry, not one per component: {logged}"
        );
        assert!(
            logged.contains(&one_id) && logged.contains(&two_id),
            "the report lists every component that imports the entry: {logged}"
        );
    }

    /// An entry the spec declares but no component imports is bound once, by
    /// the first plugin that serves it, and a second plugin serving it is
    /// reported the same way.
    #[tokio::test]
    async fn a_duplicated_spec_only_entry_is_reported() {
        let (logs, _guard) = crate::captured_logs::capture(tracing::Level::WARN);
        let iface = WitInterface::from("test:probe/thing@0.1.0");

        let first = Arc::new(MockPlugin::new("probe-b", vec![iface.clone()], vec![]));
        let second = Arc::new(MockPlugin::new("probe-a", vec![iface.clone()], vec![]));

        let mut plugins = HashMap::new();
        plugins.insert(first.id(), first.clone() as Arc<dyn HostPlugin>);
        plugins.insert(second.id(), second.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![iface],
        );

        workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .expect("a duplicated spec-only entry is reported, not refused");

        let logged = logs.text();
        assert!(
            logged.contains(r#"ignored=["probe-b"]"#),
            "a spec-only entry is checked like an imported one: {logged}"
        );
    }

    /// A plugin that only calls an interface is not a second provider of it,
    /// so binding a workload beside it reports nothing.
    #[tokio::test]
    async fn a_server_beside_a_caller_is_not_reported() {
        let (logs, _guard) = crate::captured_logs::capture(tracing::Level::WARN);
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        // The server's id sorts first, so it is the plugin that binds.
        let server = Arc::new(MockPlugin::new(
            "blobstore-a-server",
            vec![iface.clone()],
            vec![],
        ));
        let caller = Arc::new(MockPlugin::new(
            "blobstore-b-caller",
            vec![],
            vec![iface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(server.id(), server.clone() as Arc<dyn HostPlugin>);
        plugins.insert(caller.id(), caller.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![iface],
        );

        workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .expect("the server binds the entry");

        let logged = logs.text();
        assert!(
            !logged.contains("multiple plugins serve an interface"),
            "a caller is not a duplicate provider: {logged}"
        );
    }

    /// A plugin that only calls an interface can still bind it when its id
    /// sorts first. The one plugin that serves the entry is then passed over,
    /// and that is reported.
    #[tokio::test]
    async fn a_server_passed_over_for_a_caller_is_reported() {
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");
        let caller = Arc::new(MockPlugin::new(
            "blobstore-a-caller",
            vec![],
            vec![iface.clone()],
        ));
        let server = Arc::new(MockPlugin::new(
            "blobstore-b-server",
            vec![iface.clone()],
            vec![],
        ));
        let plugins: PluginMap = plugin_map(&[&caller, &server]);

        let logged =
            bind_and_log(&plugins, &crate::plugin::PluginBindings::new(), vec![iface]).await;
        assert!(
            logged.contains(r#"selected="blobstore-a-caller""#)
                && logged.contains(r#"ignored=["blobstore-b-server"]"#),
            "the server the caller displaced is reported: {logged}"
        );
    }

    /// Operator bindings declaring each `(plugin, binding)` pair under that
    /// plugin's `host.plugins` entry.
    fn declaring(pairs: &[(&'static str, &str)]) -> crate::plugin::PluginBindings {
        pairs.iter().fold(
            crate::plugin::PluginBindings::new(),
            |bindings, (plugin, binding)| {
                bindings.with_plugin(
                    crate::plugin::PluginBindingSet::new(*plugin)
                        .with_binding(*binding, Default::default()),
                )
            },
        )
    }

    /// Binds a single-component workload on `entries` against `plugins` and
    /// `declared`, returning what it logged at warn and above.
    async fn bind_and_log(
        plugins: &PluginMap,
        declared: &crate::plugin::PluginBindings,
        entries: Vec<WitInterface>,
    ) -> String {
        let (logs, _guard) = crate::captured_logs::capture(tracing::Level::WARN);
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            entries,
        );
        workload
            .bind_plugins(plugins, declared)
            .await
            .expect("a duplicated entry is reported, not refused");
        logs.text()
    }

    /// Two plugins declaring the same label under `host.plugins` tie as surely
    /// as two plugins with no routing: the lower id binds it, and the other is
    /// reported rather than passed over without a word.
    #[tokio::test]
    async fn a_label_declared_under_two_plugins_is_reported() {
        let iface = WitInterface::from("wasi:blobstore/container");
        let first = Arc::new(MockPlugin::new("blobstore-a", vec![iface.clone()], vec![]));
        let second = Arc::new(MockPlugin::new("blobstore-b", vec![iface.clone()], vec![]));
        let plugins: PluginMap = plugin_map(&[&first, &second]);
        let declared = declaring(&[(first.id(), "cache"), (second.id(), "cache")]);
        let mut labeled = iface;
        labeled.name = Some("cache".to_string());

        let logged = bind_and_log(&plugins, &declared, vec![labeled]).await;
        assert!(
            logged.contains(r#"selected="blobstore-a""#)
                && logged.contains(r#"ignored=["blobstore-b"]"#),
            "the second plugin declaring the label is reported: {logged}"
        );
    }

    /// Declaring a label under one plugin settles a tie between two plugins
    /// that serve the entry, which is the fix the report offers, so it is not
    /// reported.
    #[tokio::test]
    async fn a_label_declared_under_one_plugin_is_not_reported() {
        let iface = WitInterface::from("wasi:blobstore/container");
        let first = Arc::new(MockPlugin::new("blobstore-a", vec![iface.clone()], vec![]));
        let second = Arc::new(MockPlugin::new("blobstore-b", vec![iface.clone()], vec![]));
        let plugins: PluginMap = plugin_map(&[&first, &second]);
        let declared = declaring(&[(second.id(), "cache")]);
        let mut labeled = iface;
        labeled.name = Some("cache".to_string());

        let logged = bind_and_log(&plugins, &declared, vec![labeled]).await;
        assert!(
            !logged.contains("multiple plugins serve an interface"),
            "the declaration routes the label, so nothing is ignored: {logged}"
        );
        assert_eq!(second.get_call_count("on_workload_bind"), 1);
        assert_eq!(first.get_call_count("on_workload_bind"), 0);
    }

    /// Two plugins both holding the default route for a plain import tie: the
    /// lower id takes it, and the other is reported.
    #[tokio::test]
    async fn two_default_routes_for_a_plain_import_are_reported() {
        let iface = WitInterface::from("wasi:blobstore/container");
        let first = Arc::new(
            MockPlugin::new("blobstore-mux-a", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .routing_declared_unnamed(),
        );
        let second = Arc::new(
            MockPlugin::new("blobstore-mux-b", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .routing_declared_unnamed(),
        );
        let plugins: PluginMap = plugin_map(&[&first, &second]);
        let unnamed = crate::plugin::bindings::UNNAMED_BINDING;
        let declared = declaring(&[(first.id(), unnamed), (second.id(), unnamed)]);

        let logged = bind_and_log(&plugins, &declared, vec![iface]).await;
        assert!(
            logged.contains(r#"selected="blobstore-mux-a""#)
                && logged.contains(r#"ignored=["blobstore-mux-b"]"#),
            "the second plugin routing the import is reported: {logged}"
        );
    }

    /// Reports come out sorted by entry, so one manifest logs the same lines
    /// in the same order on every start.
    #[tokio::test]
    async fn duplicate_reports_are_logged_in_entry_order() {
        let blobstore = WitInterface::from("wasi:blobstore/container@0.2.0-draft");
        let probe = WitInterface::from("test:probe/thing@0.1.0");
        let first = Arc::new(MockPlugin::new(
            "dup-a",
            vec![blobstore.clone(), probe.clone()],
            vec![],
        ));
        let second = Arc::new(MockPlugin::new(
            "dup-b",
            vec![blobstore.clone(), probe.clone()],
            vec![],
        ));
        let plugins: PluginMap = plugin_map(&[&first, &second]);

        for entries in [
            vec![blobstore.clone(), probe.clone()],
            vec![probe.clone(), blobstore.clone()],
        ] {
            let logged =
                bind_and_log(&plugins, &crate::plugin::PluginBindings::new(), entries).await;
            let at = |needle: &str| {
                logged
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle} is reported: {logged}"))
            };
            assert!(
                at("interface=test:probe") < at("interface=wasi:blobstore"),
                "entries are reported in sorted order: {logged}"
            );
        }
    }

    /// A multiplexer beside a plain plugin is not a tie: the multiplexer defers
    /// an unlabeled import to the plugin that serves it plainly, and the plain
    /// plugin has no way to tell one label from another. `wash host` registers
    /// exactly this pair, so reporting it would fire on every default host.
    #[test]
    fn a_multiplexer_beside_a_plain_plugin_leaves_one_provider() {
        let iface = keyvalue_interface(None);

        let plain = Arc::new(MockPlugin::new(
            "kv-standalone",
            vec![iface.clone()],
            vec![],
        ));
        let multiplexed = Arc::new(
            MockPlugin::new("kv-multiplexed", vec![iface.clone()], vec![])
                .with_named_instance_support(),
        );

        let mut plugins = HashMap::new();
        plugins.insert(plain.id(), plain.clone() as Arc<dyn HostPlugin>);
        plugins.insert(multiplexed.id(), multiplexed.clone() as Arc<dyn HostPlugin>);
        let worlds = worlds_of(&plugins);
        let bindings = crate::plugin::PluginBindings::new();

        assert_eq!(
            providers_for(&plugins, &bindings, &HashMap::new(), &worlds, &iface),
            vec!["kv-standalone"],
            "an unlabeled entry is the plain plugin's; the multiplexer defers it"
        );
        assert_eq!(
            providers_for(
                &plugins,
                &bindings,
                &HashMap::new(),
                &worlds,
                &keyvalue_interface(Some("cache"))
            ),
            vec!["kv-multiplexed"],
            "a labeled entry is the multiplexer's; the plain plugin cannot route labels"
        );
    }

    /// Two multiplexers at different revisions are not a tie either: a
    /// versionless entry matches both worlds, and `claims` is what separates
    /// them. `multiplexed_plugins()` registers the sync and async pair together.
    #[test]
    fn multiplexers_at_different_revisions_leave_one_provider() {
        let iface = WitInterface::from("wasi:blobstore/container");

        let older = Arc::new(
            MockPlugin::new("blobstore-a-older", vec![iface.clone()], vec![])
                .with_named_instance_support(),
        );
        let newer = Arc::new(
            MockPlugin::new("blobstore-b-newer", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .claiming_from("0.3.0"),
        );

        let mut plugins = HashMap::new();
        plugins.insert(older.id(), older.clone() as Arc<dyn HostPlugin>);
        plugins.insert(newer.id(), newer.clone() as Arc<dyn HostPlugin>);

        assert_eq!(
            providers_for(
                &plugins,
                &crate::plugin::PluginBindings::new(),
                &HashMap::new(),
                &worlds_of(&plugins),
                &iface,
            ),
            vec!["blobstore-a-older"],
            "the entry pins no version, so the plugin claiming only >= 0.3.0 refuses it"
        );
    }

    /// A plugin that only calls an interface on a workload has it in
    /// `exports`, so it is not a provider beside the plugin that serves it.
    #[test]
    fn a_plugin_that_only_calls_an_interface_is_not_a_provider() {
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        let server = Arc::new(MockPlugin::new(
            "blobstore-server",
            vec![iface.clone()],
            vec![],
        ));
        let caller = Arc::new(MockPlugin::new(
            "blobstore-caller",
            vec![],
            vec![iface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(server.id(), server.clone() as Arc<dyn HostPlugin>);
        plugins.insert(caller.id(), caller.clone() as Arc<dyn HostPlugin>);

        assert_eq!(
            providers_for(
                &plugins,
                &crate::plugin::PluginBindings::new(),
                &HashMap::new(),
                &worlds_of(&plugins),
                &iface,
            ),
            vec!["blobstore-server"],
            "the caller's export is a call it makes, not an interface it serves"
        );
    }

    /// An entry naming only a package covers every interface in it, so a
    /// plugin that calls one of them still does not provide the package.
    #[test]
    fn a_plugin_that_only_calls_into_a_package_is_not_a_provider() {
        let entry = WitInterface::from("wasi:blobstore");
        let container = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        let server = Arc::new(MockPlugin::new(
            "blobstore-server",
            vec![container.clone()],
            vec![],
        ));
        let caller = Arc::new(MockPlugin::new("blobstore-caller", vec![], vec![container]));

        let mut plugins = HashMap::new();
        plugins.insert(server.id(), server.clone() as Arc<dyn HostPlugin>);
        plugins.insert(caller.id(), caller.clone() as Arc<dyn HostPlugin>);

        assert_eq!(
            providers_for(
                &plugins,
                &crate::plugin::PluginBindings::new(),
                &HashMap::new(),
                &worlds_of(&plugins),
                &entry,
            ),
            vec!["blobstore-server"],
            "a package-wide entry is served from imports, not matched by an export"
        );
    }

    /// A messaging plugin serves `consumer` and calls `handler`, so it provides
    /// an entry naming both, and two such plugins are a tie.
    #[test]
    fn plugins_serving_part_of_an_entry_and_calling_the_rest_are_providers() {
        let entry = WitInterface::from("wasmcloud:messaging/consumer,handler@0.2.0");
        let consumer = WitInterface::from("wasmcloud:messaging/consumer,types@0.2.0");
        let handler = WitInterface::from("wasmcloud:messaging/handler@0.2.0");

        let nats = Arc::new(MockPlugin::new(
            "messaging-nats",
            vec![consumer.clone()],
            vec![handler.clone()],
        ));
        let in_memory = Arc::new(MockPlugin::new(
            "messaging-in-memory",
            vec![consumer],
            vec![handler],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(nats.id(), nats.clone() as Arc<dyn HostPlugin>);
        plugins.insert(in_memory.id(), in_memory.clone() as Arc<dyn HostPlugin>);

        assert_eq!(
            providers_for(
                &plugins,
                &crate::plugin::PluginBindings::new(),
                &HashMap::new(),
                &worlds_of(&plugins),
                &entry,
            ),
            vec!["messaging-in-memory", "messaging-nats"],
            "each serves `consumer` and calls `handler`, as both messaging plugins do"
        );
    }

    /// A plugin that serves labeled *and* plain imports off one backend keeps
    /// its plain imports when a single-backend native serves the same
    /// interface. A host component plugin is that shape: the operator deployed
    /// it to answer `wasi:keyvalue`, and declaring a binding on it says which
    /// labels it answers to — not that it has stopped answering the unlabeled
    /// import it was already serving.
    #[tokio::test]
    async fn test_a_dual_mode_plugin_keeps_its_plain_imports() {
        let iface = WitInterface::from("wasi:blobstore/container");

        // Sorts first, so ordering alone cannot be what decides this.
        let dual = Arc::new(
            MockPlugin::new("blobstore-a-component", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .serving_unnamed_too(),
        );
        let native = Arc::new(MockPlugin::new(
            "blobstore-b-native",
            vec![iface.clone()],
            vec![],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(dual.id(), dual.clone() as Arc<dyn HostPlugin>);
        plugins.insert(native.id(), native.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![iface],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(bound_plugins.len(), 1);
        assert_eq!(
            bound_plugins[0].0.id(),
            "blobstore-a-component",
            "a plugin serving both must not hand its unlabeled import to a native"
        );
    }

    /// A multiplexer defers a plain import to any plugin that serves plain
    /// imports itself — including one that also routes labels. Keying the
    /// deferral target on named-instance support alone would have the
    /// multiplexer keep the import the moment the other plugin grew a label.
    #[tokio::test]
    async fn test_a_multiplexer_defers_plain_imports_to_a_dual_mode_plugin() {
        let iface = WitInterface::from("wasi:blobstore/container");

        // Sorts first, so it is offered the import before the dual plugin.
        let mux = Arc::new(
            MockPlugin::new("aaa-multiplexed", vec![iface.clone()], vec![])
                .with_named_instance_support(),
        );
        let dual = Arc::new(
            MockPlugin::new("zzz-component", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .serving_unnamed_too(),
        );

        let mut plugins = HashMap::new();
        plugins.insert(mux.id(), mux.clone() as Arc<dyn HostPlugin>);
        plugins.insert(dual.id(), dual.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![iface],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(bound_plugins.len(), 1);
        assert_eq!(
            bound_plugins[0].0.id(),
            "zzz-component",
            "the multiplexer must hand a plain import to the plugin serving it plainly"
        );
    }

    /// The standalone/multiplexer pair as a host registers it: the standalone
    /// serves plain imports, and the multiplexer defers them unless the
    /// workload has a default route on it. Ids as wash-runtime's own, so the
    /// standalone sorts first.
    type PluginMap = HashMap<&'static str, Arc<dyn HostPlugin>>;

    fn standalone_and_multiplexer(
        iface: &WitInterface,
    ) -> (Arc<MockPlugin>, Arc<MockPlugin>, PluginMap) {
        let standalone = Arc::new(MockPlugin::new(
            "wasi-blobstore",
            vec![iface.clone()],
            vec![],
        ));
        let mux = Arc::new(
            MockPlugin::new("wasi-blobstore-multiplexed", vec![iface.clone()], vec![])
                .with_named_instance_support()
                .routing_declared_unnamed(),
        );
        let mut plugins = HashMap::new();
        plugins.insert(standalone.id(), standalone.clone() as Arc<dyn HostPlugin>);
        plugins.insert(mux.id(), mux.clone() as Arc<dyn HostPlugin>);
        (standalone, mux, plugins)
    }

    fn workload_with(entries: Vec<WitInterface>) -> UnresolvedWorkload {
        UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            entries,
        )
    }

    /// With no default route anywhere, a plain import binds the standalone
    /// exactly as before — even when the operator declared labels on the
    /// multiplexer, which say nothing about the unlabeled import.
    #[tokio::test]
    async fn test_a_plain_import_without_a_default_route_stays_standalone() {
        let iface = WitInterface::from("wasi:blobstore/container");
        let (standalone, mux, plugins) = standalone_and_multiplexer(&iface);

        for declared in [
            crate::plugin::PluginBindings::new(),
            crate::plugin::PluginBindings::new().with_plugin(
                crate::plugin::PluginBindingSet::new("wasi-blobstore-multiplexed")
                    .with_binding("tenant-a", Default::default()),
            ),
        ] {
            let mut workload = workload_with(vec![iface.clone()]);
            let bound = workload.bind_plugins(&plugins, &declared).await.unwrap();
            assert_eq!(bound.len(), 1);
            assert_eq!(bound[0].0.id(), "wasi-blobstore");
        }
        assert_eq!(mux.get_call_count("on_workload_bind"), 0);
        assert_eq!(standalone.get_call_count("on_workload_item_bind"), 2);
    }

    /// A declared unnamed binding is the plain import's route: it goes to the
    /// multiplexer even though the standalone sorts first and serves plain
    /// imports itself, and the standalone is not bound at all — the plain
    /// interface is linked once.
    #[tokio::test]
    async fn test_a_plain_import_follows_its_default_route() {
        let iface = WitInterface::from("wasi:blobstore/container");
        let (standalone, mux, plugins) = standalone_and_multiplexer(&iface);

        let declared = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("wasi-blobstore-multiplexed")
                .with_binding(crate::plugin::bindings::UNNAMED_BINDING, Default::default()),
        );
        let mut workload = workload_with(vec![iface.clone()]);
        let bound = workload.bind_plugins(&plugins, &declared).await.unwrap();

        assert_eq!(
            bound.iter().map(|(p, _)| p.id()).collect::<Vec<_>>(),
            vec!["wasi-blobstore-multiplexed"]
        );
        assert_eq!(mux.get_call_count("on_workload_item_bind"), 1);
        assert_eq!(
            standalone.get_call_count("on_workload_bind"),
            0,
            "a plain import with a default route must not also bind the standalone"
        );
    }

    /// Labels are routed as before beside a default route: a labeled entry
    /// and the plain one both land on the multiplexer, as one bind — and the
    /// declared unnamed binding does not close the list of labels.
    #[tokio::test]
    async fn test_a_default_route_leaves_labels_where_they_were() {
        let iface = WitInterface::from("wasi:blobstore/container");
        let (standalone, mux, plugins) = standalone_and_multiplexer(&iface);

        let mut labeled = iface.clone();
        labeled.name = Some("tenant-a".to_string());
        let declared = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("wasi-blobstore-multiplexed")
                // Only the default route: under the default `deny` the
                // undeclared label is still allowed, as with nothing declared.
                .with_binding(crate::plugin::bindings::UNNAMED_BINDING, Default::default()),
        );
        let mut workload = workload_with(vec![iface.clone(), labeled]);
        let bound = workload.bind_plugins(&plugins, &declared).await.unwrap();

        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].0.id(), "wasi-blobstore-multiplexed");
        assert_eq!(standalone.get_call_count("on_workload_bind"), 0);
        let mut seen: Vec<Option<String>> = mux
            .bound_interfaces
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.name.clone())
            .collect();
        seen.sort();
        seen.dedup();
        assert_eq!(seen, vec![None, Some("tenant-a".to_string())]);
    }

    /// The invariant, against the REAL sync blobstore multiplexer: it is never
    /// the default for a plain import. With no declared unnamed binding and no
    /// `backend` on the base or on the plain entry, the plain import binds the
    /// standalone — whatever else the operator declared. Naming a `backend` on
    /// either is what moves it.
    #[cfg(all(
        feature = "wasi-blobstore",
        feature = "wasm_component_model_implements"
    ))]
    #[tokio::test]
    async fn test_the_sync_multiplexer_is_never_the_default_for_a_plain_import() {
        use crate::plugin::wasi_blobstore::{InMemoryProvider, MultiplexedBlobstore};
        let config = |pairs: &[(&str, &str)]| -> crate::wit::Config {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };
        let set = || crate::plugin::PluginBindingSet::new("wasi-blobstore-multiplexed");
        let iface = WitInterface::from("wasi:blobstore/container");
        let mut with_backend = iface.clone();
        with_backend.config = config(&[("backend", "in-memory")]);
        let mut without_backend = iface.clone();
        without_backend.config = config(&[("some-key", "x")]);

        let cases = [
            (
                "nothing declared",
                iface.clone(),
                crate::plugin::PluginBindings::new(),
                false,
            ),
            (
                "a label with its own backend",
                iface.clone(),
                crate::plugin::PluginBindings::new().with_plugin(
                    set().with_binding("tenant-a", config(&[("backend", "in-memory")])),
                ),
                false,
            ),
            (
                "a base without a backend",
                iface.clone(),
                crate::plugin::PluginBindings::new()
                    .with_plugin(set().with_base(config(&[("root", "/srv/blobs")]))),
                false,
            ),
            (
                "a plain entry without a backend",
                without_backend,
                crate::plugin::PluginBindings::new(),
                false,
            ),
            (
                "a base naming a backend",
                iface.clone(),
                crate::plugin::PluginBindings::new()
                    .with_plugin(set().with_base(config(&[("backend", "in-memory")]))),
                true,
            ),
            (
                "a plain entry naming a backend",
                with_backend,
                crate::plugin::PluginBindings::new(),
                true,
            ),
        ];
        for (case, entry, declared, routed) in cases {
            let standalone = Arc::new(MockPlugin::new(
                "wasi-blobstore",
                vec![iface.clone()],
                vec![],
            ));
            let mux: Arc<dyn HostPlugin> =
                Arc::new(MultiplexedBlobstore::new().with_provider(Arc::new(InMemoryProvider)));
            let mut plugins: PluginMap = HashMap::new();
            plugins.insert(standalone.id(), standalone.clone() as Arc<dyn HostPlugin>);
            plugins.insert(mux.id(), mux);

            let mut workload = workload_with(vec![entry]);
            let bound = workload
                .bind_plugins(&plugins, &declared)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e:#}"));
            let ids: Vec<&str> = bound.iter().map(|(p, _)| p.id()).collect();
            let expected = if routed {
                "wasi-blobstore-multiplexed"
            } else {
                "wasi-blobstore"
            };
            assert_eq!(ids, vec![expected], "{case}");
        }
    }

    /// A package's plain entries route together. One entry naming a backend
    /// takes its siblings with it, so a plain `container` entry without one
    /// does not stay with the standalone and define the package's plain
    /// instances a second time.
    #[cfg(all(
        feature = "wasi-blobstore",
        feature = "wasm_component_model_implements"
    ))]
    #[tokio::test]
    async fn test_plain_entries_of_one_package_route_together() {
        use crate::plugin::wasi_blobstore::{InMemoryProvider, MultiplexedBlobstore};
        let mut with_backend = WitInterface::from("wasi:blobstore/blobstore");
        with_backend.config = [("backend".to_string(), "in-memory".to_string())]
            .into_iter()
            .collect();
        let sibling = WitInterface::from("wasi:blobstore/container");

        let standalone = Arc::new(MockPlugin::new(
            "wasi-blobstore",
            vec![WitInterface::from("wasi:blobstore/blobstore,container")],
            vec![],
        ));
        let mux: Arc<dyn HostPlugin> =
            Arc::new(MultiplexedBlobstore::new().with_provider(Arc::new(InMemoryProvider)));
        let mut plugins: PluginMap = HashMap::new();
        plugins.insert(standalone.id(), standalone.clone() as Arc<dyn HostPlugin>);
        plugins.insert(mux.id(), mux);

        // Either order in the manifest.
        for entries in [
            vec![with_backend.clone(), sibling.clone()],
            vec![sibling.clone(), with_backend.clone()],
        ] {
            let mut workload = workload_with(entries);
            let bound = workload
                .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
                .await
                .unwrap();
            let ids: Vec<&str> = bound.iter().map(|(p, _)| p.id()).collect();
            assert_eq!(ids, vec!["wasi-blobstore-multiplexed"]);
        }
    }

    #[tokio::test]
    async fn test_plain_default_routes_preserve_incompatible_versions() {
        let draft = WitInterface::from("wasi:blobstore/container@0.2.0-draft");
        let newer = WitInterface::from("wasi:blobstore/container@0.3.0");
        let mux = Arc::new(
            MockPlugin::new("draft-multiplexed", vec![draft.clone()], vec![])
                .with_named_instance_support()
                .routing_declared_unnamed(),
        );
        let standalone = Arc::new(MockPlugin::new(
            "newer-standalone",
            vec![newer.clone()],
            vec![],
        ));
        let plugins: PluginMap = plugin_map(&[&mux, &standalone]);
        let declared = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new(mux.id())
                .with_binding(crate::plugin::bindings::UNNAMED_BINDING, Default::default()),
        );

        for entries in [
            vec![draft.clone(), newer.clone()],
            vec![newer.clone(), draft.clone()],
        ] {
            let mut workload = workload_with(entries);
            let bound = workload.bind_plugins(&plugins, &declared).await.unwrap();
            assert_eq!(bound.len(), 2);
        }
        assert_eq!(mux.get_call_count("on_workload_bind"), 2);
        assert_eq!(standalone.get_call_count("on_workload_bind"), 2);
    }

    /// An `(implements ..)` label declared under a plugin's `host.plugins`
    /// entry routes to that plugin: ahead of id order, and whether or not the
    /// plugin reports named-instance support of its own. The declaration also
    /// lets it take a named entry beside the unnamed one.
    #[tokio::test]
    async fn test_a_declared_label_routes_to_the_declaring_plugin() {
        let iface = WitInterface::from("wasi:blobstore/container");

        // Sorts first and supports names, so without the declaration it would
        // claim the label.
        let mux = Arc::new(
            MockPlugin::new("aaa-multiplexed", vec![iface.clone()], vec![])
                .with_named_instance_support(),
        );
        let component = Arc::new(MockPlugin::new(
            "zzz-component",
            vec![iface.clone()],
            vec![],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(mux.id(), mux.clone() as Arc<dyn HostPlugin>);
        plugins.insert(component.id(), component.clone() as Arc<dyn HostPlugin>);

        let mut labeled = iface.clone();
        labeled.name = Some("tenant-a".to_string());
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![iface, labeled],
        );

        let declared = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("zzz-component")
                .with_binding("tenant-a", Default::default()),
        );
        let bound_plugins = workload.bind_plugins(&plugins, &declared).await.unwrap();

        assert_eq!(
            bound_plugins.len(),
            1,
            "both entries must land on the declaring plugin, got {:?}",
            bound_plugins
                .iter()
                .map(|(p, _)| p.id())
                .collect::<Vec<_>>()
        );
        assert_eq!(bound_plugins[0].0.id(), "zzz-component");
        assert_eq!(
            mux.get_call_count("on_workload_bind"),
            0,
            "a label the operator declared elsewhere is not the multiplexer's"
        );
    }

    /// Tests basic plugin binding with one plugin and one component.
    /// Verifies that `on_workload_bind` is called before `on_workload_item_bind`.
    #[tokio::test]
    async fn test_single_plugin_single_component() {
        // An interface the http_counter.wasm fixture actually imports. Declared
        // without a version so the test tracks the fixture across rebuilds; a
        // versionless interface matches any version (see WitInterface::same_package).
        let blobstore_interface = WitInterface::from("wasi:blobstore/container");

        let plugin = Arc::new(MockPlugin::new(
            "blobstore-plugin",
            vec![],
            vec![blobstore_interface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        // Create workload with single component
        let components = vec![create_test_component("component1")];

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![blobstore_interface.clone()],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        // Verify plugin was called once for workload binding
        assert_eq!(plugin.get_call_count("on_workload_bind"), 1);

        // Verify plugin was called once for component binding
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 1);

        // Verify bound_plugins contains our plugin with the component
        assert_eq!(bound_plugins.len(), 1);
        let (_bound_plugin, component_ids) = &bound_plugins[0];
        assert_eq!(component_ids.len(), 1);

        // Verify call order
        let records = plugin.get_call_records();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].method, "on_workload_bind");
        assert_eq!(records[1].method, "on_workload_item_bind");
        assert_eq!(records[1].component_id.as_ref().unwrap(), &component_ids[0]);
    }

    /// Tests complex binding scenarios with multiple plugins and components.
    /// Verifies that each plugin gets called once for workload binding.
    #[tokio::test]
    async fn test_multiple_plugins_multiple_components() {
        let http_interface = WitInterface::from("wasi:http/incoming-handler");
        let blobstore_interface = WitInterface::from("wasi:blobstore/blobstore");
        let keyvalue_interface = WitInterface::from("wasi:keyvalue/store");

        let http_plugin = Arc::new(MockPlugin::new(
            "http-plugin",
            vec![],
            vec![http_interface.clone()],
        ));

        let storage_plugin = Arc::new(MockPlugin::new(
            "storage-plugin",
            vec![],
            vec![blobstore_interface.clone(), keyvalue_interface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(http_plugin.id(), http_plugin.clone() as Arc<dyn HostPlugin>);
        plugins.insert(
            storage_plugin.id(),
            storage_plugin.clone() as Arc<dyn HostPlugin>,
        );

        // Create components
        let components = vec![
            create_test_component("component1"),
            create_test_component("component2"),
            create_test_component("component3"),
        ];

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![
                http_interface.clone(),
                blobstore_interface.clone(),
                keyvalue_interface.clone(),
            ],
        );

        // Note: Due to the way world() works on real components, we can't easily mock it
        // This test verifies the structure and call patterns are correct
        let _bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        // Each plugin that matches should be in the result
        for (plugin, _component_ids) in &_bound_plugins {
            // Each plugin gets called once for on_workload_bind
            if plugin.id() == "http-plugin" {
                assert_eq!(http_plugin.get_call_count("on_workload_bind"), 1);
            } else if plugin.id() == "storage-plugin" {
                assert_eq!(storage_plugin.get_call_count("on_workload_bind"), 1);
            }
        }
    }

    /// Tests that when multiple plugins provide the same interface,
    /// only one plugin gets bound to avoid duplicate interface handling.
    #[tokio::test]
    async fn test_no_duplicate_bindings() {
        let http_interface = WitInterface::from("wasi:http/incoming-handler");

        // Two plugins that both provide HTTP
        let plugin1 = Arc::new(MockPlugin::new(
            "http-plugin-1",
            vec![],
            vec![http_interface.clone()],
        ));

        let plugin2 = Arc::new(MockPlugin::new(
            "http-plugin-2",
            vec![],
            vec![http_interface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin1.id(), plugin1.clone() as Arc<dyn HostPlugin>);
        plugins.insert(plugin2.id(), plugin2.clone() as Arc<dyn HostPlugin>);

        let components = vec![create_test_component("component1")];

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![http_interface.clone()],
        );

        let _bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        // Only one plugin should be bound per interface
        // Due to HashMap iteration order being unstable, we can't predict which one
        let total_workload_binds =
            plugin1.get_call_count("on_workload_bind") + plugin2.get_call_count("on_workload_bind");

        // Important: Only one plugin should handle the interface
        assert!(
            total_workload_binds <= 1,
            "Only one plugin should bind for a given interface"
        );
    }

    /// Tests error handling when a workload requests interfaces that no plugin provides.
    /// The binding should fail gracefully with a descriptive error message.
    #[tokio::test]
    async fn test_missing_interface_fails() {
        let http_interface = WitInterface::from("wasi:http/incoming-handler");
        let blobstore_interface = WitInterface::from("wasi:blobstore/blobstore");

        // Plugin only provides HTTP
        let plugin = Arc::new(MockPlugin::new(
            "http-plugin",
            vec![],
            vec![http_interface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        // Create a component - it will declare what it actually imports
        let components = vec![create_test_component("component1")];

        // Workload requests both HTTP and Blobstore interfaces
        // But only HTTP is available via plugins
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![http_interface.clone(), blobstore_interface.clone()],
        );

        // The component imports wasi:blobstore but no plugin provides it, so
        // binding must fail. (The http interface is host-served and never
        // requires a plugin.)
        let err = match workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
        {
            Ok(_) => panic!("binding should fail for an unprovided interface"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("not available on this host"),
            "unexpected error: {err}"
        );
    }

    fn random_importer(version: &str) -> WorkloadComponent {
        component_from_wat(
            "random-importer",
            &format!(r#"(component (import "wasi:random/random@{version}" (instance)))"#),
        )
    }

    async fn bind_without_plugins(
        component: WorkloadComponent,
        host_interfaces: Vec<WitInterface>,
    ) -> anyhow::Result<Vec<(Arc<dyn HostPlugin + 'static>, Vec<String>)>> {
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![component],
            host_interfaces,
        );
        workload
            .bind_plugins(&HashMap::new(), &crate::plugin::PluginBindings::new())
            .await
    }

    /// The host links the WASI base itself, so an entry pinning any version
    /// compatible with the component's import needs no plugin.
    #[tokio::test]
    async fn a_wasi_builtin_pinned_at_a_compatible_version_needs_no_plugin() {
        for (imported, pinned) in [
            ("0.2.0", "wasi:random/random@0.2.2"),
            ("0.2.2", "wasi:random/random@0.2.2"),
            ("0.2.12", "wasi:random/random@0.2.2"),
            ("0.2.2", "wasi:random/random@0.2.0"),
            ("0.2.2", "wasi:random/random"),
            ("0.3.0", "wasi:random/random@0.3.0"),
            ("0.3.3", "wasi:random/random@0.3.3"),
        ] {
            let bound = bind_without_plugins(random_importer(imported), vec![pinned.into()])
                .await
                .unwrap_or_else(|e| panic!("import @{imported}, entry {pinned}: {e:#}"));
            assert!(bound.is_empty(), "import @{imported}, entry {pinned}");
        }
    }

    /// A version or label the host does not link still needs a plugin.
    #[tokio::test]
    async fn a_wasi_builtin_the_host_cannot_serve_still_needs_a_plugin() {
        let mut labelled = WitInterface::from("wasi:random/random@0.2.2");
        labelled.name = Some("custom".to_string());
        for (imported, entry) in [
            ("0.4.0", WitInterface::from("wasi:random/random@0.4.0")),
            ("0.4.0", WitInterface::from("wasi:random/random")),
            ("0.2.2", labelled),
        ] {
            let err = bind_without_plugins(random_importer(imported), vec![entry])
                .await
                .err()
                .unwrap_or_else(|| panic!("import @{imported} should not bind"));
            assert!(
                err.to_string().contains("not available on this host"),
                "unexpected error: {err}"
            );
        }
    }

    /// An unversioned entry is judged by the version the component imports, so
    /// a WASI base version the host does not link still reaches a plugin.
    #[tokio::test]
    async fn an_unversioned_wasi_entry_reaches_a_plugin_for_a_version_the_host_lacks() {
        let plugin = Arc::new(MockPlugin::new(
            "random-plugin",
            vec![WitInterface::from("wasi:random/random@0.4.0")],
            vec![],
        ));
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![random_importer("0.4.0")],
            vec![WitInterface::from("wasi:random/random")],
        );

        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(bound.len(), 1);
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 1);
    }

    /// A native plugin serves an entry pinned at any version compatible with
    /// both its own and the component's.
    #[tokio::test]
    async fn a_native_plugin_serves_a_compatible_pinned_version() {
        let plugin = Arc::new(MockPlugin::new(
            "kv-plugin",
            vec![WitInterface::from("acme:kv/store@0.2.0")],
            vec![],
        ));
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);
        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![component_from_wat(
                "kv-importer",
                r#"(component (import "acme:kv/store@0.2.1" (instance)))"#,
            )],
            vec![WitInterface::from("acme:kv/store@0.2.2")],
        );

        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(bound.len(), 1);
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 1);
    }

    /// A component exporting the unified WASI P3 `wasi:http/handler` interface
    /// must bind with no HTTP plugin present, exactly like a P2
    /// `incoming-handler` component: HTTP is served by the host, so the
    /// requested interface must not fall through to plugin matching.
    #[tokio::test]
    async fn test_p3_http_handler_served_by_host() {
        let engine = wasmtime::Engine::default();
        let wasm = wat::parse_str(
            r#"(component
                (component $empty)
                (instance $i (instantiate $empty))
                (export "wasi:http/handler@0.3.0" (instance $i))
            )"#,
        )
        .unwrap();
        let component = Component::new(&engine, &wasm).unwrap();
        let workload_component = WorkloadComponent::new(
            "workload-p3-http".to_string(),
            "test-workload-p3-http".to_string(),
            "test-namespace".to_string(),
            "test-component".to_string(),
            component,
            Linker::new(&engine),
            Vec::new(),
            LocalResources::default(),
            Arc::default(),
            InstancePolicy::Ephemeral,
        );

        let mut http_interface = WitInterface::from("wasi:http/handler");
        http_interface
            .config
            .insert("host".to_string(), "localhost".to_string());
        assert!(http_interface.is_incoming_http_handler());

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![workload_component],
            vec![http_interface],
        );

        let bound_plugins = workload
            .bind_plugins(&HashMap::new(), &crate::plugin::PluginBindings::new())
            .await
            .unwrap();
        assert!(
            bound_plugins.is_empty(),
            "host-served wasi:http/handler must not require a plugin"
        );
    }

    /// Tests that plugin callbacks are invoked in the correct order:
    /// `on_workload_bind` first, then `on_workload_item_bind` for each component.
    #[tokio::test]
    async fn test_plugin_callback_order() {
        let interface1 = WitInterface::from("test:interface/handler");

        let plugin = Arc::new(MockPlugin::new(
            "test-plugin",
            vec![],
            vec![interface1.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let components = vec![
            create_test_component("comp1"),
            create_test_component("comp2"),
        ];

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![interface1.clone()],
        );

        let _bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        // Verify callback order
        let records = plugin.get_call_records();

        // First call should always be on_workload_bind
        if !records.is_empty() {
            assert_eq!(
                records[0].method, "on_workload_bind",
                "on_workload_bind should be called before component bindings"
            );

            // All subsequent calls should be on_workload_item_bind
            for record in records.iter().skip(1) {
                assert_eq!(
                    record.method, "on_workload_item_bind",
                    "All calls after on_workload_bind should be on_workload_item_bind"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_world_includes_bidirectional() {
        let world = WitWorld {
            imports: HashSet::from([WitInterface::from("wasmcloud:messaging/handler")]),
            exports: HashSet::from([WitInterface::from("wasmcloud:messaging/consumer,types")]),
        };

        let interface1 = WitInterface::from("wasmcloud:messaging/handler");
        let interface2 = WitInterface::from("wasmcloud:messaging/consumer,types");
        let interface3 = WitInterface::from("wasmcloud:messaging/handler,consumer,types");
        let interface4 = WitInterface::from("wasmcloud:messaging/producer");

        assert!(world.includes_bidirectional(&interface1));
        assert!(world.includes_bidirectional(&interface2));
        assert!(world.includes_bidirectional(&interface3));
        assert!(!world.includes_bidirectional(&interface4));
        // Show the difference between includes and includes_bidirectional
        assert!(!world.includes(&interface3));
    }

    /// Tests topological sort with a chain dependency: A -> B -> C
    /// Expected order: C, B, A (or any valid topological order)
    #[test]
    fn build_export_map_registers_unique_exports() {
        let exports = vec![
            (
                ComponentExporter {
                    name: Arc::from("comp-a"),
                    id: Arc::from("comp-a"),
                },
                vec!["wasi:http/incoming-handler".to_string()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("comp-b"),
                    id: Arc::from("comp-b"),
                },
                vec!["custom:pkg/iface".to_string()],
            ),
        ];
        let ExportMaps {
            unambiguous: map,
            ambiguous,
            ..
        } = build_export_map(&exports);
        assert_eq!(
            map.get("custom:pkg/iface").map(|c| c.as_ref()),
            Some("comp-b")
        );
        assert!(ambiguous.is_empty());
    }

    #[test]
    fn build_export_map_marks_duplicate_exports_ambiguous() {
        // Two workers exporting the same handler interface: ambiguous, and
        // dropped from the resolvable map (only an importer would error).
        let exports = vec![
            (
                ComponentExporter {
                    name: Arc::from("task-leet"),
                    id: Arc::from("task-leet"),
                },
                vec!["wasmcloud:messaging/handler@0.2.0".to_string()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("task-reverse"),
                    id: Arc::from("task-reverse"),
                },
                vec!["wasmcloud:messaging/handler@0.2.0".to_string()],
            ),
        ];
        let ExportMaps {
            unambiguous: map,
            ambiguous,
            ..
        } = build_export_map(&exports);
        assert!(!map.contains_key("wasmcloud:messaging/handler@0.2.0"));
        assert!(ambiguous.contains("wasmcloud:messaging/handler@0.2.0"));
    }

    #[test]
    fn build_export_map_three_exporters_stay_ambiguous() {
        // A third exporter must not accidentally re-register the interface.
        let iface = "wasmcloud:messaging/handler@0.2.0".to_string();
        let exports = vec![
            (
                ComponentExporter {
                    name: Arc::from("a"),
                    id: Arc::from("a"),
                },
                vec![iface.clone()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("b"),
                    id: Arc::from("b"),
                },
                vec![iface.clone()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("c"),
                    id: Arc::from("c"),
                },
                vec![iface.clone()],
            ),
        ];
        let ExportMaps {
            unambiguous: map,
            ambiguous,
            ..
        } = build_export_map(&exports);
        assert!(!map.contains_key(&iface));
        assert!(ambiguous.contains(&iface));
    }

    #[test]
    fn exporters_keeps_every_candidate_an_ambiguous_interface_dropped() {
        // `unambiguous` collapses to nothing once two components export the
        // same interface — which is precisely when a label needs the
        // candidates. They have to survive that collapse.
        let iface = "example:feeds/reader@0.1.0".to_string();
        let exports = vec![
            (
                ComponentExporter {
                    name: Arc::from("feed-a"),
                    id: Arc::from("id-1"),
                },
                vec![iface.clone()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("feed-b"),
                    id: Arc::from("id-2"),
                },
                vec![iface.clone()],
            ),
        ];
        let ExportMaps {
            unambiguous: map,
            ambiguous,
            exporters,
        } = build_export_map(&exports);
        assert!(
            !map.contains_key(&iface),
            "ambiguous, so not directly resolvable"
        );
        assert!(ambiguous.contains(&iface));
        let names: Vec<&str> = exporters[&iface].iter().map(|e| e.name.as_ref()).collect();
        assert_eq!(names, vec!["feed-a", "feed-b"]);
        // The ids are the runtime's UUIDs, not the manifest names. Matching a
        // label against an id is what made the first version of this inert.
        let ids: Vec<&str> = exporters[&iface].iter().map(|e| e.id.as_ref()).collect();
        assert_eq!(ids, vec!["id-1", "id-2"]);
    }

    #[test]
    fn resolve_import_unwraps_the_implements_annotation() {
        // A plain import names its interface. A labelled one names the LABEL and
        // carries the interface in `implements`; reading the name alone is what
        // made a labelled import miss the export map entirely.
        assert_eq!(
            resolve_import("example:feeds/reader@0.1.0", None),
            ("example:feeds/reader@0.1.0", None)
        );
        assert_eq!(
            resolve_import("feed-a", Some("example:feeds/reader@0.1.0")),
            ("example:feeds/reader@0.1.0", Some("feed-a"))
        );
    }

    #[test]
    fn a_label_routes_to_the_component_it_names() {
        let iface = "example:feeds/reader@0.1.0".to_string();
        let exports = vec![
            (
                ComponentExporter {
                    name: Arc::from("feed-a"),
                    id: Arc::from("id-1"),
                },
                vec![iface.clone()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("feed-b"),
                    id: Arc::from("id-2"),
                },
                vec![iface.clone()],
            ),
        ];
        let ExportMaps { exporters, .. } = build_export_map(&exports);

        // Label in is the MANIFEST name; what comes back is the runtime id the
        // component map is keyed by.
        assert_eq!(
            labelled_exporter(&exporters, &iface, "feed-a")
                .unwrap()
                .map(|(id, export)| (id.as_ref(), export)),
            Some(("id-1", iface.as_str()))
        );
        assert_eq!(
            labelled_exporter(&exporters, &iface, "feed-b")
                .unwrap()
                .map(|(id, export)| (id.as_ref(), export)),
            Some(("id-2", iface.as_str()))
        );
        // A label matching a runtime id must NOT resolve: ids are UUIDs a user
        // never sees and never writes in a manifest.
        assert!(
            labelled_exporter(&exporters, &iface, "id-1")
                .unwrap()
                .is_none()
        );
        // A label naming no component in the workload resolves to nothing, so
        // the caller falls through to the existing paths rather than guessing.
        assert!(
            labelled_exporter(&exporters, &iface, "feed-c")
                .unwrap()
                .is_none()
        );
        // A component that exists but does not export this interface is not a
        // candidate for it.
        let other = "wasi:keyvalue/store@0.2.0".to_string();
        assert!(
            labelled_exporter(&exporters, &other, "feed-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_label_resolves_a_compatible_export_version() {
        let imported = "example:feeds/reader@0.1.0";
        let exported = "example:feeds/reader@0.1.1";
        let exports = build_export_map(&[(
            ComponentExporter {
                name: Arc::from("feed-a"),
                id: Arc::from("id-1"),
            },
            vec![exported.to_string()],
        )]);

        assert_eq!(
            labelled_exporter(&exports.exporters, imported, "feed-a")
                .unwrap()
                .map(|(id, export)| (id.as_ref(), export)),
            Some(("id-1", exported))
        );
        assert!(
            labelled_exporter(&exports.exporters, "example:feeds/reader@0.2.0", "feed-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_exact_version_takes_precedence_over_compatible_exports() {
        let imported = "example:feeds/reader@0.1.0";
        let exports = build_export_map(&[
            (
                ComponentExporter {
                    name: Arc::from("feed-a"),
                    id: Arc::from("compatible"),
                },
                vec!["example:feeds/reader@0.1.1".to_string()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("feed-a"),
                    id: Arc::from("exact"),
                },
                vec![imported.to_string()],
            ),
        ]);

        assert_eq!(
            labelled_exporter(&exports.exporters, imported, "feed-a")
                .unwrap()
                .map(|(id, export)| (id.as_ref(), export)),
            Some(("exact", imported))
        );
    }

    #[test]
    fn a_duplicated_component_name_is_refused_rather_than_guessed() {
        // Two components sharing a manifest name, both exporting the interface:
        // the label names both. Picking one silently mis-routes half the calls,
        // and the winner would be whichever UUID sorted first.
        let iface = "example:feeds/reader@0.1.0".to_string();
        let exports = vec![
            (
                ComponentExporter {
                    name: Arc::from("feed-a"),
                    id: Arc::from("id-1"),
                },
                vec![iface.clone()],
            ),
            (
                ComponentExporter {
                    name: Arc::from("feed-a"),
                    id: Arc::from("id-2"),
                },
                vec![iface.clone()],
            ),
        ];
        let ExportMaps { exporters, .. } = build_export_map(&exports);
        let err = labelled_exporter(&exporters, &iface, "feed-a")
            .expect_err("a duplicated name must not resolve");
        assert!(err.to_string().contains("ambiguous"), "{err}");
        // A name that is still unique resolves normally.
        assert!(
            labelled_exporter(&exporters, &iface, "feed-b")
                .expect("unambiguous")
                .is_none()
        );
    }

    #[test]
    fn expand_link_closure_adds_nested_links_only() {
        let a: Arc<str> = Arc::from("component-a");
        let b: Arc<str> = Arc::from("component-b");
        let c: Arc<str> = Arc::from("component-c");
        let unrelated: Arc<str> = Arc::from("unrelated");

        let direct_links = HashSet::from([a.clone()]);
        let resolved_links = HashMap::from([
            (a.clone(), HashSet::from([b.clone(), c.clone()])),
            (unrelated.clone(), HashSet::from([Arc::from("ignored")])),
        ]);

        let closure = expand_link_closure(&direct_links, &resolved_links);

        assert_eq!(closure.len(), 3);
        assert!(closure.contains(&a));
        assert!(closure.contains(&b));
        assert!(closure.contains(&c));
        assert!(!closure.contains(&unrelated));
    }

    #[test]
    fn test_topological_sort_chain() {
        let a: Arc<str> = Arc::from("component-a");
        let b: Arc<str> = Arc::from("component-b");
        let c: Arc<str> = Arc::from("component-c");

        // A depends on B, B depends on C
        let mut dependencies: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();
        dependencies.insert(a.clone(), HashSet::from([b.clone()]));
        dependencies.insert(b.clone(), HashSet::from([c.clone()]));
        dependencies.insert(c.clone(), HashSet::new());

        let result = topological_sort_components(&dependencies).unwrap();

        // C should come before B, and B should come before A
        let c_pos = result.iter().position(|x| x == &c).unwrap();
        let b_pos = result.iter().position(|x| x == &b).unwrap();
        let a_pos = result.iter().position(|x| x == &a).unwrap();

        assert!(
            c_pos < b_pos,
            "C should be processed before B: C at {c_pos}, B at {b_pos}"
        );
        assert!(
            b_pos < a_pos,
            "B should be processed before A: B at {b_pos}, A at {a_pos}"
        );
    }

    /// Tests topological sort with no dependencies
    #[test]
    fn test_topological_sort_no_dependencies() {
        let a: Arc<str> = Arc::from("component-a");
        let b: Arc<str> = Arc::from("component-b");
        let c: Arc<str> = Arc::from("component-c");

        let mut dependencies: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();
        dependencies.insert(a.clone(), HashSet::new());
        dependencies.insert(b.clone(), HashSet::new());
        dependencies.insert(c.clone(), HashSet::new());

        let result = topological_sort_components(&dependencies).unwrap();

        // All components should be present
        assert_eq!(result.len(), 3);
        assert!(result.contains(&a));
        assert!(result.contains(&b));
        assert!(result.contains(&c));
    }

    /// Tests topological sort with diamond dependency: A -> B, A -> C, B -> D, C -> D
    #[test]
    fn test_topological_sort_diamond() {
        let a: Arc<str> = Arc::from("component-a");
        let b: Arc<str> = Arc::from("component-b");
        let c: Arc<str> = Arc::from("component-c");
        let d: Arc<str> = Arc::from("component-d");

        // A depends on B and C, both B and C depend on D
        let mut dependencies: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();
        dependencies.insert(a.clone(), HashSet::from([b.clone(), c.clone()]));
        dependencies.insert(b.clone(), HashSet::from([d.clone()]));
        dependencies.insert(c.clone(), HashSet::from([d.clone()]));
        dependencies.insert(d.clone(), HashSet::new());

        let result = topological_sort_components(&dependencies).unwrap();

        let a_pos = result.iter().position(|x| x == &a).unwrap();
        let b_pos = result.iter().position(|x| x == &b).unwrap();
        let c_pos = result.iter().position(|x| x == &c).unwrap();
        let d_pos = result.iter().position(|x| x == &d).unwrap();

        // D should come before B and C
        assert!(d_pos < b_pos, "D should be processed before B");
        assert!(d_pos < c_pos, "D should be processed before C");
        // B and C should come before A
        assert!(b_pos < a_pos, "B should be processed before A");
        assert!(c_pos < a_pos, "C should be processed before A");
    }

    /// Tests topological sort with circular dependency detection
    #[test]
    fn test_topological_sort_circular_dependency() {
        let a: Arc<str> = Arc::from("component-a");
        let b: Arc<str> = Arc::from("component-b");
        let c: Arc<str> = Arc::from("component-c");

        // Circular: A -> B -> C -> A
        let mut dependencies: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();
        dependencies.insert(a.clone(), HashSet::from([b.clone()]));
        dependencies.insert(b.clone(), HashSet::from([c.clone()]));
        dependencies.insert(c.clone(), HashSet::from([a.clone()]));

        let result = topological_sort_components(&dependencies);
        assert!(
            result.is_err(),
            "Should detect circular dependency: {result:?}"
        );
    }

    /// A component exporting the handler half of a `consumer,handler` entry
    /// binds the messaging plugin, so its handler is subscribed. That entry is
    /// how a workload which both publishes and handles is written, often with
    /// the two halves in different components.
    #[tokio::test]
    async fn a_component_exporting_half_an_entry_binds_the_plugin() {
        let messaging_handler = WitInterface::from("wasmcloud:messaging/handler@0.2.0");

        let messaging_consumer = WitInterface::from("wasmcloud:messaging/consumer,types@0.2.0");

        let logging = WitInterface::from("wasi:logging/logging@0.1.0-draft");

        let messaging_plugin = Arc::new(MockPlugin::new(
            "messaging-plugin",
            vec![messaging_consumer],
            vec![messaging_handler],
        ));

        let logging_plugin = Arc::new(MockPlugin::new(
            "logging-plugin",
            vec![logging.clone()],
            vec![],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(
            logging_plugin.id(),
            logging_plugin.clone() as Arc<dyn HostPlugin>,
        );
        plugins.insert(
            messaging_plugin.id(),
            messaging_plugin.clone() as Arc<dyn HostPlugin>,
        );

        // Create workload with single component
        let components = vec![create_test_messaging_component("component")];

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![
                WitInterface::from("wasmcloud:messaging/consumer,handler@0.2.0"),
                logging,
            ],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        // The component imports `wasi:logging`, so the logging plugin binds it.
        assert_eq!(logging_plugin.get_call_count("on_workload_bind"), 1);
        assert_eq!(logging_plugin.get_call_count("on_workload_item_bind"), 1);

        // It exports `wasmcloud:messaging/handler`, one of the two interfaces
        // the messaging entry names, so the messaging plugin binds it too —
        // without that bind nothing subscribes and the handler never runs.
        assert_eq!(messaging_plugin.get_call_count("on_workload_bind"), 1);
        assert_eq!(messaging_plugin.get_call_count("on_workload_item_bind"), 1);

        assert_eq!(bound_plugins.len(), 2);
    }

    #[tokio::test]
    async fn test_single_plugin_single_service() {
        let logging_interface = WitInterface::from("wasi:logging/logging@0.1.0-draft");

        let plugin = Arc::new(MockPlugin::new(
            "logging-plugin",
            vec![logging_interface.clone()],
            vec![],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        // Create workload with single component
        let service = create_test_service_component("service");

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            Some(service),
            vec![],
            vec![logging_interface.clone()],
        );

        let bound_plugins = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        // Verify plugin was called once for workload binding
        assert_eq!(plugin.get_call_count("on_workload_bind"), 1);

        // Verify plugin was called once for service binding
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 1);

        // Verify bound_plugins contains our plugin with the component
        assert_eq!(bound_plugins.len(), 1);
        let (_bound_plugin, component_ids) = &bound_plugins[0];
        assert_eq!(component_ids.len(), 1);
    }

    fn keyvalue_interface(name: Option<&str>) -> WitInterface {
        WitInterface {
            namespace: "wasi".to_string(),
            package: "keyvalue".to_string(),
            interfaces: ["store".to_string()].into_iter().collect(),
            version: Some(semver::Version::parse("0.2.0-draft").unwrap()),
            name: name.map(String::from),
            ..Default::default()
        }
    }

    /// Two named `wasi:keyvalue` entries, plugin doesn't support naming -> error
    #[tokio::test]
    async fn test_named_interfaces_fail_without_plugin_support() {
        let plugin = Arc::new(MockPlugin::new(
            "keyvalue-plugin",
            vec![],
            vec![keyvalue_interface(None)],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![
                keyvalue_interface(Some("cache")),
                keyvalue_interface(Some("sessions")),
            ],
        );

        let result = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await;
        match result {
            Ok(_) => panic!("Expected error for unsupported named instances"),
            Err(e) => {
                let err_msg = format!("{e}");
                assert!(
                    err_msg.contains("does not support named instances"),
                    "Expected 'does not support named instances' error, got: {err_msg}"
                );
            }
        }
    }

    /// A named entry beside an unnamed one is two bindings for one package, so
    /// a plugin serving a single instance has nowhere to route the second.
    #[tokio::test]
    async fn test_a_named_entry_beside_an_unnamed_one_is_refused() {
        let plugin = Arc::new(MockPlugin::new(
            "keyvalue-plugin",
            vec![],
            vec![keyvalue_interface(None)],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![keyvalue_interface(None), keyvalue_interface(Some("cache"))],
        );

        let err = match workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
        {
            Ok(_) => panic!("two bindings cannot share one instance"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains("does not support named instances") && err.contains("cache"),
            "the refusal must name the binding that has nowhere to go, got: {err}"
        );
    }

    /// Declaring the unnamed binding is declaring the plain-import default, not
    /// a name the plugin routes, so it does not license a second binding on a
    /// plugin that serves a single instance.
    #[tokio::test]
    async fn test_a_declared_unnamed_binding_does_not_license_named_entries() {
        let plugin = Arc::new(MockPlugin::new(
            "keyvalue-plugin",
            vec![],
            vec![keyvalue_interface(None)],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);
        let declared = crate::plugin::PluginBindings::new().with_plugin(
            crate::plugin::PluginBindingSet::new("keyvalue-plugin")
                .with_binding(crate::plugin::bindings::UNNAMED_BINDING, Default::default()),
        );

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![keyvalue_interface(None), keyvalue_interface(Some("cache"))],
        );

        let err = match workload.bind_plugins(&plugins, &declared).await {
            Ok(_) => panic!("the unnamed binding is not a name this plugin routes"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains("does not support named instances") && err.contains("cache"),
            "got: {err}"
        );
    }

    /// Plugins bind in id order, so a refusal partway through leaves earlier
    /// ones holding state — a connection, a subscription — for a workload that
    /// never deploys.
    #[tokio::test]
    async fn test_a_refused_binding_rolls_back_the_plugins_already_bound() {
        let earlier = Arc::new(RollbackPlugin::new(None));
        let later = Arc::new(MockPlugin::new(
            "zz-keyvalue-plugin",
            vec![],
            vec![keyvalue_interface(None)],
        ));
        let mut plugins = earlier.registered();
        plugins.insert(later.id(), later.clone() as Arc<dyn HostPlugin>);

        let importer = component_from_wat(
            "importer",
            &format!(
                r#"(component
                     (import "{MARKER}" (instance))
                     (import "wasi:keyvalue/store@0.2.0-draft" (instance)))"#
            ),
        );
        let mut workload = UnresolvedWorkload::new(
            "rollback",
            "rollback",
            "test-namespace",
            None,
            vec![importer],
            vec![
                WitInterface::from(MARKER),
                keyvalue_interface(None),
                keyvalue_interface(Some("cache")),
            ],
        );

        assert!(
            workload
                .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
                .await
                .is_err(),
            "two bindings cannot share one instance"
        );
        assert_eq!(
            earlier.unbind_count(),
            1,
            "the plugin bound before the refusal must be unbound"
        );
    }

    #[tokio::test]
    async fn an_undeclared_label_does_not_disable_routing_for_another_package() {
        use crate::plugin::{PluginBindingSet, PluginBindings, WorkloadConfigPolicy};

        let other = WitInterface::from("acme:other/service");
        let plugin = Arc::new(
            MockPlugin::new(
                "keyvalue-plugin",
                vec![],
                vec![keyvalue_interface(None), other.clone()],
            )
            .owning(&["prefix"]),
        );
        let plugins = HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);
        let declared = PluginBindings::new().with_plugin(
            PluginBindingSet::new(plugin.id())
                .with_binding("", [("prefix", "tenant-a:")].into_iter().collect())
                .with_binding("cache", Default::default())
                .with_workload_config(WorkloadConfigPolicy::Warn),
        );
        let importer = component_from_wat(
            "importer",
            r#"(component (import "wasi:keyvalue/store@0.2.0-draft" (instance)))"#,
        );
        let mut workload = UnresolvedWorkload::new(
            "test-workload",
            "test-workload",
            "test",
            None,
            vec![importer],
            vec![
                keyvalue_interface(None),
                keyvalue_interface(Some("cache")),
                WitInterface {
                    name: Some("other".into()),
                    ..other
                },
            ],
        );
        workload
            .bind_plugins(&plugins, &declared)
            .await
            .expect("a lone label in another package needs no routing");
        assert_eq!(plugin.get_call_count("on_workload_bind"), 1);
    }

    #[tokio::test]
    async fn restricted_unnamed_binding_cannot_share_one_backend_with_an_undeclared_label() {
        use crate::plugin::{PluginBindingSet, PluginBindings, WorkloadConfigPolicy};

        for named_declaration in [false, true] {
            for policy in [WorkloadConfigPolicy::Deny, WorkloadConfigPolicy::Warn] {
                let plugin = Arc::new(
                    MockPlugin::new("keyvalue-plugin", vec![], vec![keyvalue_interface(None)])
                        .owning(&["prefix"]),
                );
                let plugins = HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);
                let mut set = PluginBindingSet::new(plugin.id())
                    .with_binding("", [("prefix", "tenant-a:")].into_iter().collect())
                    .with_workload_config(policy);
                if named_declaration {
                    set = set.with_binding("declared", Default::default());
                }
                let importer = component_from_wat(
                    "importer",
                    r#"(component (import "wasi:keyvalue/store@0.2.0-draft" (instance)))"#,
                );
                let mut workload = UnresolvedWorkload::new(
                    "test-workload",
                    "test-workload",
                    "test",
                    None,
                    vec![importer],
                    vec![keyvalue_interface(None), keyvalue_interface(Some("x"))],
                );
                let err = workload
                    .bind_plugins(&plugins, &PluginBindings::new().with_plugin(set))
                    .await
                    .err()
                    .expect("an undeclared label cannot share a restricted backend");
                let message = format!("{err:#}");
                let expected = if policy == WorkloadConfigPolicy::Deny {
                    "carries restrictions"
                } else {
                    "does not support named instances"
                };
                assert!(message.contains(expected), "got: {message}");
                assert_eq!(plugin.get_call_count("on_workload_bind"), 0);
            }
        }
    }

    /// A lone name is one binding: it selects the operator's declaration for
    /// this plugin and is delivered to it, which a single instance can serve.
    #[tokio::test]
    async fn test_a_lone_named_entry_binds_a_single_instance_plugin() {
        let plugin = Arc::new(MockPlugin::new(
            "keyvalue-plugin",
            vec![],
            vec![keyvalue_interface(None)],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![keyvalue_interface(Some("cache"))],
        );

        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .expect("one binding needs no routing");
        assert_eq!(bound.len(), 1);
    }

    /// Same setup but plugin returns `supports_named_instances() == true` -> succeeds
    #[tokio::test]
    async fn test_named_interfaces_succeed_with_plugin_support() {
        let plugin = Arc::new(
            MockPlugin::new("keyvalue-plugin", vec![], vec![keyvalue_interface(None)])
                .with_named_instance_support(),
        );

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![
                keyvalue_interface(Some("cache")),
                keyvalue_interface(Some("sessions")),
            ],
        );

        let result = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await;
        if let Err(e) = result {
            panic!("Expected success but got error: {e}");
        }
    }

    /// Only one named entry -> no multiplexing needed, passes even without plugin support
    #[tokio::test]
    async fn test_single_named_interface_no_validation() {
        let plugin = Arc::new(MockPlugin::new(
            "keyvalue-plugin",
            vec![],
            vec![keyvalue_interface(None)],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![keyvalue_interface(Some("cache"))],
        );

        let result = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await;
        if let Err(e) = result {
            panic!("Single named entry should not require named instance support: {e}");
        }
    }

    /// Coexistence: a regular (standalone) plugin and a named-capable
    /// (multiplexed) plugin both matching the same package bind together, with
    /// the unnamed interface routed to the regular plugin and the `(implements
    /// ..)` named interfaces routed to the named-capable one. Without the
    /// name-aware dispatch this errors (the regular plugin would claim the two
    /// named entries it cannot serve).
    #[tokio::test]
    async fn test_named_and_regular_plugins_coexist() {
        let regular = Arc::new(MockPlugin::new(
            "kv-standalone",
            vec![],
            vec![keyvalue_interface(None)],
        ));
        let multiplexed = Arc::new(
            MockPlugin::new("kv-multiplexed", vec![], vec![keyvalue_interface(None)])
                .with_named_instance_support(),
        );

        let mut plugins = HashMap::new();
        plugins.insert(regular.id(), regular.clone() as Arc<dyn HostPlugin>);
        plugins.insert(multiplexed.id(), multiplexed.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![
                keyvalue_interface(None),
                keyvalue_interface(Some("cache")),
                keyvalue_interface(Some("sessions")),
            ],
        );

        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .expect("standalone + multiplexed plugins should bind together");
        let bound_ids: std::collections::HashSet<&str> =
            bound.iter().map(|(p, _)| p.id()).collect();
        assert!(
            bound_ids.contains("kv-standalone"),
            "regular plugin must bind the unnamed interface"
        );
        assert!(
            bound_ids.contains("kv-multiplexed"),
            "named-capable plugin must bind the named interfaces"
        );
    }

    /// Existing unnamed entries -> no change in behavior
    #[tokio::test]
    async fn test_unnamed_interfaces_backwards_compatible() {
        let iface = WitInterface::from("wasi:blobstore/container@0.2.0-draft");

        let plugin = Arc::new(MockPlugin::new(
            "blobstore-plugin",
            vec![],
            vec![iface.clone()],
        ));

        let mut plugins = HashMap::new();
        plugins.insert(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>);

        let mut workload = UnresolvedWorkload::new(
            "test-workload-id".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            vec![create_test_component("component1")],
            vec![iface],
        );

        let result = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await;
        if let Err(e) = result {
            panic!("Unnamed interfaces should work as before: {e}");
        }
    }

    #[test]
    fn stable_workload_name_filtering_and_fallback() {
        // 1. Valid deployment annotation with surrounding whitespace gets trimmed
        let mut annotations = HashMap::new();
        annotations.insert(
            WORKLOAD_DEPLOYMENT_ANNOTATION.to_string(),
            "  my-deployment  ".to_string(),
        );
        let comp = create_test_component("c").with_annotations(annotations);
        assert_eq!(comp.stable_workload_name(), "my-deployment");

        // 2. Blank deployment annotation falls back to daemonset
        let mut annotations = HashMap::new();
        annotations.insert(
            WORKLOAD_DEPLOYMENT_ANNOTATION.to_string(),
            "   ".to_string(),
        );
        annotations.insert(
            WORKLOAD_DAEMONSET_ANNOTATION.to_string(),
            "my-daemonset".to_string(),
        );
        annotations.insert(
            WORKLOAD_REPLICASET_ANNOTATION.to_string(),
            "my-replicaset".to_string(),
        );
        let comp = create_test_component("c").with_annotations(annotations);
        assert_eq!(comp.stable_workload_name(), "my-daemonset");

        // Without a daemonset, a blank deployment annotation falls back to replicaset
        let mut annotations = HashMap::new();
        annotations.insert(
            WORKLOAD_DEPLOYMENT_ANNOTATION.to_string(),
            "   ".to_string(),
        );
        annotations.insert(
            WORKLOAD_REPLICASET_ANNOTATION.to_string(),
            "my-replicaset".to_string(),
        );
        let comp = create_test_component("c").with_annotations(annotations);
        assert_eq!(comp.stable_workload_name(), "my-replicaset");

        // 3. Blank deployment and blank replicaset falls back to legacy replicaset
        let mut annotations = HashMap::new();
        annotations.insert(WORKLOAD_DEPLOYMENT_ANNOTATION.to_string(), "".to_string());
        annotations.insert(
            WORKLOAD_REPLICASET_ANNOTATION.to_string(),
            "   ".to_string(),
        );
        annotations.insert(
            WORKLOAD_REPLICASET_LEGACY_ANNOTATION.to_string(),
            "my-legacy-rs".to_string(),
        );
        let comp = create_test_component("c").with_annotations(annotations);
        assert_eq!(comp.stable_workload_name(), "my-legacy-rs");

        // 4. Blank replicasets fall back to k8s app name
        let mut annotations = HashMap::new();
        annotations.insert(WORKLOAD_REPLICASET_ANNOTATION.to_string(), "".to_string());
        annotations.insert(
            WORKLOAD_REPLICASET_LEGACY_ANNOTATION.to_string(),
            "".to_string(),
        );
        annotations.insert(K8S_APP_NAME_ANNOTATION.to_string(), "my-app".to_string());
        let comp = create_test_component("c").with_annotations(annotations);
        assert_eq!(comp.stable_workload_name(), "my-app");

        // 5. All blank annotations fall back to raw workload_name
        let mut annotations = HashMap::new();
        annotations.insert(WORKLOAD_DEPLOYMENT_ANNOTATION.to_string(), "".to_string());
        annotations.insert(
            WORKLOAD_REPLICASET_ANNOTATION.to_string(),
            "   ".to_string(),
        );
        annotations.insert(
            WORKLOAD_REPLICASET_LEGACY_ANNOTATION.to_string(),
            "".to_string(),
        );
        annotations.insert(K8S_APP_NAME_ANNOTATION.to_string(), "   ".to_string());
        let comp = create_test_component("c").with_annotations(annotations);
        assert_eq!(comp.stable_workload_name(), "test-workload-c");
    }

    /// A grant matches the orchestrator's replica group, never the
    /// application name annotation, which anything may carry.
    #[test]
    fn a_grant_name_is_the_replica_group_or_the_workload_name() {
        let workload = |annotations: &[(&str, &str)]| {
            let annotations = annotations
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            UnresolvedWorkload::new(
                "id".to_string(),
                "billing-api".to_string(),
                "billing".to_string(),
                None,
                vec![],
                vec![],
            )
            .with_annotations(&annotations)
        };
        for (annotations, expected) in [
            (&[][..], "billing-api"),
            (&[(K8S_APP_NAME_ANNOTATION, "billing")][..], "billing-api"),
            (
                &[(WORKLOAD_REPLICASET_ANNOTATION, "billing-rs")][..],
                "billing-rs",
            ),
            (
                &[
                    (WORKLOAD_REPLICASET_ANNOTATION, "billing-rs"),
                    (WORKLOAD_DEPLOYMENT_ANNOTATION, "billing"),
                ][..],
                "billing",
            ),
        ] {
            assert_eq!(
                workload(annotations).grant_name(),
                expected,
                "{annotations:?}"
            );
        }
    }

    /// Like [`component_from_wat`], but on an engine that parses
    /// `(implements ..)`. The default engine does not.
    fn implements_component_from_wat(id: &str, wat: &str) -> WorkloadComponent {
        let mut cfg = wasmtime::Config::new();
        cfg.wasm_component_model_implements(true);
        let engine = wasmtime::Engine::new(&cfg).expect("failed to build engine");
        let linker = Linker::new(&engine);
        let wasm = wat::parse_str(wat).expect("failed to parse WAT");
        let component = Component::new(&engine, &wasm).expect("failed to compile");
        WorkloadComponent::new(
            "workload-served-within".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            id.to_string(),
            component,
            linker,
            Vec::new(),
            LocalResources::default(),
            Arc::default(),
            InstancePolicy::Ephemeral,
        )
    }

    fn implements_marker_exporter(name: &str) -> WorkloadComponent {
        implements_component_from_wat(
            name,
            &format!(r#"(component (instance $marker) (export "{MARKER}" (instance $marker)))"#),
        )
    }

    /// An importer that imports MARKER once per label in `labels`.
    fn labelled_marker_importer(name: &str, labels: &[&str]) -> WorkloadComponent {
        let imports = labels
            .iter()
            .map(|l| format!(r#"(import "{l}" (implements "{MARKER}") (instance))"#))
            .collect::<Vec<_>>()
            .join(" ");
        implements_component_from_wat(name, &format!("(component {imports})"))
    }

    /// The host defines only the plain WASI instance, so an import labelled
    /// with a plugin's id still binds that plugin under an unnamed entry.
    #[tokio::test]
    async fn a_labelled_wasi_import_still_binds_its_plugin() {
        let plugin = Arc::new(MockPlugin::new(
            "random-plugin",
            vec![WitInterface::from("wasi:random/random@0.2.2")],
            vec![],
        ));
        let plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(plugin.id(), plugin.clone() as Arc<dyn HostPlugin>)]);
        let mut workload = served_within_workload_fixture(
            vec![implements_component_from_wat(
                "random-importer",
                r#"(component (import "random-plugin" (implements "wasi:random/random@0.2.2") (instance)))"#,
            )],
            vec![WitInterface::from("wasi:random/random")],
        );

        let bound = workload
            .bind_plugins(&plugins, &crate::plugin::PluginBindings::new())
            .await
            .unwrap();

        assert_eq!(bound.len(), 1);
        assert_eq!(plugin.get_call_count("on_workload_item_bind"), 1);
    }

    /// Skipping a plugin-bound import is per import, not per interface: the
    /// same importer's label naming one of the two siblings still links to
    /// that sibling, while its unlabelled import stays with the plugin.
    #[tokio::test]
    async fn a_plugin_bound_import_leaves_a_labelled_sibling_link_in_place() {
        let importer = func_marker_importer("importer", &[MARKER, "exporter-a"]);
        let importer_id: Arc<str> = Arc::from(importer.id());
        let exporter_a = func_marker_exporter("exporter-a");
        let exporter_b = func_marker_exporter("exporter-b");
        let exporter_a_id: Arc<str> = Arc::from(exporter_a.id());
        let exporter_b_id: Arc<str> = Arc::from(exporter_b.id());

        let workload = marker_workload(vec![importer, exporter_a, exporter_b]);
        let resolved = resolve_marker_workload(workload, Some(&marker_plugin()))
            .await
            .expect("the unlabelled import is the plugin's and the label settles the other");

        let components = resolved.components();
        let components = components.read().await;
        let importer = components.get(&importer_id).expect("importer is resolved");
        assert!(importer.metadata.plugin_bound_instances.contains(MARKER));
        assert!(importer.linked_components.contains(&exporter_a_id));
        assert!(!importer.linked_components.contains(&exporter_b_id));
    }

    /// A workload, the plugins serving it, the importer's id, and the ids of
    /// the siblings it might link to.
    type PluginFixture<E> = (
        UnresolvedWorkload,
        HashMap<&'static str, Arc<dyn HostPlugin>>,
        Arc<str>,
        E,
    );

    /// An importer of MARKER's function under the interface name `import`,
    /// beside two siblings exporting it under the same name, in a workload
    /// whose one entry is `entry`. The plugin serves `entry` too.
    fn versioned_marker_workload(import: &str, entry: &str) -> PluginFixture<HashSet<Arc<str>>> {
        let importer = component_from_wat(
            "importer",
            &format!(r#"(component (import "{import}" (instance (export "f" (func)))))"#),
        );
        let importer_id: Arc<str> = Arc::from(importer.id());
        let exporter = |name: &str| {
            component_from_wat(
                name,
                &format!(
                    r#"(component
                        (core module $m (func (export "f")))
                        (core instance $i (instantiate $m))
                        (func $f (canon lift (core func $i "f")))
                        (instance $marker (export "f" (func $f)))
                        (export "{import}" (instance $marker)))"#
                ),
            )
        };
        let exporter_a = exporter("exporter-a");
        let exporter_b = exporter("exporter-b");
        let exporter_ids = [exporter_a.id(), exporter_b.id()]
            .into_iter()
            .map(Arc::from)
            .collect();
        let workload = UnresolvedWorkload::new(
            "versioned".to_string(),
            "versioned".to_string(),
            "test-namespace".to_string(),
            None,
            vec![importer, exporter_a, exporter_b],
            vec![WitInterface::from(entry)],
        );
        let plugin = Arc::new(MockPlugin::new(
            "marker-plugin",
            vec![WitInterface::from(entry)],
            vec![],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);
        (workload, plugins, importer_id, exporter_ids)
    }

    async fn assert_versioned_import_stays_with_the_plugin(import: &str, entry: &str) {
        let (workload, plugins, importer_id, exporter_ids) =
            versioned_marker_workload(import, entry);
        let resolved = resolve_marker_workload(workload, Some(&plugins))
            .await
            .unwrap_or_else(|e| panic!("entry `{entry}` serves import `{import}`: {e:#}"));
        let components = resolved.components();
        let components = components.read().await;
        let importer = components.get(&importer_id).expect("importer is resolved");
        assert!(
            !importer.metadata.plugin_bound_instances.is_empty(),
            "the plugin holds the import"
        );
        assert!(
            importer.linked_components.is_disjoint(&exporter_ids),
            "a plugin-bound import must not also link to a sibling exporter"
        );
    }

    /// The entry pins no version and the import does: binding matches them,
    /// so resolve must treat the import as the plugin's too.
    #[tokio::test]
    async fn a_versionless_entry_holds_a_versioned_import() {
        assert_versioned_import_stays_with_the_plugin(MARKER, "test:probe/marker").await;
    }

    /// The entry and the import name semver-compatible but different versions
    /// of the same interface.
    #[tokio::test]
    async fn an_entry_holds_an_import_at_a_compatible_version() {
        assert_versioned_import_stays_with_the_plugin("test:probe/marker@0.1.1", MARKER).await;
    }

    /// An importer that exports half of the entry keeps the entry, so the
    /// plugin binds its import of the other half, at a compatible version of
    /// the entry's. One sibling exporting that import at its exact version
    /// still serves it, as it does without the plugin; two siblings are the
    /// ambiguity the plugin's binding resolves, so the plugin holds it and
    /// the importer links to neither.
    #[tokio::test]
    async fn a_compatible_version_import_stays_with_its_one_sibling() {
        const X: &str = "test:probe/x@0.1.1";
        const Y: &str = "test:probe/y@0.1.1";
        for exporters in [1, 2] {
            let importer = component_from_wat(
                "importer",
                &format!(
                    r#"(component
                        (import "{X}" (instance (export "f" (func))))
                        (instance $y)
                        (export "{Y}" (instance $y)))"#
                ),
            );
            let importer_id: Arc<str> = Arc::from(importer.id());
            let mut components = vec![importer];
            let mut exporter_ids = HashSet::new();
            for index in 0..exporters {
                let exporter = component_from_wat(
                    &format!("exporter-{index}"),
                    &format!(
                        r#"(component
                            (core module $m (func (export "f")))
                            (core instance $i (instantiate $m))
                            (func $f (canon lift (core func $i "f")))
                            (instance $x (export "f" (func $f)))
                            (export "{X}" (instance $x)))"#
                    ),
                );
                exporter_ids.insert(Arc::<str>::from(exporter.id()));
                components.push(exporter);
            }
            let entry = WitInterface::from("test:probe/x,y@0.1.0");
            let workload = UnresolvedWorkload::new(
                "half".to_string(),
                "half".to_string(),
                "test-namespace".to_string(),
                None,
                components,
                vec![entry.clone()],
            );
            let plugin = Arc::new(MockPlugin::new("xy-plugin", vec![entry], vec![]));
            let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);
            let resolved = resolve_marker_workload(workload, Some(&plugins))
                .await
                .unwrap_or_else(|e| panic!("{exporters} exporter(s): {e:#}"));
            let components = resolved.components();
            let components = components.read().await;
            let importer = components.get(&importer_id).expect("importer is resolved");
            let held = importer.metadata.plugin_bound_instances.contains(X);
            let linked = !importer.linked_components.is_disjoint(&exporter_ids);
            if exporters == 1 {
                assert!(!held && linked, "one exporter keeps the import");
            } else {
                assert!(held && !linked, "the plugin holds an ambiguous import");
            }
        }
    }

    /// A workload of one importer of every interface in `imports` and one
    /// sibling per `(name, interface)` in `exporters`, each import and export
    /// carrying a function `f` so a link is recorded. The workload's one entry
    /// is `entry`, and a plugin whose world is `plugin_world` serves it.
    fn package_wide_workload(
        entry: &str,
        plugin_world: &str,
        imports: &[&str],
        exporters: &[(&str, &str)],
    ) -> PluginFixture<HashMap<String, Arc<str>>> {
        let importer = component_from_wat(
            "importer",
            &format!(
                "(component {})",
                imports
                    .iter()
                    .map(|i| format!(r#"(import "{i}" (instance (export "f" (func))))"#))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        );
        let importer_id: Arc<str> = Arc::from(importer.id());
        let mut components = vec![importer];
        let mut exporter_ids = HashMap::new();
        for (name, interface) in exporters {
            let exporter = component_from_wat(
                name,
                &format!(
                    r#"(component
                        (core module $m (func (export "f")))
                        (core instance $i (instantiate $m))
                        (func $f (canon lift (core func $i "f")))
                        (instance $x (export "f" (func $f)))
                        (export "{interface}" (instance $x)))"#
                ),
            );
            exporter_ids.insert(name.to_string(), Arc::from(exporter.id()));
            components.push(exporter);
        }
        let workload = UnresolvedWorkload::new(
            "package-wide".to_string(),
            "package-wide".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            vec![WitInterface::from(entry)],
        );
        let plugin = Arc::new(MockPlugin::new(
            "marker-plugin",
            vec![WitInterface::from(plugin_world)],
            vec![],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);
        (workload, plugins, importer_id, exporter_ids)
    }

    /// An entry naming a package and no interface binds the whole package, so
    /// an import the plugin serves of an interface two siblings export is the
    /// plugin's, not an ambiguity. Versioned and versionless entries alike.
    #[tokio::test]
    async fn a_package_wide_entry_holds_an_import_in_its_package() {
        for entry in ["test:probe@0.1.0", "test:probe"] {
            let (workload, plugins, importer_id, exporter_ids) = package_wide_workload(
                entry,
                MARKER,
                &[MARKER],
                &[("exporter-a", MARKER), ("exporter-b", MARKER)],
            );
            let resolved = resolve_marker_workload(workload, Some(&plugins))
                .await
                .unwrap_or_else(|e| panic!("entry `{entry}` holds the import: {e:#}"));
            let components = resolved.components();
            let components = components.read().await;
            let importer = components.get(&importer_id).expect("importer is resolved");
            assert!(
                importer.metadata.plugin_bound_instances.contains(MARKER),
                "entry `{entry}`: the plugin holds the import"
            );
            for id in exporter_ids.values() {
                assert!(
                    !importer.linked_components.contains(id),
                    "entry `{entry}`: a plugin-bound import must not also link to a sibling"
                );
            }
        }
    }

    /// The importer exporting the interface itself makes a second exporter
    /// in the link step's export map, so one sibling beside it is not an
    /// unambiguous provider: the plugin holds the import and the workload
    /// resolves instead of being refused as ambiguous.
    #[tokio::test]
    async fn a_package_wide_entry_holds_an_import_its_importer_also_exports() {
        let importer = component_from_wat(
            "importer",
            &format!(
                r#"(component
                    (import "{MARKER}" (instance (export "f" (func))))
                    (core module $m (func (export "f")))
                    (core instance $i (instantiate $m))
                    (func $f (canon lift (core func $i "f")))
                    (instance $own (export "f" (func $f)))
                    (export "{MARKER}" (instance $own)))"#
            ),
        );
        let importer_id: Arc<str> = Arc::from(importer.id());
        let sibling = component_from_wat(
            "sibling",
            &format!(
                r#"(component
                    (core module $m (func (export "f")))
                    (core instance $i (instantiate $m))
                    (func $f (canon lift (core func $i "f")))
                    (instance $x (export "f" (func $f)))
                    (export "{MARKER}" (instance $x)))"#
            ),
        );
        let sibling_id: Arc<str> = Arc::from(sibling.id());
        let workload = UnresolvedWorkload::new(
            "self-export".to_string(),
            "self-export".to_string(),
            "test-namespace".to_string(),
            None,
            vec![importer, sibling],
            vec![WitInterface::from("test:probe@0.1.0")],
        );
        let plugin = Arc::new(MockPlugin::new(
            "marker-plugin",
            vec![WitInterface::from(MARKER)],
            vec![],
        ));
        let plugins = HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)]);
        let resolved = resolve_marker_workload(workload, Some(&plugins))
            .await
            .expect("the plugin holds the import, so the two exporters are not ambiguous");
        let components = resolved.components();
        let components = components.read().await;
        let importer = components.get(&importer_id).expect("importer is resolved");
        assert!(importer.metadata.plugin_bound_instances.contains(MARKER));
        assert!(!importer.linked_components.contains(&sibling_id));
    }

    /// A package-wide entry does not take an import away from the one sibling
    /// that exports it, and does not hold an interface its plugin does not
    /// serve: the importer links to the sibling in both cases, and two
    /// siblings exporting an interface the plugin does not serve are still
    /// refused as ambiguous.
    #[tokio::test]
    async fn a_package_wide_entry_leaves_a_sibling_its_import() {
        const OTHER: &str = "test:probe/other@0.1.0";
        for (entry, plugin_world) in [
            ("test:probe@0.1.0", MARKER),
            ("test:probe", MARKER),
            ("test:probe@0.1.0", OTHER),
        ] {
            let (workload, plugins, importer_id, exporter_ids) = package_wide_workload(
                entry,
                plugin_world,
                &[MARKER, OTHER],
                &[("exporter", MARKER)],
            );
            let resolved = resolve_marker_workload(workload, Some(&plugins))
                .await
                .unwrap_or_else(|e| panic!("entry `{entry}`, plugin `{plugin_world}`: {e:#}"));
            let components = resolved.components();
            let components = components.read().await;
            let importer = components.get(&importer_id).expect("importer is resolved");
            assert!(
                !importer.metadata.plugin_bound_instances.contains(MARKER),
                "entry `{entry}`, plugin `{plugin_world}`: the sibling keeps the import"
            );
            assert!(
                importer
                    .linked_components
                    .contains(&exporter_ids["exporter"]),
                "entry `{entry}`, plugin `{plugin_world}`: the import links to its one exporter"
            );
        }

        // A second sibling at a compatible but different version is not a
        // second exporter of the import's exact name, so the link is unchanged.
        let (workload, plugins, importer_id, exporter_ids) = package_wide_workload(
            "test:probe@0.1.0",
            MARKER,
            &[MARKER],
            &[
                ("exporter", MARKER),
                ("compatible", "test:probe/marker@0.1.1"),
            ],
        );
        let resolved = resolve_marker_workload(workload, Some(&plugins))
            .await
            .unwrap_or_else(|e| panic!("a compatible second exporter: {e:#}"));
        let components = resolved.components();
        let components = components.read().await;
        let importer = components.get(&importer_id).expect("importer is resolved");
        assert!(
            importer
                .linked_components
                .contains(&exporter_ids["exporter"]),
            "the import links to the sibling exporting its exact version"
        );
        drop(components);

        let (workload, plugins, _, _) = package_wide_workload(
            "test:probe@0.1.0",
            OTHER,
            &[MARKER, OTHER],
            &[("exporter-a", MARKER), ("exporter-b", MARKER)],
        );
        let Err(err) = resolve_marker_workload(workload, Some(&plugins)).await else {
            panic!("two exporters of an interface the plugin does not serve");
        };
        assert!(
            format!("{err:#}").contains("exported by multiple components"),
            "unexpected error: {err:#}"
        );
    }

    /// The inverse: a package-wide entry covers only its own package at a
    /// compatible version. An import of another package beside it, or of the
    /// same package at an incompatible version, still links to its one
    /// exporter, and is still refused when two siblings export it.
    #[tokio::test]
    async fn a_package_wide_entry_leaves_other_packages_alone() {
        for (entry, other) in [
            ("test:probe@0.1.0", "test:other/api@0.1.0"),
            ("test:probe", "test:other/api@0.1.0"),
            ("test:probe@0.1.0", "test:probe/marker@0.2.0"),
        ] {
            let (workload, plugins, importer_id, exporter_ids) =
                package_wide_workload(entry, MARKER, &[MARKER, other], &[("other", other)]);
            let resolved = resolve_marker_workload(workload, Some(&plugins))
                .await
                .unwrap_or_else(|e| panic!("entry `{entry}`: {e:#}"));
            let components = resolved.components();
            let components = components.read().await;
            let importer = components.get(&importer_id).expect("importer is resolved");
            assert!(
                importer.linked_components.contains(&exporter_ids["other"]),
                "entry `{entry}`: `{other}` is outside the binding and still links to its exporter"
            );

            let (workload, plugins, _, _) = package_wide_workload(
                entry,
                MARKER,
                &[MARKER, other],
                &[("other-a", other), ("other-b", other)],
            );
            let Err(err) = resolve_marker_workload(workload, Some(&plugins)).await else {
                panic!("entry `{entry}`: two exporters of `{other}`, outside the binding");
            };
            assert!(
                format!("{err:#}").contains("exported by multiple components"),
                "entry `{entry}`: unexpected error: {err:#}"
            );
        }
    }

    /// A binding is held under the names the component imports the entry by.
    /// A package-wide entry holds every unlabelled import in the package at a
    /// compatible version that the plugin serves and no single sibling
    /// exports, and nothing in another package, at an incompatible version,
    /// or under a label. A labelled entry is held by its label only.
    #[test]
    fn a_binding_records_the_imports_it_covers() {
        const OTHER: &str = "test:probe/other@0.1.3";
        const SIBLING: &str = "test:probe/sibling@0.1.0";
        let component = implements_component_from_wat(
            "importer",
            &format!(
                r#"(component
                    (import "{MARKER}" (instance))
                    (import "{OTHER}" (instance))
                    (import "{SIBLING}" (instance))
                    (import "test:probe/marker@0.2.0" (instance))
                    (import "test:other/marker@0.1.0" (instance))
                    (import "primary" (implements "{MARKER}") (instance)))"#
            ),
        );
        let sibling_world = WitWorld {
            imports: HashSet::new(),
            exports: HashSet::from([WitInterface::from(SIBLING)]),
        };
        let component_worlds = vec![(Arc::from("sibling-id"), Arc::from("sibling"), sibling_world)];
        let serves_all = WitWorld {
            imports: HashSet::from([WitInterface::from("test:probe/marker,other,sibling")]),
            exports: HashSet::new(),
        };
        let serves_marker = WitWorld {
            imports: HashSet::from([WitInterface::from("test:probe/marker")]),
            exports: HashSet::new(),
        };
        let names = |entry: WitInterface, plugin_world: &WitWorld| {
            component
                .plugin_bound_import_names(&entry, plugin_world, &component_worlds)
                .into_iter()
                .collect::<HashSet<_>>()
        };

        assert_eq!(
            names(WitInterface::from("test:probe@0.1.0"), &serves_all),
            HashSet::from([MARKER.to_string(), OTHER.to_string()])
        );
        assert_eq!(
            names(WitInterface::from("test:probe"), &serves_all),
            HashSet::from([
                MARKER.to_string(),
                OTHER.to_string(),
                "test:probe/marker@0.2.0".to_string(),
            ])
        );
        assert_eq!(
            names(WitInterface::from("test:probe@0.1.0"), &serves_marker),
            HashSet::from([MARKER.to_string()])
        );

        let mut labelled = WitInterface::from("test:probe@0.1.0");
        labelled.name = Some("primary".to_string());
        assert_eq!(
            names(labelled, &serves_all),
            HashSet::from(["primary".to_string()])
        );

        assert_eq!(
            names(WitInterface::from("test:probe/marker@0.1.0"), &serves_all),
            HashSet::from([MARKER.to_string()])
        );
        assert_eq!(
            names(WitInterface::from("test:probe/marker@0.1.1"), &serves_all),
            HashSet::from([MARKER.to_string(), "test:probe/marker@0.1.1".to_string()])
        );

        // An interface the plugin only calls on a workload is not one it serves.
        let calls_marker = WitWorld {
            imports: HashSet::new(),
            exports: HashSet::from([WitInterface::from("test:probe/marker")]),
        };
        assert_eq!(
            names(WitInterface::from("test:probe@0.1.0"), &calls_marker),
            HashSet::new()
        );

        // A versionless entry holds an import only at a version the plugin
        // serves, beside the entry's own name.
        let serves_marker_0_1 = WitWorld {
            imports: HashSet::from([WitInterface::from(MARKER)]),
            exports: HashSet::new(),
        };
        assert_eq!(
            names(WitInterface::from("test:probe/marker"), &serves_marker_0_1),
            HashSet::from([MARKER.to_string(), "test:probe/marker".to_string()])
        );

        // A sibling exporting a compatible but different version is not the
        // exporter the link step would find for the import's exact name.
        let compatible_sibling = vec![(
            Arc::from("sibling-id"),
            Arc::from("sibling"),
            WitWorld {
                imports: HashSet::new(),
                exports: HashSet::from([WitInterface::from("test:probe/other@0.1.0")]),
            },
        )];
        assert!(
            component
                .plugin_bound_import_names(
                    &WitInterface::from("test:probe@0.1.0"),
                    &serves_all,
                    &compatible_sibling,
                )
                .contains(&OTHER.to_string())
        );
    }

    fn served_within_workload_fixture(
        components: Vec<WorkloadComponent>,
        entries: Vec<WitInterface>,
    ) -> UnresolvedWorkload {
        UnresolvedWorkload::new(
            "workload-served-within".to_string(),
            "test-workload".to_string(),
            "test-namespace".to_string(),
            None,
            components,
            entries,
        )
    }

    fn marker_entry(name: Option<&str>) -> WitInterface {
        let mut i = WitInterface::from(MARKER);
        i.name = name.map(str::to_string);
        i
    }

    fn named_instance_marker_plugin() -> HashMap<&'static str, Arc<dyn HostPlugin>> {
        let plugin = Arc::new(
            MockPlugin::new("marker-plugin", vec![], vec![WitInterface::from(MARKER)])
                .with_named_instance_support()
                .serving_unnamed_too(),
        );
        HashMap::from([(plugin.id(), plugin as Arc<dyn HostPlugin>)])
    }

    async fn plugin_bound_ids(workload: &mut UnresolvedWorkload) -> HashSet<String> {
        let bound = workload
            .bind_plugins(
                &named_instance_marker_plugin(),
                &crate::plugin::PluginBindings::new(),
            )
            .await
            .expect("bind_plugins should succeed");
        bound_component_ids(&bound)
    }

    /// Two exporters is the ambiguity `build_export_map` declines to resolve. A
    /// label naming one of them settles it, so the import stays in the workload
    /// and must NOT be handed to a plugin.
    #[tokio::test]
    async fn a_label_settles_the_ambiguity_for_plugin_matching() {
        let importer = labelled_marker_importer("importer", &["exporter-a"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            vec![
                importer,
                implements_marker_exporter("exporter-a"),
                implements_marker_exporter("exporter-b"),
            ],
            vec![WitInterface::from(MARKER)],
        );
        assert!(
            !plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "a label naming a sibling exporter should keep the import in-workload"
        );
    }

    /// The control for the test above: a label naming no component is one the
    /// operator meant for a host interface, so it must still reach the plugin.
    #[tokio::test]
    async fn a_label_naming_no_component_falls_to_the_plugin() {
        let importer = labelled_marker_importer("importer", &["nobody"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            vec![
                importer,
                implements_marker_exporter("exporter-a"),
                implements_marker_exporter("exporter-b"),
            ],
            vec![WitInterface::from(MARKER)],
        );
        assert!(
            plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "a label naming no component must be left to the plugin"
        );
    }

    /// One component importing the same interface twice, once under a label
    /// naming a sibling and once under a label meant for a host plugin. The
    /// verdict is per-entry, so answering for only one of the two imports would
    /// drop the entry and leave the plugin label with no provider at all.
    #[tokio::test]
    async fn a_sibling_label_does_not_answer_for_a_plugin_label() {
        let importer = labelled_marker_importer("importer", &["exporter-a", "plug"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            vec![
                importer,
                implements_marker_exporter("exporter-a"),
                implements_marker_exporter("exporter-b"),
            ],
            vec![marker_entry(Some("plug"))],
        );
        assert!(
            plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "the `plug` label still needs the plugin, even though a sibling \
             label on the same interface is served in-workload"
        );
    }

    /// The control for the test above: the same importer carrying ONLY the
    /// plugin label binds, so a failure there is attributable to the sibling.
    #[tokio::test]
    async fn a_plugin_label_alone_binds_the_plugin() {
        let importer = labelled_marker_importer("importer", &["plug"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            vec![
                importer,
                implements_marker_exporter("exporter-a"),
                implements_marker_exporter("exporter-b"),
            ],
            vec![marker_entry(Some("plug"))],
        );
        assert!(
            plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "control: a lone plugin label must bind the plugin"
        );
    }

    /// A single sibling exporter must not swallow a plugin label either. The
    /// unlabelled single-exporter route is for unlabelled imports; a label
    /// naming nobody belongs to the host.
    #[tokio::test]
    async fn a_plugin_label_survives_a_single_sibling_exporter() {
        let importer = labelled_marker_importer("importer", &["plug"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            vec![importer, implements_marker_exporter("exporter-a")],
            vec![marker_entry(Some("plug"))],
        );
        assert!(
            plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "one sibling exporter must not swallow a label meant for the host"
        );
    }

    /// Direction 1: the label IS declared under `hostInterfaces`. A component
    /// named the same as that label, exporting the very interface the host
    /// serves, must NOT capture it. Before the precedence rule this silently
    /// routed guest-to-guest while the manifest still asked for the host.
    #[tokio::test]
    async fn a_declared_host_label_beats_a_component_of_the_same_name() {
        let importer = labelled_marker_importer("importer", &["plug"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            // The squatter: named `plug`, exports what the host plugin serves.
            vec![importer, implements_marker_exporter("plug")],
            vec![marker_entry(Some("plug"))],
        );
        assert!(
            plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "a declared `hostInterfaces` label must beat a component sharing its \
             name, or the component silently captures host traffic"
        );
    }

    /// Direction 2: the label is NOT declared under `hostInterfaces`, so there
    /// is no host claim on it and the sibling it names still wins. The
    /// precedence rule must not swallow ordinary guest-to-guest routing.
    #[tokio::test]
    async fn an_undeclared_label_still_routes_to_its_component() {
        let importer = labelled_marker_importer("importer", &["exporter-a"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            vec![
                importer,
                implements_marker_exporter("exporter-a"),
                implements_marker_exporter("exporter-b"),
            ],
            // Declared under a DIFFERENT name, so `exporter-a` is unclaimed.
            vec![marker_entry(Some("plug"))],
        );
        assert!(
            !plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "a label the host never declared must still route to the sibling \
             component it names"
        );
    }

    /// The precedence rule keys on the declared label, not merely on a label
    /// being present: an unnamed `hostInterfaces` entry claims nothing, so a
    /// labelled import still resolves in-workload.
    #[tokio::test]
    async fn an_unnamed_host_entry_claims_no_label() {
        let importer = labelled_marker_importer("importer", &["exporter-a"]);
        let importer_id = importer.id().to_string();
        let mut workload = served_within_workload_fixture(
            vec![
                importer,
                implements_marker_exporter("exporter-a"),
                implements_marker_exporter("exporter-b"),
            ],
            vec![marker_entry(None)],
        );
        assert!(
            !plugin_bound_ids(&mut workload).await.contains(&importer_id),
            "an unnamed host entry must not claim a label"
        );
    }

    /// The two predicates that gate the shadow warning. The last assertion is
    /// the one that matters: an exporter imports nothing, so a workload that
    /// merely contains a namesake exporter and no importer must not warn.
    /// Exporting a host-served interface is ordinary, and is how the host
    /// reaches into a workload at all.
    #[test]
    fn the_shadow_warning_gates_on_an_actual_capture() {
        let entry = marker_entry(Some("plug"));

        // A namesake that exports what the entry names is a candidate shadow.
        assert!(exports_any_of(
            &entry,
            &implements_marker_exporter("plug").world()
        ));
        // One that only imports it is not.
        assert!(!exports_any_of(
            &entry,
            &labelled_marker_importer("importer", &["plug"]).world()
        ));

        // The label has to be the one actually imported.
        assert!(imports_under_label(
            &entry,
            &labelled_marker_importer("importer", &["plug"]).world(),
            "plug"
        ));
        assert!(!imports_under_label(
            &entry,
            &labelled_marker_importer("importer", &["other"]).world(),
            "plug"
        ));
        // Nothing imports it here, so there is no capture to report.
        assert!(!imports_under_label(
            &entry,
            &implements_marker_exporter("plug").world(),
            "plug"
        ));
    }

    /// A component linked to a sibling's async export registers a closure in
    /// its linker that reaches back to the component map, which holds that
    /// linker. The map must still be freed once the workload drops.
    #[tokio::test]
    async fn a_linked_async_export_does_not_keep_the_components_alive() -> anyhow::Result<()> {
        let engine = crate::engine::Engine::builder().build()?;
        let engine = engine.inner();
        let component = |id: &str, wat: &str| -> anyhow::Result<WorkloadComponent> {
            Ok(WorkloadComponent::new(
                "linked-cycle",
                "linked-cycle",
                "test",
                id,
                Component::new(engine, wat::parse_str(wat)?)?,
                Linker::new(engine),
                Vec::new(),
                LocalResources::default(),
                Arc::default(),
                InstancePolicy::Ephemeral,
            ))
        };
        let exporter = component(
            "exporter",
            r#"(component
                (core module $m
                    (func (export "f") (result i32) (i32.const 0))
                    (func (export "cb") (param i32 i32 i32) (result i32) (i32.const 0)))
                (core instance $i (instantiate $m))
                (type $f (func async))
                (func $f (type $f)
                    (canon lift (core func $i "f") async (callback (core func $i "cb"))))
                (instance $inst (export "f" (func $f)))
                (export "test:probe/linked@0.1.0" (instance $inst))
            )"#,
        )?;
        let importer = component(
            "importer",
            r#"(component
                (import "test:probe/linked@0.1.0" (instance (export "f" (func async))))
            )"#,
        )?;

        let resolved = UnresolvedWorkload::new(
            "linked-cycle",
            "linked-cycle",
            "test",
            None,
            [exporter, importer],
            vec![],
        )
        .resolve(
            None,
            &crate::plugin::PluginBindings::default(),
            &crate::host::HostRef::detached(),
            &crate::observability::Meters::default(),
        )
        .await?;
        let importer_links = resolved
            .components
            .read()
            .await
            .values()
            .find(|c| c.name() == "importer")
            .map(|c| c.linked_components.len());
        assert_eq!(importer_links, Some(1), "the importer should be linked");

        let components = Arc::downgrade(&resolved.components);
        drop(resolved);
        assert!(
            components.upgrade().is_none(),
            "the component map outlived its workload"
        );
        Ok(())
    }

    /// A p3 service that cannot be pre-instantiated fails the start rather than
    /// reading as a workload without a service.
    #[tokio::test]
    async fn a_p3_service_that_cannot_pre_instantiate_fails_to_execute() -> anyhow::Result<()> {
        let engine = wasmtime::Engine::default();
        let service = WorkloadService::new(
            "p3-service-error",
            "p3-service-error",
            "test",
            Component::new(
                &engine,
                wat::parse_str(
                    r#"(component
                        (import "wasi:probe/missing@0.3.0" (instance (export "f" (func))))
                    )"#,
                )?,
            )?,
            Linker::new(&engine),
            vec![],
            LocalResources::default(),
            0,
            Arc::default(),
        );
        assert!(service.metadata.targets_p3());
        let mut resolved = UnresolvedWorkload::new(
            "p3-service-error",
            "p3-service-error",
            "test",
            Some(service),
            [],
            vec![],
        )
        .resolve(
            None,
            &crate::plugin::PluginBindings::default(),
            &crate::host::HostRef::detached(),
            &crate::observability::Meters::default(),
        )
        .await?;

        let err = resolved
            .execute_service()
            .await
            .expect_err("a service that cannot pre-instantiate must fail");
        assert!(
            format!("{err:#}").contains("P3 service of workload 'test/p3-service-error'"),
            "the error should name the service, got: {err:#}"
        );
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "workload_supervision_tests.rs"]
mod supervision_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "workload_wasi_resource_tests.rs"]
mod wasi_resource_tests;

#[cfg(test)]
#[path = "workload_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "workload_contract_tests.rs"]
mod contract_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "workload_runtime_tests.rs"]
pub(super) mod runtime_tests;

#[cfg(test)]
#[path = "workload_companion_startup_tests.rs"]
mod companion_startup_tests;
