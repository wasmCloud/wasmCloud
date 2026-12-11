//! Host-owned TLS transport; guest streams carry application bytes only.

use super::*;
use bindings::wasmcloud::tls::dialer;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use wasmtime::AsContextMut as _;

type Io = Shared<ConnectionIo>;

pub struct Connection {
    send: Option<Io>,
    receive: Option<Io>,
    owner: Option<crate::plugin::component_host::caller_egress::Scope>,
}

struct ConnectionIo {
    stream: Box<dyn ConnectionStream>,
    _permit: Option<crate::host::quota::ConnectionSlot>,
}

trait ConnectionStream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> ConnectionStream for T {}

impl Connection {
    pub(crate) fn scoped(
        stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
        permit: Option<crate::host::quota::ConnectionSlot>,
        owner: Option<crate::plugin::component_host::caller_egress::Scope>,
    ) -> Self {
        let io = Shared::new(ConnectionIo {
            stream: Box::new(stream),
            _permit: permit,
        });
        Self {
            send: Some(io.clone()),
            receive: Some(io),
            owner,
        }
    }
}

impl AsyncRead for ConnectionIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for ConnectionIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.stream).poll_shutdown(cx)
    }
}

impl dialer::Host for PluginTlsView<'_> {}

impl dialer::HostWithStore<SharedCtx> for PluginTls {
    async fn connect(
        accessor: &Accessor<SharedCtx, Self>,
        server_name: String,
        port: u16,
    ) -> wasmtime::Result<Result<Resource<Connection>, Resource<TlsError>>> {
        enum DialPlan {
            Static {
                policy: Arc<PluginTlsPolicy>,
                network: Arc<crate::plugin::tls::PluginNetwork>,
            },
            Delegated(crate::plugin::component_host::caller_egress::DelegatedCaller),
            Error(anyhow::Error),
        }

        let plan = accessor.with(|mut access| {
            let (policy, network) = {
                let view = access.get();
                (view.policy.cloned(), view.network.cloned())
            };
            let (Some(policy), Some(network)) = (policy, network) else {
                return DialPlan::Error(anyhow::anyhow!("TLS dialer has no plugin network grant"));
            };
            let target = crate::plugin::tls::dial_target(&server_name, port);
            let delegated = match target {
                Ok((_, host, _)) => match policy.for_endpoint(&host, port, &["tls"]) {
                    Ok(Some(trust)) => trust.grant().caller_identity,
                    Ok(None) => false,
                    Err(err) => return DialPlan::Error(err),
                },
                Err(err) => return DialPlan::Error(err),
            };
            if delegated {
                match crate::plugin::component_host::caller_egress::DelegatedCaller::from_active_store(
                    &mut access.as_context_mut(),
                ) {
                    Ok(caller) => DialPlan::Delegated(caller),
                    Err(err) => DialPlan::Error(err),
                }
            } else {
                DialPlan::Static { policy, network }
            }
        });

        let result = match plan {
            DialPlan::Static { policy, network } => network
                .dial(&policy, &server_name, port)
                .await
                .map(|(stream, permit)| (Connection::scoped(stream, permit, None), None)),
            DialPlan::Delegated(caller) => caller
                .dial(&server_name, port)
                .await
                .map(|conn| (conn, Some(caller))),
            DialPlan::Error(err) => Err(err),
        };
        accessor.with(|mut access| {
            let table = access.get().table;
            match result {
                Ok((_connection, Some(caller))) if !caller.active() => Ok(Err(table.push(
                    TlsError::msg("TLS dial failed: the delegated invocation has ended"),
                )?)),
                Ok((connection, _)) => Ok(Ok(table.push(connection)?)),
                Err(err) => Ok(Err(
                    table.push(TlsError::msg(format!("TLS dial failed: {err:#}")))?
                )),
            }
        })
    }
}

impl dialer::HostConnection for PluginTlsView<'_> {
    fn drop(&mut self, this: Resource<Connection>) -> wasmtime::Result<()> {
        self.table.delete(this)?;
        Ok(())
    }
}

/// Maximum time `send` waits for TLS `close_notify` and TCP write shutdown.
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

impl<T: 'static> dialer::HostConnectionWithStore<T> for PluginTls {
    fn send(
        mut store: Access<'_, T, Self>,
        this: Resource<Connection>,
        mut data: StreamReader<u8>,
    ) -> wasmtime::Result<ResultFuture> {
        let getter = store.getter();
        let owner = store.get().table.get(&this)?.owner.clone();
        if let Some(owner) = owner
            && let Err(err) = owner.validate(&mut store)
        {
            data.close(&mut store)?;
            return FutureReader::new(
                &mut store,
                ResultProducer::ready(getter, Err(TlsError::msg(err.to_string()))),
            );
        }
        let Some(io) = store.get().table.get_mut(&this)?.send.take() else {
            data.close(&mut store)?;
            return FutureReader::new(
                &mut store,
                ResultProducer::ready(getter, Err(TlsError::msg("send already configured"))),
            );
        };
        let (ended_tx, ended_rx) = oneshot::channel();
        let (result_tx, result_rx) = oneshot::channel();
        data.pipe(&mut store, AsyncWriteConsumer::new(io, ended_tx))?;
        store.spawn(FnTask(async move || {
            let result = match ended_rx.await? {
                Ok(mut io) => match tokio::time::timeout(SHUTDOWN_TIMEOUT, io.shutdown()).await {
                    Ok(res) => res,
                    Err(_) => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "TLS shutdown timed out",
                    )),
                },
                Err(err) => Err(err),
            };
            let _ = result_tx.send(result.map_err(TlsError::from));
            Ok(())
        }))?;
        FutureReader::new(&mut store, ResultProducer::new(getter, result_rx))
    }

    fn receive(
        mut store: Access<'_, T, Self>,
        this: Resource<Connection>,
    ) -> wasmtime::Result<(StreamReader<u8>, ResultFuture)> {
        let getter = store.getter();
        let owner = store.get().table.get(&this)?.owner.clone();
        if let Some(owner) = owner
            && let Err(err) = owner.validate(&mut store)
        {
            return Ok((
                StreamReader::new(&mut store, Closed)?,
                FutureReader::new(
                    &mut store,
                    ResultProducer::ready(getter, Err(TlsError::msg(err.to_string()))),
                )?,
            ));
        }
        let Some(io) = store.get().table.get_mut(&this)?.receive.take() else {
            return already_configured(store, getter, "receive already configured");
        };
        let (result_tx, result_rx) = oneshot::channel();
        let stream = StreamReader::new(&mut store, AsyncReadProducer::new(io, result_tx))?;
        Ok((
            stream,
            FutureReader::new(&mut store, ResultProducer::new(getter, result_rx))?,
        ))
    }
}
