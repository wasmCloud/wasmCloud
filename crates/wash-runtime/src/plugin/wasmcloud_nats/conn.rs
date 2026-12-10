//! Per-workload NATS connections.
//!
//! Connections are never shared across workloads, even when configuration
//! matches. NATS authorizes per principal, so one shared client would give
//! every workload identical rights and defeat the isolation the sandbox
//! provides. Within a workload, bindings with identical configuration do share
//! one client — `async_nats::Client` multiplexes subscriptions over a single
//! TCP connection.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context as _;
use tokio::sync::RwLock;
use tracing::{debug, warn};

use super::config::{ConnKey, NatsConfig};
use super::policy::PolicyEngine;

/// Budget for draining one connection's in-flight work at shutdown.
///
/// The host drops the plugin's `stop()` future at `plugin_stop() + 1s`, so the
/// budget is taken from that cap rather than hard-coded: a
/// `WASH_PLUGIN_STOP_TIMEOUT_SECS` override moves both together. Half a second
/// is held back to log what was abandoned before the task is killed.
fn drain_budget() -> std::time::Duration {
    crate::timeouts::plugin_stop().saturating_sub(std::time::Duration::from_millis(500))
}

/// How long a delivered `reply-to` stays publishable — see [`ConnHandle::pending_replies`].
const REPLY_GRANT_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Cap on outstanding reply grants, so a firehose of unanswered requests cannot
/// grow the map without bound.
const MAX_PENDING_REPLIES: usize = 1024;

/// A live connection plus everything derived from the config that opened it.
pub struct ConnHandle {
    /// Bumped every time the client (re)connects.
    ///
    /// A JetStream push subscription cannot survive a server restart — an
    /// ephemeral consumer is gone with the server's state, and the client
    /// resubscribes to a deliver subject nothing publishes to any more.
    ///
    /// The client's own 2x-idle-heartbeat timer does eventually notice
    /// (`Messages::poll_next` fires whatever stopped the traffic), so this is a
    /// ~30s backstop rather than the only detector. Watching reconnects is what
    /// makes the rebuild *prompt*: seeing a heartbeat-triggered rebuild without
    /// a reconnect-triggered one means the `Connected` event was dropped by the
    /// bounded event channel.
    pub reconnects: tokio::sync::watch::Sender<u64>,
    /// Subjects the server refused a SUB for, as they arrive.
    ///
    /// A permissions violation is asynchronous: the subscription is accepted
    /// locally and simply never delivers. Without this the workload runs
    /// forever receiving nothing, and the only trace is a generic server-error
    /// warn that names no subject.
    pub subscription_denials: tokio::sync::broadcast::Sender<String>,
    pub client: async_nats::Client,
    pub jetstream: async_nats::jetstream::Context,
    pub(super) jetstream_prefix: String,
    pub policy: Arc<PolicyEngine>,
    pub ack_mode: super::config::AckMode,
    pub limits: super::config::Limits,
    /// What this binding's pull consumers are holding in host memory, shared
    /// by every consumer opened on it. See
    /// [`super::jetstream::FetchBudget`].
    pub fetch_budget: Arc<super::jetstream::FetchBudget>,
    /// `request-timeout-ms`, as configured. The client applies it to every
    /// `request`, but a JetStream call that opens a *stream* — a history
    /// drain, a paged subject walk — is not one request and has to bound
    /// itself. See [`super::interfaces::with_deadline`].
    pub request_timeout: Option<std::time::Duration>,
    /// What this binding has published and what the host dropped on the way.
    /// The publish-side half of the shed accounting the delivery side has —
    /// see [`super::ledger::PublishLedger`].
    pub publishes: super::ledger::PublishLedger,
    /// Inboxes the host has handed to the guest as a `reply-to`, each good for
    /// one publish.
    ///
    /// A responder has to answer on a random `_INBOX` subject that no sane
    /// grant covers. Granting `_INBOX.>` instead would let the workload read
    /// every other client's replies, so the authorization is scoped to the
    /// exact inbox the host just delivered and consumed on first use.
    pending_replies: std::sync::Mutex<HashMap<String, tokio::time::Instant>>,
}

