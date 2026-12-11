//! Workload component sitting on both sides of `acme:events`: it imports
//! `control` (served by the host component plugin, the usual capability
//! direction) and exports `handler` (which the plugin calls back into, the
//! direction this fixture exists to exercise).
//!
//! Every reply from `notify` is prefixed with this workload's `EVENT_TAG`, so a
//! test can tell WHICH workload actually ran the callback rather than only that
//! one did:
//!
//! - `GET /echo?msg=M`           -> `control.echo(M)`          -> handling tag
//! - `GET /dispatch?id=W&msg=M`  -> `control.dispatch(W, M)`   -> W's tag + W
//! - `GET /nested?id=W&msg=M`    -> `control.nested(W, M)`     -> `W|self`
//! - `GET /bulk-absorb?id=W&n=N` -> `control.bulk-absorb(W, N)` -> bytes W read
//! - `GET /bulk-emit?id=W&n=N`   -> `control.bulk-emit(W, N)`   -> bytes W sent
//! - `GET /callable`             -> `control.callable()`       -> `id=iface,…` a line
//! - `GET /report?id=W&m=M`      -> `control.report(W, M)`     -> no target for it
//! - `GET /report-inherited?m=M` -> `control.report-inherited(M)` -> borrowed error case
//! - `GET /probe?id=W`           -> `control.lifecycle-probe(W)` -> what W's hooks saw
//! - `GET /tag`                  -> this workload's own tag

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({ world: "caller", generate_all });
}

use std::sync::atomic::{AtomicU32, Ordering};

use bindings::acme::events::control;
use bindings::exports::acme::events::handler::{CallError, Guest as HandlerGuest};
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::http::types::{ErrorCode, Fields, Request, Response};

struct Component;

/// This workload's own name, from its manifest environment. Lets two deploys of
/// this same wasm be told apart in a callback's reply.
fn tag() -> String {
    std::env::var("EVENT_TAG").unwrap_or_else(|_| "untagged".to_string())
}

use bindings::exports::acme::events::handler::{GuestSession, Session};
pub struct SessionValue(u32);
static LAST_ISSUED: AtomicU32 = AtomicU32::new(0);
impl GuestSession for SessionValue {
    async fn read(&self) -> Result<u32, CallError> {
        Ok(self.0)
    }
}

impl HandlerGuest for Component {
    type Session = SessionValue;
    async fn issue(value: u32) -> Result<Session, CallError> {
        LAST_ISSUED.store(value, Ordering::Relaxed);
        Ok(Session::new(SessionValue(value)))
    }
    async fn redeem(input: wit_bindgen::FutureReader<Option<Session>>) -> Result<u32, CallError> {
        let session = input.await.ok_or_else(|| CallError::Other(None))?;
        Ok(session.get::<SessionValue>().0)
    }

    /// Called by the plugin across the store boundary. Reports which workload
    /// handled it, and what it was handed.
    async fn notify(message: String) -> Result<String, CallError> {
        if message == "last-issued" {
            return Ok(LAST_ISSUED.load(Ordering::Relaxed).to_string());
        }
        // A workload tagged `poison` traps instead of answering, so a test can
        // prove the host reports that to the plugin rather than faulting the
        // store the plugin shares with every other workload.
        assert!(tag() != "poison", "deliberate trap for the no-trap test");
        Ok(format!("{}:{message}", tag()))
    }
}

impl HttpGuest for Component {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request
            .get_path_with_query()
            .unwrap_or_else(|| "/".to_string());
        let (route, query) = match path.split_once('?') {
            Some((r, q)) => (r, q),
            None => (path.as_str(), ""),
        };

        if route == "/resource" {
            let id = query_get(query, "id").unwrap_or_default();
            let result = control::resource_roundtrip(id).await;
            return Ok(match result {
                Ok(value) => make_response(200, value.to_string().into_bytes()),
                Err(error) => make_response(500, error.into_bytes()),
            });
        }
        if route.starts_with("/echo") {
            let msg = query_get(query, "msg").unwrap_or_default();
            let reply = control::echo(msg).await;
            return Ok(make_response(200, reply.into_bytes()));
        }
        if route.starts_with("/dispatch") {
            let id = query_get(query, "id").unwrap_or_default();
            let msg = query_get(query, "msg").unwrap_or_default();
            let reply = control::dispatch(id, msg).await;
            return Ok(make_response(200, reply.into_bytes()));
        }
        if route.starts_with("/nested") {
            let id = query_get(query, "id").unwrap_or_default();
            let msg = query_get(query, "msg").unwrap_or_default();
            let reply = control::nested(id, msg).await;
            return Ok(make_response(200, reply.into_bytes()));
        }
        if route.starts_with("/bulk-absorb") {
            let id = query_get(query, "id").unwrap_or_default();
            let n = query_get(query, "n")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let reply = control::bulk_absorb(id, n).await;
            return Ok(make_response(200, reply.into_bytes()));
        }
        if route.starts_with("/bulk-emit") {
            let id = query_get(query, "id").unwrap_or_default();
            let n = query_get(query, "n")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let reply = control::bulk_emit(id, n).await;
            return Ok(make_response(200, reply.into_bytes()));
        }
        if route.starts_with("/callable") {
            let ids = control::callable().await;
            return Ok(make_response(200, ids.join("\n").into_bytes()));
        }
        if route.starts_with("/report-inherited") {
            let m = query_get(query, "m").unwrap_or_default();
            let reply = control::report_inherited(m).await;
            return Ok(make_response(200, reply.into_bytes()));
        }
        if route.starts_with("/report") {
            let id = query_get(query, "id").unwrap_or_default();
            let m = query_get(query, "m").unwrap_or_default();
            let reply = control::report(id, m).await;
            return Ok(make_response(200, reply.into_bytes()));
        }
        if route.starts_with("/probe") {
            let id = query_get(query, "id").unwrap_or_default();
            let seen = control::lifecycle_probe(id).await;
            return Ok(make_response(200, seen.into_bytes()));
        }
        if route.starts_with("/tag") {
            return Ok(make_response(200, tag().into_bytes()));
        }

        Ok(make_response(404, Vec::new()))
    }
}

fn query_get(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn make_response(status: u16, body: Vec<u8>) -> Response {
    let headers = Fields::new();
    let _ = headers.set(
        &"content-type".to_string(),
        &[b"application/octet-stream".to_vec()],
    );
    let (mut tx, rx) = bindings::wit_stream::new();
    let (trailers_tx, trailers_rx) = bindings::wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _result) = Response::new(headers, Some(rx), trailers_rx);
    let _ = response.set_status_code(status);
    response
}

mod export {
    #![allow(unsafe_code)]
    use super::{bindings, Component};
    bindings::export!(Component with_types_in bindings);
}
