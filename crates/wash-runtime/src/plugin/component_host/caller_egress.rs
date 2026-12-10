//! Invocation-scoped egress using the attested caller's workload credential.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use anyhow::{Context as _, ensure};
use futures::FutureExt as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use wasmtime::{
    AsContextMut,
    component::{Access, Accessor, HasData, Linker, Resource},
};
use wasmtime_wasi_http::p3::bindings::http::types::ErrorCode;
use wasmtime_wasi_http::p3::{Request, Response};
use wasmtime_wasi_http::{WasiBody, WasiHttpView};

use super::{ComponentHostPluginState, SharedCtx, WorkloadCaller, caller_root_task};
use crate::host::http_client::{DestinationTls, PooledClient};
use crate::host::job_registry::{JobId, JobRegistry};
use crate::plugin::tls::PluginNetwork;
use crate::plugin::tls::component::Connection;

type HttpError = wasmtime_wasi::TrappableError<ErrorCode>;
type HttpResult<T> = Result<T, HttpError>;

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit/broker",
        world: "caller-egress",
        imports: {
            "wasmcloud:egress/caller.open": store | trappable | tracing,
            default: trappable | tracing,
        },
        with: {
            "wasi:http/types@0.3.0": wasmtime_wasi_http::p3::bindings::http::types,
            "wasi:clocks/types@0.3.0": wasmtime_wasi::p3::bindings::clocks::types,
            "wasmcloud:tls/dialer.connection": crate::plugin::tls::component::Connection,
            "wasmcloud:egress/caller.session": super::Session,
        },
        trappable_error_type: {
            "wasi:http/types.error-code" => super::HttpError,
        },
        require_store_data_send: true,
    });
}
use bindings::wasmcloud::egress::caller;

pub(super) fn serves(wit: &crate::wit::WitInterface) -> bool {
    wit.namespace == "wasmcloud"
        && wit.package == "egress"
        && wit.name.is_none()
        && wit
            .version
            .as_ref()
            .is_some_and(|version| version.major == 0 && version.minor == 1)
}

pub(super) fn add_to_linker(linker: &mut Linker<SharedCtx>) -> anyhow::Result<()> {
    caller::add_to_linker::<_, CallerEgress>(linker, WasiHttpView::http)?;
    Ok(())
}

pub struct CallerEgress;
impl HasData for CallerEgress {
    type Data<'a> = wasmtime_wasi_http::WasiHttpCtxView<'a>;
}

/// Unique to one job in one plugin incarnation. No guest-selected identifiers.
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
        let root =
            caller_root_task(&mut store.as_context_mut()).context("no active caller task")?;
        ensure!(
            self.registry.job_for_task(root) == Some(self.job),
            "the delegated resource belongs to another invocation"
        );
        Ok(())
    }
}

#[derive(Clone)]
pub struct Session {
    scope: Scope,
    caller: WorkloadCaller,
    network: Arc<crate::host::CallerNetwork>,
    plugin: Arc<PluginNetwork>,
    handler: std::sync::Weak<dyn crate::host::http::HostHandler>,
}

