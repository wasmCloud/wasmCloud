//! Host-owned TLS dialer for component plugins with required TLS grants.

mod bindings;
mod dialer;
mod io;
pub use dialer::Connection;

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;
use wasmtime::StoreContextMut;
use wasmtime::component::{
    Access, Accessor, AccessorTask, FutureProducer, FutureReader, HasData, Linker, Resource,
    ResourceTable, StreamReader,
};

use self::io::{AsyncReadProducer, AsyncWriteConsumer, Closed, Shared};
use super::PluginTlsPolicy;
use crate::engine::ctx::SharedCtx;

/// Whether the host serves this version of its host-owned TLS dialer.
pub(crate) fn serves(namespace: &str, package: &str, version: Option<&semver::Version>) -> bool {
    namespace == "wasmcloud"
        && package == "tls"
        && version.is_some_and(|version| version.major == 0 && version.minor == 1)
}

/// Which of the clients that apply a plugin's declared trust it imports.
///
/// An import under an `(implements ..)` label counts for none: these are
/// linked by interface name, so a labeled one would not reach them.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClientImports {
    /// `wasi:tls/client`, over a guest's socket.
    pub(crate) tls_client: bool,
    /// `wasmcloud:tls/dialer`, which owns the connection too.
    pub(crate) dialer: bool,
    /// `wasi:http`, whose outgoing requests take the grant's trust.
    pub(crate) http_client: bool,
    /// `wasi:http/client@0.3.x`, which can also apply `callerIdentity: true`.
    pub(crate) http_client_p3: bool,
}

impl ClientImports {
    pub(crate) fn of<'a>(imports: impl IntoIterator<Item = &'a crate::wit::WitInterface>) -> Self {
        let mut clients = Self::default();
        for wit in imports.into_iter().filter(|wit| wit.name.is_none()) {
            let version = wit.version.as_ref();
            if serves(&wit.namespace, &wit.package, version) {
                clients.dialer |= wit.interfaces.contains("dialer");
            }
            clients.tls_client |=
                wit.is_host_builtin() && wit.package == "tls" && wit.interfaces.contains("client");
            if (wit.namespace.as_str(), wit.package.as_str()) == ("wasi", "http") {
                let p2 = version.map(|v| (v.major, v.minor)) == Some((0, 2))
                    && wit.interfaces.contains("outgoing-handler");
                let p3 = version.map(|v| (v.major, v.minor)) == Some((0, 3))
                    && wit.interfaces.contains("client");
                clients.http_client |= p2 || p3;
                clients.http_client_p3 |= p3;
            }
        }
        clients
    }

    /// Whether anything here can apply declared trust at all.
    pub(crate) fn any(self) -> bool {
        self.tls_client || self.dialer || self.http_client
    }
}

/// Link the host-owned dialer. Standard client TLS uses the upstream linker.
pub(crate) fn add_to_linker(linker: &mut Linker<SharedCtx>) -> anyhow::Result<()> {
    bindings::wasmcloud::tls::dialer::add_to_linker::<_, PluginTls>(linker, view)?;
    Ok(())
}

fn view(ctx: &mut SharedCtx) -> PluginTlsView<'_> {
    PluginTlsView {
        table: &mut ctx.table,
        policy: ctx.active_ctx.plugin_tls.as_ref(),
        network: ctx.active_ctx.plugin_network.as_ref(),
    }
}

/// The store data this implementation reads.
pub(crate) struct PluginTlsView<'a> {
    table: &'a mut ResourceTable,
    policy: Option<&'a Arc<PluginTlsPolicy>>,
    network: Option<&'a Arc<super::PluginNetwork>>,
}

/// [`HasData`] marker for this implementation.
pub(crate) struct PluginTls;

impl HasData for PluginTls {
    type Data<'a> = PluginTlsView<'a>;
}

/// A TLS failure as the guest sees it: a message, cheap to clone into every
/// stream and future that reports it.
#[derive(Debug, Clone)]
pub struct TlsError(Arc<str>);

impl TlsError {
    fn msg(msg: impl Into<Arc<str>>) -> Self {
        Self(msg.into())
    }
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<TlsError> for std::io::Error {
    fn from(err: TlsError) -> Self {
        std::io::Error::other(err.0.to_string())
    }
}

impl From<std::io::Error> for TlsError {
    fn from(err: std::io::Error) -> Self {
        Self::msg(err.to_string())
    }
}

type ResultFuture = FutureReader<Result<(), Resource<TlsError>>>;

fn already_configured<T: 'static>(
    mut store: Access<'_, T, PluginTls>,
    getter: Getter<T>,
    msg: &'static str,
) -> wasmtime::Result<(StreamReader<u8>, ResultFuture)> {
    let err = TlsError::msg(msg);
    Ok((
        StreamReader::new(&mut store, Closed)?,
        FutureReader::new(&mut store, ResultProducer::ready(getter, Err(err)))?,
    ))
}

impl bindings::wasmcloud::tls::dialer::HostError for PluginTlsView<'_> {
    fn to_debug_string(&mut self, this: Resource<TlsError>) -> wasmtime::Result<String> {
        Ok(self.table.get(&this)?.to_string())
    }

    fn drop(&mut self, rep: Resource<TlsError>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

struct FnTask<F>(F);

impl<F, Fut, T, D> AccessorTask<T, D> for FnTask<F>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = wasmtime::Result<()>> + Send + 'static,
    D: HasData + ?Sized,
{
    fn run(self, _accessor: &Accessor<T, D>) -> impl Future<Output = wasmtime::Result<()>> + Send {
        self.0()
    }
}

type Getter<T> = for<'a> fn(&'a mut T) -> PluginTlsView<'a>;

/// The result beside a stream, resolved when that direction ends.
struct ResultProducer<T> {
    result: oneshot::Receiver<Result<(), TlsError>>,
    getter: Getter<T>,
}

impl<T> ResultProducer<T> {
    fn new(getter: Getter<T>, result: oneshot::Receiver<Result<(), TlsError>>) -> Self {
        Self { result, getter }
    }

    fn ready(getter: Getter<T>, result: Result<(), TlsError>) -> Self {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(result);
        Self { result: rx, getter }
    }
}

impl<T: 'static> FutureProducer<T> for ResultProducer<T> {
    type Item = Result<(), Resource<TlsError>>;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<T>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        match Pin::new(&mut self.result).poll(cx) {
            Poll::Ready(Ok(Ok(()))) => Poll::Ready(Ok(Some(Ok(())))),
            Poll::Ready(Ok(Err(err))) => {
                let err = (self.getter)(store.data_mut()).table.push(err)?;
                Poll::Ready(Ok(Some(Err(err))))
            }
            Poll::Ready(Err(_)) => Poll::Ready(Err(wasmtime::format_err!(
                "TLS stream task ended without a result"
            ))),
            Poll::Pending if finish => Poll::Ready(Ok(None)),
            Poll::Pending => Poll::Pending,
        }
    }
}
