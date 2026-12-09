#[cfg(feature = "host-component-plugins")]
use super::contract_tests::engine;
use super::contract_tests::{API, EXPORTER, component, resolve, service};
use super::*;
use crate::engine::pool_share::{PoolCost, PoolShare, Share};
use crate::observability::{MeterKind, Meters, WorkloadIdentity};
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const MIDDLE: &str = "test:workload/middle@0.1.0";
const ROOT: &str = "test:workload/root@0.1.0";

fn forwarder(name: &str, import: &str, export: &str) -> WorkloadComponent {
    component(
        name,
        &format!(
            r#"(component
        (import "{import}" (instance $api (export "f" (func (result u32)))))
        (alias export $api "f" (func $f))
        (core func $f (canon lower (func $f)))
        (core module $m
            (import "host" "f" (func $f (result i32)))
            (memory 1)
            (func (export "f") (result i32) call $f))
        (core instance $m (instantiate $m (with "host" (instance (export "f" (func $f))))))
        (func $forward (result u32) (canon lift (core func $m "f")))
        (instance $forwarded (export "f" (func $forward)))
        (export "{export}" (instance $forwarded)))"#
        ),
    )
}

async fn linked_workload() -> anyhow::Result<(ResolvedWorkload, [String; 3])> {
    let leaf = component(
        "leaf",
        &EXPORTER.replace("(core module $m", "(core module $m (memory 1)"),
    );
    let middle = forwarder("middle", API, MIDDLE);
    let root = forwarder("root", MIDDLE, ROOT);
    let ids = [
        root.id().to_string(),
        middle.id().to_string(),
        leaf.id().to_string(),
    ];
    Ok((resolve(None, [root, leaf, middle]).await?, ids))
}

fn pool_share() -> PoolShare {
    pool_share_with_memories(64)
}

fn pool_share_with_memories(memories: u32) -> PoolShare {
    PoolShare::new(
        super::super::pool_usage::PoolTotals {
            memories,
            tables: 64,
            core_instances: 320,
            component_instances: 64,
            stacks: 64,
            gc_heaps: 64,
        },
        Share {
            numerator: 1,
            denominator: 1,
            floor: 0,
            cap: 64,
        },
        "workload tests",
    )
}

fn warm_policy() -> InstancePolicy {
    InstancePolicy::Warm {
        pool_size: NonZeroUsize::new(2).unwrap(),
        max_invocations: None,
        max_concurrency: NonZeroUsize::new(3).unwrap(),
        reclaim: None,
    }
}

async fn call_export(
    pre: &InstancePre<SharedCtx>,
    store: &mut wasmtime::Store<SharedCtx>,
    interface: &str,
) -> anyhow::Result<u32> {
    let instance = pre.instantiate_async(&mut *store).await?;
    let (_, interface) = instance
        .get_export(&mut *store, None, interface)
        .context("interface missing")?;
    let (_, index) = instance
        .get_export(&mut *store, Some(&interface), "f")
        .context("function missing")?;
    let function = instance
        .get_func(&mut *store, index)
        .context("function missing")?
        .typed::<(), (u32,)>(&*store)?;
    let (value,) = function.call_async(&mut *store, ()).await?;
    Ok(value)
}

#[tokio::test]
async fn admission_charges_the_transitive_store_once_and_shares_its_gc_heap() -> anyhow::Result<()>
{
    let (resolved, ids) = linked_workload().await?;
    for gc_component in [None, Some(0), Some(1), Some(2)] {
        let mut components = resolved.components.write().await;
        for (index, id) in ids.iter().enumerate() {
            components.get_mut(id.as_str()).unwrap().metadata.may_use_gc =
                gc_component == Some(index);
        }
        drop(components);
        let cost = resolved.admit_store(&ids[0], &pool_share()).await?;
        assert_eq!(
            cost,
            PoolCost {
                memories: 3 + u32::from(gc_component.is_some()),
                tables: 0,
                core_instances: 15,
                component_instances: 3,
                stacks: 1,
                gc_heaps: u32::from(gc_component.is_some()),
            }
        );
    }
    for component in resolved.components.write().await.values_mut() {
        component.metadata.may_use_gc = true;
    }
    assert_eq!(
        resolved.admit_store(&ids[0], &pool_share()).await?.gc_heaps,
        1
    );
    let error = resolved
        .admit_store(&ids[0], &pool_share_with_memories(2))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("memories"), "{error:#}");
    assert!(
        resolved
            .admit_store("unknown", &pool_share())
            .await
            .unwrap_err()
            .to_string()
            .contains("component ID not found")
    );
    Ok(())
}

#[tokio::test]
async fn stores_install_transitive_contexts_and_execute_the_linked_export() -> anyhow::Result<()> {
    let (resolved, ids) = linked_workload().await?;
    let mut store = resolved.new_store(&ids[0]).await?;
    assert_eq!(store.data().active_ctx.component_id.as_ref(), ids[0]);
    for id in &ids[1..] {
        let context = &store.data().contexts[id.as_str()];
        assert_eq!(context.workload_id.as_ref(), "contracts");
        assert_eq!(context.store_id, store.data().active_ctx.store_id);
        assert!(store.data().exporter_instances.contains_key(id.as_str()));
    }
    assert_eq!(store.data().exporter_instances.len(), 2);
    let pre = resolved.instantiate_pre(&ids[0]).await?;
    assert_eq!(call_export(&pre, &mut store, ROOT).await?, 42);
    assert_eq!(store.data().active_ctx.component_id.as_ref(), ids[0]);
    assert!(
        resolved
            .new_store("unknown")
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("component ID not found")
    );
    Ok(())
}

#[tokio::test]
async fn store_metering_uses_the_host_setting_and_the_supplied_or_manifest_identity()
-> anyhow::Result<()> {
    let (mut resolved, ids) = linked_workload().await?;
    let supplied = WorkloadIdentity::new("override-ns", "override-workload", "override-item");
    for kind in [MeterKind::Off, MeterKind::Duration] {
        resolved.invocation = Meters::new(kind).invocation;
        for identity in [None, Some(&supplied)] {
            let store = resolved.new_store_as(&ids[0], identity).await?;
            let stamp = store.data().executed.identity();
            if kind == MeterKind::Off {
                assert!(stamp.is_none());
            } else {
                let stamp = stamp.unwrap();
                let expected = identity
                    .cloned()
                    .unwrap_or_else(|| WorkloadIdentity::new("test", "contracts", "root"));
                assert_eq!(stamp.namespace, expected.namespace);
                assert_eq!(stamp.name, expected.name);
                assert_eq!(stamp.component, expected.component);
            }
        }
    }
    let service = service("(component)");
    let service_id = service.id().to_string();
    let resolved = resolve(Some(service), []).await?;
    assert_eq!(
        resolved
            .component_identity(&service_id)
            .await
            .component
            .as_ref(),
        "service"
    );
    assert_eq!(
        resolved
            .component_identity("unknown")
            .await
            .component
            .as_ref(),
        "unknown"
    );
    Ok(())
}