impl ConnHandle {
    /// True when the connected server is at least `major.minor`.
    ///
    /// Any patch release of that minor qualifies. A floor that landed in a
    /// patch release wants [`server_at_least`] directly, which is also what a
    /// caller that has to name the running version in an error message
    /// already holds.
    pub fn server_at_least(&self, major: u64, minor: u64) -> bool {
        server_at_least(&self.server_version(), (major, minor, 0))
    }

    /// The server's current `max_payload`.
    ///
    /// Read live rather than snapshotted at connect: async-nats refreshes it
    /// from every reconnect's INFO, and a failover onto a node with a smaller
    /// limit would otherwise pass oversize bodies through the pre-flight check
    /// and report the old limit in the error.
    pub fn max_payload(&self) -> u64 {
        self.client.max_payload() as u64
    }

    /// The connected server's version, live for the same reason.
    pub fn server_version(&self) -> String {
        self.client.server_info().version
    }

    /// Records that `inbox` was handed to the guest and may be replied to once.
    pub fn grant_reply(&self, inbox: &str) {
        let now = tokio::time::Instant::now();
        let Ok(mut pending) = self.pending_replies.lock() else {
            return;
        };
        pending.retain(|_, granted| now.duration_since(*granted) < REPLY_GRANT_TTL);
        if pending.len() >= MAX_PENDING_REPLIES {
            return;
        }
        pending.insert(inbox.to_string(), now);
    }

    /// Consumes a reply grant, if this subject has an unexpired one.
    pub fn take_reply_grant(&self, subject: &str) -> bool {
        let Ok(mut pending) = self.pending_replies.lock() else {
            return false;
        };
        pending.remove(subject).is_some_and(|granted| {
            tokio::time::Instant::now().duration_since(granted) < REPLY_GRANT_TTL
        })
    }
}

/// Compares a NATS server version string against a `major.minor.patch` floor.
///
/// The patch takes part because not every capability floor lands on a minor
/// boundary — subject-filtered stream info arrived in 2.7.2. A component that
/// will not parse reads as zero, so an unrecognisable version gates the call
/// off rather than being trusted with it.
pub fn server_at_least(version: &str, floor: (u64, u64, u64)) -> bool {
    let mut parts = version.split('.');
    let major: u64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let patch: u64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (major, minor, patch) >= floor
}

/// Connections held on behalf of one workload.
///
/// A workload's `wasmcloud:nats` bindings are addressed by *binding name*: the
/// `(implements ..)` label a component imports the interface under, or the
/// empty string for a plain, unlabeled binding. Two labels pointing at the same
/// server share one connection — `by_key` is what makes that so — while two
/// labels on different servers get one each.
#[derive(Default)]
struct WorkloadConns {
    by_key: HashMap<ConnKey, Arc<ConnHandle>>,
    /// Binding name -> the connection it resolves to, with the key it was
    /// opened under so a re-bind under different configuration is caught.
    by_name: HashMap<String, (ConnKey, Arc<ConnHandle>)>,
}

/// The binding name of a plain, unlabeled `wasmcloud:nats` interface.
pub use crate::plugin::bindings::UNNAMED_BINDING;

/// All connections the plugin holds, partitioned by workload.
#[derive(Default)]
pub struct ConnectionRegistry {
    /// Keyed by the host's workload id — the opaque string
    /// `WorkloadStartRequest::workload_id` carries, such as
    /// `"3f2b1c4e-9a7d-4f10-8b55-0c1d2e3f4a5b"` under `wash dev` or
    /// `"default/orders-api"` for an operator-managed workload. Never a
    /// component id: every component of a workload shares its connections.
    workloads: RwLock<HashMap<String, WorkloadConns>>,
}

/// Whether `config` means to use TLS, so a server the plaintext INFO advertises
/// is never taken: async-nats dials an advertised `ws://` one without TLS
/// whatever it is told to require. A `tls://` server upgrades only after that
/// plaintext INFO, so it counts even with no CA or certificate.
fn requires_tls(config: &NatsConfig) -> bool {
    config.tls.ca.is_some()
        || config.tls.cert.is_some()
        || config.tls.first
        || config.servers.iter().any(|server| {
            server
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("tls"))
        })
}

