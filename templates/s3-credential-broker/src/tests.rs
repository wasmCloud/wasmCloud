use std::collections::VecDeque;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use wstd::http::body::{Frame, HttpBody};

use super::{Body, Bytes, MAX_UPLOAD_BYTES, StatusCode, read_upload};

struct Frames {
    frames: VecDeque<Result<Frame<Bytes>, wstd::http::Error>>,
    reads: Arc<AtomicUsize>,
}

impl HttpBody for Frames {
    type Data = Bytes;
    type Error = wstd::http::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frames = self.get_mut();
        frames.reads.fetch_add(1, Ordering::Relaxed);
        Poll::Ready(frames.frames.pop_front())
    }
}

// These in-memory bodies are always ready, so they need no WASI reactor.
fn read(body: Body) -> Poll<Result<Bytes, StatusCode>> {
    pin!(read_upload(body)).poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn accepts_empty_and_exact_limit_bodies() {
    for data in [Vec::new(), vec![42; MAX_UPLOAD_BYTES]] {
        assert_eq!(read(data.clone().into()), Poll::Ready(Ok(data.into())));
    }
}

#[test]
fn rejects_body_above_limit() {
    assert_eq!(
        read(vec![42; MAX_UPLOAD_BYTES + 1].into()),
        Poll::Ready(Err(StatusCode::PAYLOAD_TOO_LARGE))
    );
}

#[test]
fn accepts_unknown_length_body_at_limit() {
    let body = Body::from_http_body(Frames {
        frames: VecDeque::from([
            Ok(Frame::data(vec![42; MAX_UPLOAD_BYTES / 2].into())),
            Ok(Frame::data(vec![42; MAX_UPLOAD_BYTES / 2].into())),
        ]),
        reads: Arc::default(),
    });
    assert_eq!(body.content_length(), None);
    assert_eq!(
        read(body),
        Poll::Ready(Ok(vec![42; MAX_UPLOAD_BYTES].into()))
    );
}

#[test]
fn stops_reading_unknown_length_body_when_it_exceeds_limit() {
    let reads = Arc::new(AtomicUsize::new(0));
    let body = Body::from_http_body(Frames {
        frames: VecDeque::from([
            Ok(Frame::data(vec![42; MAX_UPLOAD_BYTES].into())),
            Ok(Frame::data(Bytes::from_static(b"x"))),
            Err(wstd::http::Error::msg("must not read past the limit")),
        ]),
        reads: Arc::clone(&reads),
    });
    assert_eq!(body.content_length(), None);
    assert_eq!(read(body), Poll::Ready(Err(StatusCode::PAYLOAD_TOO_LARGE)));
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

#[test]
fn reports_body_read_failure_as_bad_request() {
    let body = Body::from_http_body(Frames {
        frames: VecDeque::from([
            Ok(Frame::data(Bytes::from_static(b"incomplete"))),
            Err(wstd::http::Error::msg("body read failed")),
        ]),
        reads: Arc::default(),
    });
    assert_eq!(read(body), Poll::Ready(Err(StatusCode::BAD_REQUEST)));
}
