//! P3 components over HTTP, and P2 and P3 components linked in one workload.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};

use wash_runtime::types::{Component, LocalResources};

use crate::common;
use common::{
    component_workload_request, get_status_and_body, http_blobstore_host_interfaces,
    http_only_host_interfaces, start_host_with_dev_router, start_running,
};

const HTTP_HANDLER_P3_WASM: &[u8] = include_bytes!("wasm/http_handler_p3.wasm");
const HTTP_BLOBSTORE_P3_WASM: &[u8] = include_bytes!("wasm/http_blobstore_p3.wasm");

const P3_CALLER_WASM: &[u8] = include_bytes!("wasm/inter_component_call_p3_caller.wasm");
const P3_CALLEE_WASM: &[u8] = include_bytes!("wasm/inter_component_call_p3_callee.wasm");
const P2_CALLER_WASM: &[u8] = include_bytes!("wasm/inter_component_call_caller.wasm");
const P2_MIDDLEWARE_WASM: &[u8] = include_bytes!("wasm/inter_component_call_middleware.wasm");
const P2_CALLEE_WASM: &[u8] = include_bytes!("wasm/inter_component_call_callee.wasm");

/// One instance serving one call at a time still answers every request of a
/// burst: those it cannot take get a store of their own.
#[tokio::test]
async fn test_p3_http_concurrent_requests() -> Result<()> {
    let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(
        &host,
        component_workload_request(
            "http-handler-p3.wasm",
            "p3-http-concurrent",
            HTTP_HANDLER_P3_WASM,
            LocalResources::default(),
            http_only_host_interfaces("p3-concurrent"),
        ),
    )
    .await?;

    let client = reqwest::Client::new();
    let requests = (0..5).map(|_| get_status_and_body(&client, addr, "p3-concurrent"));
    for (index, response) in futures::future::join_all(requests)
        .await
        .into_iter()
        .enumerate()
    {
        let (status, body) = response.with_context(|| format!("request {index}"))?;
        assert_eq!(status, reqwest::StatusCode::OK, "request {index}: {body}");
        assert_eq!(body, "hello from p3", "request {index}");
    }
    Ok(())
}

#[tokio::test]
async fn test_p3_http_blobstore() -> Result<()> {
    let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(
        &host,
        component_workload_request(
            "http-blobstore-p3.wasm",
            "p3-http-blobstore",
            HTTP_BLOBSTORE_P3_WASM,
            LocalResources::default(),
            http_blobstore_host_interfaces("p3-blobstore"),
        ),
    )
    .await?;

    let (status, body) = get_status_and_body(&reqwest::Client::new(), addr, "p3-blobstore").await?;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(
        body, "hello from p3 blobstore",
        "P3 blobstore body should echo stored data"
    );
    Ok(())
}

/// A caller serving HTTP, a middleware it imports, and a callee the middleware
/// imports, linked across revisions through the WIT interfaces they share.
#[tokio::test]
async fn test_p2_and_p3_components_link_to_each_other() -> Result<()> {
    // The P2 caller answers with an empty body and the P3 one with a marker.
    // Either answers 500 if the chain behind it fails.
    let cases = [
        ("p3-p2-p2", P3_CALLER_WASM, P2_CALLEE_WASM, "p3-caller-ok"),
        ("p2-p2-p3", P2_CALLER_WASM, P3_CALLEE_WASM, ""),
        ("p3-p2-p3", P3_CALLER_WASM, P3_CALLEE_WASM, "p3-caller-ok"),
    ];

    for (chain, caller, callee, expected) in cases {
        let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;
        let mut host_interfaces = http_only_host_interfaces(chain);
        host_interfaces.push("wasi:logging/logging@0.1.0-draft".into());
        let mut request = component_workload_request(
            "caller",
            chain,
            caller,
            LocalResources::default(),
            host_interfaces,
        );
        for (name, wasm) in [("middleware", P2_MIDDLEWARE_WASM), ("callee", callee)] {
            request.workload.components.push(Component {
                name: name.to_string(),
                bytes: bytes::Bytes::from_static(wasm),
                pool_size: 1,
                max_invocations: 100,
                max_concurrency: 1,
                ..Default::default()
            });
        }
        start_running(&host, request).await?;

        let (status, body) = get_status_and_body(&reqwest::Client::new(), addr, chain)
            .await
            .with_context(|| format!("{chain} failed"))?;
        assert_eq!(status, reqwest::StatusCode::OK, "{chain}: {body}");
        assert_eq!(body, expected, "{chain}");
    }
    Ok(())
}
