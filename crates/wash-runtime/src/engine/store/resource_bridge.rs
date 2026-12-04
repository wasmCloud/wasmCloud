//! Cross-store resource ownership transfers and plugin resource proxies.
//!
//! Registered native resource types transfer ownership into the destination's
//! table, retaining their concrete host type. Types with embedded store handles
//! provide adapters that extract portable state and rebuild it in the destination.
//! Unregistered plugin resources use the proxy path described below.
//!
//! A `resource` handle is a capability into one store's table and cannot be
//! moved to another store by value. When a host component plugin (running in its
//! own store) returns `own<bucket>` to a workload, the host keeps the *real*
//! resource in the plugin store and hands the workload an opaque **proxy**; when
//! the workload calls a method on the proxy or drops it, the call routes back to
//! the real resource across the bridge.
//!
//! Two pieces make this work, wired through [`crate::engine::store::relocate`]:
//! - Each plugin store owns a [`ResourceRegistry`] keeping its handed-out real
//!   resources alive, keyed by a `proxy_id`.
//! - Each caller store holds a [`ProxyResource`] (host resource type) per proxy,
//!   carrying only the `proxy_id`.
//!
//! Relocation distinguishes the two sides by whether the store has a registry: a
//! plugin store (`Some`) registers/looks up reals; a caller store (`None`)
//! creates/reads proxies. Within a store, a proxy is told apart from a real
//! resource by its host [`wasmtime::component::ResourceType`].
//!
//! # Known limitations
//! - **Caller crash leaks reals.** A real is freed only when the caller's guest
//!   drops its proxy (which fires the proxy destructor and routes a drop) or when
//!   the plugin store is torn down (restart/stop drains the whole registry). A
//!   workload that stops or crashes still holding proxies does not fire those
//!   destructors, so its reals stay registered until the plugin next restarts.
//!   Reclaiming a specific caller's outstanding proxies on workload unbind needs
//!   per-caller tracking, which is tied to the deferred per-caller-identity work.
//! - **Shared proxy type.** All proxied resource kinds share one host type
//!   ([`proxy_resource_type`]). A well-typed guest can only return a handle of
//!   the kind it received, so kinds never mix; a hand-built adversarial guest
//!   that smuggles one kind's proxy into another kind's method is caught by the
//!   plugin-side `call_concurrent` type check (a trap, not memory corruption).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use wasmtime::component::{Resource, ResourceAny, ResourceType, Val};
use wasmtime::{AsContextMut as _, StoreContextMut};

use super::relocate::ValFactory;
use crate::engine::ctx::SharedCtx;

/// Rebuild an owned native handle in its destination store from portable state.
pub type NativeResourceTransfer<T> =
    Box<dyn FnOnce(StoreContextMut<SharedCtx>) -> wasmtime::Result<Resource<T>> + Send>;

type NativeTransfer = dyn Fn(StoreContextMut<SharedCtx>, ResourceAny, bool) -> wasmtime::Result<ValFactory>
    + Send
    + Sync;

/// Engine-local adapters for transferring owned native resources across stores.
///
/// Register before loading plugins or resolving workloads. A registration keeps
/// the native host type in both stores; it does not replace it with a proxy.
/// Borrowed native resources cannot transfer ownership and are rejected.
#[derive(Default)]
pub struct NativeResources(RwLock<Vec<(ResourceType, Arc<NativeTransfer>)>>);

