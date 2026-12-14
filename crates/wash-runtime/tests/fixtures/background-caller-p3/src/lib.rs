//! P3 fixture for guest work that outlives its HTTP response.
//!
//! `GET /bg?id=X` spawns a task and responds 202 without waiting for it. The
//! task waits on a timer (so the response is out well before it continues),
//! calls the linked `ephemeral-callee-p3` (`run(21) == 43`), and stores the
//! answer under `bg-X` in keyvalue. `GET /check?id=X` answers 200 with the
//! stored value, or 404 while there is none.
//!
//! The record can only appear if the host keeps the caller's store running
//! after the response was delivered: the task needs the store's event loop to
//! wake from the timer, to start the linked call, and to receive its answer.

mod bindings {
    wit_bindgen::generate!({
        generate_all,
        async: [
            "import:wasmcloud:ephemeral-test/compute@0.1.0#run",
            "import:wasmcloud:ephemeral-test/compute@0.1.0#calls",
            "export:wasi:http/handler@0.3.2#handle",
        ],
    });
}

use bindings::exports::wasi::http::handler::Guest as Handler;
use bindings::wasi::clocks::monotonic_clock;
use bindings::wasi::http::types::{ErrorCode, Fields, Request, Response};
use bindings::wasmcloud::ephemeral_test::compute;
use bindings::wasmcloud::keyvalue::store;

const BUCKET: &str = "background";
/// How long the spawned task waits before calling the callee.
const DELAY_NS: u64 = 1_000_000_000;

struct Component;

fn id_of(path: &str) -> String {
    path.split_once("id=")
        .map(|(_, id)| id.to_string())
        .unwrap_or_default()
}

async fn record(id: String) -> Result<(), String> {
    monotonic_clock::wait_for(DELAY_NS).await;
    let answer = compute::run(21).await;
    let bucket = store::open(BUCKET.to_string())
        .await
        .map_err(|e| format!("open: {e:?}"))?;
    bucket
        .set(format!("bg-{id}"), answer.to_string().into_bytes(), None)
        .await
        .map_err(|e| format!("set: {e:?}"))
}

async fn check(id: String) -> Result<Option<Vec<u8>>, String> {
    let bucket = store::open(BUCKET.to_string())
        .await
        .map_err(|e| format!("open: {e:?}"))?;
    bucket
        .get(format!("bg-{id}"))
        .await
        .map_err(|e| format!("get: {e:?}"))
}

impl Handler for Component {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request.get_path_with_query().unwrap_or_default();
        let id = id_of(&path);
        if path.starts_with("/bg") {
            wit_bindgen::spawn_local(async move {
                let _ = record(id).await;
            });
            respond(202, b"accepted".to_vec())
        } else if path.starts_with("/check") {
            match check(id).await {
                Ok(Some(value)) => respond(200, value),
                Ok(None) => respond(404, b"not recorded".to_vec()),
                Err(e) => respond(500, e.into_bytes()),
            }
        } else {
            respond(404, b"not found".to_vec())
        }
    }
}

fn respond(status: u16, body: Vec<u8>) -> Result<Response, ErrorCode> {
    let (mut tx, rx) = bindings::wit_stream::new::<u8>();
    let (trailers_tx, trailers_rx) = bindings::wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _result) = Response::new(Fields::new(), Some(rx), trailers_rx);
    response
        .set_status_code(status)
        .map_err(|()| ErrorCode::InternalError(Some("failed to set status".into())))?;
    Ok(response)
}

bindings::export!(Component with_types_in bindings);
