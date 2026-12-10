//! Stream adapters for a host-owned TLS connection.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;
use wasmtime::StoreContextMut;
use wasmtime::component::{Destination, Source, StreamConsumer, StreamProducer, StreamResult};

/// Maximum bytes one stream read hands the guest at once.
pub(super) const CAPACITY: usize = 16 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keep `waker` in `slot`, cloning only when it would wake a different task.
fn register(slot: &Mutex<Option<Waker>>, waker: &Waker) {
    let mut slot = lock(slot);
    if !slot.as_ref().is_some_and(|kept| kept.will_wake(waker)) {
        *slot = Some(waker.clone());
    }
}

/// One session shared by its send and receive halves.
///
/// Every poll runs under a waker that wakes both halves. The transport keeps
/// one waker per direction, and a TLS stream sometimes waits on the direction
/// it was not polled for — a read that must first send an alert — which would
/// overwrite the other half's registration and strand it. A spurious wake
/// costs a re-poll.
pub(super) struct Shared<IO> {
    io: Arc<Mutex<IO>>,
    wakers: Arc<BothHalves>,
}

#[derive(Default)]
struct BothHalves {
    read: Mutex<Option<Waker>>,
    write: Mutex<Option<Waker>>,
}

impl Wake for BothHalves {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        for slot in [&self.read, &self.write] {
            let waker = lock(slot).take();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl<IO> Shared<IO> {
    pub(super) fn new(io: IO) -> Self {
        Self {
            io: Arc::new(Mutex::new(io)),
            wakers: Arc::default(),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, IO> {
        lock(&self.io)
    }

    fn poll_half<R>(
        &self,
        half: &Mutex<Option<Waker>>,
        cx: &Context<'_>,
        f: impl FnOnce(Pin<&mut IO>, &mut Context<'_>) -> Poll<R>,
    ) -> Poll<R>
    where
        IO: Unpin,
    {
        register(half, cx.waker());
        let waker = Waker::from(Arc::clone(&self.wakers));
        f(
            Pin::new(&mut *self.lock()),
            &mut Context::from_waker(&waker),
        )
    }
}

impl<IO> Clone for Shared<IO> {
    fn clone(&self) -> Self {
        Self {
            io: Arc::clone(&self.io),
            wakers: Arc::clone(&self.wakers),
        }
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for Shared<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.poll_half(&self.wakers.read, cx, |io, cx| io.poll_read(cx, buf))
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for Shared<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.poll_half(&self.wakers.write, cx, |io, cx| io.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_half(&self.wakers.write, cx, |io, cx| io.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_half(&self.wakers.write, cx, |io, cx| io.poll_shutdown(cx))
    }
}

/// An already-closed guest stream for a refused receive call.
pub(super) struct Closed;

impl<D> StreamProducer<D> for Closed {
    type Item = u8;
    type Buffer = BytesMut;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _store: StoreContextMut<'a, D>,
        _dst: Destination<'a, Self::Item, Self::Buffer>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        Poll::Ready(Ok(StreamResult::Dropped))
    }
}

/// Serves a guest `stream<u8>` read from an [`AsyncRead`].
///
/// The IO is released the moment the stream ends, however it ends: a pipe end
/// kept alive past that would hide a dead transport from its other side.
pub(super) struct AsyncReadProducer<IO> {
    io: Option<IO>,
    ended: Option<oneshot::Sender<Result<(), super::TlsError>>>,
}

impl<IO> AsyncReadProducer<IO> {
    pub(super) fn new(io: IO, ended: oneshot::Sender<Result<(), super::TlsError>>) -> Self {
        Self {
            io: Some(io),
            ended: Some(ended),
        }
    }

    fn end(&mut self, result: std::io::Result<()>) {
        self.io = None;
        if let Some(ended) = self.ended.take() {
            let _ = ended.send(result.map_err(super::TlsError::from));
        }
    }
}

impl<IO> Drop for AsyncReadProducer<IO> {
    fn drop(&mut self) {
        self.end(Ok(()));
    }
}

impl<D, IO> StreamProducer<D> for AsyncReadProducer<IO>
where
    IO: AsyncRead + Send + Unpin + 'static,
{
    type Item = u8;
    type Buffer = BytesMut;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<'a, D>,
        dst: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let Some(io) = self.io.as_mut() else {
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        let mut dst = dst.as_direct(store, CAPACITY);
        let remaining = dst.remaining();
        // A zero-length read asks only whether the stream is ready, which an
        // `AsyncRead` cannot answer without reading; say yes and read on the
        // next poll (WebAssembly/component-model#561).
        if remaining.is_empty() {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let mut buf = ReadBuf::new(remaining);
        match Pin::new(io).poll_read(cx, &mut buf) {
            Poll::Ready(Ok(())) if buf.filled().is_empty() => {
                self.end(Ok(()));
                Poll::Ready(Ok(StreamResult::Dropped))
            }
            Poll::Ready(Ok(())) => {
                let n = buf.filled().len();
                dst.mark_written(n);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Err(e)) => {
                self.end(Err(e));
                Poll::Ready(Ok(StreamResult::Dropped))
            }
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Where a consumer reports how its IO ended: the IO back on a clean end, so
/// the caller can shut it down, or the error that ended it.
type Ended<IO> = oneshot::Sender<std::io::Result<IO>>;

/// Drains a guest `stream<u8>` into an [`AsyncWrite`], flushing each write so
/// accepted bytes reach the transport while the guest keeps its stream open.
pub(super) struct AsyncWriteConsumer<IO> {
    io: Option<(IO, Ended<IO>)>,
    phase: WritePhase,
}

#[derive(Clone, Copy)]
enum WritePhase {
    Writing,
    /// Bytes accepted from the current write operation are not yet flushed.
    FlushingCurrent,
    /// Bytes accepted from a cancelled write operation are not yet flushed.
    FlushingCancelled,
}

impl<IO> AsyncWriteConsumer<IO> {
    pub(super) fn new(io: IO, ended: Ended<IO>) -> Self {
        Self {
            io: Some((io, ended)),
            phase: WritePhase::Writing,
        }
    }

    fn end(&mut self, result: std::io::Result<()>) {
        if let Some((io, ended)) = self.io.take() {
            let _ = ended.send(result.map(|()| io));
        }
    }
}

impl<IO> Drop for AsyncWriteConsumer<IO> {
    fn drop(&mut self) {
        self.end(Ok(()));
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWriteConsumer<IO> {
    fn flush(
        &mut self,
        cx: &mut Context<'_>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let Some((io, _)) = self.io.as_mut() else {
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        match Pin::new(io).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.phase = WritePhase::Writing;
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Err(err)) => {
                self.end(Err(err));
                Poll::Ready(Ok(StreamResult::Dropped))
            }
            // Cancellation leaves accepted bytes buffered. A later write or
            // shutdown must flush them without waiting for the cancelled call.
            Poll::Pending if finish => {
                self.phase = WritePhase::FlushingCancelled;
                Poll::Ready(Ok(StreamResult::Cancelled))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    /// Returns the number accepted from this operation, even if its flush blocks.
    fn poll_bytes(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &[u8],
        finish: bool,
    ) -> (usize, Poll<wasmtime::Result<StreamResult>>) {
        match self.phase {
            WritePhase::Writing => {}
            WritePhase::FlushingCurrent => return (0, self.flush(cx, finish)),
            WritePhase::FlushingCancelled => match self.flush(cx, finish) {
                Poll::Ready(Ok(StreamResult::Completed)) => {
                    if bytes.is_empty() {
                        return (0, Poll::Ready(Ok(StreamResult::Completed)));
                    }
                }
                result => return (0, result),
            },
        }
        let Some((io, _)) = self.io.as_mut() else {
            return (0, Poll::Ready(Ok(StreamResult::Dropped)));
        };
        // A zero-length write is a readiness check, not end-of-stream.
        if bytes.is_empty() {
            return (
                0,
                Poll::Ready(Ok(if finish {
                    StreamResult::Cancelled
                } else {
                    StreamResult::Completed
                })),
            );
        }
        let count = match Pin::new(io).poll_write(cx, bytes) {
            Poll::Ready(Ok(0)) => {
                self.end(Err(std::io::ErrorKind::WriteZero.into()));
                return (0, Poll::Ready(Ok(StreamResult::Dropped)));
            }
            Poll::Ready(Ok(count)) => count,
            Poll::Ready(Err(err)) => {
                self.end(Err(err));
                return (0, Poll::Ready(Ok(StreamResult::Dropped)));
            }
            Poll::Pending if finish => return (0, Poll::Ready(Ok(StreamResult::Cancelled))),
            Poll::Pending => return (0, Poll::Pending),
        };
        self.phase = WritePhase::FlushingCurrent;
        (count, self.flush(cx, finish))
    }
}

impl<D, IO> StreamConsumer<D> for AsyncWriteConsumer<IO>
where
    IO: AsyncWrite + Send + Unpin + 'static,
{
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        src: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut src = src.as_direct(store);
        let (count, result) = self.poll_bytes(cx, src.remaining(), finish);
        src.mark_read(count);
        result
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Wake;

    use tokio::io::AsyncWriteExt as _;

    use super::*;

    #[derive(Default)]
    struct Flag(AtomicBool);

    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A transport keeping one waker per direction, the shape of tokio's own.
    #[derive(Default)]
    struct OneWakerPerDirection {
        write_waker: Option<Waker>,
    }

    impl AsyncRead for OneWakerPerDirection {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            // A read that must first write — a TLS alert — waits on the write
            // direction with the reader's context.
            self.write_waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    impl AsyncWrite for OneWakerPerDirection {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.write_waker = Some(cx.waker().clone());
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// The reader overwriting the transport's single write waker must still
    /// wake the writer parked on it.
    #[test]
    fn a_read_registering_for_write_still_wakes_the_writer() {
        let mut shared = Shared::new(OneWakerPerDirection::default());
        let writer = Arc::new(Flag::default());
        let writer_waker = Waker::from(Arc::clone(&writer));
        let reader_waker = Waker::from(Arc::new(Flag::default()));

        assert!(
            Pin::new(&mut shared)
                .poll_write(&mut Context::from_waker(&writer_waker), b"x")
                .is_pending()
        );
        let mut buf = [0u8; 1];
        assert!(
            Pin::new(&mut shared)
                .poll_read(
                    &mut Context::from_waker(&reader_waker),
                    &mut ReadBuf::new(&mut buf)
                )
                .is_pending()
        );
        let stored = shared.lock().write_waker.take().unwrap();
        stored.wake();
        assert!(writer.0.load(Ordering::SeqCst), "the writer was stranded");
    }

    #[test]
    fn wake_callbacks_run_without_holding_their_registration_lock() {
        struct Reentrant(Arc<BothHalves>);
        impl Wake for Reentrant {
            fn wake(self: Arc<Self>) {
                assert!(self.0.read.try_lock().is_ok());
                assert!(self.0.write.try_lock().is_ok());
            }
        }
        let halves = Arc::new(BothHalves::default());
        *lock(&halves.read) = Some(Waker::from(Arc::new(Reentrant(halves.clone()))));
        *lock(&halves.write) = Some(Waker::from(Arc::new(Reentrant(halves.clone()))));
        halves.wake_by_ref();
    }

    #[derive(Default)]
    struct FlushState {
        ready: bool,
        buffered: Vec<u8>,
        delivered: Vec<u8>,
    }

    struct ControlledFlush(Arc<Mutex<FlushState>>);
    impl AsyncWrite for ControlledFlush {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            lock(&self.0).buffered.extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let mut state = lock(&self.0);
            if !state.ready {
                return Poll::Pending;
            }
            let buffered = std::mem::take(&mut state.buffered);
            state.delivered.extend(buffered);
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    #[test]
    fn a_write_after_cancelled_flush_consumes_its_own_bytes() {
        let state = Arc::new(Mutex::new(FlushState::default()));
        let (ended, _) = oneshot::channel();
        let mut consumer = AsyncWriteConsumer::new(ControlledFlush(state.clone()), ended);
        let mut cx = Context::from_waker(Waker::noop());
        let (count, result) = consumer.poll_bytes(&mut cx, b"first", false);
        assert_eq!(count, 5);
        assert!(result.is_pending());
        let (count, result) = consumer.poll_bytes(&mut cx, b"", true);
        assert_eq!(count, 0);
        assert!(matches!(result, Poll::Ready(Ok(StreamResult::Cancelled))));
        assert!(lock(&state).delivered.is_empty());

        lock(&state).ready = true;
        let (count, result) = consumer.poll_bytes(&mut cx, b"second", false);
        assert_eq!(
            count, 6,
            "completion must consume the new operation's source"
        );
        assert!(matches!(result, Poll::Ready(Ok(StreamResult::Completed))));
        assert_eq!(lock(&state).delivered, b"firstsecond");
    }

    #[test]
    fn a_pending_flush_can_finish_after_its_source_was_consumed() {
        let state = Arc::new(Mutex::new(FlushState::default()));
        let (ended, _) = oneshot::channel();
        let mut consumer = AsyncWriteConsumer::new(ControlledFlush(state.clone()), ended);
        let mut cx = Context::from_waker(Waker::noop());
        let (count, result) = consumer.poll_bytes(&mut cx, b"data", false);
        assert_eq!(count, 4);
        assert!(result.is_pending());
        lock(&state).ready = true;
        let (count, result) = consumer.poll_bytes(&mut cx, b"", false);
        assert_eq!(count, 0);
        assert!(matches!(result, Poll::Ready(Ok(StreamResult::Completed))));
        assert_eq!(lock(&state).delivered, b"data");
    }

    #[test]
    fn a_partial_write_completes_once_its_own_flush_finishes() {
        let state = Arc::new(Mutex::new(FlushState::default()));
        let (ended, _) = oneshot::channel();
        let mut consumer = AsyncWriteConsumer::new(ControlledFlush(state.clone()), ended);
        let mut cx = Context::from_waker(Waker::noop());
        let (count, result) = consumer.poll_bytes(&mut cx, b"part1", false);
        assert_eq!(count, 5);
        assert!(result.is_pending());

        lock(&state).ready = true;
        let (count, result) = consumer.poll_bytes(&mut cx, b"part2", false);
        assert_eq!(
            count, 0,
            "completing the current write's flush must not consume additional bytes"
        );
        assert!(matches!(result, Poll::Ready(Ok(StreamResult::Completed))));
        assert_eq!(lock(&state).delivered, b"part1");
    }

    /// A dead reader must reach the writer as a broken pipe, not a full one.
    #[tokio::test]
    async fn a_producer_that_ends_releases_its_io() {
        let (reader, mut writer) = tokio::io::duplex(CAPACITY);
        let (ended, ended_rx) = oneshot::channel();
        drop(AsyncReadProducer::new(reader, ended));
        ended_rx.await.unwrap().unwrap();
        let err = writer.write_all(b"x").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }
}