#[tokio::test]
async fn pool_and_dispatch_selection_require_every_linked_component_to_opt_in() -> anyhow::Result<()>
{
    let (resolved, ids) = linked_workload().await?;
    for ephemeral in [None, Some(0), Some(1), Some(2)] {
        let mut components = resolved.components.write().await;
        for (index, id) in ids.iter().enumerate() {
            components.get_mut(id.as_str()).unwrap().instances =
                Arc::new(InstancePool::new(if ephemeral == Some(index) {
                    InstancePolicy::Ephemeral
                } else {
                    warm_policy()
                }));
        }
        let root_pool = Arc::clone(&components[ids[0].as_str()].instances);
        drop(components);
        let pool = resolved.instance_pool_for_component(&ids[0]).await;
        assert_eq!(pool.is_some(), ephemeral.is_none());
        if let Some(pool) = pool {
            assert!(Arc::ptr_eq(&pool, &root_pool));
        }
        let (_, _, dispatch_pool) = resolved.component_dispatch(&ids[0]).await?;
        assert_eq!(dispatch_pool.is_some(), ephemeral.is_none());
        assert_eq!(
            resolved
                .warm_instance_policy(&ids[0])
                .await
                .keeps_instances_warm(),
            ephemeral.is_none()
        );
        assert_eq!(
            resolved.call_concurrency(&ids[0]).await,
            if ephemeral == Some(0) { 1 } else { 6 }
        );
        resolved.dispatch_target(&ids[0], "test-dispatch").await?;
    }
    assert!(
        resolved
            .instance_pool_for_component("unknown")
            .await
            .is_none()
    );
    assert!(
        !resolved
            .warm_instance_policy("unknown")
            .await
            .keeps_instances_warm()
    );
    assert_eq!(resolved.call_concurrency("unknown").await, 1);
    let error = resolved
        .dispatch_target("unknown", "test-dispatch")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no item 'unknown'"));
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Callback {
    Bind,
    Item,
    Resolved,
}

struct RecordingPlugin {
    id: &'static str,
    interface: &'static str,
    events: Arc<Mutex<Vec<String>>>,
    fail: Option<Callback>,
    unbind_failures: AtomicUsize,
    unbind_gate: Option<Arc<tokio::sync::Semaphore>>,
    entered: tokio::sync::Notify,
    overrides: WitWorld,
    /// The workload it was handed, kept as a plugin may keep it.
    kept: Mutex<Option<ResolvedWorkload>>,
    /// A path whose presence the plugin records when it is unbound.
    scratch: Option<std::path::PathBuf>,
    saw_scratch: Mutex<Option<bool>>,
}

impl RecordingPlugin {
    fn new(id: &'static str, interface: &'static str, events: &Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            id,
            interface,
            events: Arc::clone(events),
            fail: None,
            unbind_failures: AtomicUsize::new(0),
            unbind_gate: None,
            entered: tokio::sync::Notify::new(),
            overrides: WitWorld::default(),
            kept: Mutex::default(),
            scratch: None,
            saw_scratch: Mutex::default(),
        }
    }

    fn event(&self, event: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("{}:{event}", self.id));
    }
    fn callback(&self, callback: Callback) -> anyhow::Result<()> {
        self.event(&format!("{callback:?}"));
        ensure!(
            self.fail != Some(callback),
            "{} refused {callback:?}",
            self.id
        );
        Ok(())
    }
}

#[async_trait::async_trait]
impl HostPlugin for RecordingPlugin {
    fn id(&self) -> &'static str {
        self.id
    }
    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::new(),
            exports: HashSet::from([WitInterface::from(self.interface)]),
        }
    }
    fn wasi_overrides(&self) -> WitWorld {
        self.overrides.clone()
    }
    async fn on_workload_bind(
        &self,
        _: &UnresolvedWorkload,
        _: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        self.callback(Callback::Bind)
    }
    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        _: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        self.callback(Callback::Item)?;
        item.linker()?
            .instance(self.interface)?
            .func_wrap("f", |_, (): ()| Ok(()))?;
        Ok(())
    }
    async fn on_workload_resolved(
        &self,
        workload: &ResolvedWorkload,
        id: &str,
    ) -> anyhow::Result<()> {
        if workload.is_service_item(id) {
            assert!(workload.service.as_ref().unwrap().metadata.is_sealed());
        } else {
            assert!(workload.components.read().await[id].metadata.is_sealed());
        }
        *self.kept.lock().unwrap() = Some(workload.clone());
        self.callback(Callback::Resolved)
    }
    async fn on_workload_unbind(&self, _: &str, _: WitInterfaces<'_>) -> anyhow::Result<()> {
        if let Some(scratch) = &self.scratch {
            *self.saw_scratch.lock().unwrap() = Some(scratch.exists());
        }
        self.entered.notify_one();
        if let Some(gate) = &self.unbind_gate {
            gate.acquire().await?.forget();
        }
        self.event("Unbind");
        let failed = self
            .unbind_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        ensure!(!failed, "{} cleanup failed", self.id);
        Ok(())
    }
}

fn requesting(interfaces: &[&str], as_service: bool) -> UnresolvedWorkload {
    let imports = interfaces
        .iter()
        .map(|interface| format!(r#"(import "{interface}" (instance (export "f" (func))))"#))
        .collect::<String>();
    let wat = format!("(component {imports})");
    UnresolvedWorkload::new(
        "contracts",
        "contracts",
        "test",
        as_service.then(|| service(&wat)),
        if as_service {
            vec![]
        } else {
            vec![component("caller", &wat)]
        },
        interfaces
            .iter()
            .map(|interface| WitInterface::from(*interface))
            .collect(),
    )
}

#[tokio::test]
async fn every_failed_plugin_callback_releases_component_and_service_bindings() -> anyhow::Result<()>
{
    for callback in [Callback::Bind, Callback::Item, Callback::Resolved] {
        for as_service in [false, true] {
            for journaled in [false, true] {
                let events = Arc::default();
                let mut plugin = RecordingPlugin::new("recording", API, &events);
                plugin.fail = Some(callback);
                let plugins =
                    HashMap::from([("recording", Arc::new(plugin) as Arc<dyn HostPlugin>)]);
                let resources = WorkloadResources::default();
                let error = requesting(&[API], as_service)
                    .resolve_for_start(
                        Some(&plugins),
                        &Default::default(),
                        &crate::host::HostRef::detached(),
                        &Default::default(),
                        journaled.then_some(&resources),
                    )
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("refused"), "{error:#}");
                if journaled {
                    assert!(
                        !events
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|e| e.ends_with(":Unbind"))
                    );
                    resources.release("contracts").await?;
                    resources.release("contracts").await?;
                }
                assert_eq!(
                    events
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|e| e.ends_with(":Unbind"))
                        .count(),
                    1,
                    "{callback:?}, service={as_service}, journaled={journaled}"
                );
            }
        }
    }
    Ok(())
}

/// A stop removes the workload's scratch at once, while something such as a
/// plugin still holds the workload.
#[tokio::test]
async fn release_removes_scratch_while_the_workload_is_held() -> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let resources = WorkloadResources::default();
    let mut resolved = requesting(&[], false)
        .with_scratch(Some(scratch))
        .resolve_for_start(
            None,
            &Default::default(),
            &crate::host::HostRef::detached(),
            &Default::default(),
            Some(&resources),
        )
        .await?;
    resources.commit(&mut resolved);
    WorkloadResources::for_teardown(&resolved)
        .release("contracts")
        .await?;
    assert!(
        !dir.exists(),
        "the stop left the scratch to the last handle"
    );
    Ok(())
}

