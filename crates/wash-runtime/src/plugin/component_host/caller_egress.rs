//! Invocation-scoped egress using the attested caller's workload credential.
//!
//! Activated when a plugin's `allowedHosts[].tls` entry sets `callerIdentity: true`,
//! and served through the plugin's standard `wasi:http/client@0.3.0` and
//! `wasmcloud:tls/dialer@0.1.0` imports rather than a separate egress WIT.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use anyhow::{Context as _, ensure};
use futures::FutureExt as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use wasmtime::{
    AsContextMut, StoreContextMut,
    component::{Accessor, AccessorTask, HasData, Linker, Resource},
};
use wasmtime_wasi_http::p3::bindings::http::types::{
    DnsErrorPayload, ErrorCode, TlsAlertReceivedPayload,
};
use wasmtime_wasi_http::p3::{Request, Response};
use wasmtime_wasi_http::{WasiBody, WasiHttpView};

use super::{ComponentHostPluginState, SharedCtx, WorkloadCaller, caller_root_task};
use crate::host::http_client::{DestinationTls, PooledClient};
use crate::host::job_registry::{JobId, JobRegistry};
use crate::plugin::tls::PluginNetwork;
use crate::plugin::tls::component::Connection;

type HttpError = wasmtime_wasi::TrappableError<ErrorCode>;
type HttpResult<T> = Result<T, HttpError>;

/// Shadow `wasi:http/client@0.3.x` on a plugin linker so requests matching a
/// `callerIdentity: true` grant execute under the active attested caller's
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
pub(crate) struct Scope {
    registry: Arc<JobRegistry>,
    job: JobId,
    ended: CancellationToken,
}

