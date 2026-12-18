//! The single long-lived **Service**. One instance, two roles:
//!
//!  * **HTTP ingress + router** (`wasi:http/handler`): the runtime routes
//!    inbound HTTP here because this is the service. It parses the request and
//!    dispatches by path to the stateless `users`/`todos` components over
//!    host-linked WIT calls.
//!  * **Shared Postgres session pool** (`wasi:cli/run`): it listens on a
//!    loopback Postgres port (`127.0.0.1:6432`) and hands each client
//!    connection a **pre-authenticated, pooled** session to the real upstream
//!    Postgres (session pooling, as in pgbouncer's session mode).
//!
//! This is the state/compute split that makes serverless database access
//! efficient: the stateless `users`/`todos` components open cheap loopback
//! connections and may be torn down at any time. Those connections are
//! virtualized in-process, with no TCP, TLS or auth. The expensive part is the
//! real TCP connections authenticated against the database, and those live
//! here, bounded and reused across both components and across instance churn. The database credentials exist
//! only in this component; the stateless components never see them.
//!
//! Upstream sessions authenticate with a password read from the
//! `upstream-password` labeled `wasmcloud:secrets` import, never from config.
//! When `UPSTREAM_TLS_SERVER_NAME` is set, each session is upgraded to TLS
//! over `wasi:tls` before it authenticates, and the server's certificate must
//! match that name under the host's trust roots.
//!
//! Lifecycle of one client connection:
//!
//!  1. The client (sqlx in `users`/`todos`) connects to `127.0.0.1:6432` and
//!     sends a Postgres `StartupMessage`.
//!  2. A pooled upstream session is checked out (or dialed and authenticated,
//!     up to `MAX_SESSIONS`; checkouts past the cap wait for a return), and
//!     the client's startup parameters are applied to it.
//!  3. The pool answers the handshake itself. It sends `AuthenticationOk`
//!     without asking for credentials, since only components in this workload
//!     can reach the loopback, and replays the real server's `ParameterStatus`
//!     values so the client sees an ordinary Postgres.
//!  4. Bytes are spliced between client and session at message granularity.
//!  5. The client disconnects, either cleanly with `Terminate` or abruptly
//!     when a serverless instance is torn down. The session is then reset with
//!     `Sync` + `ROLLBACK` + `DISCARD ALL` and returned to the pool for the
//!     next client. Sessions that fail to reset, or take too long, are
//!     dropped, freeing capacity.
//!
//! Not supported (out of scope for a session-pooling template): `COPY`
//! sub-protocol, `CancelRequest`, SCRAM authentication, and TLS on the
//! loopback hop.

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({
        path: "../wit",
        world: "service",
        generate_all,
    });
}

mod tls;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::task::{Poll, Waker};

use bindings::exports::wasi::cli::run::Guest as RunGuest;
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::clocks::monotonic_clock::wait_for;
use bindings::wasi::http::types::{ErrorCode, Fields, Method, Request, Response};
use bindings::wasi::sockets::types::{
    IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, TcpSocket,
};
use bindings::wasmcloud::app::{todos, users};
use bindings::wasmcloud::secrets::reveal::reveal;
use bindings::wasmcloud::secrets::store::SecretValue;

/// Loopback Postgres endpoint the stateless backends connect to.
const POOLER_ADDR: Ipv4SocketAddress = Ipv4SocketAddress {
    port: 6432,
    address: (127, 0, 0, 1),
};

/// Upper bound on concurrent upstream sessions. Checkouts past the cap wait
/// for a session to be returned instead of dialing more.
///
/// This has to exceed the total number of warm backend instances
/// (`poolSize` summed over `users` and `todos` in `.wash/config.yaml`, 8 as
/// configured). A warm instance keeps its sqlx connection open for as long as
/// it lives, which pins one session here for that whole time. Sizing the
/// cap at or below the warm-instance count would leave a request served by a
/// cold instance waiting for a session that is never coming back. The slack
/// between the two is what serves bursts past the warm set.
const MAX_SESSIONS: usize = 16;

/// Sessions dialed and authenticated at startup, before the first request.
const PREWARM_SESSIONS: usize = 4;

/// Upper bound on messages other than `DataRow` drained during a session
/// reset. A session that exceeds it is protocol-wedged (e.g. dropped
/// mid-`COPY`) and is discarded rather than reused.
const DRAIN_LIMIT: usize = 10_000;

/// Upper bound on a single protocol message from either peer: the 1 GiB that
/// Postgres itself allows. A length past it can only be corruption, so the
/// connection is closed rather than buffered toward it.
const MAX_MESSAGE_LEN: i32 = 1 << 30;

/// How long a session reset may take, from the moment the client goes away
/// until the session is clean. A session that has not finished by then is
/// discarded: the upstream may have gone silent, a client may have stopped
/// reading a response, or the protocol may have left fewer `ReadyForQuery`
/// messages than the reset is waiting for.
const RESET_TIMEOUT_NS: u64 = 30_000_000_000;

/// How long dialing one upstream session may take, from the TCP connect
/// through TLS and authentication. A server that accepts the connection but
/// never answers would otherwise hold the dial's capacity slot forever.
const DIAL_TIMEOUT_NS: u64 = 10_000_000_000;

/// Upper bound on a request body the router buffers for a backend.
const MAX_BODY_LEN: usize = 1024 * 1024;

struct Component;

// ---------------------------------------------------------------------------
// HTTP ingress + router (wasi:http/handler)
// ---------------------------------------------------------------------------

impl HttpGuest for Component {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let method = method_str(&request.get_method());
        let target = request
            .get_path_with_query()
            .unwrap_or_else(|| "/".to_string());
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path.to_string(), query.to_string()),
            None => (target, String::new()),
        };

        let Some(body) = read_body(request).await else {
            return Ok(make_response(
                413,
                "application/json",
                br#"{"error":"request body too large"}"#.to_vec(),
            ));
        };
        let (status, content_type, body) = route(&method, &path, &query, body).await;
        Ok(make_response(status, &content_type, body))
    }
}

