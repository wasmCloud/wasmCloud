//! Building a `wasi:http` response, shared by the fixtures that serve HTTP.
//!
//! Include it with `#[path = "../../shared/http_response.rs"] mod http_response;`
//! from a crate whose generated code is in `crate::bindings`.

use crate::bindings::{
    wasi::http::types::{Fields, Response},
    wit_future, wit_stream,
};

/// A response with no headers or trailers, whose body is written by a spawned
/// task as the host reads it.
pub fn make_response(status: u16, body: Vec<u8>) -> Response {
    let (mut tx, rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _result) = Response::new(Fields::new(), Some(rx), trailers_rx);
    response
        .set_status_code(status)
        .expect("fixtures use valid status codes");
    response
}
