//! Lends a guest resource (`borrow<token>`) across the dynamic linker through
//! two sibling components, once for P2 and once for P3, whose calls take
//! separate linker paths (P3's is `call_concurrent`). One HTTP request drives a single `token`
//! through every hop:
//!
//! ```text
//! request -> caller --Token::new--> producer                 (producer owns the token)
//!            caller --borrow--> middleware --borrow--> consumer --greet()--> producer
//!            caller --{record, tuple, option}--> middleware --same--> consumer --greet()x3--> producer
//!            caller --tuple<string, own>--> middleware --same--> consumer --greet()--> producer
//!            caller --greet()--> producer
//! ```
//!
//! Every borrow that crosses the linker opens a slot in wasmtime's host table
//! that must close before the import call returns, or wasmtime traps the caller
//! with "borrow handles still remain at the end of the call". A handle nested in
//! a compound param must cross by identity too. The response body proves it was
//! one resource throughout: every greeting reads `hello world` and the producer
//! counted exactly five `greet` calls.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};

use wash_runtime::types::{Component, LocalResources};

use crate::common;
use common::{
    component_workload_request, get_status_and_body, http_only_host_interfaces,
    start_host_with_dev_router, start_running,
};

/// One revision's four components.
struct Chain {
    revision: &'static str,
    caller: &'static [u8],
    middleware: &'static [u8],
    consumer: &'static [u8],
    producer: &'static [u8],
}

const P2: Chain = Chain {
    revision: "p2",
    caller: include_bytes!("wasm/borrow_caller_p2.wasm"),
    middleware: include_bytes!("wasm/borrow_middleware_p2.wasm"),
    consumer: include_bytes!("wasm/borrow_consumer_p2.wasm"),
    producer: include_bytes!("wasm/borrow_producer_p2.wasm"),
};

const P3: Chain = Chain {
    revision: "p3",
    caller: include_bytes!("wasm/borrow_caller_p3.wasm"),
    middleware: include_bytes!("wasm/borrow_middleware_p3.wasm"),
    consumer: include_bytes!("wasm/borrow_consumer_p3.wasm"),
    producer: include_bytes!("wasm/borrow_producer_p3.wasm"),
};

fn linked(name: &str, bytes: &'static [u8]) -> Component {
    Component {
        name: name.to_string(),
        digest: None,
        bytes: bytes::Bytes::from_static(bytes),
        local_resources: LocalResources::default(),
        pool_size: 1,
        max_invocations: 100,
        max_concurrency: 1,
        ..Default::default()
    }
}

#[tokio::test]
async fn test_p2_borrow_survives_two_linker_hops() -> Result<()> {
    borrow_survives_two_linker_hops(P2).await
}

#[tokio::test]
async fn test_p3_borrow_survives_two_linker_hops() -> Result<()> {
    borrow_survives_two_linker_hops(P3).await
}

async fn borrow_survives_two_linker_hops(chain: Chain) -> Result<()> {
    let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;

    let mut request = component_workload_request(
        "borrow-caller",
        chain.revision,
        chain.caller,
        LocalResources::default(),
        http_only_host_interfaces(chain.revision),
    );
    request.workload.components.extend([
        linked("borrow-middleware", chain.middleware),
        linked("borrow-consumer", chain.consumer),
        linked("borrow-producer", chain.producer),
    ]);
    start_running(&host, request).await?;

    let (status, body) = get_status_and_body(&reqwest::Client::new(), addr, chain.revision)
        .await
        .context("borrow-passing request failed")?;
    assert!(
        status.is_success(),
        "borrow-passing handler should return 2xx, got {status} (body: {body:?}); \
         a 5xx here with an empty body is the caller trapping because a nested \
         handle did not cross by identity or a lowered borrow was never released"
    );

    // middleware wraps consumer, consumer greets through the producer: once for
    // the plain borrow, three times for the borrows nested in a record, a tuple
    // and an option, and once on a second token it took ownership of inside a
    // tuple. The caller then greets once more itself, so the producer saw five
    // greet calls on the first token.
    assert_eq!(
        body,
        "middleware:consumer:hello world\
         |middleware:consumer:nested:pair:hello world,hello world,hello world\
         |middleware:consumer:adopted:hello owned\
         |hello world|greets=5"
    );

    Ok(())
}