/// Dispatch by path to the matching stateless backend over a host-linked WIT
/// call. The backends run sqlx on a current-thread Tokio runtime (the sqlx
/// `wasm32-wasip2` pattern), so this call is synchronous.
async fn route(method: &str, path: &str, query: &str, body: Vec<u8>) -> (u16, String, Vec<u8>) {
    if path == "/users" || path.starts_with("/users/") {
        let r = users::handle(users::Request {
            method: method.to_string(),
            path: path.to_string(),
            query: query.to_string(),
            body,
        })
        .await;
        (r.status, r.content_type, r.body)
    } else if path == "/todos" || path.starts_with("/todos/") {
        let r = todos::handle(todos::Request {
            method: method.to_string(),
            path: path.to_string(),
            query: query.to_string(),
            body,
        })
        .await;
        (r.status, r.content_type, r.body)
    } else if path == "/" {
        (
            200,
            "application/json".to_string(),
            br#"{"routes":["/users","/todos"]}"#.to_vec(),
        )
    } else {
        (
            404,
            "application/json".to_string(),
            br#"{"error":"not found"}"#.to_vec(),
        )
    }
}

/// Read the whole request body for the backend, or `None` when it is larger
/// than [`MAX_BODY_LEN`].
async fn read_body(request: Request) -> Option<Vec<u8>> {
    let (_done, done) = bindings::wit_future::new(|| Ok(()));
    let (mut rx, _trailers) = Request::consume_body(request, done);
    let mut body = Vec::new();
    loop {
        let (result, chunk) = rx.read(Vec::with_capacity(16 * 1024)).await;
        body.extend_from_slice(&chunk);
        if body.len() > MAX_BODY_LEN {
            return None;
        }
        if !matches!(result, wit_bindgen::StreamResult::Complete(_)) {
            return Some(body);
        }
    }
}

fn method_str(method: &Method) -> String {
    match method {
        Method::Get => "GET".to_string(),
        Method::Post => "POST".to_string(),
        Method::Put => "PUT".to_string(),
        Method::Delete => "DELETE".to_string(),
        Method::Patch => "PATCH".to_string(),
        Method::Head => "HEAD".to_string(),
        Method::Options => "OPTIONS".to_string(),
        Method::Connect => "CONNECT".to_string(),
        Method::Trace => "TRACE".to_string(),
        Method::Other(s) => s.clone(),
    }
}

fn make_response(status: u16, content_type: &str, body: Vec<u8>) -> Response {
    let headers = Fields::new();
    let _ = headers.set("content-type", &[content_type.as_bytes().to_vec()]);
    let (mut tx, rx) = bindings::wit_stream::new();
    let (trailers_tx, trailers_rx) = bindings::wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _result) = Response::new(headers, Some(rx), trailers_rx);
    let _ = response.set_status_code(status);
    response
}

// ---------------------------------------------------------------------------
// Shared session pool (wasi:cli/run)
// ---------------------------------------------------------------------------

impl RunGuest for Component {
    async fn run() -> Result<(), ()> {
        let password = upstream_password().await.map_err(|err| {
            eprintln!("service: {err}");
        })?;
        let Some(upstream) = upstream_config(password) else {
            eprintln!("service: UPSTREAM_ADDR is not a valid IPv4 host:port");
            return Err(());
        };

        let listener = create_listener(POOLER_ADDR).map_err(|e| {
            eprintln!("service: failed to bind {POOLER_ADDR:?}: {e}");
        })?;
        let mut accept = listener.listen().map_err(|e| {
            eprintln!("service: listen failed: {e:?}");
        })?;

        let pool = Rc::new(Pool::new(upstream));

        // Prewarm concurrently with accepting: readiness to serve is not
        // gated on the upstream dials (a slow or unreachable database should
        // not delay the listener), and clients that connect early simply
        // check out sessions on demand.
        let prewarm = async {
            let dialed = pool.prewarm().await;
            // Log the identity in use (never the password) so a mis-set
            // UPSTREAM_USER/UPSTREAM_DB is visible instead of a silent
            // fallback to the defaults.
            eprintln!(
                "service: pool listening on 127.0.0.1:{} ({dialed} of {} sessions prewarmed as {:?} to db {:?}, cap {})",
                POOLER_ADDR.port,
                PREWARM_SESSIONS,
                pool.upstream.user,
                pool.upstream.database,
                MAX_SESSIONS,
            );
        };
        let accept_loop = async {
            while let Some(client) = accept.next().await {
                wit_bindgen::spawn_local(serve_client(client, Rc::clone(&pool)));
            }
        };
        futures::join!(prewarm, accept_loop);
        Ok(())
    }
}

/// Upstream address and the credentials the pool authenticates with. Held
/// only by this component; clients on the loopback never present them.
struct Upstream {
    addr: Ipv4SocketAddress,
    user: String,
    password: String,
    database: String,
    /// Set to require TLS: the server's certificate must match this name.
    tls_server_name: Option<String>,
}

/// One checkout's place in the wait queue. Each freed slot is granted to
/// exactly one ticket, so a return wakes one checkout rather than every
/// waiter.
#[derive(Default)]
struct Ticket {
    /// Set by the pool when this ticket may take the slot just freed. Only
    /// the ticket at the head of the queue is ever granted.
    granted: Cell<bool>,
    waker: RefCell<Option<Waker>>,
}

/// The shared pool: idle pre-authenticated sessions, a live count against
/// `MAX_SESSIONS`, and a queue of checkouts waiting at the cap. The guest is
/// single-threaded, so `RefCell`/`Cell` are all the synchronization needed.
struct Pool {
    upstream: Upstream,
    idle: RefCell<Vec<Session>>,
    /// Sessions currently open (idle + checked out).
    live: Cell<usize>,
    /// Checkouts blocked at the cap, oldest first.
    waiters: RefCell<VecDeque<Rc<Ticket>>>,
    /// Raw `ParameterStatus` payloads captured from the first upstream
    /// handshake, replayed verbatim to every loopback client so it sees the
    /// real server's settings (encoding, version, ...).
    server_params: RefCell<Vec<Vec<u8>>>,
    /// Source of fabricated `BackendKeyData` process ids for clients.
    next_client_id: Cell<i32>,
}

