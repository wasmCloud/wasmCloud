//! `wasi:http` to the workload's own service, by name.
//!
//! `service.wasmcloud.internal` (and the reserved `<name>.svc.wasmcloud.internal`
//! spelling) dials the workload's *virtual* loopback. Raw sockets already reach
//! it by resolving the name; `wasi:http` had no way to, because `127.0.0.1` and
//! `localhost` over HTTP mean the machine, not the workload. So a component
//! could not make an HTTP call to its own service at all.
//!
//! The request is answered inside the store's HTTP hooks and never reaches the
//! outgoing handler, which is host-scoped and cannot see the workload's virtual
//! network. It requires an exact service name in `allowedHosts`, permission
//! to connect virtually and an outbound HTTP slot. HTTPS is unsupported.
//!
//! `host.wasmcloud.internal` is not handled here. It has its own gate (the host
//! loopback port grant plus `allowedHosts`) in the store's HTTP hooks.
//!
//! # The duplex adapter
//!
//! The virtual transport is a pair of mpsc channels carrying
//! `(Bytes, OwnedSemaphorePermit)`, not a socket. [`LoopbackStream`] adapts it
//! to `AsyncRead`/`AsyncWrite` so `hyper` can speak HTTP/1.1 over it, keeping
//! the permit discipline that bounds the channels: a write takes a permit
//! before queueing, and the permit is released when the peer consumes the
//! chunk.
//!
//! Known cost: this path bypasses the pooled client, so each request pays a
//! fresh HTTP/1.1 handshake over the virtual transport.
use core::future::Future;
use core::net::SocketAddr;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use bytes::Bytes;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore, mpsc};

use wasmtime_wasi_http::{Error as HttpError, RequestOptions, WasiBody};

use crate::host::http::{SendResult, TimedBody, hold_slot};
use crate::host::http_client::{connection_error, prepare_http1, to_origin_form, upload_io};
use crate::host::quota::ConnectionSlot;
use crate::sockets::loopback;

/// How many chunks may be queued toward the peer before a write waits.
///
/// The channels underneath are unbounded; this semaphore is the only thing
/// bounding them, exactly as it is for a guest-to-guest connection.
const MAX_INFLIGHT_CHUNKS: usize = 16;

/// An in-progress permit acquisition, polled in place rather than spawned.
type Acquiring = Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

/// An `AsyncRead`/`AsyncWrite` view of one side of a virtual connection.
pub struct LoopbackStream {
    rx: mpsc::UnboundedReceiver<(Bytes, OwnedSemaphorePermit)>,
    tx: Option<mpsc::UnboundedSender<(Bytes, OwnedSemaphorePermit)>>,
    permits: Arc<Semaphore>,
    /// Remainder of a chunk a previous `poll_read` could not fit.
    pending: Bytes,
    /// A permit this side is waiting on, resumed on the next `poll_write`.
    acquiring: Option<Acquiring>,
}

impl LoopbackStream {
    fn new(conn: loopback::TcpConn) -> Result<Self> {
        let loopback::TcpConn { rx, tx, .. } = conn;
        let Some(rx) = rx else {
            bail!("virtual connection was created without a receiver");
        };
        let Some(tx) = tx else {
            bail!("virtual connection was created without a sender");
        };
        Ok(Self {
            rx,
            tx: Some(tx),
            permits: Arc::new(Semaphore::new(MAX_INFLIGHT_CHUNKS)),
            pending: Bytes::new(),
            acquiring: None,
        })
    }
}

