//! Outgoing handlers that keep a test's egress off the network.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use wash_runtime::host::http::{OutgoingHandler, RequestIoFuture, SendFuture};
use wasmtime_wasi_http::{RequestOptions, WasiBody};

/// Answers every outgoing request with a 200 carrying [`FAKE_BODY`] and never
/// dials.
///
/// The runtime checks `allowed_hosts` *before* invoking the handler, so a
/// denied request never reaches here.
///
/// The request body is drained before responding: the wasi-side outgoing-body
/// writer is the sender for a channel whose receiver lives inside the request
/// we were handed, so dropping the request immediately would close the channel
/// and the guest's body-write would fail with `StreamError::Closed`.
pub struct FakeOutgoingHandler;

/// What [`FakeOutgoingHandler`] answers with, so a guest that reads or stores
/// the response has bytes to handle.
const FAKE_BODY: &str = "fake upstream";

impl OutgoingHandler for FakeOutgoingHandler {
    fn send_request(
        &self,
        _workload_id: &str,
        request: hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _fut: RequestIoFuture,
    ) -> SendFuture {
        Box::new(async move {
            let (_parts, body) = request.into_parts();
            // Surface drain errors so future tests sending non-empty bodies
            // don't silently mask a guest-side body-stream bug behind a 200.
            if let Err(e) = body.collect().await {
                tracing::warn!(error = ?e, "FakeOutgoingHandler: draining request body failed");
            }

            let body: WasiBody = Full::new(Bytes::from_static(FAKE_BODY.as_bytes()))
                .map_err(|never| match never {})
                .boxed_unsync();
            let resp = hyper::Response::builder()
                .status(hyper::StatusCode::OK)
                .body(body)
                .expect("static response is well-formed");
            let io: RequestIoFuture = Box::new(async { Ok(()) });
            Ok((resp, io))
        })
    }
}