/// Outcome of the non-blocking half of a checkout.
enum Checkout {
    /// An idle session was available.
    Reuse(Session),
    /// A capacity slot was claimed; the caller dials a new session.
    Dial,
}

impl Pool {
    fn new(upstream: Upstream) -> Self {
        Pool {
            upstream,
            idle: RefCell::new(Vec::new()),
            live: Cell::new(0),
            waiters: RefCell::new(VecDeque::new()),
            server_params: RefCell::new(Vec::new()),
            next_client_id: Cell::new(1),
        }
    }

    /// Dial and authenticate the initial sessions so the first requests are
    /// served from warm connections (and so the server parameters are
    /// captured before the first client handshake).
    /// Returns how many sessions were dialed.
    async fn prewarm(&self) -> usize {
        for dialed in 0..PREWARM_SESSIONS {
            // Claim a capacity slot before dialing, exactly like a checkout:
            // clients may already be connecting concurrently, and the cap is
            // a shared budget that prewarm must not push the pool past.
            if self.live.get() >= MAX_SESSIONS {
                return dialed;
            }
            self.live.set(self.live.get() + 1);
            match self.dial().await {
                Ok(session) => {
                    self.idle.borrow_mut().push(session);
                    // A checkout may be waiting at the cap for this session.
                    self.grant_slot();
                }
                Err(e) => {
                    self.live.set(self.live.get() - 1);
                    self.grant_slot();
                    eprintln!("service: prewarm failed (will retry on demand): {e}");
                    return dialed;
                }
            }
        }
        PREWARM_SESSIONS
    }

    /// Check out a session: reuse an idle one, dial a new one under the cap,
    /// or wait for a return.
    async fn acquire(self: &Rc<Self>) -> Result<Session, String> {
        let ticket = Rc::new(Ticket::default());
        let mut queued = false;
        let claimed = futures::future::poll_fn(|cx| {
            // A checkout takes a slot only when nothing is queued ahead of it,
            // or when this ticket has been granted the slot the pool just
            // freed. Together those keep checkouts FIFO and let a return wake
            // exactly one of them: a fresh checkout cannot jump the queue, and
            // a queued one is woken only when a slot is actually its to take.
            let may_take = if queued {
                ticket.granted.get()
            } else {
                self.waiters.borrow().is_empty()
            };
            if may_take {
                // The ticket stays queued until the slot is in hand, so that a
                // fresh checkout arriving in between still sees a non-empty
                // queue and waits its turn.
                let claim = |pool: &Self| {
                    if queued {
                        pool.leave_queue(&ticket);
                        // Capacity freed while this ticket waited may have
                        // gone unclaimed: a return that found every queued
                        // ticket already granted grants nobody, and a
                        // checkout that queued after it would otherwise wait
                        // for an unrelated return.
                        pool.grant_spare();
                    }
                };
                let idle = self.idle.borrow_mut().pop();
                if let Some(session) = idle {
                    claim(self);
                    return Poll::Ready(Checkout::Reuse(session));
                }
                if self.live.get() < MAX_SESSIONS {
                    self.live.set(self.live.get() + 1);
                    claim(self);
                    return Poll::Ready(Checkout::Dial);
                }
                // Granted, but the slot is gone: `close` can drain an idle
                // session that a `release` had already granted to this
                // ticket, granting its slot a second time elsewhere. Drop the
                // grant so the next freed slot can reach this ticket again;
                // a ticket left marked granted would be skipped by
                // `grant_slot` forever.
                ticket.granted.set(false);
            }
            *ticket.waker.borrow_mut() = Some(cx.waker().clone());
            if !queued {
                self.waiters.borrow_mut().push_back(Rc::clone(&ticket));
                queued = true;
            }
            Poll::Pending
        })
        .await;

        match claimed {
            Checkout::Reuse(session) => Ok(session),
            Checkout::Dial => match self.dial().await {
                Ok(session) => Ok(session),
                Err(e) => {
                    // Release the claimed capacity slot.
                    self.live.set(self.live.get() - 1);
                    self.grant_slot();
                    Err(e)
                }
            },
        }
    }

    /// Return a healthy (reset) session for the next client.
    fn release(&self, session: Session) {
        self.idle.borrow_mut().push(session);
        self.grant_slot();
    }

    /// Discard a broken session and the idle sessions with it, since they were
    /// dialed to the same upstream, freeing their capacity slots.
    ///
    /// A session almost only fails mid-use because the upstream went away: a
    /// restart, a failover, an idle-session timeout. The parked sessions have
    /// no pump running to notice that, so without this the pool hands them out
    /// one at a time and each costs another client a failed request before it
    /// is recognised as dead. Dropping them together means one request
    /// discovers the outage and the next checkout dials fresh.
    fn close(&self, session: Session) {
        self.discard(session);

        let stale: Vec<Session> = self.idle.borrow_mut().drain(..).collect();
        for session in stale {
            drop(session);
            self.live.set(self.live.get() - 1);
            self.grant_slot();
        }
    }

    /// Discard one session that cannot be reused although the upstream is
    /// still healthy (a reset that overran or failed), freeing only its own
    /// capacity slot. The idle sessions are left alone.
    fn discard(&self, session: Session) {
        drop(session);
        self.live.set(self.live.get() - 1);
        self.grant_slot();
    }

