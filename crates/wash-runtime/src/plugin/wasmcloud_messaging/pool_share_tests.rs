//! Messaging's share of the instance pool's totals, exercised through
//! [`MessagingLimits`] against a real pool: what the host message ceiling and
//! that share admit together, and what each delivery path reserves. The
//! mechanism itself, and what one share of a given pool admits, is tested in
//! [`crate::engine::pool_share`]; nothing here repeats those numbers.

use std::time::Duration;

use futures::FutureExt as _;
use tokio::task::unconstrained;
use wasmtime::Store;
use wasmtime::component::{Component, Linker};

use super::{AdmissionIdentity, Admitted, AlreadyShed, MessagingLimits, PoolCharge};
use crate::engine::Engine;
use crate::engine::pool_share::PoolCost;
use crate::engine::pool_share::test_support::{component, config, engine};

fn identity(i: usize) -> AdmissionIdentity {
    AdmissionIdentity::new("review", &format!("workload-{i}"), "component")
}

/// Admit and instantiate, holding every store and permit, until an admission
/// queues: how many messages the host message ceiling and messaging's share
/// of the pool totals admit together,
/// checked against the real pool, which must take each one. Dropping one must
/// let the queued admission through and its instantiation succeed.
async fn fill(engine: &Engine, component: &Component, explicit_host: Option<usize>) -> usize {
    let limits = MessagingLimits::resolve(explicit_host, None, engine);
    let linker = Linker::<()>::new(engine.inner());
    let mut held = Vec::new();
    for i in 0..=limits.host_total() {
        let admission = limits
            .admission(&identity(i), None)
            .with_component(component)
            .unwrap();
        // Resource availability, not whether Tokio's cooperative budget
        // happened to expire in this loop.
        let Some(permit) = unconstrained(admission.acquire(PoolCharge::Reserve))
            .now_or_never()
            .flatten()
        else {
            assert!(!held.is_empty(), "the pool should admit at least one");
            let admitted = held.len();
            drop(held.pop());
            let _permit = unconstrained(admission.acquire(PoolCharge::Reserve))
                .now_or_never()
                .flatten()
                .expect("a completed delivery must release its resources");
            let mut store = Store::new(engine.inner(), ());
            linker
                .instantiate_async(&mut store, component)
                .await
                .unwrap();
            return admitted;
        };
        let mut store = Store::new(engine.inner(), ());
        linker
            .instantiate_async(&mut store, component)
            .await
            .expect("admission must queue before instantiation can exhaust the pool");
        held.push((store, permit));
    }
    panic!("admitted more messages than the host ceiling");
}

#[tokio::test]
async fn a_lowered_core_total_binds_the_ceiling_and_an_explicit_cap_keeps_the_core_share() {
    let mut config = config();
    config.total_core_instances(32);
    let engine = engine(config);
    let component = component(&engine, 1, 0, 4);
    // 32 core instances hold 6 components of the usual shape; the message
    // ceiling is messaging's fraction of that, floored at 6.
    let limits = MessagingLimits::resolve(None, None, &engine);
    assert_eq!(limits.host_total(), 6);
    // An explicit message cap moves the message count, never the share of
    // core instances: with the cap at 64 the share still admits six.
    assert_eq!(fill(&engine, &component, Some(64)).await, 6);
}

#[tokio::test]
async fn component_and_stack_overrides_bound_explicit_message_limits() {
    for stacks in [false, true] {
        let mut config = config();
        if stacks {
            config.total_stacks(4);
        } else {
            config.total_component_instances(4);
        }
        let engine = engine(config);
        assert_eq!(
            fill(&engine, &component(&engine, 1, 0, 1), Some(64)).await,
            4
        );
    }
}

#[tokio::test]
async fn an_explicit_single_message_can_hold_multiple_memories() {
    let engine = engine(config());
    assert_eq!(
        fill(&engine, &component(&engine, 2, 0, 2), Some(1)).await,
        1
    );
}

#[test]
fn a_component_needing_more_memories_than_messagings_share_fails_to_bind() {
    // Refused where the binding is made, naming messaging as the holder; the
    // engine's pool share tests pin what the refusal says.
    let engine = engine(config());
    let limits = MessagingLimits::resolve(None, None, &engine);
    let err = limits
        .admission(&identity(0), None)
        .with_component(&component(&engine, 25, 0, 25))
        .expect_err("25 memories do not fit a share of 21 memories");
    assert!(
        format!("{err:#}").contains("messaging may hold at most 21"),
        "{err:#}"
    );
}

