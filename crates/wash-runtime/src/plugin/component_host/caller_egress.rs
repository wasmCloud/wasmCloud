//! Invocation-scoped HTTP egress using the attested caller's workload credential.
//!
//! Activated when a plugin's `allowedHosts[].tls` entry sets `identity: { caller: true }`,
//! and served through the plugin's standard `wasi:http/client@0.3.0` import rather
//! than a separate egress WIT.

use std::error::Error as _;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use wasmtime::{
    AsContextMut, StoreContextMut,
    component::{Accessor, AccessorTask, HasData, Linker, Resource},
};
use wasmtime_wasi_http::p3::bindings::http::types::{
    DnsErrorPayload, ErrorCode, FieldSizePayload, TlsAlertReceivedPayload,
};
use wasmtime_wasi_http::p3::{Request, Response};
use wasmtime_wasi_http::{WasiBody, WasiHttpHooks, WasiHttpView};

use super::{ComponentHostPluginState, SharedCtx, WorkloadCaller, caller_root_task};
use crate::host::http_client::{DestinationTls, PooledClient};
use crate::plugin::tls::PluginNetwork;

type HttpError = wasmtime_wasi::TrappableError<ErrorCode>;
type HttpResult<T> = Result<T, HttpError>;

/// Shadow `wasi:http/client@0.3.x` on a plugin linker so requests matching an
/// `identity: { caller: true }` grant execute under the active attested caller's
/// workload identity and intersected network policy, while all other requests
/// flow through the standard `WasiHttpHooks::send_request` path.
pub(super) fn add_delegated_http_to_linker(
    linker: &mut Linker<SharedCtx>,
    interface: &str,
) -> anyhow::Result<()> {
    linker.allow_shadowing(true);
    let linked = (|| -> wasmtime::Result<()> {
        let mut instance = linker.instance(interface)?;
        instance.func_wrap_concurrent(
            "send",
            |accessor: &Accessor<SharedCtx>, (request,): (Resource<Request>,)| {
                Box::pin(async move {
                    match send_http(accessor, request).await {
                        Ok(response) => Ok((Ok(response),)),
                        Err(err) => match err.downcast() {
                            Ok(code) => Ok((Err(code),)),
                            Err(trap) => Err(trap),
                        },
                    }
                })
            },
        )?;
        Ok(())
    })();
    linker.allow_shadowing(false);
    linked?;
    Ok(())
}

#[derive(Clone)]
struct DelegatedCaller {
    ended: CancellationToken,
    caller: WorkloadCaller,
    network: Arc<crate::host::CallerNetwork>,
    plugin: Arc<PluginNetwork>,
    handler: std::sync::Weak<dyn crate::host::http::HostHandler>,
}

impl DelegatedCaller {
    fn from_active_store(store: &mut StoreContextMut<'_, SharedCtx>) -> anyhow::Result<Self> {
        let root = caller_root_task(store).context("no active capability invocation")?;
        let ctx = store.data_mut();
        let state: &Arc<ComponentHostPluginState> = ctx
            .active_ctx
            .plugin_callers
            .as_ref()
            .context("not a component plugin")?;
        let registry = state.registry().context("the plugin is not running")?;
        let (_job, caller, ended) = registry
            .delegation_for_task(root)
            .context("no active delegated caller")?;
        let caller = caller
            .workload()
            .cloned()
            .context("host calls have no delegated identity")?;
        ensure!(
            caller.component_id.is_some(),
            "lifecycle hooks cannot delegate a component identity"
        );
        let network = caller
            .network
            .clone()
            .context("the calling component cannot be attested")?;
        ensure!(network.active(), "the calling workload has stopped");
        Ok(Self {
            ended,
            caller,
            network,
            plugin: ctx
                .active_ctx
                .plugin_network
                .clone()
                .context("plugin network policy is unavailable")?,
            handler: Arc::downgrade(
                &ctx.active_ctx
                    .egress_handler()
                    .map_err(anyhow::Error::msg)?,
            ),
        })
    }

    fn active(&self) -> bool {
        !self.ended.is_cancelled() && self.network.active()
    }