impl Scope {
    pub(crate) fn validate<T: 'static>(
        &self,
        store: &mut impl AsContextMut<Data = T>,
    ) -> anyhow::Result<()> {
        ensure!(
            !self.ended.is_cancelled(),
            "the delegated invocation has ended"
        );
        let root = caller_root_task(&mut store.as_context_mut())
            .context("no active capability invocation")?;
        let current = self
            .registry
            .delegation_for_task(root)
            .map(|(job, _, _)| job);
        ensure!(
            current == Some(self.job),
            "this delegated connection belongs to a different invocation"
        );
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct DelegatedCaller {
    scope: Scope,
    caller: WorkloadCaller,
    network: Arc<crate::host::CallerNetwork>,
    plugin: Arc<PluginNetwork>,
    handler: std::sync::Weak<dyn crate::host::http::HostHandler>,
}

impl DelegatedCaller {
    pub(crate) fn from_active_store(
        store: &mut StoreContextMut<'_, SharedCtx>,
    ) -> anyhow::Result<Self> {
        let root = caller_root_task(store).context("no active capability invocation")?;
        let ctx = store.data_mut();
        let state: &Arc<ComponentHostPluginState> = ctx
            .active_ctx
            .plugin_callers
            .as_ref()
            .context("not a component plugin")?;
        let registry = state.registry().context("the plugin is not running")?;
        let (job, caller, ended) = registry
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
            scope: Scope {
                registry,
                job,
                ended,
            },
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

    pub(crate) fn active(&self) -> bool {
        !self.scope.ended.is_cancelled() && self.network.active()
    }

    fn authorize(
        &self,
        uri: &http::Uri,
        request: &hyper::Request<WasiBody>,
        raw: bool,
    ) -> anyhow::Result<(
        DestinationTls,
        crate::host::egress_policy::EgressAddressGate,
    )> {
        ensure!(
            !self.scope.ended.is_cancelled(),
            "the delegated invocation has ended"
        );
        self.network.authorize(uri, raw)?;
        ensure!(
            self.plugin
                .sockets
                .allowed_hosts
                .iter()
                .any(|host| host.matches(uri)),
            "the plugin does not grant this destination"
        );
        if !raw {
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

    pub(crate) async fn dial(&self, server_name: &str, port: u16) -> anyhow::Result<Connection> {
        let (parsed, host, uri) = crate::plugin::tls::dial_target(server_name, port)?;
        let allow_loopback = crate::plugin::tls::is_loopback_target(&parsed);
        let request = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri(uri.clone())
            .body(WasiBody::default())?;
        let (tls, host_gate) = self.authorize(&uri, &request, true)?;
        if matches!(parsed, url::Host::Domain(_)) {
            ensure!(
                crate::host::allowed_ip_name::check_allowed_lookup(
                    &self.plugin.names,
                    &self.plugin.sockets.allowed_hosts,
                    &parsed,
                ) && crate::host::allowed_ip_name::check_allowed_lookup(
                    &self.network.names,
                    &self.network.hosts,
                    &parsed,
                ),
                "DNS lookup is not granted to both caller and plugin"
            );
        }
        let closes = close_future(tls.closes, self.scope.ended.clone());
        let mut ended = closes.clone();
        let connect = async {
            let addresses = tokio::net::lookup_host((host.as_str(), port)).await?;
            let gate = self.gate(host_gate);
            let mut last = anyhow::anyhow!("the endpoint resolved to no permitted addresses");
            let quota = self.quota();
            for addr in addresses {
                if addr.ip().to_canonical().is_loopback() && !allow_loopback {
                    last = anyhow::anyhow!(
                        "{addr} was refused: external TLS hostname resolved to host loopback"
                    );
                    continue;
                }
                let permitted = self
                    .plugin
                    .check_address(addr)
                    .and_then(|()| self.network.check_raw_address(addr))
                    .and_then(|()| {
                        if addr.ip().to_canonical().is_loopback() {
                            gate.check_host_loopback(addr).map_err(Into::into)
                        } else {
                            gate.filter([addr]).map(|_| ()).map_err(Into::into)
                        }
                    });
                if let Err(err) = permitted {
                    last = err;
                    continue;
                }
                let permit = quota
                    .try_acquire_outbound_socket()
                    .context("delegated connection quota exhausted")?;
                match tokio::net::TcpStream::connect(addr).await {
                    Ok(socket) => {
                        let name = rustls::pki_types::ServerName::try_from(host.clone())?;
                        let connector = tokio_rustls::TlsConnector::from(tls.config);
                        let stream = connector.connect(name, socket).await?;
                        return anyhow::Ok((
                            RevocableIo {
                                stream,
                                closes,
                                closed: false,
                            },
                            permit,
                        ));
                    }
                    Err(err) => last = err.into(),
                }
            }
            Err(last)
        };
        let (network, permit) = tokio::select! {
            biased;
            () = &mut ended => anyhow::bail!("delegated identity is no longer valid"),
            result = tokio::time::timeout(std::time::Duration::from_secs(30), connect) => result.context("delegated TLS connection timed out")??,
        };
        ensure!(self.network.active(), "the calling workload has stopped");

        let closes = network.closes.clone();
        let stream = DrivenIo::new(network, permit, closes);
        Ok(Connection::scoped(stream, None, Some(self.scope.clone())))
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
        let (tls, host_gate) = caller
            .authorize(request.uri(), &request, false)
            .map_err(|err| {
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
            caller.scope.ended.clone(),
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
                    let code = http_error_code(&err);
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
                () = caller.scope.ended.cancelled() => {
                    Err(wasmtime_wasi_http::Error::HttpRequestDenied)
                }
                response = send => response,
            } {
                Ok(pair) => pair,
                Err(err) => {
                    let code = http_error_code(&err);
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
            let ended = caller.scope.ended.clone();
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

type Closes = futures::future::Shared<Pin<Box<dyn std::future::Future<Output = ()> + Send>>>;

fn close_future(
    closes: Option<Pin<Box<dyn std::future::Future<Output = ()> + Send + Sync>>>,
    ended: CancellationToken,
) -> Closes {
    async move {
        match closes {
            Some(closes) => tokio::select! {
                () = closes => {}
                () = ended.cancelled() => {}
            },
            None => ended.cancelled().await,
        }
    }
    .boxed()
    .shared()
}

struct RevocableIo<IO> {
    stream: IO,
    closes: Closes,
    closed: bool,
}

impl<IO: Unpin> RevocableIo<IO> {
    fn check(&mut self, cx: &mut Context<'_>) -> std::io::Result<()> {
        if self.closed || Pin::new(&mut self.closes).poll(cx).is_ready() {
            self.closed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "delegated credential or invocation ended",
            ));
        }
        Ok(())
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for RevocableIo<IO> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Err(err) = self.check(cx) {
            return Poll::Ready(Err(err));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for RevocableIo<IO> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Err(err) = self.check(cx) {
            return Poll::Ready(Err(err));
        }
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if let Err(err) = self.check(cx) {
            return Poll::Ready(Err(err));
        }
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if let Err(err) = self.check(cx) {
            return Poll::Ready(Err(err));
        }
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

fn http_error_code(err: &wasmtime_wasi_http::Error) -> ErrorCode {
    use wasmtime_wasi_http::Error;
    match err {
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
        Error::HttpRequestMethodInvalid => ErrorCode::HttpRequestMethodInvalid,
        Error::HttpRequestUriInvalid => ErrorCode::HttpRequestUriInvalid,
        Error::HttpProtocolError => ErrorCode::HttpProtocolError,
        Error::InternalError(msg) => ErrorCode::InternalError(msg.clone()),
        other => ErrorCode::InternalError(Some(other.to_string())),
    }
}

/// The close task can dispose an idle transport even if its guest resource is
/// retained. Clearing the option releases TLS buffers and quota with the socket.
struct DrivenIo<IO> {
    stream: Arc<Mutex<Option<(IO, crate::host::quota::ConnectionSlot)>>>,
    _driver: tokio_util::task::AbortOnDropHandle<()>,
}
impl<IO: Send + 'static> DrivenIo<IO> {
    fn new(stream: IO, permit: crate::host::quota::ConnectionSlot, closes: Closes) -> Self {
        let stream = Arc::new(Mutex::new(Some((stream, permit))));
        let closing = stream.clone();
        let driver = tokio::spawn(async move {
            closes.await;
            closing
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        });
        Self {
            stream,
            _driver: tokio_util::task::AbortOnDropHandle::new(driver),
        }
    }
}
impl<IO> DrivenIo<IO> {
    fn lock(&self) -> MutexGuard<'_, Option<(IO, crate::host::quota::ConnectionSlot)>> {
        self.stream.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn closed() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "delegated credential or invocation ended",
        )
    }
}
impl<IO: AsyncRead + Unpin> AsyncRead for DrivenIo<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let mut guard = self.lock();
        let Some((stream, _)) = guard.as_mut() else {
            return Poll::Ready(Err(Self::closed()));
        };
        Pin::new(stream).poll_read(cx, buf)
    }
}
impl<IO: AsyncWrite + Unpin> AsyncWrite for DrivenIo<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let mut guard = self.lock();
        let Some((stream, _)) = guard.as_mut() else {
            return Poll::Ready(Err(Self::closed()));
        };
        Pin::new(stream).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let mut guard = self.lock();
        let Some((stream, _)) = guard.as_mut() else {
            return Poll::Ready(Err(Self::closed()));
        };
        Pin::new(stream).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let mut guard = self.lock();
        let Some((stream, _)) = guard.as_mut() else {
            return Poll::Ready(Err(Self::closed()));
        };
        Pin::new(stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn revocable_io_aborts_when_its_token_cancels() -> anyhow::Result<()> {
        let (client, mut server) = tokio::io::duplex(64);
        let ended = CancellationToken::new();
        let mut io = RevocableIo {
            stream: client,
            closes: close_future(None, ended.clone()),
            closed: false,
        };
        io.write_all(b"ok").await?;
        let mut buf = [0u8; 2];
        server.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"ok");

        ended.cancel();
        let err = io.write_all(b"no").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
        let err = io.read(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
        Ok(())
    }

    #[tokio::test]
    async fn driven_io_closes_unpolled_transport_and_releases_quota() -> anyhow::Result<()> {
        let quota = crate::host::quota::GuestConnectionQuota::new(
            crate::host::quota::QuotaLimits {
                outbound_sockets: 1,
                ..Default::default()
            },
            None,
        );
        let permit = quota.try_acquire_outbound_socket().unwrap();
        assert!(quota.try_acquire_outbound_socket().is_none());

        let (client, mut server) = tokio::io::duplex(64);
        let ended = CancellationToken::new();
        let _io = DrivenIo::new(client, permit, close_future(None, ended.clone()));
        ended.cancel();
        let mut buf = [0u8; 1];
        assert_eq!(server.read(&mut buf).await?, 0);
        assert!(quota.try_acquire_outbound_socket().is_some());
        Ok(())
    }
}