impl NativeResources {
    /// Register an owned, store-independent host value for direct transfer.
    ///
    /// `T` must not contain handles or indices belonging to its original store,
    /// or have children in its resource table. Use [`Self::register_with`] to
    /// relocate embedded state and child resources.
    pub fn register<T: Send + 'static>(&self) -> anyhow::Result<()> {
        self.register_with::<T>(|mut source, resource| {
            let value = source.data_mut().table.delete(resource)?;
            Ok(Box::new(move |mut destination| {
                Ok(destination.data_mut().table.push(value)?)
            }))
        })
    }

    /// Register a typed adapter for a native resource containing store-bound state.
    ///
    /// The adapter takes an owned source handle, removes its value and any
    /// children, and returns a closure that inserts them into the destination's
    /// table. The bridge preserves the native resource type. Adapters must clean
    /// up owned handles if extraction or reconstruction fails, and captured
    /// state must remain safe to drop if the transfer is abandoned.
    pub fn register_with<T: Send + 'static>(
        &self,
        transfer: impl Fn(
            StoreContextMut<SharedCtx>,
            Resource<T>,
        ) -> wasmtime::Result<NativeResourceTransfer<T>>
        + Send
        + Sync
        + 'static,
    ) -> anyhow::Result<()> {
        let ty = ResourceType::host::<T>();
        let mut adapters = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        anyhow::ensure!(
            !adapters.iter().any(|(registered, _)| *registered == ty),
            "native resource type already registered"
        );
        adapters.push((
            ty,
            Arc::new(move |mut source, resource, owned| {
                if !owned || !resource.owned() {
                    // Converting a borrow releases Wasmtime's dynamic handle
                    // bookkeeping without removing its value from the source table.
                    if !resource.owned() {
                        resource.try_into_resource::<T>(&mut source)?;
                    }
                    wasmtime::bail!("cross-store native resources require ownership transfer");
                }
                let handle = resource.try_into_resource::<T>(&mut source)?;
                let rebuild = transfer(source, handle)?;
                Ok(Box::new(move |mut destination| {
                    let handle = rebuild(destination.as_context_mut())?;
                    wasmtime::ensure!(
                        handle.owned(),
                        "native resource adapter returned a borrowed handle"
                    );
                    Ok(Val::Resource(handle.try_into_resource_any(destination)?))
                }))
            }),
        ));
        Ok(())
    }

    pub(crate) fn extract(
        &self,
        source: StoreContextMut<SharedCtx>,
        resource: ResourceAny,
        owned: bool,
    ) -> wasmtime::Result<Option<ValFactory>> {
        // Release the registry lock before entering an adapter or either store.
        let adapter = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(ty, _)| *ty == resource.ty())
            .map(|(_, adapter)| Arc::clone(adapter));
        let Some(adapter) = adapter else {
            return Ok(None);
        };
        adapter(source, resource, owned).map(Some)
    }
}

/// Process-global source of `proxy_id`s. Ids are never reused — not even across a
/// plugin restart, which builds a fresh registry — so a proxy a workload still
/// holds after its plugin restarted references an id that is simply absent from
/// the new registry (its method calls error and its drop is a no-op) rather than
/// aliasing an unrelated real resource in the new incarnation.
static NEXT_PROXY_ID: AtomicU64 = AtomicU64::new(0);

/// The host object a *caller* store keeps in its resource table for each proxied
/// resource. Opaque to the guest; `proxy_id` references the real resource in the
/// plugin store's [`ResourceRegistry`].
pub struct ProxyResource {
    pub proxy_id: u64,
}

/// The [`ResourceType`] every cross-store resource proxy uses. A single host
/// type backs all proxied resources — wasmtime allows several distinct resource
/// imports to share one host type, and a well-typed guest can only hand back a
/// handle of the type it received, so distinct resource kinds never mix.
pub fn proxy_resource_type() -> ResourceType {
    ResourceType::host::<ProxyResource>()
}

/// A plugin store's registry of the real resources it has handed out across the
/// bridge, keyed by `proxy_id`. Keeps each real [`ResourceAny`] alive until the
/// caller drops its proxy (or ownership is transferred back).
///
/// Dropping a *guest* resource runs its destructor and so requires top-level
/// async store access (`resource_drop_async`), which is unavailable from inside
/// the TriggerService's `run_concurrent` loop. Drops are therefore **staged** here when
/// a proxy is dropped and **flushed** by the TriggerService driver the moment it steps
/// out of `run_concurrent` (see [`crate::host::trigger_service`]).
#[derive(Default)]
pub struct ResourceRegistry {
    reals: BTreeMap<u64, ResourceAny>,
    pending_drops: Vec<ResourceAny>,
}

