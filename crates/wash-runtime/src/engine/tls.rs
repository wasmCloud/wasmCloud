//! The default `wasi:tls` provider, built on rustls with aws-lc-rs.
//!
//! `wasmtime-wasi-tls` ships a rustls provider of its own, but its `rustls`
//! feature turns on rustls' `ring` backend, and wasmCloud keeps `ring` out of
//! its dependency graph. This provider does what that one does (the public
//! webpki roots, no client authentication) with the process-wide aws-lc-rs
//! provider that [`crate::init_crypto`] installs.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use wasmtime_wasi_tls::{Error, TlsProvider, TlsStream, TlsTransport};

use super::ctx::TlsConnectFuture;

/// A client TLS connection over a guest's transport.
///
/// `wasmtime_wasi_tls::TlsStream` is only implemented for tokio-rustls' stream
/// under that crate's `rustls` feature, so wrap it to implement the trait here.
pub(crate) struct RustlsTlsStream(tokio_rustls::client::TlsStream<Box<dyn TlsTransport>>);

impl From<tokio_rustls::client::TlsStream<Box<dyn TlsTransport>>> for RustlsTlsStream {
    fn from(stream: tokio_rustls::client::TlsStream<Box<dyn TlsTransport>>) -> Self {
        Self(stream)
    }
}

impl TlsStream for RustlsTlsStream {}

impl AsyncRead for RustlsTlsStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for RustlsTlsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// The `wasi:tls` provider a workload gets when the embedder sets none with
/// `EngineBuilder::with_tls_provider`: the public webpki roots and no client
/// certificate.
#[derive(Clone)]
pub(crate) struct DefaultTlsProvider {
    client_config: Arc<rustls::ClientConfig>,
}

impl Default for DefaultTlsProvider {
    fn default() -> Self {
        static CONFIG: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
            crate::init_crypto();
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.into(),
            };
            Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        });
        Self {
            client_config: Arc::clone(&CONFIG),
        }
    }
}

impl TlsProvider for DefaultTlsProvider {
    fn connect(&self, server_name: String, transport: Box<dyn TlsTransport>) -> TlsConnectFuture {
        let client_config = Arc::clone(&self.client_config);
        Box::pin(async move {
            let name = rustls::pki_types::ServerName::try_from(server_name)
                .map_err(|_| Error::msg("invalid server name"))?;
            let stream = tokio_rustls::TlsConnector::from(client_config)
                .connect(name, transport)
                .await
                .map_err(rustls_to_wasi_error)?;
            Ok(Box::new(RustlsTlsStream::from(stream)) as Box<dyn TlsStream>)
        })
    }
}

/// Surface the rustls error behind an I/O error, as wasmtime's provider does.
pub(crate) fn rustls_to_wasi_error(err: io::Error) -> Error {
    match err.downcast::<rustls::Error>() {
        Ok(err) => Error::msg(err.to_string()),
        Err(err) => Error::msg(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_server_name_is_refused() {
        let (transport, _peer) = tokio::io::duplex(64);
        let err = DefaultTlsProvider::default()
            .connect("not a name".into(), Box::new(transport))
            .await
            .err()
            .expect("an invalid server name must not connect");
        assert!(err.to_string().contains("invalid server name"), "{err}");
    }

    /// A real handshake with a server outside the webpki roots fails
    /// certificate verification, so the provider trusts only the public roots.
    #[tokio::test]
    async fn untrusted_server_certificate_is_refused() {
        crate::init_crypto();
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("generating a test certificate");
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![key.cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()).into(),
            )
            .expect("building the test server config");
        let (transport, server_side) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(async move {
            // The handshake fails once the client rejects the certificate.
            let _ = tokio_rustls::TlsAcceptor::from(Arc::new(server_config))
                .accept(server_side)
                .await;
        });

        let err = DefaultTlsProvider::default()
            .connect("localhost".into(), Box::new(transport))
            .await
            .err()
            .expect("a self-signed certificate must not verify");
        assert!(err.to_string().contains("UnknownIssuer"), "{err}");
        server.await.expect("the test server task panicked");
    }
}