/// Builds connect options from a workload's config.
///
/// `reconnects` is bumped from the event callback, which is the only place the
/// client reports having come back. `grant_tls` is the trust the plugin's
/// `allowedHosts` declared for these servers; it requires TLS on every one.
async fn build_options(
    config: &NatsConfig,
    reconnects: tokio::sync::watch::Sender<u64>,
    denials: tokio::sync::broadcast::Sender<String>,
    ignore_discovered_servers: bool,
    grant_tls: Option<&crate::plugin::TlsTrust>,
) -> anyhow::Result<async_nats::ConnectOptions> {
    // The signing callback stays here, host-side, and rereads any credential
    // file on every connect.
    let mut opts = config.auth.credentials().primed_connect_options().await?;

    if let Some(name) = &config.name {
        opts = opts.name(name);
    }
    if let Some(prefix) = &config.inbox_prefix {
        opts = opts.custom_inbox_prefix(prefix.clone());
    }
    // Set unconditionally: `None` clears async-nats's implicit 10s default,
    // which would otherwise fire before any guest deadline longer than that and
    // report it as the guest's own timeout. The guest deadline is enforced by
    // the `tokio::time::timeout` wrapped around every `client.request`, so it
    // becomes the sole timer when the operator configures no cap of their own.
    opts = opts.request_timeout(config.request_timeout);
    opts = opts.subscription_capacity(config.limits.subscription_capacity);
    // A CA means TLS is required, not left to the server's plaintext INFO,
    // which a peer on the path can rewrite.
    if let Some(ca) = &config.tls.ca {
        opts = opts.add_root_certificates(ca.clone()).require_tls(true);
    }
    if config.tls.first {
        opts = opts.tls_first();
    }
    if let (Some(cert), Some(key)) = (&config.tls.cert, &config.tls.key) {
        // Without TLS the certificate is never presented, and a plaintext
        // server would admit the connection under whatever it gives anonymous
        // clients.
        opts = opts
            .add_client_certificate(cert.clone(), key.clone())
            .require_tls(true);
    }
    if let Some(trust) = grant_tls {
        opts = opts
            .tls_client_config(trust.connection_config())
            .require_tls(true);
    }
    // Only operator-declared servers are checked against an egress policy.
    if ignore_discovered_servers || requires_tls(config) || grant_tls.is_some() {
        opts = opts.ignore_discovered_servers();
    }

    // Without a callback these are raised and discarded. SlowConsumer is the
    // only signal that a subscription buffer overflowed and dropped messages.
    //
    // The plugin never sets `retry_on_initial_connect`, and events are
    // dispatched FIFO by a single task, so the first `Connected` through this
    // callback is deterministically the opening connect rather than a reconnect.
    let initial_connect_seen = Arc::new(AtomicBool::new(false));
    Ok(opts.event_callback(move |event| {
        let reconnects = reconnects.clone();
        let denials = denials.clone();
        let initial_connect_seen = initial_connect_seen.clone();
        async move {
            handle_nats_event(&event, &reconnects, &denials, &initial_connect_seen);
        }
    }))
}

/// Connects as `config` says — to its servers, with its credentials and TLS —
/// and opens JetStream in its domain.
///
/// `wasi:blobstore`'s NATS plugin connects a binding that names credentials
/// through here too, so the same keys reach the same account in both plugins.
pub(crate) async fn connect(
    config: &NatsConfig,
    reconnects: tokio::sync::watch::Sender<u64>,
    denials: tokio::sync::broadcast::Sender<String>,
    ignore_discovered_servers: bool,
    grant_tls: Option<&crate::plugin::TlsTrust>,
) -> anyhow::Result<async_nats::jetstream::Context> {
    let client = build_options(
        config,
        reconnects,
        denials,
        ignore_discovered_servers,
        grant_tls,
    )
    .await?
    .connect(config.servers.clone())
    .await
    .with_context(|| {
        format!(
            "failed to connect to NATS at {} using {} auth",
            config.servers.join(","),
            config.auth.kind()
        )
    })?;
    Ok(match &config.jetstream_domain {
        Some(domain) => async_nats::jetstream::with_domain(client, domain),
        None => async_nats::jetstream::new(client),
    })
}

