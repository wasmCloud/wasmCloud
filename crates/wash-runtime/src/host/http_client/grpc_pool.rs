//! HTTP/2 pool lifetime when two TLS identities share a connection quota.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use bytes::Bytes;
use http::uri::{Authority, Scheme};
use hyper::body::{Body, Frame, SizeHint};
use hyper_util::client::legacy::Builder;
use wasmtime_wasi_http::{Error, WasiBody};

use super::{BoundedConnector, PoolClient};

pub(super) enum GrpcPool {
    Persistent(Arc<PoolClient>),
    Active(ActivePools),
}

pub(super) struct ActivePools {
    // Boxed: a `Builder` is large, and `GrpcPool` holds this inline.
    builder: Box<Builder>,
    connector: BoundedConnector,
    origins: Mutex<HashMap<(Scheme, Authority), Weak<PoolClient>>>,
}

impl ActivePools {
    /// `builder` supplies the timer and idle timeout for every origin's pool.
    /// Each pool is made HTTP/2 only and keeps one idle connection per host
    /// here, whatever the builder says: that one connection is what
    /// concurrent RPCs to the origin multiplex onto.
    pub(super) fn new(mut builder: Builder, connector: BoundedConnector) -> Self {
        builder.http2_only(true).pool_max_idle_per_host(1);
        Self {
            builder: Box::new(builder),
            connector,
            origins: Mutex::default(),
        }
    }

    /// Each live origin owns its own Hyper pool. An RPC to a different
    /// origin cannot keep this origin's idle socket charged to the quota.
    pub(super) fn for_uri(&self, uri: &http::Uri) -> Result<Arc<PoolClient>, Error> {
        let origin = (
            uri.scheme().ok_or(Error::HttpRequestUriInvalid)?.clone(),
            uri.authority().ok_or(Error::HttpRequestUriInvalid)?.clone(),
        );
        let mut origins = self.origins.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(pool) = origins.get(&origin).and_then(Weak::upgrade) {
            return Ok(pool);
        }
        origins.retain(|_, pool| pool.strong_count() > 0);
        let pool = Arc::new(self.builder.build(self.connector.clone()));
        origins.insert(origin, Arc::downgrade(&pool));
        Ok(pool)
    }
}

/// Either half of a streaming RPC can outlive the response head. Keep its
/// pool available for multiplexing until both halves finish or are dropped.
pub(super) struct StreamingBody {
    body: WasiBody,
    pool: Option<Arc<PoolClient>>,
}

impl StreamingBody {
    pub(super) fn hold(body: WasiBody, pool: Arc<PoolClient>) -> WasiBody {
        if body.is_end_stream() {
            return body;
        }
        WasiBody::new(Self {
            body,
            pool: Some(pool),
        })
    }
}

impl Body for StreamingBody {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        if matches!(frame, Poll::Ready(None | Some(Err(_)))) || self.body.is_end_stream() {
            self.pool.take();
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
