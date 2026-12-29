//! Workload component driving the imported `acme:httpegress/fetch`
//! capability over HTTP. The host resolves that import to the
//! `http-egress-plugin` host component plugin running in its own store.
//!
//! - `GET /fetch?host=H` -> `fetch.fetch(H)` -> 200 body=the plugin's own
//!   status string ("200", "403", or "error: ..")

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({ world: "caller", generate_all });
}

#[path = "../../shared/http_response.rs"]
mod http_response;

use bindings::acme::httpegress::fetch;
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::http::types::{ErrorCode, Request, Response};
use http_response::make_response;

struct Component;

impl HttpGuest for Component {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request
            .get_path_with_query()
            .unwrap_or_else(|| "/".to_string());
        let (route, query) = match path.split_once('?') {
            Some((r, q)) => (r, q),
            None => (path.as_str(), ""),
        };

        if route.starts_with("/fetch") {
            let host = query_get(query, "host").unwrap_or_default();
            let status = fetch::fetch(host).await;
            return Ok(make_response(200, status.into_bytes()));
        }

        Ok(make_response(404, Vec::new()))
    }
}

/// Return the value of `name` from a `k=v&k2=v2` query string, if present.
fn query_get(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

mod export {
    #![allow(unsafe_code)]
    use super::{Component, bindings};
    bindings::export!(Component with_types_in bindings);
}