    fn authorize(
        &self,
        uri: &http::Uri,
        request: &hyper::Request<WasiBody>,
    ) -> anyhow::Result<(
        DestinationTls,
        crate::host::egress_policy::EgressAddressGate,
    )> {
        ensure!(
            !self.ended.is_cancelled(),
            "the delegated invocation has ended"
        );
        self.network.authorize(uri)?;
        ensure!(
            self.plugin
                .sockets
                .allowed_hosts
                .iter()
                .any(|host| host.matches(uri)),
            "the plugin does not grant this destination"
        );
        let port = uri.port_u16().unwrap_or(443);
        if uri
            .host()
            .and_then(|host| crate::host::http_client::http_loopback_addrs(host, port))
            .is_some()
        {
            ensure!(
                self.plugin
                    .sockets
                    .allowed_hosts
                    .iter()
                    .any(|host| host.grants_http_loopback(uri)),
                "the plugin does not grant HTTP loopback"
            );
        } else if let Some(addr) = uri
            .host()
            .and_then(|host| crate::host::http_client::host_loopback_addr(host, port))
        {
            self.plugin.check_address(addr)?;
        }
        let caller = crate::host::egress_credential::EgressCaller::new(
            &self.caller.workload_id,
            &self.network.namespace,
            self.network.owner.as_ref(),
            self.caller.component_id.as_deref(),
        );
        self.handler
            .upgrade()
            .context("the host HTTP handler is gone")?
            .egress()
            .delegated_tls(caller, request, &self.network.hosts)
    }

    fn gate(
        &self,
        host: crate::host::egress_policy::EgressAddressGate,
    ) -> crate::host::egress_policy::EgressAddressGate {
        crate::host::egress_policy::EgressAddressGate::from_socket_policy(&self.plugin.sockets)
            .intersect(self.network.gate.clone())
            .intersect(host)
    }

    fn quota(&self) -> crate::host::quota::GuestConnectionQuota {
        self.network.quota.clone()
    }
}

struct DelegatedHttp {
    caller: DelegatedCaller,
    request: hyper::Request<WasiBody>,
    options: Option<wasmtime_wasi_http::RequestOptions>,
    client: PooledClient,
}

enum PreparedHttp {
    Standard(crate::host::http::SendFuture),
    Delegated(Box<DelegatedHttp>),
}

struct StandardUploadTask(
    Option<crate::host::http::RequestIoFuture>,
    Option<oneshot::Sender<Result<(), wasmtime_wasi_http::Error>>>,
);

impl<D: HasData + ?Sized> AccessorTask<SharedCtx, D> for StandardUploadTask {
    async fn run(mut self, _accessor: &Accessor<SharedCtx, D>) -> wasmtime::Result<()> {
        if let (Some(io), Some(tx)) = (self.0.take(), self.1.take()) {
            let _ = tx.send(Box::into_pin(io).await);
        }
        Ok(())
    }
}

