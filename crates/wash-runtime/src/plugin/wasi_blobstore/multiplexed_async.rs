//! # Multiplexed async `wasmcloud:blobstore` (implements-routed)
//!
//! The async-native counterpart to [`super::multiplexed`]. Binds
//! `wasmcloud:blobstore@0.1.0` whose object bodies are native component-model
//! `stream<u8>` values (wasip3 style, no `wasi:io`) via the same
//! `(implements ..)` / `named_imports` mechanism, routing each named import to a
//! [`BlobBackend`].
//!
//! Because the WIT methods are `async func`s returning/consuming `stream<u8>`,
//! the generated host traits use wasmtime's *concurrent* ABI: methods are
//! `async fn`s taking an [`Accessor`] (rather than the `&mut ActiveCtx` style of
//! the `wasi:blobstore` layer). `get-data`/`list-objects` build a
//! [`StreamReader`] from a buffered `Vec` (the backend reads whole objects into
//! memory); `write-data` drains the guest's `stream<u8>` into a `Vec` via
//! [`collect_stream_charged`], up to the same per-object ceiling as the sync
//! surface and within the workload's share of a host-wide [`write_budget`] on
//! the bytes every in-progress `write-data` holds, before handing it to the
//! backend.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use wasmtime::component::{Accessor, Resource, StreamReader};

use crate::engine::ctx::{ActiveCtx, SharedCtx, extract_active_ctx};
use crate::engine::workload::WorkloadItem;
use crate::plugin::multiplex::Multiplexer;
use crate::plugin::stream_collect::{CollectBudget, CollectError, collect_stream_charged};
use crate::plugin::{HostPlugin, WitInterfaces};
use crate::wit::{WitInterface, WitWorld};

use super::multiplexed::{
    BlobBackendError, BlobContainer, BlobId, BlobProvider, DEFAULT_MAX_OBJECT_SIZE,
};

mod bindings {
    wasmtime::component::bindgen!({
        world: "async-blobstore",
        imports: { default: async | trappable | tracing },
        named_imports: {
            "wasmcloud:blobstore/blobstore": crate::plugin::wasi_blobstore::multiplexed::BlobId,
            "wasmcloud:blobstore/container": crate::plugin::wasi_blobstore::multiplexed::BlobId,
        },
        with: {
            "wasmcloud:blobstore/container.container":
                crate::plugin::wasi_blobstore::multiplexed::BlobContainer,
        },
    });
}

use bindings::wasmcloud::blobstore::types::{
    ContainerMetadata, ContainerName, Error as AsyncError, ObjectId, ObjectMetadata, ObjectName,
};

const DEFAULT_BACKEND: &str = "in-memory";
pub(crate) const MULTIPLEXED_ASYNC_BLOBSTORE_ID: &str = "wasmcloud-blobstore-multiplexed";

impl From<BlobBackendError> for AsyncError {
    fn from(e: BlobBackendError) -> Self {
        match e {
            BlobBackendError::NoSuchContainer(_) => AsyncError::NoSuchContainer,
            BlobBackendError::ContainerAlreadyExists(_) => AsyncError::ContainerAlreadyExists,
            BlobBackendError::NoSuchObject(_) => AsyncError::NoSuchObject,
            BlobBackendError::Other(s) => AsyncError::Other(s),
        }
    }
}

/// The write budget's ceiling when the host's memory limit cannot be read.
const FALLBACK_WRITE_BUDGET: usize = 8 * DEFAULT_MAX_OBJECT_SIZE;

/// The share of the host's memory limit that in-progress `write-data` bodies
/// may hold together, as a divisor.
const WRITE_BUDGET_SHARE: u64 = 8;

/// The ceiling on bytes every in-progress `write-data` on this host may hold
/// at once, given the host's memory limit.
///
/// An eighth of the limit, never less than one object at
/// [`DEFAULT_MAX_OBJECT_SIZE`] so a host with little memory can still take one
/// full-size write, and [`FALLBACK_WRITE_BUDGET`] when no limit is readable.
fn write_budget_ceiling(memory_limit: Option<u64>) -> usize {
    memory_limit
        .map(|limit| usize::try_from(limit / WRITE_BUDGET_SHARE).unwrap_or(usize::MAX))
        .unwrap_or(FALLBACK_WRITE_BUDGET)
        .max(DEFAULT_MAX_OBJECT_SIZE)
}

