//! Integration test for the http-counter component, which on every request
//! reads its config, fetches `http://example.com`, stores the response in the
//! blobstore, and answers with a counter it keeps in keyvalue.
//!
//! [`FakeOutgoingHandler`] answers the fetch, so nothing here needs a network.

use anyhow::{Context, Result};

use crate::common;
use common::{
    component_workload_request, default_counter_resources, egress::FakeOutgoingHandler,
    get_status_and_body, http_counter_host_interfaces, start_host_with_outgoing_handler,
    start_running,
};

const HTTP_COUNTER_WASM: &[u8] = include_bytes!("wasm/http_counter.wasm");

/// One request to the counter, returning the count it answered with.
async fn count(client: &reqwest::Client, addr: std::net::SocketAddr) -> Result<u64> {
    let (status, body) = get_status_and_body(client, addr, "foo").await?;
    anyhow::ensure!(status.is_success(), "got {status} with body {body:?}");
    body.trim()
        .parse()
        .with_context(|| format!("body {body:?} is not a count"))
}

/// The count lives in the host's keyvalue store, so it climbs by exactly one
/// per request, however many instances serve them and however they overlap.
#[tokio::test]
async fn test_http_counter_integration() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let (addr, host) = start_host_with_outgoing_handler("127.0.0.1:0", FakeOutgoingHandler).await?;
    start_running(
        &host,
        component_workload_request(
            "http-counter.wasm",
            "http-counter-workload",
            HTTP_COUNTER_WASM,
            default_counter_resources(),
            http_counter_host_interfaces("foo"),
        ),
    )
    .await?;

    let client = reqwest::Client::new();
    assert_eq!(count(&client, addr).await?, 1, "the first request");
    assert_eq!(count(&client, addr).await?, 2, "the second request");

    let mut concurrent =
        futures::future::try_join_all((0..5).map(|_| count(&client, addr))).await?;
    concurrent.sort_unstable();
    assert_eq!(
        concurrent,
        [3, 4, 5, 6, 7],
        "five overlapping requests must each be counted once"
    );

    assert_eq!(count(&client, addr).await?, 8, "the last request");
    Ok(())
}