#[tokio::test]
async fn a_warm_instance_delivery_reserves_nothing() {
    // A delivery a warm instance takes holds no pool slot of its own, so it
    // must not spend messaging's share of any pool total; only a store of its
    // own does.
    let engine = engine(config());
    let limits = MessagingLimits::resolve(None, None, &engine);
    let pool_share = limits.pool.clone().unwrap();
    let admission = limits
        .admission(&identity(0), None)
        .with_component(&component(&engine, 2, 1, 2))
        .unwrap();
    let per_total_budget = pool_share.budget();

    let deferred = admission.acquire(PoolCharge::Defer).await.unwrap();
    assert_eq!(pool_share.available(), per_total_budget);
    drop(deferred);

    let reserved = admission.acquire(PoolCharge::Reserve).await.unwrap();
    let available = pool_share.available();
    assert_eq!(available.memories, per_total_budget.memories - 2);
    assert_eq!(available.tables, per_total_budget.tables - 1);
    assert_eq!(
        available.core_instances,
        per_total_budget.core_instances - 2 * PoolCost::USUAL.core_instances
    );
    assert_eq!(
        available.component_instances,
        per_total_budget.component_instances - 1
    );
    assert_eq!(available.stacks, per_total_budget.stacks - 1);
    drop(reserved);
    assert_eq!(pool_share.available(), per_total_budget);

    // A store built after a deferred admission reserves then, inside the
    // permit, which carries the reservation for as long as it lives.
    let deferred = admission.acquire(PoolCharge::Defer).await.unwrap();
    let mut permit = admission
        .reserve_store_before_deadline(deferred, "comp", "subj")
        .await
        .expect("a costed component reserves");
    assert_eq!(
        pool_share.available().memories,
        per_total_budget.memories - 2
    );
    // An instance the pool took as its own gives the reservation back and
    // keeps the message permits.
    permit.release_store_reservation();
    assert_eq!(pool_share.available(), per_total_budget);
    drop(permit);
}

#[tokio::test]
async fn resource_waits_use_the_same_deadline_and_release_permits() {
    let engine = engine(config());
    let limits = MessagingLimits::resolve(None, None, &engine).with_admission_wait(Duration::ZERO);
    let pool_share = limits.pool.clone().unwrap();
    let admission = limits
        .admission(&identity(0), None)
        .with_component(&component(&engine, 2, 1, 4))
        .unwrap();
    // Spend every memory of messaging's share, and nothing else.
    let blocker = pool_share
        .reserve(PoolCost {
            memories: pool_share.budget().memories,
            tables: 0,
            core_instances: 0,
            component_instances: 0,
            stacks: 0,
            gc_heaps: 0,
        })
        .await
        .unwrap();
    assert!(matches!(
        admission
            .acquire_before_deadline("comp", "subj", PoolCharge::Reserve)
            .await,
        Admitted::Shed
    ));
    // A deferred admission is not held up by the share of memories at all,
    // and a store reserved after it sheds on what is left of the same
    // deadline — nothing, here — rather than waiting a second whole one.
    let Admitted::Slot(deferred) = admission
        .acquire_before_deadline("comp", "subj", PoolCharge::Defer)
        .await
    else {
        panic!("nothing holds a deferred admission up");
    };
    assert!(
        admission
            .reserve_store_before_deadline(deferred, "comp", "subj")
            .await
            .is_err_and(|e| e.is::<AlreadyShed>())
    );
    drop(blocker);
    assert!(
        unconstrained(admission.acquire(PoolCharge::Reserve))
            .now_or_never()
            .flatten()
            .is_some()
    );
}

