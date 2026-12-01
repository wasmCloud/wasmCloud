//! Lazy companion initialization can invoke another lazy companion.

use super::contract_tests::{component, resolve};

#[tokio::test]
async fn companion_initializers_can_call_other_companions() -> anyhow::Result<()> {
    let producer = component(
        "producer",
        r#"(component
        (type $r (resource (rep i32)))
        (core func $new (canon resource.new $r))
        (core module $m
            (import "" "new" (func $new (param i32) (result i32)))
            (func (export "make") (result i32) i32.const 7 call $new))
        (core instance $m (instantiate $m (with "" (instance (export "new" (func $new))))))
        (func $make (result (own $r)) (canon lift (core func $m "make")))
        (instance $api (export "r" (type $r)) (export "make" (func $make)))
        (export "test:startup/producer@1.0.0" (instance $api)))"#,
    );
    let middle = component(
        "middle",
        r#"(component
        (import "test:startup/producer@1.0.0" (instance $api
            (export "r" (type $r (sub resource)))
            (export "make" (func (result (own $r))))))
        (alias export $api "r" (type $r))
        (alias export $api "make" (func $make))
        (core func $make (canon lower (func $make)))
        (core module $m
            (import "" "make" (func $make (result i32)))
            (func $start call $make drop) (start $start)
            (func (export "make") (result i32) call $make))
        (core instance $m (instantiate $m (with "" (instance (export "make" (func $make))))))
        (func $forward (result (own $r)) (canon lift (core func $m "make")))
        (instance $forwarded (export "r" (type $r)) (export "make" (func $forward)))
        (export "test:startup/middle@1.0.0" (instance $forwarded)))"#,
    );
    let caller = component(
        "caller",
        r#"(component
        (import "test:startup/middle@1.0.0" (instance $api
            (export "r" (type $r (sub resource)))
            (export "make" (func (result (own $r))))))
        (alias export $api "r" (type $r))
        (alias export $api "make" (func $make))
        (core func $make (canon lower (func $make)))
        (core func $drop (canon resource.drop $r))
        (core module $m
            (import "" "make" (func $make (result i32)))
            (import "" "drop" (func $drop (param i32)))
            (func (export "run") call $make call $drop))
        (core instance $m (instantiate $m (with "" (instance
            (export "make" (func $make)) (export "drop" (func $drop))))))
        (func (export "run") (canon lift (core func $m "run"))))"#,
    );
    let id = caller.id().to_string();
    let workload = resolve(None, [producer, middle, caller]).await?;
    let mut store = workload.new_store(&id).await?;
    let pre = workload.instantiate_pre(&id).await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let instance = pre.instantiate_async(&mut store).await?;
        instance
            .get_typed_func::<(), ()>(&mut store, "run")?
            .call_async(&mut store, ())
            .await
    })
    .await??;
    Ok(())
}
