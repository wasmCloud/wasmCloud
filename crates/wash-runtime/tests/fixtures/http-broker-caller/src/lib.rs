mod bindings {
    wit_bindgen::generate!({ world: "caller", generate_all });
}

use bindings::exports::wasi::http::handler::Guest;
use bindings::wasi::http::{
    client,
    types::{ErrorCode, Fields, Method, Request, Response, Scheme},
};

struct Caller;

impl Guest for Caller {
    async fn handle(incoming: Request) -> Result<Response, ErrorCode> {
        let path = incoming.get_path_with_query().unwrap_or_default();
        let unsupported_scheme = path == "/unsupported-scheme";
        let missing_authority = path == "/missing-authority";
        let (authority, path, method, authorization) = match path.as_str() {
            "/allowed" => ("api.example.com", "/v1/whoami", Method::Get, false),
            "/stream" => ("api.example.com", "/v1/echo", Method::Get, false),
            "/wrong-host" => ("other.example.com", "/v1/whoami", Method::Get, false),
            "/wrong-route" => ("api.example.com", "/admin", Method::Get, false),
            "/wrong-method" => ("api.example.com", "/v1/whoami", Method::Delete, false),
            "/own-credential" => ("api.example.com", "/v1/whoami", Method::Get, true),
            "/unsupported-scheme" | "/missing-authority" => {
                ("api.example.com", "/v1/whoami", Method::Get, false)
            }
            _ => return respond(404, "unknown route".into()),
        };
        let headers = Fields::new();
        if authorization {
            headers
                .set("authorization", &[b"Bearer guest-supplied".to_vec()])
                .map_err(|_| ErrorCode::InternalError(None))?;
        }
        let (trailers_tx, trailers_rx) = bindings::wit_future::new(|| Ok(None));
        let streaming = path == "/v1/echo";
        let body = if streaming {
            let (mut writer, reader) = bindings::wit_stream::new();
            wit_bindgen::spawn_local(async move {
                for _ in 0..32 {
                    writer.write_all(vec![b'x'; 16 * 1024]).await;
                }
            });
            Some(reader)
        } else {
            None
        };
        wit_bindgen::spawn_local(async move {
            let trailers = Fields::new();
            let _ = trailers.set("x-upload-complete", &[b"yes".to_vec()]);
            let _ = trailers_tx.write(Ok(Some(trailers))).await;
        });
        let (request, _sent) = Request::new(headers, body, trailers_rx, None);
        let set = |result: Result<(), ()>| result.map_err(|()| ErrorCode::InternalError(None));
        let scheme = if unsupported_scheme {
            Scheme::Other("ftp".into())
        } else {
            Scheme::Https
        };
        set(request.set_scheme(Some(&scheme)))?;
        set(request.set_authority((!missing_authority).then_some(authority)))?;
        set(request.set_path_with_query(Some(path)))?;
        set(request.set_method(&method))?;

        match client::send(request).await {
            Ok(response) => {
                let headers = response.get_headers();
                let echo = headers
                    .get("x-echo-authorization")
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let audit = headers
                    .get("wasmcloud-audit-id")
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let status = response.get_status_code();
                let (_, consumed) = bindings::wit_future::new(|| Ok(()));
                let (mut body, trailers) = Response::consume_body(response, consumed);
                let mut length = 0;
                loop {
                    let (result, chunk) = body.read(Vec::with_capacity(16 * 1024)).await;
                    if chunk.iter().any(|byte| *byte != b'x') {
                        return respond(502, "corrupt response body".into());
                    }
                    length += chunk.len();
                    if !matches!(result, wit_bindgen::StreamResult::Complete(_)) {
                        break;
                    }
                }
                let trailer = trailers
                    .await?
                    .map(|fields| fields.get("x-echo-authorization"))
                    .and_then(|values| values.into_iter().next())
                    .unwrap_or_default();
                respond(
                    status,
                    format!(
                        "credential={}\naudit={}\nbytes={length}\ntrailer={}\n",
                        String::from_utf8_lossy(&echo),
                        String::from_utf8_lossy(&audit),
                        String::from_utf8_lossy(&trailer),
                    ),
                )
            }
            Err(ErrorCode::HttpRequestDenied) => respond(403, "request denied\n".into()),
            Err(error) => respond(502, format!("{error:?}\n")),
        }
    }
}

fn respond(status: u16, body: String) -> Result<Response, ErrorCode> {
    let (mut tx, rx) = bindings::wit_stream::new();
    let (trailers_tx, trailers_rx) = bindings::wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body.into_bytes()).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _sent) = Response::new(Fields::new(), Some(rx), trailers_rx);
    response
        .set_status_code(status)
        .map_err(|()| ErrorCode::InternalError(None))?;
    Ok(response)
}

bindings::export!(Caller with_types_in bindings);