#[tokio::test]
async fn a_store_reserved_after_admission_gives_the_host_permit_back_while_it_waits() {
    // The lock order is component, pool cost, host. A pooled delivery that
    // kept its host permit while waiting for memories, beside per-message
    // deliveries holding memories while waiting for a host permit, would
    // leave both waiting until they shed. So the pooled delivery gives the
    // host permit back first: while it waits, another component's message
    // can still be admitted, and once the memories come free it takes a host
    // permit again, behind that message.
    let engine = engine(config());
    let limits = MessagingLimits::resolve(Some(1), None, &engine);
    let pool_share = limits.pool.clone().unwrap();
    let pooled = limits
        .admission(&identity(0), None)
        .with_component(&component(&engine, 2, 0, 2))
        .unwrap();
    // A component with no reservation to make (`with_component` never ran),
    // so only the single host permit stands between it and admission.
    let other = limits.admission(&identity(1), None);

    let memories = pool_share
        .reserve(PoolCost {
            memories: pool_share.budget().memories,
            tables: 0,
            core_instances: 0,
            component_instances: 0,
            stacks: 0,
            gc_heaps: 0,
        })
        .await
        .unwrap();
    let deferred = pooled.acquire(PoolCharge::Defer).await.unwrap();
    assert!(
        unconstrained(other.acquire(PoolCharge::Reserve))
            .now_or_never()
            .is_none(),
        "the deferred admission holds the only host permit"
    );

    let mut waiting =
        std::pin::pin!(pooled.reserve_store_before_deadline(deferred, "comp", "subj"));
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    let held_by_other = unconstrained(other.acquire(PoolCharge::Reserve))
        .now_or_never()
        .flatten()
        .expect("the host permit was given back while the pool cost is waited for");

    drop(memories);
    assert!(
        futures::poll!(waiting.as_mut()).is_pending(),
        "the memories came free but the host permit is held by the other message"
    );
    drop(held_by_other);
    let permit = waiting.await.expect("the host permit came back");
    assert_eq!(
        pool_share.available().memories,
        pool_share.budget().memories - 2
    );
    drop(permit);
    assert_eq!(pool_share.available(), pool_share.budget());
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Exercise admission against the raw Wasmtime pool.
async fn linked_calls_reserve_headroom_without_retaining_idle_callees() -> anyhow::Result<()> {
    let mut pooling = config();
    pooling
        .total_memories(12)
        .total_component_instances(12)
        .total_stacks(12);
    let engine = engine(pooling);
    let caller = wat::parse_str(
        r#"(component
      (import "test:callee/api" (instance $api (export "f" (func))))
      (alias export $api "f" (func $f))
      (core func $f (canon lower (func $f)))
      (core module $m
        (import "api" "f" (func $f))
        (memory 1)
        (func (export "call-callee") (call $f)))
      (core instance $m (instantiate $m (with "api" (instance (export "f" (func $f))))))
      (func (export "call-callee") (canon lift (core func $m "call-callee"))))"#,
    )?;
    let callee = wat::parse_str(
        r#"(component
      (core module $m (memory 1) (func (export "f")))
      (core instance $m (instantiate $m))
      (func $f (canon lift (core func $m "f")))
      (instance $api (export "f" (func $f))) (export "test:callee/api" (instance $api)))"#,
    )?;
    let unresolved = engine
        .initialize_workload(
            "linked",
            crate::types::Workload {
                owner: None,
                plugin_secrets: Vec::new(),
                name: "linked".into(),
                namespace: "test".into(),
                annotations: Default::default(),
                service: None,
                volumes: vec![],
                host_interfaces: vec![],
                components: vec![
                    crate::types::Component {
                        name: "caller".into(),
                        bytes: caller.into(),
                        ..Default::default()
                    },
                    crate::types::Component {
                        name: "callee".into(),
                        bytes: callee.into(),
                        ..Default::default()
                    },
                ],
            },
        )
        .await?;
    let workload = unresolved
        .resolve(
            None,
            &Default::default(),
            &crate::host::HostRef::detached(),
            &Default::default(),
        )
        .await?;
    let components = workload.components();
    let components = components.read().await;
    let caller = components.values().find(|c| c.name() == "caller").unwrap();
    let id = caller.id().to_owned();
    let pre = caller.pre_instantiate_ref()?;
    drop(components);
    let limits = MessagingLimits::resolve(Some(64), None, &engine);
    let admission = limits
        .admission(&identity(0), None)
        .with_workload(&workload, &id)
        .await?;
    let mut held = Vec::new();
    for _ in 0..4 {
        let permit = unconstrained(admission.acquire(PoolCharge::Reserve))
            .now_or_never()
            .flatten()
            .unwrap();
        let mut store = workload.new_store(&id).await?;
        let instance = pre.instantiate_async(&mut store).await?;
        held.push((store, instance, permit));
    }
    assert!(
        unconstrained(admission.acquire(PoolCharge::Reserve))
            .now_or_never()
            .is_none()
    );
    // Each permit reserves room for the caller and a linked call, but the
    // callees consume no guest memory until they are called.
    assert_eq!(engine.pool_usage().unwrap().memories.in_use, 4);
    // A different trigger can still instantiate while messaging is at its cap.
    let other = component(&engine, 1, 0, 1);
    let mut store = Store::new(engine.inner(), ());
    Linker::new(engine.inner())
        .instantiate_async(&mut store, &other)
        .await?;
    // Invoking the linked callee from each held caller fits inside the reserved
    // headroom alongside `other`, and reclaims the ephemeral callee afterward.
    for (caller_store, instance, _) in &mut held {
        let call_callee = instance.get_typed_func::<(), ()>(&mut *caller_store, "call-callee")?;
        call_callee.call_async(&mut *caller_store, ()).await?;
    }
    assert_eq!(engine.pool_usage().unwrap().memories.in_use, 5);
    drop(held.pop());
    let _permit = unconstrained(admission.acquire(PoolCharge::Reserve))
        .now_or_never()
        .flatten()
        .unwrap();
    let mut replacement = workload.new_store(&id).await?;
    pre.instantiate_async(&mut replacement).await?;
    Ok(())
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Exercise admission against the raw Wasmtime pool.
async fn gc_stores_reserve_heap_backing_memory_and_independent_heap_slots() -> anyhow::Result<()> {
    for (gc_heaps, admitted) in [(12, 4), (2, 2)] {
        let mut pooling = config();
        pooling
            .total_memories(12)
            .total_component_instances(12)
            .total_stacks(12)
            .total_gc_heaps(gc_heaps)
            .max_memory_size(4 << 20);
        let engine = engine(pooling);
        let bytes = wat::parse_str(
            r#"(component
          (core module $m
            (type $s (struct (field i32)))
            (memory 1)
            (global $keep (mut (ref null $s)) (ref.null $s))
            (func $start i32.const 1 struct.new $s global.set $keep)
            (start $start))
          (core instance (instantiate $m)))"#,
        )?;
        let unresolved = engine
            .initialize_workload(
                "gc",
                crate::types::Workload {
                    owner: None,
                    plugin_secrets: Vec::new(),
                    name: "gc".into(),
                    namespace: "test".into(),
                    annotations: Default::default(),
                    service: None,
                    volumes: vec![],
                    host_interfaces: vec![],
                    components: vec![crate::types::Component {
                        name: "handler".into(),
                        bytes: bytes.into(),
                        ..Default::default()
                    }],
                },
            )
            .await?;
        let workload = unresolved
            .resolve(
                None,
                &Default::default(),
                &crate::host::HostRef::detached(),
                &Default::default(),
            )
            .await?;
        let components = workload.components();
        let components = components.read().await;
        let handler = components.values().next().unwrap();
        let id = handler.id().to_owned();
        let pre = handler.pre_instantiate_ref()?;
        drop(components);
        let limits = MessagingLimits::resolve(Some(64), None, &engine);
        let admission = limits
            .admission(&identity(0), None)
            .with_workload(&workload, &id)
            .await?;
        let budget = limits.pool.as_ref().unwrap().budget();
        let mut held = Vec::new();
        for _ in 0..admitted {
            let permit = unconstrained(admission.acquire(PoolCharge::Reserve))
                .now_or_never()
                .flatten()
                .unwrap();
            let mut store = workload.new_store(&id).await?;
            pre.instantiate_async(&mut store).await?;
            held.push((store, permit));
        }
        assert!(
            unconstrained(admission.acquire(PoolCharge::Reserve))
                .now_or_never()
                .is_none()
        );
        let actual = engine.pool_usage().unwrap();
        assert_eq!(actual.memories.in_use, admitted * 2);
        assert_eq!(actual.gc_heaps.in_use, admitted);
        assert!(actual.memories.in_use <= u64::from(budget.memories));
        assert!(actual.gc_heaps.in_use <= u64::from(budget.gc_heaps));
        drop(held.pop());
        let _permit = unconstrained(admission.acquire(PoolCharge::Reserve))
            .now_or_never()
            .flatten()
            .unwrap();
        let mut replacement = workload.new_store(&id).await?;
        pre.instantiate_async(&mut replacement).await?;
        drop(replacement);
        drop(held);
        assert_eq!(engine.pool_usage().unwrap().gc_heaps.in_use, 0);
    }
    Ok(())
}