impl AsyncRead for LoopbackStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // Returning having filled nothing is how this trait spells EOF, so a
        // caller that left no room would be told the peer hung up and would
        // silently truncate the response. Name what actually happened.
        if buf.remaining() == 0 {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "read buffer has no remaining capacity",
            )));
        }
        loop {
            // Drain whatever a previous read left over before taking a new
            // chunk, so a caller with a small buffer still makes progress.
            if !self.pending.is_empty() {
                let take = self.pending.len().min(buf.remaining());
                let head = self.pending.split_to(take);
                buf.put_slice(&head);
                return Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some((chunk, permit))) => {
                    // Dropping the permit here returns the peer's capacity as
                    // soon as the bytes are ours, which is the point at which
                    // they stop occupying the channel.
                    drop(permit);
                    // An empty chunk would fill nothing, which the caller reads
                    // as EOF; go round for one that carries bytes.
                    self.pending = chunk;
                }
                // Peer closed: EOF.
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for LoopbackStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // Take a permit before queueing, so a peer that stops reading stops
        // this side writing rather than growing the channel without limit.
        // Holding the acquisition future across polls is what registers the
        // waker: the semaphore wakes this task when the peer's read frees a
        // permit, so a full channel costs nothing while it waits.
        let mut acquire = match self.acquiring.take() {
            Some(fut) => fut,
            None => Box::pin(Arc::clone(&self.permits).acquire_owned()),
        };
        let permit = match acquire.as_mut().poll(cx) {
            Poll::Ready(Ok(permit)) => permit,
            // The semaphore only closes when the stream is being torn down.
            Poll::Ready(Err(_)) => {
                return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
            }
            Poll::Pending => {
                self.acquiring = Some(acquire);
                return Poll::Pending;
            }
        };
        let Some(tx) = self.tx.as_ref() else {
            return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        };
        if tx.send((Bytes::copy_from_slice(data), permit)).is_err() {
            return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        // Every write is queued synchronously; there is no buffer to flush.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        // Dropping the sender is what the peer observes as EOF.
        self.tx = None;
        Poll::Ready(Ok(()))
    }
}

/// Open a connection to `target` inside `network`.
///
/// Mirrors what an external client gets through a published port: the pair is
/// built the same way, so the accepting guest sees a `remote_address` it can
/// reason about rather than a synthetic one.
///
/// # Errors
///
/// Fails if nothing is listening at `target` — which, for
/// `service.wasmcloud.internal`, means the workload has no service or its
/// service has not bound that port yet.
pub fn connect(
    network: &Mutex<loopback::Network>,
    from: SocketAddr,
    target: SocketAddr,
) -> Result<LoopbackStream> {
    let accept_tx = {
        let mut net = network
            .lock()
            .map_err(|e| anyhow::anyhow!("loopback network lock poisoned: {e}"))?;
        match net.connect_tcp(&target) {
            Ok(tx) => tx.clone(),
            Err(_) => bail!(
                "nothing is listening on {target} in this workload's virtual network; \
                 service.wasmcloud.internal reaches the workload's own service, which must be \
                 running and bound to that port"
            ),
        }
    };
    let (client, server) = loopback::TcpConn::pair(from, target);
    accept_tx
        .try_send(server)
        .map_err(|_| anyhow::anyhow!("virtual listener on {target} is not accepting"))?;
    LoopbackStream::new(client)
}

/// The virtual-network address a request to the workload's own service dials,
/// or `None` for any other name (including `host.wasmcloud.internal`, which the
/// store's hooks gate separately).
pub(crate) fn service_target(uri: &http::Uri) -> Option<SocketAddr> {
    use crate::sockets::internal_names::{self, InternalName};

    let host = uri.host()?;
    if !matches!(internal_names::resolve(host)?, Ok(InternalName::Service)) {
        return None;
    }
    // Default by scheme, the way any HTTP client would.
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("https") => 443,
        _ => 80,
    });
    Some(SocketAddr::new(
        core::net::IpAddr::V4(core::net::Ipv4Addr::LOCALHOST),
        port,
    ))
}