/// A stop removes the scratch after the plugins are unbound, as the unjournaled
/// teardown does, and also when a plugin unbind fails.
#[tokio::test]
async fn release_removes_scratch_after_unbinding_even_on_failure() -> anyhow::Result<()> {
    for fail in [false, true] {
        let tmp = crate::engine::scratch::test_root()?;
        let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
        let dir = scratch.path().to_path_buf();
        let events = Arc::default();
        let mut plugin = RecordingPlugin::new("recording", API, &events);
        plugin.scratch = Some(dir.clone());
        if fail {
            plugin.unbind_failures.store(1, Ordering::SeqCst);
        }
        let plugin = Arc::new(plugin);
        let registered = HashMap::from([("recording", Arc::clone(&plugin) as Arc<dyn HostPlugin>)]);
        let resources = WorkloadResources::default();
        let mut resolved = requesting(&[API], false)
            .with_scratch(Some(scratch))
            .resolve_for_start(
                Some(&registered),
                &Default::default(),
                &crate::host::HostRef::detached(),
                &Default::default(),
                Some(&resources),
            )
            .await?;
        resources.commit(&mut resolved);
        let released = WorkloadResources::for_teardown(&resolved)
            .release("contracts")
            .await;
        plugin.kept.lock().unwrap().take();
        assert_eq!(released.is_err(), fail, "{released:?}");
        assert_eq!(
            *plugin.saw_scratch.lock().unwrap(),
            Some(true),
            "fail={fail}: the scratch was gone before the plugin was unbound"
        );
        assert!(!dir.exists(), "fail={fail}: the stop left the scratch");
    }
    Ok(())
}

/// A plugin may keep the workload it is handed. When the resolve fails after
/// that, the kept copy reads as released and its scratch is gone.
#[tokio::test]
async fn failed_resolve_releases_the_workload_a_plugin_kept() -> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let events = Arc::default();
    let mut plugin = RecordingPlugin::new("recording", API, &events);
    plugin.fail = Some(Callback::Resolved);
    let plugin = Arc::new(plugin);
    let plugins = HashMap::from([("recording", Arc::clone(&plugin) as Arc<dyn HostPlugin>)]);
    requesting(&[API], false)
        .with_scratch(Some(scratch))
        .resolve(
            Some(&plugins),
            &Default::default(),
            &crate::host::HostRef::detached(),
            &Default::default(),
        )
        .await
        .unwrap_err();
    let kept = plugin
        .kept
        .lock()
        .unwrap()
        .take()
        .expect("the plugin was handed the workload");
    assert!(
        kept.released(),
        "the failed resolve left the workload open to dispatch"
    );
    assert!(
        !dir.exists(),
        "the failed resolve left the scratch to the last handle"
    );
    Ok(())
}

async fn journaled_workload(
    plugins: &[Arc<RecordingPlugin>],
    scratch: Option<Arc<crate::engine::scratch::ScratchDir>>,
) -> anyhow::Result<(ResolvedWorkload, WorkloadResources)> {
    let registered = plugins
        .iter()
        .map(|p| (p.id, Arc::clone(p) as Arc<dyn HostPlugin>))
        .collect();
    let interfaces = plugins.iter().map(|p| p.interface).collect::<Vec<_>>();
    let resources = WorkloadResources::default();
    let mut resolved = requesting(&interfaces, false)
        .with_scratch(scratch)
        .resolve_for_start(
            Some(&registered),
            &Default::default(),
            &crate::host::HostRef::detached(),
            &Default::default(),
            Some(&resources),
        )
        .await?;
    resources.commit(&mut resolved);
    Ok((resolved, resources))
}

#[tokio::test]
async fn concurrent_cleanup_retries_only_the_failed_plugin_in_reverse_bind_order()
-> anyhow::Result<()> {
    let events = Arc::default();
    let first = Arc::new(RecordingPlugin::new("first", API, &events));
    let last = Arc::new(RecordingPlugin::new("last", MIDDLE, &events));
    last.unbind_failures.store(1, Ordering::SeqCst);
    let (resolved, _) = journaled_workload(&[first, last], None).await?;
    assert_eq!(resolved.teardown_bindings.len(), 2);
    let resources = WorkloadResources::for_teardown(&resolved);
    events.lock().unwrap().clear();
    let (first, second) = tokio::join!(
        resources.release("contracts"),
        resources.release("contracts")
    );
    assert!(first.is_err());
    second?;
    resources.release("contracts").await?;
    assert_eq!(
        *events.lock().unwrap(),
        ["last:Unbind", "first:Unbind", "last:Unbind"]
    );
    assert!(resolved.released());
    Ok(())
}

/// A cleanup cancelled while a plugin unbinds keeps what is left, the scratch
/// among it: the retry removes the scratch while a clone of the workload is held.
#[tokio::test]
async fn cancelled_cleanup_retains_the_unfinished_binding_and_scratch() -> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let events = Arc::default();
    let first = Arc::new(RecordingPlugin::new("first", API, &events));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let mut last = RecordingPlugin::new("last", MIDDLE, &events);
    last.unbind_gate = Some(Arc::clone(&gate));
    let last = Arc::new(last);
    let (resolved, resources) =
        journaled_workload(&[first, Arc::clone(&last)], Some(scratch)).await?;
    events.lock().unwrap().clear();
    let task = tokio::spawn({
        let resources = resources.clone();
        async move { resources.release("contracts").await }
    });
    tokio::time::timeout(Duration::from_secs(5), last.entered.notified()).await?;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    gate.add_permits(1);
    resources.release("contracts").await?;
    assert_eq!(*events.lock().unwrap(), ["last:Unbind", "first:Unbind"]);
    assert!(resolved.released());
    assert!(
        !dir.exists(),
        "the retry lost the scratch while a clone of the workload held it"
    );
    Ok(())
}

/// Holds a scratch's removal from another thread, as a large directory would.
struct SlowRemoval {
    finish: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl SlowRemoval {
    fn start(scratch: &Arc<crate::engine::scratch::ScratchDir>) -> Self {
        let (held, is_held) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        // The lock alone, so the test may still drop the last handle.
        let lock = scratch.removal_lock();
        let thread = std::thread::spawn(move || {
            let _removal = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held.send(()).unwrap();
            // Bounded, so a removal run on the worker ends as a finished wait.
            let _ = finished.recv_timeout(Duration::from_secs(5));
        });
        is_held.recv().unwrap();
        Self { finish, thread }
    }

    fn finish(self) {
        let _ = self.finish.send(());
        self.thread.join().unwrap();
    }
}

pub(crate) async fn gone(dir: &std::path::Path) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while dir.exists() {
        if tokio::time::Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

/// A stop removes the scratch on the blocking pool; a cancelled stop's removal
/// still finishes while a clone is held, and the retry removes nothing again.
#[tokio::test]
async fn a_stop_removes_scratch_off_the_worker_and_a_cancelled_removal_finishes()
-> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let (_held, resources) = journaled_workload(&[], Some(Arc::clone(&scratch))).await?;
    let slow = SlowRemoval::start(&scratch);
    let waited =
        tokio::time::timeout(Duration::from_millis(500), resources.release("contracts")).await;
    assert!(
        waited.is_err(),
        "the stop held its worker through the removal"
    );
    assert!(dir.exists());
    slow.finish();
    assert!(
        gone(&dir).await,
        "the cancelled stop's removal never finished"
    );
    std::fs::create_dir(&dir)?;
    std::fs::write(dir.join("data"), "the next workload's")?;
    resources.release("contracts").await?;
    assert!(
        dir.join("data").exists(),
        "the retried stop removed the directory again"
    );
    assert!(resources.state.lock().unwrap().scratch.is_none());
    Ok(())
}

/// Dropping the last handle on a runtime leaves the removal to the blocking
/// pool, which holds the host directory until the removal finishes.
#[tokio::test]
async fn dropping_the_last_handle_removes_scratch_off_the_worker() -> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let host = dir.parent().expect("the host directory").to_path_buf();
    let slow = SlowRemoval::start(&scratch);
    let started = std::time::Instant::now();
    drop(scratch);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the drop held its worker through the removal"
    );
    assert!(
        dir.exists(),
        "the host directory went before the drop's removal ran"
    );
    slow.finish();
    assert!(gone(&dir).await, "the drop's removal never finished");
    assert!(gone(&host).await, "the removal never let go of the root");
    Ok(())
}