/// The process-wide budget every async `write-data` collects its body against.
///
/// It is one static shared by every [`MultiplexedAsyncBlobstore`] in the
/// process, so several hosts embedded in one process share a single ceiling
/// sized from the one memory limit they also share.
///
/// The per-object ceiling bounds one call. Without this, a guest that starts
/// many writes at once holds up to that ceiling in each, and the sum is what
/// exhausts the host. Each workload draws on it through its own share (see
/// [`WorkloadWriteBudgets`]), so no one workload can hold all of it once the
/// budget is larger than one object.
fn write_budget() -> &'static Arc<CollectBudget> {
    static BUDGET: LazyLock<Arc<CollectBudget>> = LazyLock::new(|| {
        CollectBudget::new(write_budget_ceiling(
            crate::engine::host_memory::detected_memory_limit(),
        ))
    });
    &BUDGET
}

/// How many workloads' full shares the host budget holds: each workload may
/// hold at most this fraction of it.
const WORKLOAD_SHARE: usize = 4;

/// The ceiling on one workload's share of a host write budget of
/// `host_ceiling` bytes.
///
/// A quarter of the host's, so one workload that opens slow streams and never
/// finishes them can hold at most a quarter of the budget and the rest stays
/// available to everyone else. Never less than one object at
/// [`DEFAULT_MAX_OBJECT_SIZE`], so any workload can make one full-size write,
/// and never more than the host's own ceiling.
///
/// The one-object floor wins over the quarter on a small host: below four
/// objects of host budget a share is more than a quarter, and at one object
/// (a host memory limit of 512 MiB or less) one workload's share is the whole
/// host budget.
fn workload_share_ceiling(host_ceiling: usize) -> usize {
    (host_ceiling / WORKLOAD_SHARE)
        .max(DEFAULT_MAX_OBJECT_SIZE)
        .min(host_ceiling)
}

/// Each bound workload's share of the host write budget.
///
/// A share is a [`CollectBudget`] whose parent is the host budget, so a write
/// counts against both and is refused when either is full. A workload that
/// fills its share gets `quota-exceeded` on its own writes while other
/// workloads keep writing, unless the host budget is so small that a share
/// floored at one object covers all of it (see [`workload_share_ceiling`]).
/// Several workloads together can still fill the host budget; this bounds
/// what any one of them takes.
#[derive(Debug)]
struct WorkloadWriteBudgets {
    host: Arc<CollectBudget>,
    shares: Mutex<HashMap<Arc<str>, Arc<CollectBudget>>>,
}

impl WorkloadWriteBudgets {
    fn new(host: Arc<CollectBudget>) -> Self {
        Self {
            host,
            shares: Mutex::new(HashMap::new()),
        }
    }

    /// The share for `workload_id`, created the first time it writes.
    fn for_workload(&self, workload_id: &Arc<str>) -> Arc<CollectBudget> {
        let mut shares = self.shares.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(shares.entry(Arc::clone(workload_id)).or_insert_with(|| {
            CollectBudget::with_parent(
                workload_share_ceiling(self.host.ceiling()),
                Arc::clone(&self.host),
            )
        }))
    }

    /// Drop the share for an unbound workload. A write still in progress keeps
    /// its own reference, so its bytes stay counted until it finishes.
    fn forget(&self, workload_id: &str) {
        self.shares
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workload_id);
    }
}

