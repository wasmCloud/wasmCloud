//! Transfer owned host HTTP resources between component stores. The native
//! HTTP body carries backpressure and trailers; no body is buffered here.

use wasmtime::StoreContextMut;
use wasmtime::component::{ResourceAny, ResourceType, Val};
use wasmtime_wasi_http::WasiHttpView as _;
use wasmtime_wasi_http::p3::{Request, Response};

use super::relocate::ValFactory;
use crate::engine::ctx::SharedCtx;

pub(super) fn extract(
    mut store: StoreContextMut<'_, SharedCtx>,
    resource: ResourceAny,
    owned: bool,
) -> wasmtime::Result<Option<ValFactory>> {
    if resource.ty() == ResourceType::host::<Request>() {
        wasmtime::ensure!(
            owned,
            "cross-store HTTP requests require ownership transfer"
        );
        let handle = resource.try_into_resource::<Request>(&mut store)?;
        let mut request = store.data_mut().table.delete(handle)?;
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
            .into_http(&mut store, async move { finished.await.unwrap_or(Ok(())) })
            .map_err(|error| wasmtime::format_err!("failed to bridge HTTP request: {error:?}"))?;
        return Ok(Some(Box::new(move |mut destination| {
            let (mut request, io) =
                Request::from_http(destination.data_mut().http().hooks, request);
            request.method = method;
            request.scheme = scheme;
            request.authority = authority;
            request.path_with_query = path_with_query;
            request.headers = headers;
            request.options = options;
            tokio::spawn(async move {
                let _ = finish.send(io.await);
            });
            let handle = destination.data_mut().table.push(request)?;
            Ok(Val::Resource(handle.try_into_resource_any(destination)?))
        })));
    }
    if resource.ty() == ResourceType::host::<Response>() {
        wasmtime::ensure!(
            owned,
            "cross-store HTTP responses require ownership transfer"
        );
        let handle = resource.try_into_resource::<Response>(&mut store)?;
        let response = store.data_mut().table.delete(handle)?;
        let (finish, finished) = tokio::sync::oneshot::channel();
        let response =
            response.into_http(&mut store, async move { finished.await.unwrap_or(Ok(())) })?;
        return Ok(Some(Box::new(move |mut destination| {
            let (response, io) = Response::from_http(destination.data_mut().http().hooks, response);
            tokio::spawn(async move {
                let _ = finish.send(io.await);
            });
            let handle = destination.data_mut().table.push(response)?;
            Ok(Val::Resource(handle.try_into_resource_any(destination)?))
        })));
    }
    Ok(None)
}