/// Send `request` to the workload's own service at `target`.
///
/// HTTP/1.1 only: the virtual transport has no ALPN and no TLS to negotiate h2
/// over. The request-error future reports the body upload outcome the same way
/// pooled egress does, and the response body honours the guest's
/// between-bytes timeout.
pub(crate) async fn send(
    network: Arc<Mutex<loopback::Network>>,
    target: SocketAddr,
    request: hyper::Request<WasiBody>,
    options: Option<RequestOptions>,
    slot: ConnectionSlot,
) -> SendResult {
    use http_body_util::BodyExt as _;

    let timeout_of = |pick: fn(&RequestOptions) -> Option<Duration>| {
        options
            .as_ref()
            .and_then(pick)
            .unwrap_or(Duration::from_secs(600))
    };
    let connect_timeout = timeout_of(|o| o.connect_timeout);
    let first_byte_timeout = timeout_of(|o| o.first_byte_timeout);
    let between_bytes_timeout = timeout_of(|o| o.between_bytes_timeout);

    // Port 0 as the local address: nothing dials this side back, and the
    // virtual network keys endpoints by port only.
    let from = SocketAddr::new(core::net::IpAddr::V4(core::net::Ipv4Addr::LOCALHOST), 0);
    let stream = connect(&network, from, target).map_err(|e| {
        tracing::debug!(%target, error = %e, "service.wasmcloud.internal refused");
        HttpError::ConnectionRefused
    })?;

    let (mut sender, conn) = tokio::time::timeout(
        connect_timeout,
        hyper::client::conn::http1::handshake(TokioIo::new(stream)),
    )
    .await
    .map_err(|_| HttpError::ConnectionTimeout)?
    .map_err(|e| HttpError::InternalError(Some(e.to_string())))?;
    // The connection must keep running while the response body streams, so it
    // is spawned rather than awaited.
    tokio::spawn(async move {
        let _ = conn.await;
    });

    // An early response can arrive while the upload is still in progress.
    // Charge the call until both halves have finished.
    let slot = Arc::new(slot);
    let request = request.map(|body| hold_slot(body, Arc::clone(&slot)));
    let (mut request, mut upload) = prepare_http1(request);
    to_origin_form(&mut request);
    let response = tokio::time::timeout(first_byte_timeout, sender.send_request(request))
        .await
        .map_err(|_| HttpError::ConnectionReadTimeout)?
        .map_err(|err| match upload.try_recv() {
            Ok(Err(body_error)) => body_error,
            _ => connection_error(err),
        })?;

    let response = response.map(|body| {
        let body = hold_slot(body.map_err(connection_error).boxed_unsync(), slot);
        TimedBody::new(body, between_bytes_timeout).boxed_unsync()
    });
    Ok((response, upload_io(upload)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::host::quota::{GuestConnectionQuota, QuotaLimits};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// Register a listener the way a guest's `listen` does.
    fn listen(
        network: &Arc<Mutex<loopback::Network>>,
        target: SocketAddr,
    ) -> mpsc::Receiver<loopback::TcpConn> {
        let mut net = network.lock().unwrap();
        net.bind_tcp(target, loopback::Owner::new()).unwrap();
        let (tx, rx) = mpsc::channel(4);
        net.get_tcp_net_mut(target.ip()).insert(
            target.port().try_into().unwrap(),
            loopback::TcpEndpoint::Listening(tx),
        );
        rx
    }

    #[tokio::test]
    async fn connecting_to_nothing_says_what_is_missing() {
        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let err = connect(&network, addr("127.0.0.1:0"), addr("127.0.0.1:8080"))
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing is listening"), "got: {err}");
    }

    #[tokio::test]
    async fn the_stream_round_trips_bytes_in_both_directions() {
        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8080");
        let mut accepts = listen(&network, target);

        let mut client = connect(&network, addr("127.0.0.1:1234"), target).unwrap();
        let accepted = accepts.recv().await.expect("connect should deliver");
        assert_eq!(accepted.local_address, target);
        assert_eq!(accepted.remote_address, addr("127.0.0.1:1234"));

        let mut server = LoopbackStream::new(accepted).unwrap();

        client.write_all(b"GET / HTTP/1.1").await.unwrap();
        let mut buf = vec![0u8; b"GET / HTTP/1.1".len()];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"GET / HTTP/1.1");

        server.write_all(b"HTTP/1.1 200 OK").await.unwrap();
        let mut buf = vec![0u8; b"HTTP/1.1 200 OK".len()];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"HTTP/1.1 200 OK");
    }

    /// A reader with a buffer smaller than the chunk must still make progress
    /// rather than dropping the remainder — hyper reads in fixed-size buffers.
    #[tokio::test]
    async fn a_partial_read_keeps_the_remainder() {
        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8081");
        let mut accepts = listen(&network, target);

        let mut client = connect(&network, addr("127.0.0.1:1234"), target).unwrap();
        let mut server = LoopbackStream::new(accepts.recv().await.unwrap()).unwrap();

        client.write_all(b"abcdefghij").await.unwrap();
        let mut first = [0u8; 4];
        server.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"abcd");
        let mut rest = [0u8; 6];
        server.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"efghij");
    }

    /// A zero-length chunk carries no bytes, and filling nothing is how this
    /// trait spells EOF — so passing one through would truncate the response at
    /// whatever point the peer happened to send one.
    #[tokio::test]
    async fn an_empty_chunk_is_not_end_of_stream() {
        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8083");
        let mut accepts = listen(&network, target);

        let mut client = connect(&network, addr("127.0.0.1:1234"), target).unwrap();
        let accepted = accepts.recv().await.unwrap();
        let tx = accepted.tx.clone().expect("accepted side has a sender");

        // Queue an empty chunk ahead of real bytes, the way a guest writing a
        // zero-length body frame does.
        let permits = Arc::new(Semaphore::new(4));
        let empty = Arc::clone(&permits).try_acquire_owned().unwrap();
        let real = Arc::clone(&permits).try_acquire_owned().unwrap();
        tx.send((Bytes::new(), empty)).unwrap();
        tx.send((Bytes::from_static(b"body"), real)).unwrap();

        let mut got = [0u8; 4];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"body");
    }

    /// Filling nothing means EOF, so a caller that left no room must be told it
    /// asked for the impossible rather than that the peer hung up.
    #[tokio::test]
    async fn a_read_with_no_room_is_an_error_not_eof() {
        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8084");
        let mut accepts = listen(&network, target);

        let mut client = connect(&network, addr("127.0.0.1:1234"), target).unwrap();
        let _accepted = accepts.recv().await.unwrap();

        let err = client.read_exact(&mut []).await;
        // `read_exact` of nothing is trivially satisfied without ever reading;
        // drive `poll_read` itself to reach the case.
        assert!(err.is_ok());
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut empty = ReadBuf::new(&mut []);
        match Pin::new(&mut client).poll_read(&mut cx, &mut empty) {
            Poll::Ready(Err(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            }
            other => panic!("expected InvalidInput, got {other:?}"),
        }
    }

    /// A write that has to wait for the peer must *park* on the semaphore. A
    /// self-wake would turn backpressure into a spin, burning a core for as
    /// long as the peer is slow — and the slow peer is the case this exists for.
    #[tokio::test]
    async fn a_blocked_write_parks_instead_of_spinning() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Wake;

        struct Counting(AtomicUsize);
        impl Wake for Counting {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8085");
        let mut accepts = listen(&network, target);

        let mut client = connect(&network, addr("127.0.0.1:1234"), target).unwrap();
        let mut server = LoopbackStream::new(accepts.recv().await.unwrap()).unwrap();

        // Fill the channel: the peer has not read, so every permit is out.
        for _ in 0..MAX_INFLIGHT_CHUNKS {
            client.write_all(b"x").await.unwrap();
        }

        let counter = Arc::new(Counting(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // The next write has nowhere to put its bytes.
        for _ in 0..3 {
            assert!(
                Pin::new(&mut client).poll_write(&mut cx, b"y").is_pending(),
                "the channel is full, so the write cannot complete"
            );
            assert_eq!(
                counter.0.load(Ordering::SeqCst),
                0,
                "a blocked write must not wake itself"
            );
        }

        // The peer reading is what frees a permit, and the semaphore is what
        // turns that into a wakeup.
        let mut buf = [0u8; 1];
        server.read_exact(&mut buf).await.unwrap();
        tokio::task::yield_now().await;
        assert!(
            counter.0.load(Ordering::SeqCst) >= 1,
            "freeing a permit must wake the parked writer"
        );
        assert!(matches!(
            Pin::new(&mut client).poll_write(&mut cx, b"y"),
            Poll::Ready(Ok(1))
        ));
    }

    /// The adapter exists to carry HTTP, so the test that matters is a real
    /// `hyper` client and server talking across it — chunked framing, header
    /// parsing, connection shutdown and all.
    #[tokio::test]
    async fn hyper_speaks_http_across_the_virtual_transport() {
        use http_body_util::{BodyExt as _, Full};

        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8080");
        let mut accepts = listen(&network, target);

        let client_stream = connect(&network, addr("127.0.0.1:1234"), target).unwrap();
        let server_stream = LoopbackStream::new(accepts.recv().await.unwrap()).unwrap();

        // Serve one request on the accepted side.
        tokio::spawn(async move {
            let service = hyper::service::service_fn(
                |req: hyper::Request<hyper::body::Incoming>| async move {
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let echoed = format!("service saw {} bytes", body.len());
                    Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(Bytes::from(
                        echoed,
                    ))))
                },
            );
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server_stream), service)
                .await;
        });

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(client_stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let request = hyper::Request::builder()
            .method("POST")
            .uri("/")
            .header("host", "service.wasmcloud.internal")
            .body(Full::new(Bytes::from_static(b"hello service")))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"service saw 13 bytes");
    }

    /// `send` is what the store's hook calls: a guest body in, a response
    /// and request-error future out, all over the virtual network.
    #[tokio::test]
    async fn send_reaches_a_service_in_the_virtual_network() {
        use http_body_util::{BodyExt as _, Full};

        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8083");
        let mut accepts = listen(&network, target);
        tokio::spawn(async move {
            let server_stream = LoopbackStream::new(accepts.recv().await.unwrap()).unwrap();
            let service = hyper::service::service_fn(
                |req: hyper::Request<hyper::body::Incoming>| async move {
                    assert_eq!(req.uri(), "/check?ready=1");
                    let host = req.headers()["host"].to_str().unwrap().to_string();
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(Bytes::from(
                        format!("{host} sent {} bytes", body.len()),
                    ))))
                },
            );
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server_stream), service)
                .await;
        });

        let body: WasiBody = Full::new(Bytes::from_static(b"hello"))
            .map_err(|never| match never {})
            .boxed_unsync();
        let request = hyper::Request::builder()
            .method("POST")
            .uri("http://service.wasmcloud.internal:8083/check?ready=1")
            .header("host", "service.wasmcloud.internal:8083")
            .body(body)
            .unwrap();
        let quota = GuestConnectionQuota::new(
            QuotaLimits {
                outbound_http: 1,
                ..Default::default()
            },
            None,
        );
        let slot = quota.try_acquire_outbound_http().unwrap();
        let (response, io) = send(network, target, request, None, slot).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(quota.outbound_http_available(), 0);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"service.wasmcloud.internal:8083 sent 5 bytes");
        Box::into_pin(io).await.unwrap();
        assert_eq!(quota.outbound_http_available(), 1);
    }

    #[tokio::test]
    async fn send_with_nothing_listening_is_connection_refused() {
        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let request = hyper::Request::builder()
            .uri("http://service.wasmcloud.internal:8084/")
            .body(WasiBody::default())
            .unwrap();
        let quota = GuestConnectionQuota::new(QuotaLimits::default(), None);
        let slot = quota.try_acquire_outbound_http().unwrap();
        let err = send(network, addr("127.0.0.1:8084"), request, None, slot)
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(err, HttpError::ConnectionRefused), "got: {err:?}");
    }

    #[test]
    fn only_the_service_names_are_routed_here() {
        let target = |uri: &str| service_target(&uri.parse().unwrap());
        assert_eq!(
            target("http://service.wasmcloud.internal/"),
            Some(addr("127.0.0.1:80"))
        );
        assert_eq!(
            target("https://api.svc.wasmcloud.internal/"),
            Some(addr("127.0.0.1:443"))
        );
        assert_eq!(
            target("http://SERVICE.wasmcloud.internal.:9000/"),
            Some(addr("127.0.0.1:9000"))
        );
        // The host name has its own gate in the store's hooks.
        assert_eq!(target("http://host.wasmcloud.internal:3000/"), None);
        assert_eq!(target("http://nothing.wasmcloud.internal/"), None);
        assert_eq!(target("http://localhost:8080/"), None);
        assert_eq!(target("http://127.0.0.1:8080/"), None);
    }

    #[test]
    fn the_service_must_be_named_in_allowed_hosts() {
        use crate::host::allowed_hosts::AllowedHost;
        let explicit = "http://service.wasmcloud.internal:8080/".parse().unwrap();
        let default = "http://SERVICE.wasmcloud.internal./".parse().unwrap();
        for (entry, allows_explicit, allows_default) in [
            ("*", false, false),
            ("*.wasmcloud.internal", false, false),
            ("http://*.internal", false, false),
            ("service.wasmcloud.internal", true, true),
            ("service.wasmcloud.internal:8080", true, false),
            ("service.wasmcloud.internal:80", false, true),
            ("http://service.wasmcloud.internal:80", false, true),
            ("https://service.wasmcloud.internal", false, false),
        ] {
            let grant = entry.parse::<AllowedHost>().unwrap();
            assert_eq!(grant.grants_service(&explicit), allows_explicit, "{entry}");
            assert_eq!(grant.grants_service(&default), allows_default, "{entry}");
        }
    }

    #[tokio::test]
    async fn shutdown_is_observed_as_eof() {
        let network: Arc<Mutex<loopback::Network>> = Arc::default();
        let target = addr("127.0.0.1:8082");
        let mut accepts = listen(&network, target);

        let mut client = connect(&network, addr("127.0.0.1:1234"), target).unwrap();
        let mut server = LoopbackStream::new(accepts.recv().await.unwrap()).unwrap();

        client.write_all(b"bye").await.unwrap();
        client.shutdown().await.unwrap();
        drop(client);

        let mut got = Vec::new();
        server.read_to_end(&mut got).await.unwrap();
        assert_eq!(&got, b"bye");
    }
}