/// The body of `write-data`, with its per-object `limit` and `budget`
/// as parameters so tests can exercise both without 64 MiB bodies.
async fn write_data_bounded<T: 'static + Send>(
    accessor: &Accessor<T, SharedCtx>,
    self_: Resource<BlobContainer>,
    name: ObjectName,
    data: StreamReader<u8>,
    limit: usize,
    budget: &Arc<CollectBudget>,
) -> wasmtime::Result<Result<(), AsyncError>> {
    let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
    // Drain the guest's stream into memory, then hand the whole object to the
    // backend. The stream is collected before any backend sees it, so a
    // backend's own size limit cannot stop a guest that streams without end
    // from exhausting host memory first: `limit` bounds this body, `budget`
    // (the workload's share of the host's) the sum across writes in progress.
    let (bytes, _charge) = match collect_stream_charged(accessor, data, limit, budget).await? {
        Ok(collected) => collected,
        Err(e @ (CollectError::LimitExceeded { .. } | CollectError::BudgetExhausted { .. })) => {
            // `quota-exceeded` carries no message, so the limit goes to the
            // host log for the operator.
            tracing::warn!(container, object = name, error = %e, "refused write-data body");
            return Ok(Err(AsyncError::QuotaExceeded));
        }
        Err(e @ CollectError::Abandoned) => return Ok(Err(AsyncError::Other(e.to_string()))),
    };
    // `_charge` keeps the body counted until the backend has taken it.
    Ok(backend
        .write_data(&container, &name, bytes)
        .await
        .map_err(Into::into))
}

/// Read `(backend, container-name)` out of a container resource. Kept tiny so it
/// can run inside an [`Accessor::with`] closure without holding the store borrow
/// across an await.
fn container_ref<T>(
    access: &mut wasmtime::component::Access<'_, T, SharedCtx>,
    container: &Resource<BlobContainer>,
) -> wasmtime::Result<(BlobId, String)> {
    let c = access.get().table.get(container)?;
    Ok((c.backend().clone(), c.name().to_string()))
}

impl<T: 'static + Send> bindings::named_imports::wasmcloud::blobstore::blobstore::HostWithStore<T>
    for SharedCtx
{
    async fn create_container(
        accessor: &Accessor<T, Self>,
        id: BlobId,
        name: ContainerName,
    ) -> wasmtime::Result<Result<Resource<BlobContainer>, AsyncError>> {
        if let Err(e) = id.create_container(&name).await {
            return Ok(Err(e.into()));
        }
        let resource = accessor.with(|mut a| a.get().table.push(BlobContainer::new(id, name)))?;
        Ok(Ok(resource))
    }

    async fn get_container(
        accessor: &Accessor<T, Self>,
        id: BlobId,
        name: ContainerName,
    ) -> wasmtime::Result<Result<Resource<BlobContainer>, AsyncError>> {
        if let Err(e) = id.get_container(&name).await {
            return Ok(Err(e.into()));
        }
        let resource = accessor.with(|mut a| a.get().table.push(BlobContainer::new(id, name)))?;
        Ok(Ok(resource))
    }

    async fn delete_container(
        _accessor: &Accessor<T, Self>,
        id: BlobId,
        name: ContainerName,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        Ok(id.delete_container(&name).await.map_err(Into::into))
    }

    async fn container_exists(
        _accessor: &Accessor<T, Self>,
        id: BlobId,
        name: ContainerName,
    ) -> wasmtime::Result<Result<bool, AsyncError>> {
        Ok(id.container_exists(&name).await.map_err(Into::into))
    }

    async fn copy_object(
        _accessor: &Accessor<T, Self>,
        id: BlobId,
        src: ObjectId,
        dest: ObjectId,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        Ok(id
            .copy_object(&src.container, &src.object, &dest.container, &dest.object)
            .await
            .map_err(Into::into))
    }

    async fn move_object(
        _accessor: &Accessor<T, Self>,
        id: BlobId,
        src: ObjectId,
        dest: ObjectId,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        Ok(id
            .move_object(&src.container, &src.object, &dest.container, &dest.object)
            .await
            .map_err(Into::into))
    }
}

impl bindings::named_imports::wasmcloud::blobstore::blobstore::Host for ActiveCtx<'_> {}

/// Look up the per-workload default backend for a PLAIN (unlabeled) import,
/// populated at bind from the `""` route. `None` if the workload has no default
/// blobstore route (e.g. it only imports labeled instances).
async fn default_backend<T: 'static + Send>(
    accessor: &Accessor<T, SharedCtx>,
) -> wasmtime::Result<Option<BlobId>> {
    let (plugin, workload_id) = accessor.with(|mut a| {
        let ctx = a.get();
        (
            ctx.try_get_plugin::<MultiplexedAsyncBlobstore>(MULTIPLEXED_ASYNC_BLOBSTORE_ID),
            ctx.workload_id.clone(),
        )
    });
    let plugin = plugin?;
    Ok(plugin.mux.default_for(&workload_id))
}