/// Routes one connection event, extracted from the callback so it is testable.
fn handle_nats_event(
    event: &async_nats::Event,
    reconnects: &tokio::sync::watch::Sender<u64>,
    denials: &tokio::sync::broadcast::Sender<String>,
    initial_connect_seen: &AtomicBool,
) {
    match event {
        // Only JetStream deliver subjects and the request-reply inbox reach
        // here; core subscriptions count their own shedding in a host-side
        // backlog. These notices are themselves dropped on overflow, so treat
        // one as "lost an unknown amount", never as a tally.
        async_nats::Event::SlowConsumer(sid) => {
            warn!(
                subscription = sid,
                "NATS slow consumer: at least one message was dropped before reaching the host"
            )
        }
        async_nats::Event::Disconnected => warn!("disconnected from NATS"),
        async_nats::Event::Connected => {
            debug!("connected to NATS");
            // The opening connect is not a reconnect. Bumping the generation
            // for it races the subscriber loops' `mark_unchanged`, and losing
            // that race tears down a consumer that was just created — which for
            // `deliver-policy: new` re-anchors "now" a couple of seconds later
            // and skips whatever was published in between.
            if initial_connect_seen.swap(true, Ordering::SeqCst) {
                reconnects.send_modify(|generation| *generation += 1);
            }
        }
        async_nats::Event::ClientError(err) => warn!(%err, "NATS client error"),
        async_nats::Event::ServerError(err) => {
            if let async_nats::ServerError::Other(text) = err
                && let Some(subject) = denied_subscription_subject(text)
            {
                warn!(
                    subject = %subject,
                    "NATS server denied SUB permission; this subscription will never deliver"
                );
                let _ = denials.send(subject.to_string());
                return;
            }
            warn!(%err, "NATS server error")
        }
        other => debug!(event = %other, "NATS connection event"),
    }
}

/// Pulls the subject out of a server permissions violation for a subscription.
///
/// nats-server sends `Permissions Violation for Subscription to "orders.new"`,
/// optionally followed by ` using queue "workers"`. Anything else — including
/// the publish-side violation, which is a different failure — returns `None`.
///
/// Borrowed from `text`, so a caller that only logs the subject never allocates
/// one.
fn denied_subscription_subject(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("permissions violation for subscription") {
        return None;
    }
    let mut quoted = text.split('"');
    quoted.next()?;
    quoted.next()
}

/// Derives the per-workload inbox prefix.
///
/// The default `_INBOX.>` is shared, so two workloads on one server can observe
/// and race to consume each other's request-reply responses.
pub fn workload_inbox_prefix(workload_id: &str) -> String {
    format!("_INBOX_{}", sanitize_subject_token(workload_id))
}

/// Derives the inbox prefix for one binding of a workload.
///
/// Named bindings are separate connections, often to separate servers, and two
/// of them sharing a prefix would put both their replies on one subject where
/// either could consume the other's.
pub fn binding_inbox_prefix(workload_id: &str, binding: &str) -> String {
    if binding.is_empty() {
        return workload_inbox_prefix(workload_id);
    }
    format!(
        "_INBOX_{}_{}",
        sanitize_subject_token(workload_id),
        sanitize_subject_token(binding)
    )
}

/// Scopes a declared inbox prefix to one workload.
///
/// A host's named binding is served to every workload that asks for it, so a
/// prefix an operator declared is a *parent*, not an inbox: each workload gets
/// its own token beneath it, or two workloads sharing the binding would race to
/// consume each other's replies. Credentials granting `<declared>.>` still
/// cover the result.
pub fn scope_inbox_prefix(declared: &str, workload_id: &str) -> String {
    format!(
        "{}.{}",
        declared.trim_end_matches('.'),
        sanitize_subject_token(workload_id)
    )
}

/// Escapes anything that would widen a subscription — a `.` opens a whole extra
/// token level — into a form that stays one token.
///
/// The escape is injective: mapping every non-alphanumeric character to the
/// same `_` would give `orders.a` and `orders-a` one shared inbox prefix, and
/// two workloads sharing a prefix can read each other's replies. `_` itself is
/// escaped so nothing collides with the escape sequence.
fn sanitize_subject_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            // Fixed-width hex of the code point — eight digits, because
            // `{:04x}` is a *minimum* width and a non-BMP code point emits
            // five, letting `"\u{1f38}9"` and `"🎉"` escape to one prefix.
            out.push('_');
            out.push_str(&format!("{:08x}", c as u32));
        }
    }
    out
}