impl Session {
    fn authorize(
        &self,
        uri: &http::Uri,
        request: &http::Request<WasiBody>,
        raw: bool,
    ) -> anyhow::Result<(
        DestinationTls,
        crate::host::egress_policy::EgressAddressGate,
    )> {
        ensure!(
            !self.scope.ended.is_cancelled(),
            "the delegated invocation has ended"
        );
        ensure!(
            uri.scheme_str() == Some(if raw { "tls" } else { "https" }),
            "delegated egress requires TLS"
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

    async fn dial(&self, server_name: &str, port: u16) -> anyhow::Result<Connection> {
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
                        return anyhow::Ok((RevocableIo { stream, closes }, permit));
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

impl caller::Host for wasmtime_wasi_http::WasiHttpCtxView<'_> {}
impl caller::HostSession for wasmtime_wasi_http::WasiHttpCtxView<'_> {
    fn drop(&mut self, session: Resource<Session>) -> wasmtime::Result<()> {
        self.table.delete(session)?;
        Ok(())
    }
}

impl caller::HostWithStore<SharedCtx> for CallerEgress {
    fn open(
        mut store: Access<'_, SharedCtx, Self>,
    ) -> wasmtime::Result<Result<Resource<Session>, String>> {
        let result = (|| -> anyhow::Result<Session> {
            let root = caller_root_task(&mut store.as_context_mut())
                .context("no active capability invocation")?;
            let mut context = store.as_context_mut();
            let ctx = context.data_mut();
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
            let binding = caller
                .binding
                .as_deref()
                .context("delegation requires a named binding")?;
            ensure!(
                state.caller_identity_bindings.contains(binding),
                "the operator has not authorized identity delegation on this binding"
            );
            let network = caller
                .network
                .clone()
                .context("the calling component cannot be attested")?;
            ensure!(network.active(), "the calling workload has stopped");
            Ok(Session {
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
        })();
        Ok(match result {
            Ok(session) => Ok(store.get().table.push(session)?),
            Err(err) => Err(format!("{err:#}")),
        })
    }
}

impl caller::HostSessionWithStore<SharedCtx> for CallerEgress {
    async fn send(
        accessor: &Accessor<SharedCtx, Self>,
        this: Resource<Session>,
        request: Resource<Request>,
    ) -> HttpResult<Resource<Response>> {
        let (upload_tx, upload_rx) = oneshot::channel();
        let prepared = accessor.with(|mut store| -> HttpResult<_> {
            let request = store.get().table.delete(request).map_err(HttpError::trap)?;
            let (request, options) = request.into_http(&mut store, async move {
                upload_rx
                    .await
                    .unwrap_or(Err(wasmtime_wasi_http::Error::HttpRequestDenied))
            })?;
            let session = store
                .get()
                .table
                .get(&this)
                .map_err(HttpError::trap)?
                .clone();
            session.scope.validate(&mut store).map_err(|err| {
                tracing::debug!(
                    workload_id = %session.caller.workload_id,
                    uri = %request.uri(),
                    error = %err,
                    "delegated HTTP request denied by invocation scope"
                );
                ErrorCode::HttpRequestDenied
            })?;
            let (tls, host_gate) =
                session
                    .authorize(request.uri(), &request, false)
                    .map_err(|err| {
                        tracing::debug!(
                            workload_id = %session.caller.workload_id,
                            uri = %request.uri(),
                            error = %err,
                            "delegated HTTP request denied by policy"
                        );
                        ErrorCode::HttpRequestDenied
                    })?;
            let client = PooledClient::delegated(
                tls,
                session.gate(host_gate),
                session.quota(),
                session.scope.ended.clone(),
                Arc::clone(&session.caller.workload_id),
            );
            Ok((session, request, options.as_deref().copied(), client))
        })?;
        let (session, request, options, client) = prepared;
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
        let (response, io) = tokio::select! {
            biased;
            () = session.scope.ended.cancelled() => Err(wasmtime_wasi_http::Error::HttpRequestDenied),
            response = send => response,
        }
        .map_err(http_error_code)?;
        let response = accessor.with(|mut store| -> HttpResult<Resource<Response>> {
            if session.scope.ended.is_cancelled() || !session.network.active() {
                return Err(ErrorCode::HttpRequestDenied.into());
            }
            let (response, _outcome) = Response::from_http(store.get().hooks, response);
            store.get().table.push(response).map_err(HttpError::trap)
        })?;
        let ended = session.scope.ended.clone();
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

    async fn connect(
        accessor: &Accessor<SharedCtx, Self>,
        this: Resource<Session>,
        server_name: String,
        port: u16,
    ) -> wasmtime::Result<Result<Resource<Connection>, String>> {
        let session = accessor.with(|mut store| -> anyhow::Result<_> {
            let session = store.get().table.get(&this)?.clone();
            session.scope.validate(&mut store)?;
            Ok(session)
        });
        let result = match session {
            Ok(session) => session
                .dial(&server_name, port)
                .await
                .map(|connection| (connection, session)),
            Err(err) => Err(err),
        };
        match result {
            Ok((connection, session)) => accessor.with(|mut store| {
                // The host continuation has no guest call stack after await.
                // Its parameters were attested at entry; the invocation token
                // must still be live before handing its connection back.
                if session.scope.ended.is_cancelled() {
                    return Ok(Err("the delegated invocation has ended".into()));
                }
                Ok(Ok(store.get().table.push(connection)?))
            }),
            Err(err) => Ok(Err(format!("{err:#}"))),
        }
    }
}

type Closes = futures::future::Shared<Pin<Box<dyn Future<Output = ()> + Send + Sync>>>;
fn close_future(
    credential: Option<Pin<Box<dyn Future<Output = ()> + Send + Sync>>>,
    ended: CancellationToken,
) -> Closes {
    let future: Pin<Box<dyn Future<Output = ()> + Send + Sync>> = Box::pin(async move {
        let credential = async move {
            match credential {
                Some(closes) => closes.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! { () = credential => {}, () = ended.cancelled() => {} }
    });
    future.shared()
}
struct RevocableIo<IO> {
    stream: IO,
    closes: Closes,
}
impl<IO> RevocableIo<IO> {
    fn check(&mut self, cx: &mut Context<'_>) -> std::io::Result<()> {
        if Pin::new(&mut self.closes).poll(cx).is_ready() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "delegated identity expired or invocation ended",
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

fn http_error_code(err: wasmtime_wasi_http::Error) -> ErrorCode {
    use wasmtime_wasi_http::Error;
    use wasmtime_wasi_http::p3::bindings::http::types::{DnsErrorPayload, TlsAlertReceivedPayload};
    match err {
        Error::DnsTimeout => ErrorCode::DnsTimeout,
        Error::DnsError { rcode, info_code } => {
            ErrorCode::DnsError(DnsErrorPayload { rcode, info_code })
        }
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
            alert_id,
            alert_message,
        }),
        Error::HttpRequestDenied => ErrorCode::HttpRequestDenied,
        Error::HttpRequestMethodInvalid => ErrorCode::HttpRequestMethodInvalid,
        Error::HttpRequestUriInvalid => ErrorCode::HttpRequestUriInvalid,
        Error::HttpProtocolError => ErrorCode::HttpProtocolError,
        Error::InternalError(msg) => ErrorCode::InternalError(msg),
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
            "delegated transport closed",
        )
    }
}
impl<IO> Drop for DrivenIo<IO> {
    fn drop(&mut self) {
        self.lock().take();
    }
}
impl<IO: AsyncRead + Unpin> AsyncRead for DrivenIo<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let mut state = self.lock();
        let Some((stream, _)) = state.as_mut() else {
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
        let mut state = self.lock();
        let Some((stream, _)) = state.as_mut() else {
            return Poll::Ready(Err(Self::closed()));
        };
        Pin::new(stream).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let mut state = self.lock();
        let Some((stream, _)) = state.as_mut() else {
            return Poll::Ready(Err(Self::closed()));
        };
        Pin::new(stream).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let mut state = self.lock();
        let Some((stream, _)) = state.as_mut() else {
            return Poll::Ready(Err(Self::closed()));
        };
        Pin::new(stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn an_unpolled_resource_releases_its_transport_and_quota_on_revocation() {
        use crate::host::quota::{GuestConnectionQuota, QuotaLimits};
        let quota = GuestConnectionQuota::new(
            QuotaLimits {
                outbound_sockets: 1,
                ..Default::default()
            },
            None,
        );
        let permit = quota.try_acquire_outbound_socket().unwrap();
        let revoked = CancellationToken::new();
        let closes = close_future(None, revoked.clone());
        let (stream, mut peer) = tokio::io::duplex(32);
        let mut retained = DrivenIo::new(stream, permit, closes);
        revoked.cancel();
        let count =
            tokio::time::timeout(std::time::Duration::from_secs(1), peer.read(&mut [0u8; 1]))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            count, 0,
            "the peer closes without a poll of the retained resource"
        );
        assert_eq!(quota.outbound_sockets_available(), 1);
        assert_eq!(
            retained.read(&mut [0u8; 1]).await.unwrap_err().kind(),
            std::io::ErrorKind::ConnectionAborted
        );
    }

    #[tokio::test]
    async fn pending_io_wakes_on_call_cancellation_and_credential_revocation() {
        for revoke in [false, true] {
            let ended = CancellationToken::new();
            let credential = CancellationToken::new();
            let revoked = credential.clone();
            let closes = close_future(
                Some(Box::pin(async move { revoked.cancelled().await })),
                ended.clone(),
            );
            let (stream, _peer) = tokio::io::duplex(32);
            let mut io = RevocableIo { stream, closes };
            let cancel = tokio::spawn(async move {
                tokio::task::yield_now().await;
                if revoke {
                    credential.cancel();
                } else {
                    ended.cancel();
                }
            });
            let err = io.read(&mut [0u8; 1]).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
            cancel.await.unwrap();
        }
    }
}