fn no_default_backend<T2>() -> wasmtime::Result<Result<T2, AsyncError>> {
    Ok(Err(AsyncError::Other(
        "no default wasmcloud:blobstore backend is bound for this component".to_string(),
    )))
}

// Standard (non-`(implements)`) binding for a PLAIN `wasmcloud:blobstore/blobstore`
// import: every call routes to the workload's single default backend. The
// returned `container` resource carries that backend, so the standalone
// `container` methods (read/write/list/…) work unchanged.
impl<T: 'static + Send> bindings::wasmcloud::blobstore::blobstore::HostWithStore<T> for SharedCtx {
    async fn create_container(
        accessor: &Accessor<T, Self>,
        name: ContainerName,
    ) -> wasmtime::Result<Result<Resource<BlobContainer>, AsyncError>> {
        let Some(id) = default_backend(accessor).await? else {
            return no_default_backend();
        };
        if let Err(e) = id.create_container(&name).await {
            return Ok(Err(e.into()));
        }
        let resource = accessor.with(|mut a| a.get().table.push(BlobContainer::new(id, name)))?;
        Ok(Ok(resource))
    }

    async fn get_container(
        accessor: &Accessor<T, Self>,
        name: ContainerName,
    ) -> wasmtime::Result<Result<Resource<BlobContainer>, AsyncError>> {
        let Some(id) = default_backend(accessor).await? else {
            return no_default_backend();
        };
        if let Err(e) = id.get_container(&name).await {
            return Ok(Err(e.into()));
        }
        let resource = accessor.with(|mut a| a.get().table.push(BlobContainer::new(id, name)))?;
        Ok(Ok(resource))
    }

    async fn delete_container(
        accessor: &Accessor<T, Self>,
        name: ContainerName,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        let Some(id) = default_backend(accessor).await? else {
            return no_default_backend();
        };
        Ok(id.delete_container(&name).await.map_err(Into::into))
    }

    async fn container_exists(
        accessor: &Accessor<T, Self>,
        name: ContainerName,
    ) -> wasmtime::Result<Result<bool, AsyncError>> {
        let Some(id) = default_backend(accessor).await? else {
            return no_default_backend();
        };
        Ok(id.container_exists(&name).await.map_err(Into::into))
    }

    async fn copy_object(
        accessor: &Accessor<T, Self>,
        src: ObjectId,
        dest: ObjectId,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        let Some(id) = default_backend(accessor).await? else {
            return no_default_backend();
        };
        Ok(id
            .copy_object(&src.container, &src.object, &dest.container, &dest.object)
            .await
            .map_err(Into::into))
    }

    async fn move_object(
        accessor: &Accessor<T, Self>,
        src: ObjectId,
        dest: ObjectId,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        let Some(id) = default_backend(accessor).await? else {
            return no_default_backend();
        };
        Ok(id
            .move_object(&src.container, &src.object, &dest.container, &dest.object)
            .await
            .map_err(Into::into))
    }
}

impl bindings::wasmcloud::blobstore::blobstore::Host for ActiveCtx<'_> {}

// The `container` interface is bound as a *standalone* (non-implements)
// interface rather than per-label. A `wasmcloud:blobstore/blobstore` `use
// container.{container}` drags the `container` interface into the guest as an
// *unlabeled* transitive import (WIT forbids two interfaces sharing one
// `(implements ..)` label), so it cannot be routed per-label. It does not need
// to be: every `BlobContainer` resource already carries the backend it was
// opened through (set by `blobstore.create-container`, which *is* label-routed),
// so the container methods route via the resource regardless of the import.