async fn send_http(
    accessor: &Accessor<SharedCtx>,
    request: Resource<Request>,
) -> HttpResult<Resource<Response>> {
    let (upload_tx, upload_rx) = oneshot::channel();
    let (outcome_tx, outcome_rx) = oneshot::channel::<
        Pin<Box<dyn std::future::Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send>>,
    >();
    let prepared = accessor.with(|mut store| -> HttpResult<PreparedHttp> {
        let request = store
            .data_mut()
            .http()
            .table
            .delete(request)
            .map_err(HttpError::trap)?;
        let (request, options) = request.into_http(&mut store, async move {
            upload_rx
                .await
                .unwrap_or(Err(wasmtime_wasi_http::Error::HttpRequestDenied))
        })?;
        let delegated = store
            .data_mut()
            .active_ctx
            .plugin_tls
            .as_deref()
            .is_some_and(|policy| policy.uses_caller_identity_for_http(request.uri()));
        if !delegated {
            let outcome_fut = Box::new(async move {
                match outcome_rx.await {
                    Ok(fut) => fut.await,
                    Err(_) => Ok(()),
                }
            });
            let send = store.data_mut().http().hooks.send_request(
                request,
                options.as_deref().copied(),
                outcome_fut,
            );
            return Ok(PreparedHttp::Standard(send));
        }
        let caller =
            DelegatedCaller::from_active_store(&mut store.as_context_mut()).map_err(|err| {
                tracing::debug!(
                    uri = %request.uri(),
                    error = %err,
                    "delegated HTTP request denied by invocation scope"
                );
                ErrorCode::HttpRequestDenied
            })?;
        let (tls, host_gate) = caller.authorize(request.uri(), &request).map_err(|err| {
            tracing::debug!(
                workload_id = %caller.caller.workload_id,
                uri = %request.uri(),
                error = %err,
                "delegated HTTP request denied by policy"
            );
            ErrorCode::HttpRequestDenied
        })?;
        let client = PooledClient::delegated(
            tls,
            caller.gate(host_gate),
            caller.quota(),
            caller.ended.clone(),
            Arc::clone(&caller.caller.workload_id),
        );
        Ok(PreparedHttp::Delegated(Box::new(DelegatedHttp {
            caller,
            request,
            options: options.as_deref().copied(),
            client,
        })))
    })?;

    match prepared {
        PreparedHttp::Standard(send) => {
            let (response, io) = match Box::into_pin(send).await {
                Ok(pair) => pair,
                Err(err) => {
                    let code = accessor
                        .with(|mut store| http_error_code(store.data_mut().http().hooks, &err));
                    let _ = upload_tx.send(Err(err));
                    return Err(code.into());
                }
            };
            let response = accessor.with(|mut store| -> HttpResult<Resource<Response>> {
                let view = store.data_mut().http();
                let (response, outcome) = Response::from_http(view.hooks, response);
                let _ = outcome_tx.send(Box::pin(outcome));
                view.table.push(response).map_err(HttpError::trap)
            })?;
            accessor
                .spawn(StandardUploadTask(Some(io), Some(upload_tx)))
                .map_err(HttpError::trap)?;
            Ok(response)
        }
        PreparedHttp::Delegated(delegated) => {
            let DelegatedHttp {
                caller,
                request,
                options,
                client,
            } = *delegated;
            let grpc = request
                .headers()
                .get(http::header::CONTENT_TYPE)
                .is_some_and(|value| value.as_bytes().starts_with(b"application/grpc"));
            let send = async move {
                if grpc {
                    client.send_grpc_request(request, options).await
                } else {
                    client.send_request(request, options).await
                }
            };
            let (response, io) = match tokio::select! {
                biased;
                () = caller.ended.cancelled() => {
                    Err(wasmtime_wasi_http::Error::HttpRequestDenied)
                }
                response = send => response,
            } {
                Ok(pair) => pair,
                Err(err) => {
                    let code = accessor
                        .with(|mut store| http_error_code(store.data_mut().http().hooks, &err));
                    let _ = upload_tx.send(Err(err));
                    return Err(code.into());
                }
            };
            let response = accessor.with(|mut store| -> HttpResult<Resource<Response>> {
                if !caller.active() {
                    return Err(ErrorCode::HttpRequestDenied.into());
                }
                let view = store.data_mut().http();
                let (response, _outcome) = Response::from_http(view.hooks, response);
                view.table.push(response).map_err(HttpError::trap)
            })?;
            let ended = caller.ended.clone();
            tokio::spawn(async move {
                let outcome = tokio::select! {
                    biased;
                    () = ended.cancelled() => Err(wasmtime_wasi_http::Error::HttpRequestDenied),
                    result = Box::into_pin(io) => result,
                };
                let _ = upload_tx.send(outcome);
            });
            Ok(response)
        }
    }
}