/// A failed scratch removal stays a pending step, and the retried stop removes it.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_scratch_removal_stays_pending_for_the_retry() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    std::fs::create_dir(dir.join("sub"))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))?;
    let (_held, resources) = journaled_workload(&[], Some(scratch)).await?;
    let first = resources.release("contracts").await;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    first?;
    if !dir.exists() {
        return Ok(()); // root ignores the mode
    }
    assert!(resources.state.lock().unwrap().scratch.is_some());
    resources.release("contracts").await?;
    assert!(
        !dir.exists(),
        "the failed removal was dropped from the journal"
    );
    assert!(resources.state.lock().unwrap().scratch.is_none());
    Ok(())
}

/// Stands in for the volume handles a live workload holds open, which Windows
/// will not remove a directory under: read-only until this drops with the
/// workload's last handle, and the removal then takes a while.
#[cfg(unix)]
struct HeldOpen(Arc<crate::engine::scratch::ScratchDir>);

#[cfg(unix)]
impl HostPlugin for HeldOpen {
    fn id(&self) -> &'static str {
        "held-open"
    }
    fn world(&self) -> WitWorld {
        WitWorld::default()
    }
}

#[cfg(unix)]
impl HeldOpen {
    fn new(scratch: Arc<crate::engine::scratch::ScratchDir>) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        Self(scratch)
    }
}

#[cfg(unix)]
impl Drop for HeldOpen {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(self.0.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let slow = SlowRemoval::start(&self.0);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            slow.finish();
        });
    }
}

/// Adds a [`HeldOpen`] to the workload's component as plugin state, so it drops
/// with the workload's components.
#[cfg(unix)]
#[derive(Default)]
struct HoldsScratchOpen {
    scratch: Mutex<Option<Arc<crate::engine::scratch::ScratchDir>>>,
    dir: Mutex<Option<std::path::PathBuf>>,
}

#[cfg(unix)]
#[async_trait::async_trait]
impl HostPlugin for HoldsScratchOpen {
    fn id(&self) -> &'static str {
        "holds-scratch-open"
    }
    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::new(),
            exports: HashSet::from([WitInterface::from(API)]),
        }
    }
    async fn on_workload_bind(
        &self,
        workload: &UnresolvedWorkload,
        _: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        *self.dir.lock().unwrap() = workload.scratch.as_ref().map(|s| s.path().to_path_buf());
        *self.scratch.lock().unwrap() = workload.scratch.clone();
        Ok(())
    }
    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        _: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        if let Some(scratch) = self.scratch.lock().unwrap().take() {
            item.add_plugin("held-open", Arc::new(HeldOpen::new(scratch)));
        }
        item.linker()?
            .instance(API)?
            .func_wrap("f", |_, (): ()| Ok(()))?;
        Ok(())
    }
}

/// A stop returns once the scratch is gone, also where the workload's own open
/// handles block the removal until they close, as on Windows.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_removes_scratch_its_own_handles_held_open() -> anyhow::Result<()> {
    use crate::host::HostApi as _;
    let tmp = crate::engine::scratch::test_root()?;
    let plugin = Arc::new(HoldsScratchOpen::default());
    let host = crate::host::HostBuilder::new()
        .with_engine(
            crate::engine::Engine::builder()
                .with_scratch_root(tmp.path())
                .build()?,
        )
        .with_plugin(Arc::clone(&plugin) as Arc<dyn HostPlugin>)?
        .build()?;
    let wat = format!(r#"(component (import "{API}" (instance (export "f" (func)))))"#);
    let started = host
        .workload_start(crate::types::WorkloadStartRequest {
            workload_id: "held-open".to_string(),
            workload: crate::types::Workload {
                owner: None,
                namespace: "test".to_string(),
                name: "held-open".to_string(),
                annotations: HashMap::new(),
                service: None,
                components: vec![crate::types::Component {
                    name: "caller".to_string(),
                    bytes: wat::parse_str(&wat)?.into(),
                    ..Default::default()
                }],
                host_interfaces: vec![WitInterface::from(API)],
                volumes: vec![crate::types::Volume {
                    name: "scratch".to_string(),
                    volume_type: crate::types::VolumeType::EmptyDir(
                        crate::types::EmptyDirVolume {},
                    ),
                }],
            },
        })
        .await?;
    assert_eq!(
        started.workload_status.workload_state,
        crate::types::WorkloadState::Running,
        "{}",
        started.workload_status.message
    );
    let dir = plugin
        .dir
        .lock()
        .unwrap()
        .clone()
        .expect("the workload's scratch");
    host.workload_stop(crate::types::WorkloadStopRequest {
        workload_id: "held-open".to_string(),
    })
    .await?;
    assert!(
        !dir.exists(),
        "the stop returned before the workload's scratch was removed"
    );
    Ok(())
}

/// A rolled-back resolve removes the scratch on the blocking pool too, and a
/// removal whose resolve is cancelled still finishes.
#[tokio::test]
async fn a_rollback_removes_scratch_off_the_worker_and_a_cancelled_removal_finishes()
-> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let events = Arc::default();
    let mut plugin = RecordingPlugin::new("recording", API, &events);
    plugin.fail = Some(Callback::Resolved);
    let plugins = HashMap::from([("recording", Arc::new(plugin) as Arc<dyn HostPlugin>)]);
    let slow = SlowRemoval::start(&scratch);
    let waited = tokio::time::timeout(
        Duration::from_millis(500),
        requesting(&[API], false)
            .with_scratch(Some(scratch))
            .resolve(
                Some(&plugins),
                &Default::default(),
                &crate::host::HostRef::detached(),
                &Default::default(),
            ),
    )
    .await;
    assert!(
        waited.is_err(),
        "the rollback held its worker through the removal"
    );
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.ends_with(":Unbind")),
        "the rollback never reached the removal"
    );
    slow.finish();
    assert!(
        gone(&dir).await,
        "the cancelled rollback's removal never finished"
    );
    Ok(())
}