impl<T: 'static + Send> bindings::wasmcloud::blobstore::container::HostContainerWithStore<T>
    for SharedCtx
{
    async fn name(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
    ) -> wasmtime::Result<Result<String, AsyncError>> {
        let (_backend, name) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        Ok(Ok(name))
    }

    async fn info(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
    ) -> wasmtime::Result<Result<ContainerMetadata, AsyncError>> {
        let (backend, name) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        match backend.container_info(&name).await {
            Ok(info) => Ok(Ok(ContainerMetadata {
                name: info.name,
                created_at: info.created_at,
            })),
            Err(e) => Ok(Err(e.into())),
        }
    }

    async fn get_data(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
        name: ObjectName,
        start: u64,
        end: u64,
    ) -> wasmtime::Result<Result<StreamReader<u8>, AsyncError>> {
        let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        let bytes = match backend.get_data(&container, &name, start, end).await {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Err(e.into())),
        };
        let reader = accessor.with(|mut a| StreamReader::new(&mut a, bytes))?;
        Ok(Ok(reader))
    }

    async fn write_data(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
        name: ObjectName,
        data: StreamReader<u8>,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        let budget = accessor.with(|mut a| {
            let ctx = a.get();
            ctx.try_get_plugin::<MultiplexedAsyncBlobstore>(MULTIPLEXED_ASYNC_BLOBSTORE_ID)
                .map(|plugin| plugin.write_budgets.for_workload(&ctx.workload_id))
        })?;
        write_data_bounded(
            accessor,
            self_,
            name,
            data,
            DEFAULT_MAX_OBJECT_SIZE,
            &budget,
        )
        .await
    }

    async fn list_objects(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
    ) -> wasmtime::Result<Result<StreamReader<ObjectName>, AsyncError>> {
        let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        let names = match backend.list_objects(&container).await {
            Ok(names) => names,
            Err(e) => return Ok(Err(e.into())),
        };
        let reader = accessor.with(|mut a| StreamReader::new(&mut a, names))?;
        Ok(Ok(reader))
    }

    async fn delete_object(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
        name: ObjectName,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        Ok(backend
            .delete_object(&container, &name)
            .await
            .map_err(Into::into))
    }

    async fn delete_objects(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
        names: Vec<ObjectName>,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        Ok(backend
            .delete_objects(&container, &names)
            .await
            .map_err(Into::into))
    }

    async fn has_object(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
        name: ObjectName,
    ) -> wasmtime::Result<Result<bool, AsyncError>> {
        let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        Ok(backend
            .has_object(&container, &name)
            .await
            .map_err(Into::into))
    }

    async fn object_info(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
        name: ObjectName,
    ) -> wasmtime::Result<Result<ObjectMetadata, AsyncError>> {
        let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        match backend.object_info(&container, &name).await {
            Ok(info) => Ok(Ok(ObjectMetadata {
                name: info.name,
                container: info.container,
                created_at: info.created_at,
                size: info.size,
            })),
            Err(e) => Ok(Err(e.into())),
        }
    }

    async fn clear(
        accessor: &Accessor<T, Self>,
        self_: Resource<BlobContainer>,
    ) -> wasmtime::Result<Result<(), AsyncError>> {
        let (backend, container) = accessor.with(|mut a| container_ref(&mut a, &self_))?;
        Ok(backend
            .clear_container(&container)
            .await
            .map_err(Into::into))
    }
}

