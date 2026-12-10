//! Host-owned TLS transport; guest streams carry application bytes only.

use super::*;
use bindings::wasmcloud::tls::dialer;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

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

impl<T: 'static> dialer::HostWithStore<T> for PluginTls {
    async fn connect(
        accessor: &Accessor<T, Self>,
        server_name: String,
        port: u16,
    ) -> wasmtime::Result<Result<Resource<Connection>, Resource<TlsError>>> {
        let (policy, network) = accessor.with(|mut access| {
            let view = access.get();
            (view.policy.cloned(), view.network.cloned())
        });
        let result = match (policy, network) {
            (Some(policy), Some(network)) => network.dial(&policy, &server_name, port).await,
            _ => Err(anyhow::anyhow!("TLS dialer has no plugin network grant")),
        };
        accessor.with(|mut access| {
            let table = access.get().table;
            match result {
                Ok((stream, permit)) => {
                    Ok(Ok(table.push(Connection::scoped(stream, permit, None))?))
                }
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
