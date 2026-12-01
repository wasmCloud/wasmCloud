mod bindings {
    wit_bindgen::generate!({
        with: {
            "wasi:io/error@0.2.1": ::wasip2::io::error,
            "wasi:io/poll@0.2.1": ::wasip2::io::poll,
            "wasi:io/streams@0.2.1": ::wasip2::io::streams,
        },
        generate_all,
    });
}

use bindings::wasi::blobstore::{
    blobstore,
    container::Container,
    types::{IncomingValue, OutgoingValue},
};
use wstd::http::body::{
    Bytes,
    util::{BodyExt, LengthLimitError, Limited},
};
use wstd::http::{Body, Method, Request, Response, StatusCode};
use wstd::io::{AsyncInputStream, AsyncOutputStream};

// Buckets are provisioned outside the component and restricted by S3 policy.
const BUCKET: &str = "credential-broker-demo";
const OBJECT: &str = "hello.txt";
const MAX_UPLOAD_BYTES: usize = 1024 * 1024;

#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, wstd::http::Error> {
    if request.uri().path() != "/object" {
        return respond(StatusCode::NOT_FOUND, "Use GET or PUT /object\n".into());
    }
    if !matches!(*request.method(), Method::GET | Method::PUT) {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header("allow", "GET, PUT")
            .body("Use GET or PUT /object\n".into())
            .map_err(Into::into);
    }

    // The host resolves this import to its S3 binding and signs each request.
    let container = match blobstore::get_container(BUCKET) {
        Ok(container) => container,
        Err(error) => return storage_error(error),
    };

    match *request.method() {
        Method::GET => match container.has_object(OBJECT) {
            Ok(false) => respond(StatusCode::NOT_FOUND, "Object not found\n".into()),
            Ok(true) => match read_object(&container) {
                Ok(body) => respond(StatusCode::OK, body),
                Err(error) => storage_error(error),
            },
            Err(error) => storage_error(error),
        },
        Method::PUT => {
            let data = match read_upload(request.into_body()).await {
                Ok(data) => data,
                Err(StatusCode::PAYLOAD_TOO_LARGE) => {
                    return respond(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Uploads must be at most 1 MiB\n".into(),
                    );
                }
                Err(status) => return respond(status, "Failed to read request body\n".into()),
            };
            match write_object(&container, &data).await {
                Ok(()) => respond(StatusCode::CREATED, "Stored hello.txt\n".into()),
                Err(error) => storage_error(error),
            }
        }
        _ => respond(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method not allowed\n".into(),
        ),
    }
}

// Enforce the limit while reading, including bodies without Content-Length.
async fn read_upload(body: Body) -> Result<Bytes, StatusCode> {
    Limited::new(body.into_boxed_body(), MAX_UPLOAD_BYTES)
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            }
        })
}

fn respond(status: StatusCode, body: Body) -> Result<Response<Body>, wstd::http::Error> {
    Response::builder()
        .status(status)
        .body(body)
        .map_err(Into::into)
}

fn storage_error(error: String) -> Result<Response<Body>, wstd::http::Error> {
    respond(
        StatusCode::BAD_GATEWAY,
        format!("blobstore: {error}\n").into(),
    )
}

fn read_object(container: &Container) -> Result<Body, String> {
    let incoming = container.get_data(OBJECT, 0, u64::MAX)?;
    let stream = IncomingValue::incoming_value_consume_async(incoming)?;
    Ok(Body::from(AsyncInputStream::new(stream)))
}

async fn write_object(container: &Container, data: &[u8]) -> Result<(), String> {
    let outgoing = OutgoingValue::new_outgoing_value();
    let stream = outgoing
        .outgoing_value_write_body()
        .map_err(|()| "failed to open blobstore output stream".to_string())?;
    container.write_data(OBJECT, &outgoing)?;

    // Drop the child stream before finishing its parent outgoing value.
    let stream = AsyncOutputStream::new(stream);
    stream
        .write_all(data)
        .await
        .map_err(|error| format!("failed to write object: {error}"))?;
    stream
        .flush()
        .await
        .map_err(|error| format!("failed to flush object: {error}"))?;
    drop(stream);
    OutgoingValue::finish(outgoing)
}

#[cfg(test)]
mod tests;