    /// Hand the slot that was just freed to the longest-waiting checkout that
    /// has not already been granted one. Exactly one slot is freed per call, so
    /// exactly one checkout is woken. Waking all of them would make every
    /// checkout cost O(waiters).
    ///
    /// Skipping already-granted tickets is what makes a burst of returns
    /// correct: several sessions can be freed before any woken checkout gets to
    /// run (a database restart closes all of them at once), and each freed slot
    /// has to reach a *different* checkout. Granting them all to the same
    /// ticket would wake one checkout and strand the rest of the sessions.
    fn grant_slot(&self) {
        let mut waiters = self.waiters.borrow_mut();
        // Discard tickets whose checkout has gone away (the queue holds the
        // only reference left), so an abandoned checkout cannot strand a slot.
        waiters.retain(|t| Rc::strong_count(t) > 1);
        let waker = waiters
            .iter()
            .find(|t| !t.granted.get())
            .and_then(|ticket| {
                ticket.granted.set(true);
                ticket.waker.borrow_mut().take()
            });
        // Wake outside the borrow: the woken task may re-enter the pool.
        drop(waiters);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Grant a waiting checkout if the pool holds capacity that no granted
    /// ticket is already on its way to take.
    fn grant_spare(&self) {
        let spare = self.idle.borrow().len() + MAX_SESSIONS.saturating_sub(self.live.get());
        let promised = self
            .waiters
            .borrow()
            .iter()
            .filter(|t| t.granted.get())
            .count();
        if spare > promised {
            self.grant_slot();
        }
    }

    /// Remove a checkout's ticket once it has its slot in hand. Removal is by
    /// identity, not position: a granted ticket is not necessarily at the head
    /// when several slots were freed at once.
    fn leave_queue(&self, ticket: &Rc<Ticket>) {
        let mut waiters = self.waiters.borrow_mut();
        if let Some(pos) = waiters.iter().position(|t| Rc::ptr_eq(t, ticket)) {
            waiters.remove(pos);
        }
    }

    /// Dial an upstream session within [`DIAL_TIMEOUT_NS`]. The caller holds
    /// a capacity slot for the dial and gives it back on error.
    async fn dial(&self) -> Result<Session, String> {
        let attempt = self.dial_session();
        let timeout = wait_for(DIAL_TIMEOUT_NS);
        futures::pin_mut!(attempt, timeout);
        match futures::future::select(attempt, timeout).await {
            futures::future::Either::Left((result, _)) => result,
            futures::future::Either::Right(_) => Err("timed out dialing the upstream".to_string()),
        }
    }

    /// Dial the upstream and run the Postgres startup + authentication
    /// handshake with the pool's credentials.
    async fn dial_session(&self) -> Result<Session, String> {
        let mut session = Session::connect(
            IpSocketAddress::Ipv4(self.upstream.addr),
            self.upstream.tls_server_name.as_deref(),
        )
        .await?;

        session
            .tx
            .write_all(startup_message(
                &self.upstream.user,
                &self.upstream.database,
            ))
            .await;

        // Collected per dial and stored only once the handshake succeeds, and
        // only if no earlier dial got there first: concurrent dials (prewarm
        // racing a checkout) would otherwise each append a full copy.
        let mut params = Vec::new();
        loop {
            let msg = match session.read_msg().await {
                Some(msg) => msg,
                None => return Err("upstream closed during handshake".to_string()),
            };
            match msg.kind {
                // AuthenticationRequest; the payload's leading i32 says which.
                b'R' => match be_i32(msg.payload()) {
                    Some(0) => {} // AuthenticationOk
                    Some(3) => {
                        // AuthenticationCleartextPassword
                        let mut password = self.upstream.password.clone().into_bytes();
                        password.push(0);
                        session.tx.write_all(pg_msg(b'p', &password)).await;
                    }
                    Some(code) => {
                        return Err(format!(
                            "unsupported auth method {code} (this template supports \
                             trust and password; set POSTGRES_HOST_AUTH_METHOD=password)"
                        ));
                    }
                    None => return Err("malformed authentication message".to_string()),
                },
                // ParameterStatus: capture once, replayed to every client.
                b'S' => params.push(msg.payload().to_vec()),
                b'K' => {} // BackendKeyData: clients get fabricated ones.
                b'E' => return Err(error_response_text(msg.payload())),
                b'N' => {} // NoticeResponse
                // ReadyForQuery: the session is authenticated and idle.
                b'Z' => {
                    let mut server_params = self.server_params.borrow_mut();
                    if server_params.is_empty() {
                        *server_params = params;
                    }
                    return Ok(session);
                }
                _ => {}
            }
        }
    }
}

/// A pooled upstream session: a live socket plus its stream halves. Outbound
/// bytes are written to `tx`; inbound messages are read via `read_msg`
/// (buffered in `buf`).
struct Session {
    _sock: Rc<TcpSocket>,
    tx: ByteWriter,
    rx: ByteReader,
    // The receive-completion future must stay alive for the life of the
    // session: dropping it cancels the receive, which would make the next
    // (reused) read on a pooled session fail.
    _recv: RecvFuture,
    // Set when `tx`/`rx` are the plaintext side of a TLS connection; keeps
    // both directions of the transform running, for the same reason.
    _tls: Option<tls::TlsGuards>,
    buf: Vec<u8>,
}

/// Byte stream halves produced by `wit_stream::new()` and `receive()`.
type ByteWriter = wit_bindgen::StreamWriter<u8>;
type ByteReader = wit_bindgen::StreamReader<u8>;
/// The `future<result<_, error-code>>` half returned by `tcp-socket.receive`.
type RecvFuture = wit_bindgen::FutureReader<Result<(), bindings::wasi::sockets::types::ErrorCode>>;

impl Session {
    /// Connect to the upstream, upgrading to TLS when `tls_server_name` is
    /// set. The certificate must match that name.
    async fn connect(
        addr: IpSocketAddress,
        tls_server_name: Option<&str>,
    ) -> Result<Session, String> {
        let sock = TcpSocket::create(IpAddressFamily::Ipv4)
            .map_err(|err| format!("upstream socket: {err:?}"))?;
        sock.connect(addr)
            .await
            .map_err(|err| format!("upstream connect failed: {err:?}"))?;
        let sock = Rc::new(sock);
        let (tx, rx, recv) = open_streams(&sock);

        let Some(server_name) = tls_server_name else {
            return Ok(Session::new(sock, tx, rx, recv, None));
        };
        let upgraded = tls::upgrade(tx, rx, server_name).await?;
        Ok(Session::new(
            sock,
            upgraded.tx,
            upgraded.rx,
            recv,
            Some(upgraded.guards),
        ))
    }

    /// Wrap an accepted client socket. The loopback hop is never TLS.
    fn from_socket(sock: Rc<TcpSocket>) -> Session {
        let (tx, rx, recv) = open_streams(&sock);
        Session::new(sock, tx, rx, recv, None)
    }