#[test]
fn trigger_ingresses_match_the_claims_and_receive_fresh_channels() -> anyhow::Result<()> {
    use crate::host::trigger_service::Ingress;
    for http in [false, true] {
        for messaging in [false, true] {
            for guest in [false, true] {
                let calls = Arc::new(ServiceCalls::default());
                let _claim = guest.then(|| calls.claim()).transpose()?;
                calls.mark_started();
                let (first, http_before, messaging_before) =
                    build_trigger_ingresses(http, messaging, &calls);
                assert_eq!(
                    first
                        .iter()
                        .filter(|i| matches!(i, Ingress::Http(_)))
                        .count(),
                    usize::from(http)
                );
                assert_eq!(
                    first
                        .iter()
                        .filter(|i| matches!(i, Ingress::Messaging(_)))
                        .count(),
                    usize::from(messaging)
                );
                assert_eq!(
                    first
                        .iter()
                        .filter(|i| matches!(i, Ingress::Guest(_)))
                        .count(),
                    usize::from(guest)
                );
                let (second, http_after, messaging_after) =
                    build_trigger_ingresses(http, messaging, &calls);
                assert_eq!(second.len(), first.len());
                drop(first);
                if http {
                    let before = http_before.unwrap();
                    let after = http_after.unwrap();
                    assert!(before.is_closed());
                    assert!(!after.is_closed());
                    assert!(!before.same_channel(&after));
                    assert_eq!(after.capacity(), INGRESS_BACKLOG);
                } else {
                    assert!(http_before.is_none() && http_after.is_none());
                }
                if messaging {
                    let before = messaging_before.unwrap();
                    let after = messaging_after.unwrap();
                    assert!(before.is_closed());
                    assert!(!after.is_closed());
                    assert!(!before.same_channel(&after));
                    assert_eq!(after.capacity(), INGRESS_BACKLOG);
                } else {
                    assert!(messaging_before.is_none() && messaging_after.is_none());
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Outcome {
    Success,
    Error,
    Trap,
}

type ServiceRuns = Arc<Mutex<Vec<(String, u32, String)>>>;

fn p3_service(
    outcome: Outcome,
    restarts: u64,
) -> (WorkloadService, ServiceRuns, Arc<tokio::sync::Notify>) {
    let mut service = service(
        r#"(component
        (import "test:workload/probe@0.1.0" (instance $host
            (export "probe" (func (param "count" u32) (result u32)))))
        (alias export $host "probe" (func $probe))
        (core func $probe (canon lower (func $probe)))
        (core func $return (canon task.return (result (result))))
        (core func $reply (canon task.return (result u32)))
        (core module $m
            (import "host" "probe" (func $probe (param i32) (result i32)))
            (import "host" "return" (func $return (param i32)))
            (import "host" "reply" (func $reply (param i32)))
            (global $count (mut i32) i32.const 0)
            (func $next (result i32)
                global.get $count i32.const 1 i32.add global.set $count global.get $count)
            (func (export "run") (result i32)
                call $next call $probe call $return i32.const 0)
            (func (export "f") (result i32)
                call $next call $reply i32.const 0)
            (func (export "callback") (param i32 i32 i32) (result i32) unreachable))
        (core instance $m (instantiate $m (with "host" (instance
            (export "probe" (func $probe)) (export "return" (func $return)) (export "reply" (func $reply))))))
        (func $run async (result (result)) (canon lift (core func $m "run")
            async (callback (core func $m "callback"))))
        (instance $cli (export "run" (func $run)))
        (export "wasi:cli/run@0.3.0" (instance $cli))
        (func $f async (result u32) (canon lift (core func $m "f")
            async (callback (core func $m "callback"))))
        (instance $api (export "f" (func $f)))
        (export "test:workload/api@0.1.0" (instance $api)))"#,
    );
    service.max_restarts = restarts;
    let runs: ServiceRuns = Arc::default();
    let entered = Arc::new(tokio::sync::Notify::new());
    service
        .metadata
        .linker()
        .unwrap()
        .instance("test:workload/probe@0.1.0")
        .unwrap()
        .func_wrap("probe", {
            let runs = Arc::clone(&runs);
            let entered = Arc::clone(&entered);
            move |ctx, (count,): (u32,)| -> wasmtime::Result<(u32,)> {
                let identity = ctx
                    .data()
                    .executed
                    .identity()
                    .map(|i| i.component.to_string())
                    .unwrap_or_default();
                runs.lock().unwrap().push((
                    ctx.data().active_ctx.store_id.to_string(),
                    count,
                    identity,
                ));
                entered.notify_one();
                match outcome {
                    Outcome::Success => Ok((0,)),
                    Outcome::Error => Ok((1,)),
                    Outcome::Trap => Err(wasmtime::format_err!("service probe trapped")),
                }
            }
        })
        .unwrap();
    (service, runs, entered)
}

async fn join_service(
    resolved: &mut ResolvedWorkload,
    handle: Arc<JoinHandle<()>>,
) -> anyhow::Result<Result<(), tokio::task::JoinError>> {
    resolved.service_mut().unwrap().handle = None;
    let handle =
        Arc::try_unwrap(handle).map_err(|_| anyhow::anyhow!("service task is still shared"))?;
    Ok(tokio::time::timeout(Duration::from_secs(5), handle).await?)
}

#[tokio::test]
async fn p3_errors_and_traps_spend_the_restart_budget_on_fresh_metered_stores() -> anyhow::Result<()>
{
    for outcome in [Outcome::Error, Outcome::Trap] {
        for trigger in [false, true] {
            for budget in [0, 1, 3] {
                let (service, runs, _) = p3_service(outcome, budget);
                let mut resolved = resolve(Some(service), []).await?;
                let _claim = trigger
                    .then(|| resolved.claim_service_dispatch())
                    .transpose()?;
                let handle = resolved
                    .execute_service()
                    .await?
                    .context("service task missing")?;
                join_service(&mut resolved, handle).await??;
                let runs = runs.lock().unwrap();
                assert_eq!(runs.len(), budget as usize + 1);
                let stores = runs.iter().map(|(id, _, _)| id).collect::<HashSet<_>>();
                assert_eq!(stores.len(), runs.len());
                assert!(
                    runs.iter()
                        .all(|(_, count, identity)| *count == 1 && identity == "service")
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn successful_p3_commands_finish_without_restarting() -> anyhow::Result<()> {
    let (service, runs, _) = p3_service(Outcome::Success, 3);
    let mut resolved = resolve(Some(service), []).await?;
    let handle = resolved
        .execute_service()
        .await?
        .context("service task missing")?;
    join_service(&mut resolved, handle).await??;
    assert_eq!(runs.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_successful_claimed_service_stays_alive_until_teardown() -> anyhow::Result<()> {
    let (service, runs, entered) = p3_service(Outcome::Success, 3);
    let id = service.id().to_string();
    let mut resolved = resolve(Some(service), []).await?;
    let claim = resolved.claim_service_dispatch()?;
    let handle = resolved
        .execute_service()
        .await?
        .context("service task missing")?;
    tokio::time::timeout(Duration::from_secs(5), entered.notified()).await?;
    assert!(!handle.is_finished());
    assert!(resolved.dispatch_target(&id, "late-plugin").await.is_err());
    drop(claim);
    assert!(!handle.is_finished());
    resolved.begin_teardown();
    assert!(
        join_service(&mut resolved, handle)
            .await?
            .unwrap_err()
            .is_cancelled()
    );
    assert!(resolved.released());
    assert_eq!(runs.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn absent_and_p2_services_refuse_dispatch_claims() -> anyhow::Result<()> {
    let mut absent = resolve(None, []).await?;
    assert!(absent.execute_service().await?.is_none());
    assert!(
        absent
            .claim_service_dispatch()
            .err()
            .unwrap()
            .to_string()
            .contains("no service")
    );
    let p2 = service("(component)");
    let id = p2.id().to_string();
    let resolved = resolve(Some(p2), []).await?;
    assert!(resolved.is_service_item(&id));
    let error = resolved
        .dispatch_target(&id, "p2-plugin")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("p2 service"));
    Ok(())
}

#[cfg(feature = "host-component-plugins")]
fn actual_function(component: &Component) -> wasmtime::component::types::ComponentFunc {
    let (ComponentItem::ComponentInstance(instance), _) = component.get_export(None, API).unwrap()
    else {
        panic!("interface missing")
    };
    instance
        .exports(engine())
        .find_map(|(name, item)| match item.ty {
            ComponentItem::ComponentFunc(function) if name == "f" => Some(function),
            _ => None,
        })
        .unwrap()
}

#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn component_export_routes_execute_the_function_the_callee_declares() -> anyhow::Result<()> {
    use wasmtime::component::Val;
    let callee = component("callee", EXPORTER);
    let id = callee.id().to_string();
    let function = actual_function(callee.component());
    let params = function.params().map(|(_, ty)| ty).collect::<Vec<_>>();
    let results = function.results().collect::<Vec<_>>();
    let resolved = resolve(None, [callee, component("caller", "(component)")]).await?;
    let caller = resolved
        .components
        .read()
        .await
        .values()
        .find(|c| c.name() == "caller")
        .unwrap()
        .id()
        .to_string();
    let funcs = [ExternalCallFunc {
        name: "f",
        param_tys: &params,
        result_tys: &results,
    }];
    let routes = resolved
        .external_export_invocations(&id, API, &funcs)
        .await?;
    let route = &routes["f"];
    let mut store = resolved.new_store(&caller).await?;
    let values = tokio::time::timeout(
        Duration::from_secs(5),
        store.run_concurrent(async |accessor| {
            let mut values = [Val::U32(0)];
            invoke_linked_async_export(accessor, &[], &mut values, route).await?;
            Ok::<_, wasmtime::Error>(values)
        }),
    )
    .await???;
    assert!(matches!(values, [Val::U32(42)]));
    match resolved
        .item_exporting(&id, &WitInterface::from("test:workload/api"))
        .await
    {
        ItemExport::Component { name, export } => {
            assert_eq!(name.as_ref(), "callee");
            assert_eq!(export.as_ref(), API);
        }
        _ => panic!("component export missing"),
    }
    Ok(())
}

#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn service_export_routes_share_the_running_instance() -> anyhow::Result<()> {
    use wasmtime::component::Val;
    let (service, runs, entered) = p3_service(Outcome::Success, 0);
    let id = service.id().to_string();
    let function = actual_function(service.component());
    let results = function.results().collect::<Vec<_>>();
    let caller = component("caller", "(component)");
    let caller_id = caller.id().to_string();
    let mut resolved = resolve(Some(service), [caller]).await?;
    assert!(
        matches!(resolved.item_exporting(&id, &WitInterface::from("test:workload/api")).await,
        ItemExport::Service { export } if export.as_ref() == API)
    );
    let claim = resolved.claim_service_dispatch()?;
    let funcs = [ExternalCallFunc {
        name: "f",
        param_tys: &[],
        result_tys: &results,
    }];
    let routes = resolved.service_export_invocations(&claim, API, &funcs)?;
    let route = &routes["f"];
    let handle = resolved
        .execute_service()
        .await?
        .context("service task missing")?;
    tokio::time::timeout(Duration::from_secs(5), entered.notified()).await?;
    let mut store = resolved.new_store(&caller_id).await?;
    for expected in [2, 3] {
        let values = tokio::time::timeout(
            Duration::from_secs(5),
            store.run_concurrent(async |accessor| {
                let mut values = [Val::U32(0)];
                invoke_linked_async_export(accessor, &[], &mut values, route).await?;
                Ok::<_, wasmtime::Error>(values)
            }),
        )
        .await???;
        assert!(matches!(values, [Val::U32(value)] if value == expected));
    }
    assert_eq!(runs.lock().unwrap().len(), 1);
    resolved.begin_teardown();
    assert!(
        join_service(&mut resolved, handle)
            .await?
            .unwrap_err()
            .is_cancelled()
    );
    Ok(())
}

#[tokio::test]
async fn plugin_selection_is_stable_across_registration_orders() -> anyhow::Result<()> {
    for reverse in [false, true] {
        let events = Arc::default();
        let first = Arc::new(RecordingPlugin::new("a-provider", API, &events));
        let last = Arc::new(RecordingPlugin::new("z-provider", API, &events));
        let mut registered = HashMap::new();
        let order = if reverse {
            [last, first]
        } else {
            [first, last]
        };
        for plugin in order {
            registered.insert(plugin.id, plugin as Arc<dyn HostPlugin>);
        }
        requesting(&[API], false)
            .resolve(
                Some(&registered),
                &Default::default(),
                &crate::host::HostRef::detached(),
                &Default::default(),
            )
            .await?;
        assert_eq!(
            *events.lock().unwrap(),
            ["a-provider:Bind", "a-provider:Item", "a-provider:Resolved"]
        );
    }
    Ok(())
}

#[tokio::test]
async fn wasi_overrides_bind_last_and_restore_shadowing_after_an_error() -> anyhow::Result<()> {
    let events = Arc::default();
    let native = Arc::new(RecordingPlugin::new("z-native", API, &events));
    let mut overriding = RecordingPlugin::new("a-override", MIDDLE, &events);
    overriding
        .overrides
        .imports
        .insert(WitInterface::from("wasi:clocks/monotonic-clock@0.2.0"));
    overriding.fail = Some(Callback::Item);
    let registered = HashMap::from([
        ("a-override", Arc::new(overriding) as Arc<dyn HostPlugin>),
        ("z-native", native as Arc<dyn HostPlugin>),
    ]);
    let mut unresolved = requesting(&[API, MIDDLE], false);
    assert!(
        unresolved
            .bind_plugins(&registered, &Default::default())
            .await
            .is_err()
    );
    assert_eq!(
        *events.lock().unwrap(),
        [
            "z-native:Bind",
            "z-native:Item",
            "a-override:Bind",
            "a-override:Item",
            "a-override:Unbind",
            "z-native:Unbind"
        ]
    );
    let metadata = &mut unresolved.components.values_mut().next().unwrap().metadata;
    let duplicate = metadata
        .linker()?
        .instance(API)?
        .func_wrap("f", |_, (): ()| Ok(()));
    assert!(
        duplicate.is_err(),
        "override shadowing leaked into the next bind"
    );
    Ok(())
}

#[derive(Default)]
struct RecordingHttp {
    resolved: Mutex<Vec<String>>,
    /// A clone of the workload kept while the route is registered, as a
    /// router keeps it; cleared on a successful workload unbind.
    kept: Mutex<Option<ResolvedWorkload>>,
    unbinds: AtomicUsize,
    /// How many unbinds fail before one succeeds.
    unbind_failures: AtomicUsize,
    service_http_unbinds: AtomicUsize,
    service_http_unbind_failures: AtomicUsize,
    service_messaging_unbinds: AtomicUsize,
    service_messaging_unbind_failures: AtomicUsize,
    fail_resolved: bool,
}

#[async_trait::async_trait]
impl crate::host::http::HostHandler for RecordingHttp {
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
        workload: &ResolvedWorkload,
        id: &str,
    ) -> anyhow::Result<()> {
        let components = workload.components.read().await;
        let component = &components[id];
        assert!(component.is_sealed());
        self.resolved
            .lock()
            .unwrap()
            .push(component.name().to_string());
        *self.kept.lock().unwrap() = Some(workload.clone());
        ensure!(!self.fail_resolved, "HTTP registration refused");
        Ok(())
    }
    async fn on_workload_unbind(&self, _: &str) -> anyhow::Result<()> {
        self.unbinds.fetch_add(1, Ordering::SeqCst);
        let failing = self
            .unbind_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        ensure!(failing.is_err(), "HTTP unbind refused");
        self.kept.lock().unwrap().take();
        Ok(())
    }
    async fn on_service_http_unbind(&self, _: &str) -> anyhow::Result<()> {
        self.service_http_unbinds.fetch_add(1, Ordering::SeqCst);
        let failing =
            self.service_http_unbind_failures
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        ensure!(failing.is_err(), "service HTTP unbind refused");
        Ok(())
    }
    async fn on_trigger_service_messaging_unbind(&self, _: &str) -> anyhow::Result<()> {
        self.service_messaging_unbinds
            .fetch_add(1, Ordering::SeqCst);
        let failing = self.service_messaging_unbind_failures.try_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |n| n.checked_sub(1),
        );
        ensure!(failing.is_err(), "service messaging unbind refused");
        Ok(())
    }
    fn outgoing_request(
        &self,
        workload: &str,
        request: hyper::Request<wasmtime_wasi_http::WasiBody>,
        options: Option<wasmtime_wasi_http::RequestOptions>,
        future: crate::host::http::RequestIoFuture,
        allowed_hosts: &[crate::host::allowed_hosts::AllowedHost],
    ) -> crate::host::http::SendFuture {
        crate::host::http::HostHandler::outgoing_request(
            &crate::host::http::NullServer::default(),
            workload,
            request,
            options,
            future,
            allowed_hosts,
        )
    }
}

#[tokio::test]
async fn http_registration_uses_manifest_order_and_failed_registration_rolls_back_plugins()
-> anyhow::Result<()> {
    for fail in [false, true] {
        let events = Arc::default();
        let plugin = Arc::new(RecordingPlugin::new("recording", API, &events));
        let plugins = HashMap::from([("recording", plugin as Arc<dyn HostPlugin>)]);
        let wat = r#"(component
            (import "test:workload/api@0.1.0" (instance (export "f" (func))))
            (instance $http)
            (export "wasi:http/incoming-handler@0.2.0" (instance $http)))"#;
        let mut first = component("manifest-first", wat);
        first.metadata.id = Arc::from("z-first");
        let mut second = component("map-first", wat);
        second.metadata.id = Arc::from("a-second");
        let recording = Arc::new(RecordingHttp {
            fail_resolved: fail,
            ..Default::default()
        });
        let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
        let resources = WorkloadResources::default();
        let result = UnresolvedWorkload::new(
            "contracts",
            "contracts",
            "test",
            None,
            [first, second],
            vec![
                WitInterface::from(API),
                WitInterface::from("wasi:http/incoming-handler@0.2.0"),
            ],
        )
        .resolve_for_start(
            Some(&plugins),
            &Default::default(),
            &crate::host::HostRef::from_handler(&handler),
            &Default::default(),
            Some(&resources),
        )
        .await;
        assert_eq!(*recording.resolved.lock().unwrap(), ["manifest-first"]);
        if fail {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("HTTP registration refused")
            );
        } else {
            assert_eq!(result?.component_count(), 2);
        }
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.ends_with(":Unbind"))
        );
        resources.release("contracts").await?;
        resources.release("contracts").await?;
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.ends_with(":Unbind"))
                .count(),
            1
        );
        assert_eq!(recording.unbinds.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

/// A stop whose HTTP unbind fails keeps the scratch, since the route still
/// serves requests from it; the retried stop removes it once the route is gone.
#[tokio::test]
async fn a_failed_http_unbind_keeps_the_scratch_for_the_retry() -> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let recording = Arc::new(RecordingHttp::default());
    recording.unbind_failures.store(1, Ordering::SeqCst);
    let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
    let http = r#"(component
        (instance $http)
        (export "wasi:http/incoming-handler@0.2.0" (instance $http)))"#;
    let resources = WorkloadResources::default();
    let mut resolved = UnresolvedWorkload::new(
        "contracts",
        "contracts",
        "test",
        None,
        [component("served", http)],
        vec![WitInterface::from("wasi:http/incoming-handler@0.2.0")],
    )
    .with_scratch(Some(scratch))
    .resolve_for_start(
        None,
        &Default::default(),
        &crate::host::HostRef::from_handler(&handler),
        &Default::default(),
        Some(&resources),
    )
    .await?;
    resources.commit(&mut resolved);
    assert_eq!(*recording.resolved.lock().unwrap(), ["served"]);

    let stopped = resources.release("contracts").await;
    assert!(stopped.is_err(), "{stopped:?}");
    assert!(
        dir.exists(),
        "the stop removed the scratch while the route was still registered"
    );
    resources.release("contracts").await?;
    assert_eq!(recording.unbinds.load(Ordering::SeqCst), 2);
    assert!(!dir.exists(), "the retried stop left the scratch");
    Ok(())
}

/// The unjournaled teardown unbinds HTTP too: the rollback of a failed HTTP
/// registration, and a direct release as a failed workload gets.
#[tokio::test]
async fn the_unjournaled_teardown_unbinds_http() -> anyhow::Result<()> {
    for fail_registration in [true, false] {
        let recording = Arc::new(RecordingHttp {
            fail_resolved: fail_registration,
            ..Default::default()
        });
        let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
        let http = r#"(component
            (instance $http)
            (export "wasi:http/incoming-handler@0.2.0" (instance $http)))"#;
        let resolved = UnresolvedWorkload::new(
            "contracts",
            "contracts",
            "test",
            None,
            [component("served", http)],
            vec![WitInterface::from("wasi:http/incoming-handler@0.2.0")],
        )
        .resolve(
            None,
            &Default::default(),
            &crate::host::HostRef::from_handler(&handler),
            &Default::default(),
        )
        .await;
        assert_eq!(resolved.is_err(), fail_registration);
        if let Ok(resolved) = resolved {
            resolved.release_unjournaled().await?;
        }
        assert_eq!(
            recording.unbinds.load(Ordering::SeqCst),
            1,
            "fail_registration={fail_registration}: the route was left registered"
        );
    }
    Ok(())
}

/// Unjournaled teardown makes one HTTP unbind attempt and keeps scratch when
/// the route refuses it, both on direct release and while rolling back.
#[tokio::test]
async fn a_failed_http_unbind_in_unjournaled_teardown_keeps_scratch_until_route_drops()
-> anyhow::Result<()> {
    for fail_registration in [false, true] {
        let tmp = crate::engine::scratch::test_root()?;
        let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
        let dir = scratch.path().to_path_buf();
        let recording = Arc::new(RecordingHttp {
            fail_resolved: fail_registration,
            ..Default::default()
        });
        recording.unbind_failures.store(1, Ordering::SeqCst);
        let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
        let http = r#"(component
            (instance $http)
            (export "wasi:http/incoming-handler@0.2.0" (instance $http)))"#;
        let resolved = UnresolvedWorkload::new(
            "contracts",
            "contracts",
            "test",
            None,
            [component("served", http)],
            vec![WitInterface::from("wasi:http/incoming-handler@0.2.0")],
        )
        .with_scratch(Some(scratch))
        .resolve(
            None,
            &Default::default(),
            &crate::host::HostRef::from_handler(&handler),
            &Default::default(),
        )
        .await;
        assert_eq!(resolved.is_err(), fail_registration);
        if let Ok(ref resolved) = resolved {
            let result = resolved.release_unjournaled().await;
            if !fail_registration {
                assert!(result.is_err(), "failed HTTP unbind should be returned");
            }
        }
        assert_eq!(
            recording.unbinds.load(Ordering::SeqCst),
            1,
            "fail_registration={fail_registration}: unjournaled teardown retried a failed HTTP unbind"
        );
        assert!(
            dir.exists(),
            "fail_registration={fail_registration}: scratch was removed while HTTP remained bound"
        );
        recording.kept.lock().unwrap().take();
        drop(resolved);
        assert!(
            gone(&dir).await,
            "fail_registration={fail_registration}: scratch was not removed after the last handle dropped"
        );
    }
    Ok(())
}

/// A handler that never accepts unbind must not make rollback retry forever.
#[tokio::test]
async fn resolve_returns_registration_error_when_http_unbind_keeps_failing() -> anyhow::Result<()> {
    let tmp = crate::engine::scratch::test_root()?;
    let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
    let dir = scratch.path().to_path_buf();
    let recording = Arc::new(RecordingHttp {
        fail_resolved: true,
        ..Default::default()
    });
    recording
        .unbind_failures
        .store(usize::MAX, Ordering::SeqCst);
    let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
    let http = r#"(component
        (instance $http)
        (export "wasi:http/incoming-handler@0.2.0" (instance $http)))"#;
    let workload = UnresolvedWorkload::new(
        "contracts",
        "contracts",
        "test",
        None,
        [component("served", http)],
        vec![WitInterface::from("wasi:http/incoming-handler@0.2.0")],
    )
    .with_scratch(Some(scratch));
    let host = crate::host::HostRef::from_handler(&handler);

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        workload.resolve(None, &Default::default(), &host, &Default::default()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("resolve did not return after HTTP unbind failed"))?;
    let Err(error) = result else {
        bail!("resolve succeeded despite HTTP registration failure");
    };
    assert_eq!(error.to_string(), "HTTP registration refused");
    assert_eq!(recording.unbinds.load(Ordering::SeqCst), 1);
    assert!(
        dir.exists(),
        "scratch must remain while the route is retained"
    );
    recording.kept.lock().unwrap().take();
    assert!(gone(&dir).await);
    Ok(())
}