/// Drains one connection, logging exactly one outcome line for it.
async fn drain_one(workload_id: &str, key: &ConnKey, handle: &Arc<ConnHandle>) {
    let servers = if key.servers_secret {
        "<redacted>".to_string()
    } else {
        key.servers.join(",")
    };
    // Before the drain, not after: the lifetime totals are what a run that
    // finished inside one report interval never got to see, and this is the
    // last moment they exist.
    handle.publishes.flush(workload_id, &servers);
    match tokio::time::timeout(drain_budget(), handle.client.drain()).await {
        Ok(Ok(())) => debug!(workload_id, servers, "drained NATS connection"),
        Ok(Err(err)) => warn!(workload_id, servers, %err, "NATS drain failed"),
        Err(_) => warn!(
            workload_id,
            servers, "NATS drain exceeded budget; in-flight messages abandoned"
        ),
    }
}

impl ConnectionRegistry {
    /// Opens or joins a connection for a workload, returning a live handle.
    pub async fn acquire(
        &self,
        workload_id: &str,
        binding: &str,
        config: &NatsConfig,
        lattice_prefixes: Vec<String>,
        ignore_discovered_servers: bool,
        grant_tls: Option<&crate::plugin::TlsTrust>,
    ) -> anyhow::Result<Arc<ConnHandle>> {
        let key = config.connection_key().with_grant_tls(grant_tls);

        if let Some(existing) = self
            .workloads
            .write()
            .await
            .get_mut(workload_id)
            .and_then(|w| {
                let handle = w.by_key.get(&key).cloned()?;
                w.by_name
                    .insert(binding.to_string(), (key.clone(), handle.clone()));
                Some(handle)
            })
        {
            return Ok(existing);
        }

        let (reconnects, _) = tokio::sync::watch::channel(0);
        let (subscription_denials, _) = tokio::sync::broadcast::channel(64);
        let jetstream = connect(
            config,
            reconnects.clone(),
            subscription_denials.clone(),
            ignore_discovered_servers,
            grant_tls,
        )
        .await?;
        let client = jetstream.client();

        let handle = Arc::new(ConnHandle {
            reconnects,
            subscription_denials,
            client,
            jetstream,
            jetstream_prefix: config.jetstream_domain.as_ref().map_or_else(
                || "$JS.API".to_string(),
                |domain| format!("$JS.{domain}.API"),
            ),
            policy: Arc::new(PolicyEngine::new(&config.policy, lattice_prefixes)),
            ack_mode: config.ack_mode,
            limits: config.limits.clone(),
            request_timeout: config.request_timeout,
            publishes: super::ledger::PublishLedger::default(),
            fetch_budget: Arc::new(super::jetstream::FetchBudget::new(
                u64::try_from(config.limits.subscription_capacity_bytes).unwrap_or(u64::MAX),
            )),
            pending_replies: std::sync::Mutex::new(HashMap::new()),
        });

        let mut workloads = self.workloads.write().await;
        let entry = workloads.entry(workload_id.to_string()).or_default();
        // A concurrent acquire may have won; prefer the connection already stored.
        let handle = match entry.by_key.get(&key) {
            Some(existing) => existing.clone(),
            None => {
                entry.by_key.insert(key.clone(), handle.clone());
                handle
            }
        };
        entry
            .by_name
            .insert(binding.to_string(), (key, handle.clone()));
        Ok(handle)
    }

    /// Looks up the connection a plain, unlabeled binding calls through.
    ///
    /// `None` when the workload binds `wasmcloud:nats` only under
    /// `(implements ..)` labels: an unlabeled call names no binding, so there is
    /// no grant to check it against.
    pub async fn get(&self, workload_id: &str) -> Option<Arc<ConnHandle>> {
        self.get_named(workload_id, UNNAMED_BINDING).await
    }