fn http_error_code(hooks: &mut dyn WasiHttpHooks, err: &wasmtime_wasi_http::Error) -> ErrorCode {
    use wasmtime_wasi_http::Error;
    match err {
        Error::Hyper(hyper_err) => {
            if let Some(cause) = hyper_err.source() {
                if let Some(code) = cause.downcast_ref::<ErrorCode>() {
                    return code.clone();
                }
                if let Some(inner) = cause.downcast_ref::<Error>() {
                    return http_error_code(hooks, inner);
                }
            }
            hooks.p3_error_from_hyper(hyper_err)
        }
        Error::Connect(io_err) => {
            if io_err.kind() == ErrorKind::AddrNotAvailable
                || io_err
                    .to_string()
                    .starts_with("failed to lookup address information")
            {
                return ErrorCode::DnsError(DnsErrorPayload {
                    rcode: Some("address not available".to_string()),
                    info_code: None,
                });
            }
            hooks.p3_error_from_connect(io_err)
        }
        Error::Tls(tls_err) => hooks.p3_error_from_tls(tls_err),
        Error::InvalidDnsNameError(dns_err) => hooks.p3_error_from_dns(dns_err),
        Error::DnsTimeout => ErrorCode::DnsTimeout,
        Error::DnsError { rcode, info_code } => ErrorCode::DnsError(DnsErrorPayload {
            rcode: rcode.clone(),
            info_code: *info_code,
        }),
        Error::DestinationNotFound => ErrorCode::DestinationNotFound,
        Error::DestinationUnavailable => ErrorCode::DestinationUnavailable,
        Error::DestinationIpProhibited => ErrorCode::DestinationIpProhibited,
        Error::DestinationIpUnroutable => ErrorCode::DestinationIpUnroutable,
        Error::ConnectionRefused => ErrorCode::ConnectionRefused,
        Error::ConnectionTerminated => ErrorCode::ConnectionTerminated,
        Error::ConnectionTimeout => ErrorCode::ConnectionTimeout,
        Error::ConnectionReadTimeout => ErrorCode::ConnectionReadTimeout,
        Error::ConnectionWriteTimeout => ErrorCode::ConnectionWriteTimeout,
        Error::ConnectionLimitReached => ErrorCode::ConnectionLimitReached,
        Error::TlsProtocolError => ErrorCode::TlsProtocolError,
        Error::TlsCertificateError => ErrorCode::TlsCertificateError,
        Error::TlsAlertReceived {
            alert_id,
            alert_message,
        } => ErrorCode::TlsAlertReceived(TlsAlertReceivedPayload {
            alert_id: *alert_id,
            alert_message: alert_message.clone(),
        }),
        Error::HttpRequestDenied => ErrorCode::HttpRequestDenied,
        Error::HttpRequestLengthRequired => ErrorCode::HttpRequestLengthRequired,
        Error::HttpRequestBodySize(payload) => ErrorCode::HttpRequestBodySize(*payload),
        Error::HttpRequestMethodInvalid => ErrorCode::HttpRequestMethodInvalid,
        Error::HttpRequestUriInvalid => ErrorCode::HttpRequestUriInvalid,
        Error::HttpRequestUriTooLong => ErrorCode::HttpRequestUriTooLong,
        Error::HttpRequestHeaderSectionSize(payload) => {
            ErrorCode::HttpRequestHeaderSectionSize(*payload)
        }
        Error::HttpRequestHeaderSize {
            field_name,
            field_size,
        } => ErrorCode::HttpRequestHeaderSize(Some(FieldSizePayload {
            field_name: field_name.clone(),
            field_size: *field_size,
        })),
        Error::HttpRequestTrailerSectionSize(payload) => {
            ErrorCode::HttpRequestTrailerSectionSize(*payload)
        }
        Error::HttpRequestTrailerSize {
            field_name,
            field_size,
        } => ErrorCode::HttpRequestTrailerSize(FieldSizePayload {
            field_name: field_name.clone(),
            field_size: *field_size,
        }),
        Error::HttpResponseIncomplete => ErrorCode::HttpResponseIncomplete,
        Error::HttpResponseHeaderSectionSize(payload) => {
            ErrorCode::HttpResponseHeaderSectionSize(*payload)
        }
        Error::HttpResponseHeaderSize {
            field_name,
            field_size,
        } => ErrorCode::HttpResponseHeaderSize(FieldSizePayload {
            field_name: field_name.clone(),
            field_size: *field_size,
        }),
        Error::HttpResponseBodySize(payload) => ErrorCode::HttpResponseBodySize(*payload),
        Error::HttpResponseTrailerSectionSize(payload) => {
            ErrorCode::HttpResponseTrailerSectionSize(*payload)
        }
        Error::HttpResponseTrailerSize {
            field_name,
            field_size,
        } => ErrorCode::HttpResponseTrailerSize(FieldSizePayload {
            field_name: field_name.clone(),
            field_size: *field_size,
        }),
        Error::HttpResponseTransferCoding(payload) => {
            ErrorCode::HttpResponseTransferCoding(payload.clone())
        }
        Error::HttpResponseContentCoding(payload) => {
            ErrorCode::HttpResponseContentCoding(payload.clone())
        }
        Error::HttpResponseTimeout => ErrorCode::HttpResponseTimeout,
        Error::HttpUpgradeFailed => ErrorCode::HttpUpgradeFailed,
        Error::HttpProtocolError => ErrorCode::HttpProtocolError,
        Error::LoopDetected => ErrorCode::LoopDetected,
        Error::ConfigurationError => ErrorCode::ConfigurationError,
        Error::InternalError(payload) => ErrorCode::InternalError(payload.clone()),
        _ => ErrorCode::InternalError(None),
    }
}
