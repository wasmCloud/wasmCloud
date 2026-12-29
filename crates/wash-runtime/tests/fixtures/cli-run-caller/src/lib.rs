//! A p3 trigger service that calls `wasi:cli/run` on a workload component.
//!
//! Each HTTP request invokes the imported `wasi:cli/run`, which the host routes
//! to the component exporting it, and answers with the outcome — driving it
//! from a request rather than a timer keeps the test deterministic.
//!
//! The service's own exported `cli/run` is an idle keep-alive loop, so the same
//! interface name is in play as both a co-driven export and a routed import.

mod bindings;

#[path = "../../shared/http_response.rs"]
mod http_response;

use bindings::exports::wasi::cli::run::Guest as RunGuest;
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::http::types::{ErrorCode, Request, Response};
use http_response::make_response;

struct Component;

impl HttpGuest for Component {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request
            .get_path_with_query()
            .unwrap_or_else(|| "/".to_string());
        if !path.starts_with("/run") {
            return Ok(make_response(404, Vec::new()));
        }
        let outcome = bindings::wasi::cli::run::run().await;
        let body = format!("{{\"ok\":{}}}", outcome.is_ok());
        Ok(make_response(200, body.into_bytes()))
    }
}

impl RunGuest for Component {
    async fn run() -> Result<(), ()> {
        use bindings::wasi::clocks::monotonic_clock;
        // Keep the service alive; the co-driver runs this concurrently with HTTP.
        loop {
            monotonic_clock::wait_for(1_000_000).await;
        }
    }
}

mod export {
    #![allow(unsafe_code)]
    use super::{bindings, Component};
    bindings::export!(Component with_types_in bindings);
}
