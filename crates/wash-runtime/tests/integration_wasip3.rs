//! P2 components still link on an engine, which always registers the P3
//! bindings too.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};
use std::collections::HashMap;

use wash_runtime::{
    engine::Engine,
    host::HostRef,
    types::{Component, LocalResources, Workload},
};

#[tokio::test]
async fn test_p3_linker_accepts_p2_component() -> Result<()> {
    // Each import names a resource or function, so linking fails if the host
    // does not provide it.
    let engine = Engine::builder().build().expect("failed to build engine");
    let wasm = wat::parse_str(
        r#"(component
            (import "wasi:io/poll@0.2.0" (instance
                (export "pollable" (type (sub resource)))))
            (import "wasi:clocks/monotonic-clock@0.2.0" (instance
                (export "now" (func (result u64)))))
            (import "wasi:http/types@0.2.0" (instance
                (export "fields" (type (sub resource))))))"#,
    )?;

    let workload = Workload {
        owner: None,
        plugin_secrets: Vec::new(),
        namespace: "test".to_string(),
        name: "p2-on-p3-linker".to_string(),
        annotations: HashMap::new(),
        service: None,
        components: vec![Component {
            name: "p2-http".to_string(),
            digest: None,
            bytes: wasm.into(),
            local_resources: LocalResources::default(),
            pool_size: 1,
            max_invocations: 100,
            max_concurrency: 1,
            ..Default::default()
        }],
        host_interfaces: vec![],
        volumes: vec![],
    };

    let resolved = engine
        .initialize_workload("test-id", workload)
        .await?
        .resolve(
            None,
            &Default::default(),
            &HostRef::detached(),
            &Default::default(),
        )
        .await
        .context("the engine should accept a P2 component")?;
    let components = resolved.components().read_owned().await;
    assert_eq!(components.len(), 1);
    for component in components.values() {
        component
            .pre_instantiate()
            .map_err(anyhow::Error::from)
            .context("the linker should provide P2 interfaces")?;
    }

    Ok(())
}