/// `unbind_all_plugins` attempts every HTTP unbind hook on a service workload
/// without short-circuiting, reports any HTTP unbind failure as `Err`, and keeps
/// plugin-only unbind failures logged-and-continued so scratch is still removed.
#[tokio::test]
async fn unbind_all_plugins_reports_failed_http_unbind_and_attempts_all_hooks() -> anyhow::Result<()>
{
    let http = r#"(component
        (instance $http)
        (export "wasi:http/incoming-handler@0.2.0" (instance $http)))"#;

    // 1. Failing `on_workload_unbind` returns `Err` and still invokes both
    //    service HTTP and trigger service messaging unbind hooks.
    {
        let recording = Arc::new(RecordingHttp::default());
        recording.unbind_failures.store(1, Ordering::SeqCst);
        let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
        let resolved = UnresolvedWorkload::new(
            "contracts",
            "contracts",
            "test",
            Some(service("(component)")),
            [component("served", http)],
            vec![WitInterface::from("wasi:http/incoming-handler@0.2.0")],
        )
        .resolve(
            None,
            &Default::default(),
            &crate::host::HostRef::from_handler(&handler),
            &Default::default(),
        )
        .await?;

        let err = resolved
            .unbind_all_plugins()
            .await
            .expect_err("failed HTTP unbind should be reported as Err");
        assert!(err.to_string().contains("HTTP unbind refused"), "{err:#}");
        assert_eq!(recording.unbinds.load(Ordering::SeqCst), 1);
        assert_eq!(recording.service_http_unbinds.load(Ordering::SeqCst), 1);
        assert_eq!(
            recording.service_messaging_unbinds.load(Ordering::SeqCst),
            1
        );
        recording.kept.lock().unwrap().take();
    }

    // 2. A failed service hook is reported promptly; no hook is retried and
    //    scratch stays until the handler's last workload handle is dropped.
    for fail_service_http in [true, false] {
        let tmp = crate::engine::scratch::test_root()?;
        let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
        let dir = scratch.path().to_path_buf();
        let recording = Arc::new(RecordingHttp::default());
        if fail_service_http {
            recording
                .service_http_unbind_failures
                .store(1, Ordering::SeqCst);
        } else {
            recording
                .service_messaging_unbind_failures
                .store(1, Ordering::SeqCst);
        }
        let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
        let resolved = UnresolvedWorkload::new(
            "contracts",
            "contracts",
            "test",
            Some(service("(component)")),
            [component("served", http)],
            vec![WitInterface::from("wasi:http/incoming-handler@0.2.0")],
        )
        .with_scratch(Some(scratch))
        .resolve(
            None,
            &Default::default(),
            &crate::host::HostRef::from_handler(&handler),
            &Default::default(),
        )
        .await?;

        let result = resolved.release_unjournaled().await;
        assert!(result.is_err());
        assert_eq!(recording.unbinds.load(Ordering::SeqCst), 1);
        assert_eq!(recording.service_http_unbinds.load(Ordering::SeqCst), 1);
        assert_eq!(
            recording.service_messaging_unbinds.load(Ordering::SeqCst),
            1
        );
        assert!(
            dir.exists(),
            "fail_service_http={fail_service_http}: scratch was removed after a failed HTTP hook"
        );
        recording.kept.lock().unwrap().take();
        drop(resolved);
        assert!(gone(&dir).await);
    }

    // 3. A plugin-only unbind failure while HTTP unbinds succeed returns `Ok(())`
    //    and eagerly removes the scratch.
    {
        let tmp = crate::engine::scratch::test_root()?;
        let scratch = crate::engine::scratch::ScratchRoot::open(tmp.path())?.workload_dir()?;
        let dir = scratch.path().to_path_buf();
        let events = Arc::default();
        let plugin = Arc::new(RecordingPlugin::new("recording", API, &events));
        plugin.unbind_failures.store(2, Ordering::SeqCst);
        let plugins = HashMap::from([("recording", Arc::clone(&plugin) as Arc<dyn HostPlugin>)]);
        let recording = Arc::new(RecordingHttp::default());
        let handler: Arc<dyn crate::host::http::HostHandler> = recording.clone();
        let wat = r#"(component
            (import "test:workload/api@0.1.0" (instance (export "f" (func))))
            (instance $http)
            (export "wasi:http/incoming-handler@0.2.0" (instance $http)))"#;
        let resolved = UnresolvedWorkload::new(
            "contracts",
            "contracts",
            "test",
            Some(service("(component)")),
            [component("served", wat)],
            vec![
                WitInterface::from(API),
                WitInterface::from("wasi:http/incoming-handler@0.2.0"),
            ],
        )
        .with_scratch(Some(scratch))
        .resolve(
            Some(&plugins),
            &Default::default(),
            &crate::host::HostRef::from_handler(&handler),
            &Default::default(),
        )
        .await?;

        assert!(
            resolved.unbind_all_plugins().await.is_ok(),
            "plugin-only unbind failure must remain logged-and-continued"
        );
        resolved.release_unjournaled().await?;
        assert!(
            !dir.exists(),
            "scratch should be eagerly removed when all HTTP unbinds succeed"
        );
        assert_eq!(recording.unbinds.load(Ordering::SeqCst), 2);
        assert_eq!(recording.service_http_unbinds.load(Ordering::SeqCst), 2);
        assert_eq!(
            recording.service_messaging_unbinds.load(Ordering::SeqCst),
            2
        );
        drop(resolved);
        plugin.kept.lock().unwrap().take();
    }

    Ok(())
}

#[test]
fn dependency_order_is_stable_and_ignores_dependencies_outside_the_workload() -> anyhow::Result<()>
{
    let entries = [("a", vec!["outside"]), ("b", vec![]), ("c", vec!["a"])];
    for reverse in [false, true] {
        let mut graph = HashMap::new();
        let mut entries = entries.clone();
        if reverse {
            entries.reverse();
        }
        for (id, dependencies) in entries {
            graph.insert(
                Arc::from(id),
                dependencies.into_iter().map(Arc::from).collect(),
            );
        }
        assert_eq!(
            topological_sort_components(&graph)?,
            [Arc::<str>::from("b"), Arc::from("a"), Arc::from("c")]
        );
    }
    assert!(topological_sort_components(&HashMap::new())?.is_empty());
    let graph = HashMap::from([(Arc::from("self"), HashSet::from([Arc::from("self")]))]);
    assert!(topological_sort_components(&graph).is_err());
    Ok(())
}