impl bindings::wasmcloud::blobstore::container::HostContainer for ActiveCtx<'_> {
    async fn drop(&mut self, rep: Resource<BlobContainer>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl bindings::wasmcloud::blobstore::container::Host for ActiveCtx<'_> {}

/// A blobstore [`HostPlugin`] that multiplexes async `wasmcloud:blobstore`
/// across backends selected per `(implements ..)` import. Shares the
/// [`BlobBackend`](super::multiplexed::BlobBackend) providers with [`super::multiplexed::MultiplexedBlobstore`].
pub struct MultiplexedAsyncBlobstore {
    mux: Multiplexer<BlobId>,
    write_budgets: WorkloadWriteBudgets,
}

impl Default for MultiplexedAsyncBlobstore {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiplexedAsyncBlobstore {
    pub fn new() -> Self {
        Self {
            mux: Multiplexer::new("wasmcloud", "blobstore", DEFAULT_BACKEND),
            write_budgets: WorkloadWriteBudgets::new(Arc::clone(write_budget())),
        }
    }

    /// Collect writes against `host` instead of the process-wide
    /// [`write_budget`], so a test can fill a budget it owns.
    #[cfg(test)]
    fn with_host_write_budget(mut self, host: Arc<CollectBudget>) -> Self {
        self.write_budgets = WorkloadWriteBudgets::new(host);
        self
    }

    /// Register a backend provider keyed by its `backend_type()`.
    pub fn with_provider(mut self, provider: Arc<BlobProvider>) -> Self {
        self.mux = self.mux.with_provider(provider);
        self
    }

    /// Build the routing registry (host-interface name -> backend) for a
    /// component from its matched blobstore host interfaces.
    pub async fn build_registry<'i>(
        &self,
        interfaces: impl IntoIterator<Item = &'i WitInterface>,
    ) -> anyhow::Result<std::collections::HashMap<String, BlobId>> {
        self.mux.build_registry(interfaces).await
    }
}

#[async_trait::async_trait]
impl HostPlugin for MultiplexedAsyncBlobstore {
    fn id(&self) -> &'static str {
        MULTIPLEXED_ASYNC_BLOBSTORE_ID
    }

    /// Retains the declared ceiling; each bind checks its backend's url
    /// against it before a connection is opened or reused.
    fn configure_egress_policy(
        &self,
        policy: Arc<crate::plugin::PluginEgressPolicy>,
    ) -> anyhow::Result<()> {
        self.mux.configure_egress_policy(policy)
    }

    /// Same schema as the sync plugin: the blobstore address keys and every
    /// S3 key are host-owned.
    fn binding_schema(&self) -> crate::plugin::BindingSchema {
        crate::plugin::BindingSchema::with_host_owned_keys(
            crate::plugin::multiplex::BLOBSTORE_HOST_OWNED_KEYS
                .iter()
                .copied()
                .chain(super::multiplexed::host_owned_spellings()),
        )
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::from([WitInterface::from(
                "wasmcloud:blobstore/blobstore,container,types@0.1.0",
            )]),
            ..Default::default()
        }
    }

    fn supports_named_instances(&self) -> bool {
        true
    }

    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        if !interfaces.contains("wasmcloud", "blobstore", &[]) {
            return Ok(());
        }

        let registry = self.build_registry(interfaces.iter()).await?;

        // Does the component import blobstore with an `(implements ..)` label, or
        // plainly (unlabeled), or both? Bind only what's needed so a plain-only
        // component doesn't also get the labeled instance (and vice versa).
        let has_labeled = interfaces
            .iter()
            .any(|i| i.namespace == "wasmcloud" && i.package == "blobstore" && i.name.is_some());
        let has_plain = interfaces
            .iter()
            .any(|i| i.namespace == "wasmcloud" && i.package == "blobstore" && i.name.is_none());

        // A plain import routes to the workload's default backend (the `""` route
        // from the registry), stashed on the multiplexer so the standard host impl
        // can find it — the shared mechanism every multiplexed plugin uses.
        if has_plain {
            self.mux.set_default(item.workload_id(), &registry);
        }

        let component = item.component().clone();
        let linker = item.linker()?;

        // `blobstore` (create/get/delete container, copy/move) routed per
        // `(implements ..)` label so each label lands on its own backend.
        if has_labeled {
            bindings::named_imports::wasmcloud::blobstore::blobstore::add_to_linker::<_, SharedCtx>(
                linker,
                &component,
                |name| self.mux.resolve(&registry, name),
                extract_active_ctx,
            )?;
        }
        // A plain (unlabeled) `blobstore` import: bind the standard interface to
        // the workload's default backend — no label required.
        if has_plain {
            bindings::wasmcloud::blobstore::blobstore::add_to_linker::<_, SharedCtx>(
                linker,
                extract_active_ctx,
            )?;
        }
        // `container` is bound standalone regardless: a guest imports it
        // *unlabeled* via `blobstore`'s `use container`, and its methods route
        // through the resource's stored backend, not a label.
        bindings::wasmcloud::blobstore::container::add_to_linker::<_, SharedCtx>(
            linker,
            extract_active_ctx,
        )?;
        Ok(())
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        self.mux.forget_default(workload_id);
        self.write_budgets.forget(workload_id);
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::plugin::wasi_blobstore::InMemoryProvider;

    fn blob_iface(name: &str) -> WitInterface {
        WitInterface {
            namespace: "wasmcloud".to_string(),
            package: "blobstore".to_string(),
            interfaces: ["blobstore".to_string()].into_iter().collect(),
            config: crate::wit::Config::from_iter([(
                "backend".to_string(),
                "in-memory".to_string(),
            )]),
            name: Some(name.to_string()),
            ..Default::default()
        }
    }

    /// The async blobstore plugin routes two named `wasmcloud:blobstore`
    /// interfaces to distinct backends, proving the `("wasmcloud", "blobstore")`
    /// multiplexer is wired and isolation holds over the shared `BlobBackend`.
    #[tokio::test]
    async fn registry_routes_named_interfaces_to_distinct_backends() {
        let plugin = MultiplexedAsyncBlobstore::new().with_provider(Arc::new(InMemoryProvider));
        let interfaces = HashSet::from([blob_iface("team-a"), blob_iface("team-b")]);

        let registry = plugin.build_registry(&interfaces).await.unwrap();
        let a = registry.get("team-a").expect("team-a routed").clone();
        let b = registry.get("team-b").expect("team-b routed").clone();

        a.create_container("bucket").await.unwrap();
        a.write_data("bucket", "k", b"v".to_vec()).await.unwrap();
        assert!(
            !b.container_exists("bucket").await.unwrap(),
            "backends leaked"
        );
        assert_eq!(
            a.get_data("bucket", "k", 0, u64::MAX).await.unwrap(),
            b"v".to_vec()
        );
    }

    #[tokio::test]
    async fn async_error_maps_from_backend_error() {
        assert!(matches!(
            AsyncError::from(BlobBackendError::NoSuchContainer("c".into())),
            AsyncError::NoSuchContainer
        ));
        assert!(matches!(
            AsyncError::from(BlobBackendError::ContainerAlreadyExists("c".into())),
            AsyncError::ContainerAlreadyExists
        ));
        assert!(matches!(
            AsyncError::from(BlobBackendError::NoSuchObject("o".into())),
            AsyncError::NoSuchObject
        ));
        assert!(matches!(
            AsyncError::from(BlobBackendError::Other("x".into())),
            AsyncError::Other(_)
        ));
    }

    /// A workload's default backend leaves with the workload: unbinding it
    /// releases the backend, and every other workload keeps its own default.
    #[tokio::test]
    async fn unbind_forgets_only_that_workloads_default() {
        let plugin = MultiplexedAsyncBlobstore::new().with_provider(Arc::new(InMemoryProvider));
        let mut iface = blob_iface("default");
        iface.name = None;
        let interfaces = HashSet::from([iface]);
        let a = plugin.build_registry(&interfaces).await.unwrap();
        let b = plugin.build_registry(&interfaces).await.unwrap();
        let a_backend = Arc::downgrade(a.get("").expect("plain import is the default route"));
        plugin.mux.set_default("workload-a", &a);
        plugin.mux.set_default("workload-b", &b);
        drop((a, b));

        let empty = HashSet::new();
        plugin
            .on_workload_unbind("workload-a", WitInterfaces::new(&empty))
            .await
            .expect("unbind should succeed");

        assert!(plugin.mux.default_for("workload-a").is_none());
        assert!(
            a_backend.upgrade().is_none(),
            "workload-a's backend outlived it"
        );
        assert!(plugin.mux.default_for("workload-b").is_some());
    }

    #[test]
    fn schema_matches_the_sync_plugin() {
        // The two surfaces route to the same backends, so a key the operator
        // owns on one must be owned on the other.
        assert_eq!(
            MultiplexedAsyncBlobstore::new().binding_schema(),
            crate::plugin::wasi_blobstore::MultiplexedBlobstore::new().binding_schema()
        );
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "multiplexed_async_contract_tests.rs"]
mod contract_tests;
