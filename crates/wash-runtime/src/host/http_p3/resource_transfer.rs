//! Native HTTP resource adapters. The body representation carries backpressure
//! and trailers across stores without buffering the body.

use wasmtime::StoreContextMut;
use wasmtime::component::Resource;
use wasmtime_wasi_http::WasiHttpView as _;
use wasmtime_wasi_http::p3::{Request, Response};

use crate::engine::ctx::SharedCtx;
use crate::engine::{NativeResourceTransfer, NativeResources};

pub(crate) fn register(resources: &NativeResources) -> anyhow::Result<()> {
    resources.register_with::<Request>(request)?;
    resources.register_with::<Response>(response)
}

fn request(
    mut source: StoreContextMut<SharedCtx>,
    request: Resource<Request>,
) -> wasmtime::Result<NativeResourceTransfer<Request>> {
    let mut request = source.data_mut().table.delete(request)?;
    // Only the body needs the native HTTP representation to cross stores.
    // Preserve the original head, including incomplete or custom URIs, so
    // the Wasm override decides how to handle it before network validation.
    let method = std::mem::replace(&mut request.method, http::Method::GET);
    let scheme = request.scheme.replace(http::uri::Scheme::HTTP);
    let authority = request
        .authority
        .replace(http::uri::Authority::from_static("component.invalid"));
    let path_with_query = request
        .path_with_query
        .replace(http::uri::PathAndQuery::from_static("/"));
    let headers = std::mem::take(&mut request.headers);
    let options = request.options.take();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let (request, _) = request
        .into_http(&mut source, async move { finished.await.unwrap_or(Ok(())) })
        .map_err(|error| wasmtime::format_err!("failed to bridge HTTP request: {error:?}"))?;
    Ok(Box::new(move |mut destination| {
        let (mut request, io) = Request::from_http(destination.data_mut().http().hooks, request);
        request.method = method;
        request.scheme = scheme;
        request.authority = authority;
        request.path_with_query = path_with_query;
        request.headers = headers;
        request.options = options;
        tokio::spawn(async move {
            let _ = finish.send(io.await);
        });
        Ok(destination.data_mut().table.push(request)?)
    }))
}

fn response(
    mut source: StoreContextMut<SharedCtx>,
    response: Resource<Response>,
) -> wasmtime::Result<NativeResourceTransfer<Response>> {
    let response = source.data_mut().table.delete(response)?;
    let (finish, finished) = tokio::sync::oneshot::channel();
    let response =
        response.into_http(&mut source, async move { finished.await.unwrap_or(Ok(())) })?;
    Ok(Box::new(move |mut destination| {
        let (response, io) = Response::from_http(destination.data_mut().http().hooks, response);
        tokio::spawn(async move {
            let _ = finish.send(io.await);
        });
        Ok(destination.data_mut().table.push(response)?)
    }))
}