    /// Looks up the connection a named (labeled) binding calls through.
    pub async fn get_named(&self, workload_id: &str, binding: &str) -> Option<Arc<ConnHandle>> {
        self.workloads
            .read()
            .await
            .get(workload_id)?
            .by_name
            .get(binding)
            .map(|(_, handle)| handle.clone())
    }

    /// Every binding name this workload holds, for wiring label-routed imports.
    pub async fn bindings_for(&self, workload_id: &str) -> HashMap<String, Arc<ConnHandle>> {
        self.workloads
            .read()
            .await
            .get(workload_id)
            .map(|conns| {
                conns
                    .by_name
                    .iter()
                    .map(|(name, (_, handle))| (name.clone(), handle.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// True when this binding name already resolves to a connection opened with
    /// a different configuration.
    ///
    /// Scoped to the name because that is what a call carries: two *labels* may
    /// differ freely, but one label with two configurations would leave the
    /// grant a call is checked against undefined.
    pub async fn has_conflicting(&self, workload_id: &str, binding: &str, key: &ConnKey) -> bool {
        self.workloads
            .read()
            .await
            .get(workload_id)
            .and_then(|conns| conns.by_name.get(binding))
            .is_some_and(|(existing, _)| existing != key)
    }

    /// Drops every connection held for a workload, draining within budget.
    pub async fn release(&self, workload_id: &str) {
        let Some(conns) = self.workloads.write().await.remove(workload_id) else {
            return;
        };
        // A workload holds few connections — one per distinct binding config —
        // and this path is not racing the host's stop cap, so serial is fine.
        for (key, handle) in conns.by_key {
            drain_one(workload_id, &key, &handle).await;
        }
    }

    /// Drains everything at host shutdown.
    ///
    /// Concurrently, so wall-clock stays near one [`drain_budget`] however many
    /// workloads are bound: draining serially at up to a full budget each
    /// overruns the host's stop cap from the third workload on, and every
    /// connection after the cut-off is abandoned without even a log line.
    pub async fn shutdown(&self) {
        let workloads = std::mem::take(&mut *self.workloads.write().await);
        let drains = workloads.iter().flat_map(|(workload_id, conns)| {
            conns
                .by_key
                .iter()
                .map(move |(key, handle)| drain_one(workload_id, key, handle))
        });
        futures::future::join_all(drains).await;
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn inbox_prefix_is_per_workload() {
        assert_eq!(workload_inbox_prefix("orders"), "_INBOX_orders");
        assert_ne!(
            workload_inbox_prefix("orders"),
            workload_inbox_prefix("payments")
        );
    }

    #[test]
    fn inbox_prefix_sanitizes_subject_separators() {
        // A dot would widen the subscription to a whole extra token level.
        let prefix = workload_inbox_prefix("a.b/c-d");
        assert!(!prefix.contains('.'), "{prefix} spans two tokens");
        assert!(prefix.starts_with("_INBOX_"));
    }

    /// A declared prefix is a parent: every workload served the same named
    /// binding still gets an inbox of its own beneath it.
    #[test]
    fn a_declared_inbox_prefix_is_scoped_per_workload() {
        assert_eq!(
            scope_inbox_prefix("_INBOX_orders", "wl1"),
            "_INBOX_orders.wl1"
        );
        assert_ne!(
            scope_inbox_prefix("_INBOX_orders", "wl1"),
            scope_inbox_prefix("_INBOX_orders", "wl2")
        );
        // A trailing separator does not produce an empty token.
        assert_eq!(
            scope_inbox_prefix("_INBOX_orders.", "wl1"),
            "_INBOX_orders.wl1"
        );
        // And the workload token is escaped, as it is everywhere else.
        assert!(!scope_inbox_prefix("_INBOX_orders", "a.b").ends_with("a.b"));
    }

    /// Two workload ids that differ only in punctuation must not land on one
    /// inbox prefix — sharing it means sharing replies.
    #[test]
    fn inbox_prefix_escaping_is_injective() {
        assert_ne!(workload_inbox_prefix("a.b"), workload_inbox_prefix("a-b"));
        assert_ne!(workload_inbox_prefix("a.b"), workload_inbox_prefix("a_b"));
        assert_ne!(
            workload_inbox_prefix("a_0062"),
            workload_inbox_prefix("a.b")
        );
        // Non-BMP: a five-digit code point followed by an alphanumeric is the
        // pair a minimum-width escape collapses.
        assert_ne!(
            workload_inbox_prefix("\u{1f38}9"),
            workload_inbox_prefix("🎉")
        );
    }

    #[test]
    fn binding_inbox_prefixes_are_per_binding() {
        assert_eq!(
            binding_inbox_prefix("orders", ""),
            workload_inbox_prefix("orders")
        );
        assert_ne!(
            binding_inbox_prefix("orders", "hub"),
            binding_inbox_prefix("orders", "leaf")
        );
    }

    /// The opening connect must not read as a reconnect: the subscriber loops
    /// would tear down a consumer they had just created.
    #[test]
    fn the_first_connect_is_not_a_reconnect() {
        let (reconnects, _rx) = tokio::sync::watch::channel(0u64);
        let (denials, _drx) = tokio::sync::broadcast::channel(4);
        let seen = AtomicBool::new(false);

        handle_nats_event(&async_nats::Event::Connected, &reconnects, &denials, &seen);
        assert_eq!(*reconnects.borrow(), 0);

        handle_nats_event(
            &async_nats::Event::Disconnected,
            &reconnects,
            &denials,
            &seen,
        );
        assert_eq!(*reconnects.borrow(), 0);

        handle_nats_event(&async_nats::Event::Connected, &reconnects, &denials, &seen);
        assert_eq!(*reconnects.borrow(), 1);
    }

    #[test]
    fn a_subscription_denial_names_its_subject() {
        assert_eq!(
            denied_subscription_subject(
                r#"Permissions Violation for Subscription to "internal.events""#
            ),
            Some("internal.events")
        );
        assert_eq!(
            denied_subscription_subject(
                r#"Permissions Violation for Subscription to "_nats_push.>" using queue "workers""#
            ),
            Some("_nats_push.>")
        );
        // The publish-side violation is a different failure and is not routed here.
        assert_eq!(
            denied_subscription_subject(r#"Permissions Violation for Publish to "orders.new""#),
            None
        );
        assert_eq!(
            denied_subscription_subject("Unknown Protocol Operation"),
            None
        );
    }

    /// A binding's secret file is read on every connect, so a rotated Secret
    /// is what the next reconnect presents, with no rebind.
    #[tokio::test]
    async fn a_rotated_token_file_is_presented_on_reconnect() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::accept_connect;

        let dir = tempfile::tempdir()?;
        let token = dir.path().join("token");
        std::fs::write(&token, "first\n")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let config = NatsConfig::from_map(
            &[
                ("servers", format!("nats://{}", listener.local_addr()?)),
                ("token-file", token.display().to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        )?;

        let registry = ConnectionRegistry::default();
        let (first, _handle) = tokio::try_join!(
            accept_connect(&listener),
            registry.acquire("wl", UNNAMED_BINDING, &config, Vec::new(), true, None),
        )?;
        assert_eq!(first["auth_token"], "first");

        std::fs::write(&token, "second\n")?;
        let second = accept_connect(&listener).await?;
        assert_eq!(second["auth_token"], "second");
        Ok(())
    }

    /// A binding with a `tls-ca` gets a TLS handshake from a server whose INFO
    /// omits `tls_required`, never a plaintext CONNECT carrying its token.
    #[tokio::test]
    async fn a_binding_ca_requires_tls() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::{record_after_plaintext_info, write_ca};
        crate::init_crypto();

        let dir = tempfile::tempdir()?;
        let ca = write_ca(dir.path())?;
        let token = dir.path().join("token");
        std::fs::write(&token, "secret-token")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let config = NatsConfig::from_map(
            &[
                ("servers", format!("nats://{}", listener.local_addr()?)),
                ("token-file", token.display().to_string()),
                ("tls-ca", ca.display().to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        )?;

        let (received, client) = tokio::join!(
            record_after_plaintext_info(&listener),
            connect(
                &config,
                tokio::sync::watch::channel(0).0,
                tokio::sync::broadcast::channel(1).0,
                false,
                None,
            ),
        );
        let received = received?;
        assert!(!received.contains("CONNECT"), "{received}");
        assert!(!received.contains("secret-token"), "{received}");
        assert!(client.is_err());
        Ok(())
    }

    /// A `ws://` server is dialed without TLS, so a binding that requires TLS
    /// never takes one from the plaintext INFO.
    #[tokio::test]
    async fn a_binding_ca_ignores_advertised_servers() -> anyhow::Result<()> {
        let server = crate::nats_test::TlsServer::new()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let config = NatsConfig::from_map(
            &[
                (
                    "servers",
                    format!("nats://localhost:{}", listener.local_addr()?.port()),
                ),
                ("tls-ca", server.ca.display().to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        )?;
        let (_stream, jetstream) = tokio::try_join!(
            server.accept_advertising(&listener, "ws://127.0.0.1:1"),
            connect(
                &config,
                tokio::sync::watch::channel(0).0,
                tokio::sync::broadcast::channel(1).0,
                false,
                None,
            ),
        )?;
        let pool = jetstream.client().server_pool().await?;
        assert_eq!(pool.len(), 1);
        assert!(pool.iter().all(|s| !s.is_discovered));
        Ok(())
    }

    /// A `tls://` server with no CA or certificate reads INFO in plaintext
    /// before it upgrades, so its binding ignores advertised servers too.
    #[test]
    fn a_tls_url_requires_tls() -> anyhow::Result<()> {
        let config = |servers: &str| {
            NatsConfig::from_map(
                &[("servers".to_string(), servers.to_string())]
                    .into_iter()
                    .collect(),
            )
        };
        assert!(requires_tls(&config("tls://localhost:4222")?));
        assert!(requires_tls(&config("TLS://localhost:4222")?));
        assert!(requires_tls(&config("nats://a:4222,tls://b:4222")?));
        assert!(!requires_tls(&config("nats://localhost:4222")?));
        Ok(())
    }

    /// `jwt-as-token` repeats whichever JWT the creds file holds on each
    /// connect, so the token follows a rotation too.
    #[tokio::test]
    async fn jwt_as_token_repeats_the_current_jwt() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::{accept_connect, creds_file};

        let dir = tempfile::tempdir()?;
        let creds = dir.path().join("user.creds");
        let key = nkeys::KeyPair::new_user();
        std::fs::write(&creds, creds_file("first.jwt", &key.seed()?))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let config = NatsConfig::from_map(
            &[
                ("servers", format!("nats://{}", listener.local_addr()?)),
                ("creds", creds.display().to_string()),
                ("jwt-as-token", "true".to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        )?;

        let registry = ConnectionRegistry::default();
        let (first, _handle) = tokio::try_join!(
            accept_connect(&listener),
            registry.acquire("wl", UNNAMED_BINDING, &config, Vec::new(), true, None),
        )?;
        assert_eq!(first["jwt"], "first.jwt");
        assert_eq!(first["auth_token"], "first.jwt");

        std::fs::write(&creds, creds_file("rotated.jwt", &key.seed()?))?;
        let second = accept_connect(&listener).await?;
        assert_eq!(second["jwt"], "rotated.jwt");
        assert_eq!(second["auth_token"], "rotated.jwt");
        Ok(())
    }

    #[test]
    fn server_version_comparison() {
        assert!(server_at_least("2.11.0", (2, 10, 0)));
        assert!(server_at_least("2.10.0", (2, 10, 0)));
        assert!(server_at_least("2.12.1", (2, 10, 0)));
        assert!(!server_at_least("2.9.5", (2, 10, 0)));
        assert!(!server_at_least("", (2, 10, 0)));
        assert!(!server_at_least("garbage", (2, 10, 0)));

        // A floor inside a minor release separates the patches around it.
        assert!(server_at_least("2.7.2", (2, 7, 2)));
        assert!(server_at_least("2.7.3", (2, 7, 2)));
        assert!(!server_at_least("2.7.1", (2, 7, 2)));
        assert!(!server_at_least("2.7", (2, 7, 2)));
        // A missing or unreadable patch is zero, which clears a floor that
        // does not name one.
        assert!(server_at_least("2.10", (2, 10, 0)));
        assert!(server_at_least("2.10.x", (2, 10, 0)));
        assert!(!server_at_least("2.10.x", (2, 10, 1)));
    }
}