impl ResourceRegistry {
    /// Register a real resource and return its `proxy_id` (globally unique — see
    /// [`NEXT_PROXY_ID`]).
    pub fn register(&mut self, real: ResourceAny) -> u64 {
        let id = NEXT_PROXY_ID.fetch_add(1, Ordering::Relaxed);
        self.reals.insert(id, real);
        id
    }

    /// The real resource for `proxy_id`, if still registered (for a borrowing
    /// method call — leaves ownership in the registry).
    pub fn get(&self, proxy_id: u64) -> Option<ResourceAny> {
        self.reals.get(&proxy_id).copied()
    }

    /// Remove and return the real resource for `proxy_id` (for an ownership
    /// transfer back to the plugin guest).
    pub fn take(&mut self, proxy_id: u64) -> Option<ResourceAny> {
        self.reals.remove(&proxy_id)
    }

    /// Move `proxy_id`'s real resource to the pending-drop list (the caller
    /// dropped its proxy). Returns whether a resource was staged. A no-op for an
    /// already-gone id (idempotent).
    pub fn stage_drop(&mut self, proxy_id: u64) -> bool {
        if let Some(real) = self.reals.remove(&proxy_id) {
            self.pending_drops.push(real);
            true
        } else {
            false
        }
    }

    /// Whether any drops are staged and waiting to be flushed.
    pub fn has_pending_drops(&self) -> bool {
        !self.pending_drops.is_empty()
    }

    /// Take the staged drops to flush them (the TriggerService calls this with
    /// top-level store access, then `resource_drop_async`s each).
    pub fn take_pending_drops(&mut self) -> Vec<ResourceAny> {
        std::mem::take(&mut self.pending_drops)
    }

