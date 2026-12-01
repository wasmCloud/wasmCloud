mod bindings {
    wit_bindgen::generate!({ world: "plugin", generate_all });
}

use bindings::backend;
use bindings::exports::wasi::http::client::Guest;
use bindings::exports::wasmcloud::host::workload_lifecycle::{Guest as Lifecycle, WorkloadInfo};
use bindings::wasi::http::types::{ErrorCode, Request, Response};

struct Plugin;

impl Guest for Plugin {
    async fn send(request: Request) -> Result<Response, ErrorCode> {
        backend::send(request).await.map_err(|error| match error {
            backend::ErrorCode::Denied(_) => ErrorCode::HttpRequestDenied,
            backend::ErrorCode::Transport(error) => error,
            // A mutation may have taken effect, so do not retry an indeterminate
            // outcome when adapting the broker's error to WASI HTTP.
            backend::ErrorCode::Indeterminate(detail) | backend::ErrorCode::Other(detail) => {
                ErrorCode::InternalError(detail)
            }
        })
    }
}

impl Lifecycle for Plugin {
    async fn on_workload_bind(workload: WorkloadInfo) -> Result<(), String> {
        if workload.id == "http-broker-demo"
            && workload.namespace == "demo"
            && workload.name == "http-broker"
        {
            Ok(())
        } else {
            Err("workload is not entitled to brokered HTTP".into())
        }
    }

    async fn on_workload_unbind(_workload_id: String) {}
}

bindings::export!(Plugin with_types_in bindings);