    fn new(
        sock: Rc<TcpSocket>,
        tx: ByteWriter,
        rx: ByteReader,
        recv: RecvFuture,
        tls: Option<tls::TlsGuards>,
    ) -> Session {
        Session {
            _sock: sock,
            tx,
            rx,
            _recv: recv,
            _tls: tls,
            buf: Vec::new(),
        }
    }

    /// Read one regular Postgres message (type byte + length-prefixed body).
    /// Returns `None` when the peer closes.
    async fn read_msg(&mut self) -> Option<Msg> {
        read_pg_msg(&mut self.rx, &mut self.buf).await
    }
}

/// Start a connected socket's one `send` and one `receive`, returning the
/// writer that feeds the send, the received bytes, and the receive's
/// completion.
fn open_streams(sock: &Rc<TcpSocket>) -> (ByteWriter, ByteReader, RecvFuture) {
    let (tx, out_rx) = bindings::wit_stream::new();
    let send_sock = Rc::clone(sock);
    // Drive the outbound stream for the life of the session.
    wit_bindgen::spawn_local(async move {
        let _ = send_sock.send(out_rx).await;
    });
    let (rx, recv) = sock.receive();
    (tx, rx, recv)
}

/// One regular Postgres protocol message, kept in wire form so it can be
/// forwarded without re-encoding. `raw` is `kind` + i32 length + body.
struct Msg {
    kind: u8,
    raw: Vec<u8>,
}

impl Msg {
    /// The message body (after the type byte and length).
    fn payload(&self) -> &[u8] {
        &self.raw[5..]
    }
}

// ---------------------------------------------------------------------------
// Per-client serving: handshake, splice, reset, return.
// ---------------------------------------------------------------------------

/// How the client side of a splice ended.
#[derive(Clone, Copy, PartialEq)]
enum ClientEnd {
    /// Still connected.
    Open,
    /// Sent `Terminate` or dropped; a reset is in flight on the session.
    Resetting,
}

/// What to do with the session once a client's splice has ended.
#[derive(Clone, Copy, PartialEq)]
enum SessionFate {
    /// The reset completed: return it to the pool.
    Release,
    /// The reset overran, but the upstream is healthy: drop this session only.
    Discard,
    /// The upstream closed or misbehaved: drop it and the idle sessions.
    Close,
}

async fn serve_client(client_sock: TcpSocket, pool: Rc<Pool>) {
    let mut client = Session::from_socket(Rc::new(client_sock));

    // -- Startup: read the client's `StartupMessage`. No credentials are
    // required on the loopback (only components in this workload can reach
    // it), but the reply waits until a session is in hand: the client must
    // see the real server's parameters, which are only known once a session
    // has been dialed, and its own startup parameters applied.
    let startup = match read_client_startup(&mut client).await {
        Some(startup) => startup,
        None => return,
    };

    // -- Check out a pooled upstream session (may wait at the cap).
    let mut session = match pool.acquire().await {
        Ok(session) => session,
        Err(e) => {
            eprintln!("service: checkout failed: {e}");
            // Dropping the client socket mid-startup surfaces in sqlx as a
            // failed connect, which its pool retries.
            return;
        }
    };

    // -- Apply the client's startup parameters (`DateStyle`, `TimeZone`,
    // `client_encoding`, ...) to the session, as the server would have done
    // had the client connected directly. `DISCARD ALL` reverts them on reset.
    let reported = match apply_startup_params(&mut session, &startup).await {
        Ok(reported) => reported,
        Err(StartupError::Rejected(error)) => {
            // The session itself is fine (the failed statement rolled back);
            // the client gets the server's error, as a direct connect would.
            client.tx.write_all(error).await;
            pool.release(session);
            return;
        }
        Err(StartupError::Broken) => {
            pool.close(session);
            return;
        }
    };
    client_handshake_reply(&mut client, &pool, &reported).await;

    // -- Splice until the client goes away, then reset the session. The two
    // pumps run concurrently in this task, so each connection is split into
    // its disjoint halves (reads on one side, writes on the other).
    let end = Cell::new(ClientEnd::Open);
    let fate = Cell::new(SessionFate::Close);
    // `ReadyForQuery` messages the upstream still owes the client: one per
    // forwarded `Query`, `Sync`, or `FunctionCall`. The reset is complete
    // only once every one of them, plus the three for the reset's own
    // messages, has arrived; matching on the `DISCARD ALL` tag alone would
    // be fooled by a client that sent `DISCARD ALL` itself just before going
    // away, returning the session with the reset's responses still in flight.
    let owed = Cell::new(0u64);
    // Set when the session side stops, whatever the reason.
    let session_done = Cell::new(false);
    // Wakes the watch below once the client has gone away or the session side
    // has stopped.
    let reset_waker: RefCell<Option<Waker>> = RefCell::new(None);
    let Session {
        _sock: client_sock,
        tx: client_tx,
        rx: mut client_rx,
        _recv: client_recv,
        _tls: _,
        buf: mut client_buf,
    } = client;
    let Session {
        _sock: session_sock,
        tx: mut session_tx,
        rx: mut session_rx,
        _recv: session_recv,
        _tls: session_tls,
        buf: mut session_buf,
    } = session;

    // Client -> session: forward messages, intercepting `Terminate`. On any
    // client end (graceful or an abrupt instance teardown) start the reset:
    // `Sync` closes any open extended-protocol sequence, `ROLLBACK` clears
    // any open transaction, `DISCARD ALL` clears session state (prepared
    // statements, GUCs, temp tables). The reset traffic also wakes the
    // session-side pump so it can observe the state change.
    //
    // Writes to a peer that has meanwhile gone away are safe: a wit stream
    // write to a dropped reader returns promptly with the unwritten values
    // (`StreamResult::Dropped`) rather than blocking.
    let client_to_session = async {
        // Set while an extended-protocol batch (Parse, Bind, Execute, ...) has
        // been forwarded without the `Sync` that ends it.
        let mut open_batch = false;
        loop {
            match read_pg_msg(&mut client_rx, &mut client_buf).await {
                Some(msg) if msg.kind == b'X' => break, // Terminate: not forwarded
                Some(msg) => {
                    if matches!(msg.kind, b'Q' | b'S' | b'F') {
                        owed.set(owed.get() + 1);
                    }
                    match msg.kind {
                        b'S' => open_batch = false,
                        b'P' | b'B' | b'E' | b'D' | b'C' | b'H' => open_batch = true,
                        _ => {}
                    }
                    session_tx.write_all(msg.raw).await;
                }
                None => break, // client dropped without Terminate
            }
        }
        // Count the replies the reset will produce before the session side
        // sees the reset start. The writes below can yield, and if the count
        // were raised after them, the session side could drain the replies
        // the client was owed, find nothing left owing, and return the session
        // with the reset's own replies still to come.
        owed.set(owed.get() + 3); // the reset's Sync, ROLLBACK, DISCARD ALL
        end.set(ClientEnd::Resetting);
        if let Some(waker) = reset_waker.borrow_mut().take() {
            waker.wake();
        }
        // A `CopyFail` ends a `COPY FROM STDIN` the client left running, and
        // is ignored outside one.
        session_tx
            .write_all(pg_msg(b'f', b"client went away\0"))
            .await;
        if open_batch {
            // `Sync` commits the implicit transaction of a batch outside
            // `BEGIN`, so a batch the client never finished would be committed
            // without the client ever seeing it succeed. Executing a portal
            // that does not exist fails the batch first, and the `Sync` then
            // rolls it back instead.
            let mut execute = b"pool reset: abort batch\0".to_vec();
            execute.extend_from_slice(&0i32.to_be_bytes());
            session_tx.write_all(pg_msg(b'E', &execute)).await;
        }
        session_tx.write_all(pg_msg(b'S', &[])).await; // Sync
        session_tx.write_all(query_message("ROLLBACK")).await;
        session_tx.write_all(query_message("DISCARD ALL")).await;
    };

    // Session -> client: forward responses while the client is connected; once
    // the reset starts, discard responses until every owed `ReadyForQuery`
    // has arrived, the last following `CommandComplete` for `DISCARD ALL`; the
    // session is then clean and reusable. `DRAIN_LIMIT` bounds a
    // protocol-wedged session.
    //
    // This is the row-carrying direction, so it forwards a whole read at a
    // time rather than a message at a time. Postgres sends one `DataRow` per
    // row: copying each into its own buffer and giving each its own stream
    // write is what made a large result set cost far more crossing the pool
    // than it did in the database. Framing is still tracked, and only
    // complete messages are forwarded, so `session_buf` always resumes on a
    // message boundary when the reset below takes over.
    let session_to_client = async {
        // Own the client's socket and write half so they drop the moment this
        // pump exits. When the upstream dies mid-session this is what unwinds
        // everything: closing the client's socket ends the other pump's read
        // and surfaces an error to the client instead of an indefinite hang.
        // The freed pool slot then lets the client's retry dial a fresh
        // session.
        let _client_sock = client_sock;
        let mut client_tx = client_tx;
        let mut drained = 0usize;
        let mut discard_done = false;
        loop {
            if end.get() == ClientEnd::Open {
                if !fill(&mut session_rx, &mut session_buf).await {
                    break; // upstream closed: not reusable
                }
                // The client may have gone away while this read was pending;
                // re-check before forwarding so the reset's own traffic is
                // never sent on to a client that is no longer there.
                if end.get() != ClientEnd::Open {
                    continue;
                }
                match complete_prefix(&session_buf) {
                    Some(0) => {} // only a partial message so far
                    Some(prefix) => {
                        let ready: Vec<u8> = session_buf.drain(..prefix).collect();
                        owed.set(owed.get().saturating_sub(count_ready(&ready)));
                        client_tx.write_all(ready).await;
                    }
                    None => break, // malformed length: not reusable
                }
                continue;
            }

            let msg = match read_pg_msg(&mut session_rx, &mut session_buf).await {
                Some(msg) => msg,
                None => break, // upstream closed: not reusable
            };
            // Rows of a result the client walked away from are expected and
            // bounded by the query; only other traffic counts toward the
            // wedge limit, so a client dropped mid-way through a large result
            // does not cost a healthy session.
            if msg.kind != b'D' {
                drained += 1;
                if drained > DRAIN_LIMIT {
                    eprintln!("service: session reset overran; discarding session");
                    fate.set(SessionFate::Discard);
                    break;
                }
            }
            if msg.kind == b'C' {
                discard_done = msg.payload().starts_with(b"DISCARD ALL");
            } else if msg.kind == b'Z' {
                owed.set(owed.get().saturating_sub(1));
                if owed.get() == 0 {
                    fate.set(if discard_done {
                        SessionFate::Release
                    } else {
                        SessionFate::Discard
                    });
                    break;
                }
            }
        }
        session_done.set(true);
        if let Some(waker) = reset_waker.borrow_mut().take() {
            waker.wake();
        }
    };

    // Watch the splice so it cannot hold the session's capacity slot forever.
    //
    // If the session side stops while the client is still connected, the
    // upstream is gone. Nothing would otherwise end the client side until a
    // warm backend happened to send its next query, so the splice ends at
    // once and the session is closed along with the idle ones.
    //
    // Once the client is gone, the reset gets [`RESET_TIMEOUT_NS`]. Without
    // that, a reset waiting for a `ReadyForQuery` that never comes, or a
    // forward blocked on a client that stopped reading, would never finish.
    let timed_out = {
        let splice = async {
            futures::join!(client_to_session, session_to_client);
        };
        let watch = async {
            let upstream_gone = futures::future::poll_fn(|cx| {
                if end.get() == ClientEnd::Resetting {
                    return Poll::Ready(false);
                }
                if session_done.get() {
                    return Poll::Ready(true);
                }
                *reset_waker.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            })
            .await;
            if !upstream_gone {
                wait_for(RESET_TIMEOUT_NS).await;
            }
            upstream_gone
        };
        futures::pin_mut!(splice, watch);
        match futures::future::select(splice, watch).await {
            futures::future::Either::Left(_) => false,
            // The session side already chose the fate (`Close`).
            futures::future::Either::Right((true, _)) => false,
            futures::future::Either::Right((false, _)) => true,
        }
    };
    if timed_out {
        eprintln!("service: session reset timed out; discarding session");
        fate.set(SessionFate::Discard);
    }
    drop((client_rx, client_recv, client_buf));

    let session = Session {
        _sock: session_sock,
        tx: session_tx,
        rx: session_rx,
        _recv: session_recv,
        _tls: session_tls,
        buf: session_buf,
    };
    match fate.get() {
        SessionFate::Release => pool.release(session),
        SessionFate::Discard => pool.discard(session),
        SessionFate::Close => pool.close(session),
    }
}

/// Read the client's `StartupMessage`, declining TLS/GSS encryption requests
/// on the way. Returns the message body (protocol version + parameters), or
/// `None` if the client vanishes or speaks something other than protocol 3.0.
async fn read_client_startup(client: &mut Session) -> Option<Vec<u8>> {
    const PROTOCOL_3_0: i32 = 196608;
    const SSL_REQUEST: i32 = 80877103;
    const GSSENC_REQUEST: i32 = 80877104;

    loop {
        let payload = read_startup(&mut client.rx, &mut client.buf).await?;
        match be_i32(&payload) {
            // TLS/GSS on the in-process loopback would be pure overhead;
            // decline and the client continues in the clear.
            Some(SSL_REQUEST) | Some(GSSENC_REQUEST) => {
                client.tx.write_all(vec![b'N']).await;
            }
            Some(PROTOCOL_3_0) => return Some(payload),
            _ => return None, // CancelRequest or unknown: unsupported
        }
    }
}

/// Why a client's startup parameters could not be applied.
enum StartupError {
    /// The server rejected a parameter; carries its `ErrorResponse` in wire
    /// form for the client.
    Rejected(Vec<u8>),
    /// The upstream closed or sent something unparseable.
    Broken,
}

/// Apply the client's startup parameters to a checked-out session with
/// `set_config`, returning the `ParameterStatus` payloads the server reported
/// for them. `user` and `database` are the pool's, `options` carries
/// command-line switches `set_config` cannot apply, and `replication` is not
/// supported, so those are skipped.
async fn apply_startup_params(
    session: &mut Session,
    startup: &[u8],
) -> Result<Vec<Vec<u8>>, StartupError> {
    let mut sql = String::new();
    // Skip the protocol version; the rest is `name\0value\0` pairs ending in
    // an empty name.
    let mut fields = startup
        .get(4..)
        .unwrap_or(&[])
        .split(|b| *b == 0)
        .map(String::from_utf8_lossy);
    while let (Some(name), Some(value)) = (fields.next(), fields.next()) {
        if name.is_empty() {
            break;
        }
        if matches!(&*name, "user" | "database" | "options" | "replication") {
            continue;
        }
        sql.push_str(&format!(
            "SELECT pg_catalog.set_config({}, {}, false);",
            escape_literal(&name),
            escape_literal(&value),
        ));
    }
    if sql.is_empty() {
        return Ok(Vec::new());
    }

    session.tx.write_all(query_message(&sql)).await;
    let mut reported = Vec::new();
    let mut error = None;
    loop {
        let msg = session.read_msg().await.ok_or(StartupError::Broken)?;
        match msg.kind {
            b'S' => reported.push(msg.payload().to_vec()),
            b'E' => error = Some(msg.raw),
            b'Z' => break,
            _ => {} // RowDescription, DataRow, CommandComplete, notices
        }
    }
    match error {
        Some(error) => Err(StartupError::Rejected(error)),
        None => Ok(reported),
    }
}

/// Quote `value` as an escape string literal (`E'...'`). Its quoting rules do
/// not depend on the server's `standard_conforming_strings` setting, unlike a
/// plain `'...'` literal.
fn escape_literal(value: &str) -> String {
    format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

/// Finish the server side of the Postgres startup handshake with a loopback
/// client: `AuthenticationOk` (no credentials on the loopback), the captured
/// upstream `ParameterStatus` values overlaid with those the client's own
/// startup parameters changed, a fabricated `BackendKeyData`, and
/// `ReadyForQuery`.
async fn client_handshake_reply(client: &mut Session, pool: &Pool, reported: &[Vec<u8>]) {
    let param_name = |payload: &[u8]| payload.split(|b| *b == 0).next().map(<[u8]>::to_vec);
    let mut reply = pg_msg(b'R', &0i32.to_be_bytes()); // AuthenticationOk
    for params in pool.server_params.borrow().iter() {
        let overridden = reported.iter().any(|r| param_name(r) == param_name(params));
        if !overridden {
            reply.extend_from_slice(&pg_msg(b'S', params));
        }
    }
    for params in reported {
        reply.extend_from_slice(&pg_msg(b'S', params));
    }
    let id = pool.next_client_id.get();
    pool.next_client_id.set(id.wrapping_add(1));
    let mut key_data = Vec::with_capacity(8);
    key_data.extend_from_slice(&id.to_be_bytes());
    key_data.extend_from_slice(&(!id).to_be_bytes());
    reply.extend_from_slice(&pg_msg(b'K', &key_data)); // BackendKeyData
    reply.extend_from_slice(&pg_msg(b'Z', b"I")); // ReadyForQuery (idle)
    client.tx.write_all(reply).await;
}

// ---------------------------------------------------------------------------
// Postgres wire encoding/decoding.
// ---------------------------------------------------------------------------

/// Encode a regular message: type byte, then an i32 length that counts itself
/// plus the body.
fn pg_msg(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(5 + body.len());
    msg.push(kind);
    msg.extend_from_slice(&((4 + body.len()) as i32).to_be_bytes());
    msg.extend_from_slice(body);
    msg
}

/// Encode a simple `Query` message.
fn query_message(sql: &str) -> Vec<u8> {
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    pg_msg(b'Q', &body)
}

/// Encode the `StartupMessage` (no type byte; length counts itself).
fn startup_message(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196608i32.to_be_bytes()); // protocol 3.0
    for (key, value) in [("user", user), ("database", database)] {
        body.extend_from_slice(key.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = Vec::with_capacity(4 + body.len());
    msg.extend_from_slice(&((4 + body.len()) as i32).to_be_bytes());
    msg.extend_from_slice(&body);
    msg
}

/// Length of the longest prefix of `buf` that holds only complete messages,
/// so it can be forwarded verbatim in one write while leaving any trailing
/// partial message behind for the next read. `None` when a length is
/// malformed, which is fatal for the connection just as it is in
/// [`read_pg_msg`].
///
/// Only lengths are read, and bodies are never copied or inspected, so this
/// costs a few bytes of scanning per message rather than a buffer per message.
fn complete_prefix(buf: &[u8]) -> Option<usize> {
    let mut prefix = 0;
    while buf.len() - prefix >= 5 {
        let len = be_i32(buf.get(prefix + 1..prefix + 5)?)?;
        if !(4..=MAX_MESSAGE_LEN).contains(&len) {
            return None;
        }
        let total = 1 + len as usize;
        if buf.len() - prefix < total {
            break; // body still arriving
        }
        prefix += total;
    }
    Some(prefix)
}

/// Count the `ReadyForQuery` messages in `buf`, which must hold only complete
/// messages (a prefix accepted by [`complete_prefix`]).
fn count_ready(buf: &[u8]) -> u64 {
    let mut count = 0;
    let mut at = 0;
    while let Some(len) = buf.get(at + 1..at + 5).and_then(be_i32) {
        if buf[at] == b'Z' {
            count += 1;
        }
        at += 1 + len as usize;
    }
    count
}

/// Read one regular message (type byte + i32 length + body) in wire form.
async fn read_pg_msg(rx: &mut ByteReader, buf: &mut Vec<u8>) -> Option<Msg> {
    while buf.len() < 5 {
        if !fill(rx, buf).await {
            return None;
        }
    }
    let len = be_i32(&buf[1..5])?; // counts itself, not the type byte
    if !(4..=MAX_MESSAGE_LEN).contains(&len) {
        return None; // malformed or corrupted length
    }
    let total = 1 + len as usize;
    while buf.len() < total {
        if !fill(rx, buf).await {
            return None;
        }
    }
    let raw: Vec<u8> = buf.drain(..total).collect();
    Some(Msg { kind: raw[0], raw })
}

/// Read one startup-style message (i32 length + body, no type byte),
/// returning just the body.
async fn read_startup(rx: &mut ByteReader, buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    while buf.len() < 4 {
        if !fill(rx, buf).await {
            return None;
        }
    }
    let len = be_i32(&buf[..4])?; // counts itself
    if !(4..=MAX_MESSAGE_LEN).contains(&len) {
        return None; // malformed or corrupted length
    }
    let len = len as usize;
    while buf.len() < len {
        if !fill(rx, buf).await {
            return None;
        }
    }
    let mut raw: Vec<u8> = buf.drain(..len).collect();
    raw.drain(..4);
    Some(raw)
}

/// Pull the next chunk off the stream into `buf`. Returns `false` when the
/// peer has closed and no bytes arrived.
async fn fill(rx: &mut ByteReader, buf: &mut Vec<u8>) -> bool {
    use wit_bindgen::StreamResult;
    let (result, chunk) = rx.read(Vec::with_capacity(8192)).await;
    let got = !chunk.is_empty();
    buf.extend_from_slice(&chunk);
    got || !matches!(result, StreamResult::Dropped)
}

fn be_i32(bytes: &[u8]) -> Option<i32> {
    Some(i32::from_be_bytes(bytes.get(..4)?.try_into().ok()?))
}

/// Extract the human-readable message from an `ErrorResponse` payload
/// (severity/code/message fields as `type-byte + cstring` pairs).
fn error_response_text(payload: &[u8]) -> String {
    let mut rest = payload;
    while let [kind, tail @ ..] = rest {
        if *kind == 0 {
            break;
        }
        let end = tail.iter().position(|b| *b == 0).unwrap_or(tail.len());
        if *kind == b'M' {
            return String::from_utf8_lossy(&tail[..end]).to_string();
        }
        // A field without a NUL terminator is malformed; stop rather than
        // slicing past the end.
        rest = tail.get(end + 1..).unwrap_or(&[]);
    }
    "upstream error".to_string()
}

// ---------------------------------------------------------------------------
// Plumbing.
// ---------------------------------------------------------------------------

fn create_listener(addr: Ipv4SocketAddress) -> Result<TcpSocket, String> {
    let sock = TcpSocket::create(IpAddressFamily::Ipv4).map_err(|e| format!("create: {e:?}"))?;
    sock.bind(IpSocketAddress::Ipv4(addr))
        .map_err(|e| format!("bind: {e:?}"))?;
    let _ = sock.set_listen_backlog_size(128);
    Ok(sock)
}

/// Read the upstream from config. The password is not config: it arrives
/// separately, from the `upstream-password` secret.
fn upstream_config(password: String) -> Option<Upstream> {
    let raw = std::env::var("UPSTREAM_ADDR").ok()?;
    let (host, port) = raw.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let mut octets = [0u8; 4];
    let mut parts = host.split('.');
    for o in octets.iter_mut() {
        *o = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| "app".to_string());
    Some(Upstream {
        addr: Ipv4SocketAddress {
            port,
            address: (octets[0], octets[1], octets[2], octets[3]),
        },
        user: var("UPSTREAM_USER"),
        password,
        database: var("UPSTREAM_DB"),
        tls_server_name: std::env::var("UPSTREAM_TLS_SERVER_NAME")
            .ok()
            .filter(|name| !name.is_empty()),
    })
}

/// The database password, from the `upstream-password` labeled secret.
async fn upstream_password() -> Result<String, String> {
    let secret = bindings::upstream_password::get().await;
    match reveal(&secret).await {
        SecretValue::String(value) => Ok(value),
        SecretValue::Bytes(bytes) => String::from_utf8(bytes)
            .map_err(|_| "the upstream-password secret is not UTF-8".to_string()),
    }
}

mod export {
    #![allow(unsafe_code)]
    use super::{bindings, Component};
    bindings::export!(Component with_types_in bindings);
}