    /// Every real resource still owned by the plugin (registered or staged),
    /// draining the registry — used on store teardown to drop them all.
    pub fn drain_all(&mut self) -> Vec<ResourceAny> {
        let mut all: Vec<ResourceAny> = std::mem::take(&mut self.reals).into_values().collect();
        all.append(&mut self.pending_drops);
        all
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::engine::ctx::Ctx;
    use crate::engine::store::relocate;
    use std::sync::atomic::AtomicUsize;
    use wasmtime::Store;
    use wasmtime::component::Type;

    struct Value {
        number: u32,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for Value {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn stores() -> (Store<SharedCtx>, Store<SharedCtx>) {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        let engine = wasmtime::Engine::default();
        let make = || {
            Store::new(
                &engine,
                SharedCtx::new(Ctx::builder("test", "test").build()),
            )
        };
        (make(), make())
    }

    fn put<T: Send + 'static>(store: &mut Store<SharedCtx>, value: T) -> (ResourceAny, u32) {
        let resource = store.data_mut().table.push(value).unwrap();
        let rep = resource.rep();
        (resource.try_into_resource_any(store).unwrap(), rep)
    }

    fn extract(
        store: &mut Store<SharedCtx>,
        resource: ResourceAny,
    ) -> wasmtime::Result<relocate::Relocated> {
        relocate::extract(
            store.as_context_mut(),
            &Val::Resource(resource),
            &Type::Own(resource.ty()),
            &mut Vec::new(),
        )
    }

    fn inject<T: 'static>(store: &mut Store<SharedCtx>, value: relocate::Relocated) -> Resource<T> {
        let Val::Resource(resource) = relocate::inject(store.as_context_mut(), value).unwrap()
        else {
            panic!("expected resource")
        };
        assert_eq!(resource.ty(), ResourceType::host::<T>());
        resource.try_into_resource(store).unwrap()
    }

    #[test]
    fn native_ownership_round_trips_without_a_proxy_or_early_drop() {
        let (mut caller, mut plugin) = stores();
        plugin.data_mut().resource_registry = Some(ResourceRegistry::default());
        caller.data().native_resources.register::<Value>().unwrap();
        plugin.data_mut().native_resources = caller.data().native_resources.clone();
        let drops = Arc::new(AtomicUsize::new(0));
        let (original, original_rep) = put(
            &mut caller,
            Value {
                number: 42,
                drops: drops.clone(),
            },
        );
        let outbound = extract(&mut caller, original).unwrap();
        assert!(
            caller
                .data()
                .table
                .get(&Resource::<Value>::new_borrow(original_rep))
                .is_err()
        );
        let resource = inject::<Value>(&mut plugin, outbound);
        assert_eq!(plugin.data().table.get(&resource).unwrap().number, 42);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        let returning = resource.try_into_resource_any(&mut plugin).unwrap();
        let inbound = extract(&mut plugin, returning).unwrap();
        let returned = inject::<Value>(&mut caller, inbound);
        assert_eq!(caller.data().table.get(&returned).unwrap().number, 42);
        drop(caller.data_mut().table.delete(returned).unwrap());
        drop(plugin);
        drop(caller);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn adapter_rebuilds_embedded_native_handles_in_the_destination() {
        struct Parent(Option<Resource<String>>);
        let (mut source, mut destination) = stores();
        source
            .data()
            .native_resources
            .register_with::<Parent>(|mut source, parent| {
                let child = source.data_mut().table.get_mut(&parent)?.0.take().unwrap();
                let child = source.data_mut().table.delete(child)?;
                source.data_mut().table.delete(parent)?;
                Ok(Box::new(move |mut destination| {
                    let parent = destination.data_mut().table.push(Parent(None))?;
                    let child = destination.data_mut().table.push_child(child, &parent)?;
                    destination.data_mut().table.get_mut(&parent)?.0 = Some(child);
                    Ok(parent)
                }))
            })
            .unwrap();
        let parent = source.data_mut().table.push(Parent(None)).unwrap();
        let child = source
            .data_mut()
            .table
            .push_child(String::from("payload"), &parent)
            .unwrap();
        let original_child = child.rep();
        source.data_mut().table.get_mut(&parent).unwrap().0 = Some(child);
        let parent = parent.try_into_resource_any(&mut source).unwrap();
        // Occupy the original child index so copying the handle cannot pass.
        destination.data_mut().table.push(0_u32).unwrap();
        destination.data_mut().table.push(1_u32).unwrap();
        let transfer = extract(&mut source, parent).unwrap();
        assert!(
            source
                .data()
                .table
                .get(&Resource::<String>::new_borrow(original_child))
                .is_err()
        );
        let parent = inject::<Parent>(&mut destination, transfer);
        let child = destination
            .data()
            .table
            .get(&parent)
            .unwrap()
            .0
            .as_ref()
            .unwrap();
        assert_ne!(child.rep(), original_child);
        assert_eq!(destination.data().table.get(child).unwrap(), "payload");
    }

    #[test]
    fn borrowing_a_registered_native_resource_keeps_it_in_the_source() {
        use wasmtime::component::{Component, Linker};

        let (mut source, _) = stores();
        source.data().native_resources.register::<String>().unwrap();
        let handle = source
            .data_mut()
            .table
            .push(String::from("retained"))
            .unwrap();
        let rep = handle.rep();
        let component = Component::new(
            source.engine(),
            wat::parse_str(
                r#"
            (component
                (import "types" (instance $types
                    (export "value" (type (sub resource)))))
                (alias export $types "value" (type $value))
                (import "check" (func $check (param "value" (borrow $value))))
                (core func $lower (canon lower (func $check)))
                (core func $drop (canon resource.drop $value))
                (core module $module
                    (import "" "check" (func $check (param i32)))
                    (import "" "drop" (func $drop (param i32)))
                    (func (export "run") (param i32)
                        local.get 0
                        call $check
                        local.get 0
                        call $check
                        local.get 0
                        call $drop))
                (core instance $instance (instantiate $module
                    (with "" (instance
                        (export "check" (func $lower))
                        (export "drop" (func $drop))))))
                (func (export "run") (param "value" (borrow $value))
                    (canon lift (core func $instance "run"))))
        "#,
            )
            .unwrap(),
        )
        .unwrap();
        let mut linker = Linker::new(source.engine());
        linker
            .instance("types")
            .unwrap()
            .resource("value", ResourceType::host::<String>(), |_, _| Ok(()))
            .unwrap();
        let checks = Arc::new(AtomicUsize::new(0));
        let checked = Arc::clone(&checks);
        linker
            .root()
            .func_wrap(
                "check",
                move |mut source: StoreContextMut<SharedCtx>, (resource,): (ResourceAny,)| {
                    assert!(!resource.owned());
                    // Each invocation supplies a fresh dynamic borrow. Check both
                    // matching metadata and an export claiming ownership of it.
                    let ty = match checked.fetch_add(1, Ordering::SeqCst) {
                        0 => Type::Borrow(resource.ty()),
                        1 => Type::Own(resource.ty()),
                        _ => unreachable!(),
                    };
                    let result = relocate::extract(
                        source.as_context_mut(),
                        &Val::Resource(resource),
                        &ty,
                        &mut Vec::new(),
                    );
                    assert!(
                        result
                            .err()
                            .unwrap()
                            .to_string()
                            .contains("require ownership transfer")
                    );
                    assert_eq!(
                        source
                            .data()
                            .table
                            .get(&Resource::<String>::new_borrow(rep))
                            .unwrap(),
                        "retained"
                    );
                    Ok(())
                },
            )
            .unwrap();
        let instance = linker.instantiate(&mut source, &component).unwrap();
        let run = instance
            .get_typed_func::<(Resource<String>,), ()>(&mut source, "run")
            .unwrap();
        run.call(&mut source, (Resource::new_borrow(rep),)).unwrap();
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        assert_eq!(source.data_mut().table.delete(handle).unwrap(), "retained");
    }

    #[test]
    fn abandoning_a_native_transfer_drops_the_owned_value_once() {
        let (mut source, _) = stores();
        source.data().native_resources.register::<Value>().unwrap();
        let drops = Arc::new(AtomicUsize::new(0));
        let (resource, _) = put(
            &mut source,
            Value {
                number: 7,
                drops: drops.clone(),
            },
        );
        let transfer = extract(&mut source, resource).unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(transfer);
        drop(source);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn registrations_are_explicit_unique_and_local_to_the_registry() {
        let (mut first, mut second) = stores();
        first.data().native_resources.register::<String>().unwrap();
        assert!(first.data().native_resources.register::<String>().is_err());
        let (resource, rep) = put(&mut second, String::from("unregistered"));
        assert!(
            extract(&mut second, resource)
                .err()
                .unwrap()
                .to_string()
                .contains("no resource bridge")
        );
        assert_eq!(
            second
                .data()
                .table
                .get(&Resource::<String>::new_borrow(rep))
                .unwrap(),
            "unregistered"
        );
        // Registering one native type never transfers another type implicitly.
        let (resource, _) = put(&mut first, 7_u32);
        assert!(extract(&mut first, resource).is_err());
    }

    #[test]
    fn unregistered_plugin_resources_still_use_proxies() {
        let (mut plugin, mut caller) = stores();
        plugin.data_mut().resource_registry = Some(ResourceRegistry::default());
        let (resource, _) = put(&mut plugin, String::from("plugin-owned"));
        let outbound = extract(&mut plugin, resource).unwrap();
        let proxy = inject::<ProxyResource>(&mut caller, outbound);
        let proxy = proxy.try_into_resource_any(&mut caller).unwrap();
        let inbound = extract(&mut caller, proxy).unwrap();
        let original = inject::<String>(&mut plugin, inbound);
        assert_eq!(plugin.data().table.get(&original).unwrap(), "plugin-owned");
    }
}
