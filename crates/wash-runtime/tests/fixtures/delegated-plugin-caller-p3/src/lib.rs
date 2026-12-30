//! Workload component driving the `tls-plugin-p3` host component plugin's
//! `acme:tlsprobe/probe` capability over HTTP.
//!
//! HTTP and raw TLS probes use an operator-authorized named import; the
//! `denied` import exercises a binding without delegated identity permission.

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({ world: "caller", generate_all });
}

#[path = "../../shared/http_response.rs"]
mod http_response;

use bindings::delegated as probe;
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::http::types::{ErrorCode, Request, Response};
use http_response::make_response;

struct Component;

impl HttpGuest for Component {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request
            .get_path_with_query()
            .unwrap_or_else(|| "/".to_string());
        let (route, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
        let endpoint = query_get(query, "endpoint").unwrap_or_default();
        let mode = query_get(query, "mode").unwrap_or_else(|| "fresh".into());
        let grpc = query_get(query, "grpc").as_deref() == Some("true");
        let reply = match route {
            "/http" => probe::delegated_get(endpoint, grpc, mode).await,
            "/denied" => bindings::denied::delegated_get(endpoint, grpc, mode).await,
            _ => "error: route".into(),
        };
        Ok(make_response(200, reply.into_bytes()))
    }
}

fn query_get(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

bindings::export!(Component with_types_in bindings);
