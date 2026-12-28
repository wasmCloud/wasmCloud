//! Which callees need a companion, and how companions start.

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

/// A companion serves every call to its callee, and cannot carry a payload type
/// nobody registered. That is refused when the workload deploys, whichever
/// component imports the function, rather than when it is called.
#[tokio::test]
async fn callees_a_companion_cannot_serve_fail_deployment() -> anyhow::Result<()> {
    const API: &str = "test:startup/library@1.0.0";
    const MAKE: &str = r#"
        (export "token" (type $token (sub resource)))
        (export "make" (func (result (own $token))))"#;
    const SEND: &str = r#"(export "send" (func async (param "rows" (stream (tuple u32 string)))))"#;
    let library = || {
        component(
            "library",
            &format!(
                r#"(component
                (type $token (resource (rep i32)))
                (type $rows (stream (tuple u32 string)))
                (core module $m
                    (func (export "make") (result i32) unreachable)
                    (func (export "send") (param i32)))
                (core instance $m (instantiate $m))
                (func $make (result (own $token)) (canon lift (core func $m "make")))
                (func $send async (param "rows" $rows) (canon lift (core func $m "send")))
                (instance $api
                    (export "token" (type $token))
                    (export "make" (func $make))
                    (export "send" (func $send)))
                (export "{API}" (instance $api)))"#
            ),
        )
    };
    let importer = |name, imports: &str| {
        component(
            name,
            &format!(r#"(component (import "{API}" (instance {imports})))"#),
        )
    };

    // Either half is fine without the other.
    for imports in [MAKE, SEND] {
        resolve(None, [library(), importer("caller", imports)]).await?;
    }
    let both = format!("{MAKE}{SEND}");
    for importers in [
        vec![importer("caller", &both)],
        vec![importer("maker", MAKE), importer("sender", SEND)],
    ] {
        let Err(error) = resolve(None, importers.into_iter().chain([library()])).await else {
            anyhow::bail!("deployed a function that could only fail");
        };
        let message = format!("{error:#}");
        assert!(message.contains("component 'library'"), "{message}");
        assert!(message.contains(&format!("{API}#send")), "{message}");
    }
    Ok(())
}
