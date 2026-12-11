//! The `wasmcloud:nats` host plugin: the connections a workload's bindings open
//! at bind, and the subscription loops those bindings carry.
//!
//! What a binding is described by is parsed in `super::config`; this module is
//! the `HostPlugin` lifecycle around it.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use anyhow::Context as _;
use futures::StreamExt as _;
use tokio::sync::RwLock;
use tracing::{debug, info};

use crate::engine::workload::{ResolvedWorkload, UnresolvedWorkload, WorkloadItem};
use crate::observability::{MeterKind, Meters};
use crate::plugin::bindings::{UNNAMED_BINDING, describe_binding};
use crate::plugin::{
    HostPlugin, PluginEgressPolicy, WitInterfaces, WorkloadFailureSink, WorkloadTracker,
};
use crate::wit::{Config, ConfigStr, ConfigValue, WitInterface, WitWorld};

use super::config::{
    CoreSubscriptionConfig, JetStreamSubscriptionConfig, KvWatchConfig, NatsConfig,
    parse_core_subscriptions, parse_jetstream_subscriptions, parse_kv_watches, subscription_spec,
};
use super::conn::{self, ConnHandle, ConnectionRegistry};
use super::{NATS_VERSION, PLUGIN_NATS_ID, interfaces, subscriber};

/// The share of the host's guest-memory budget this plugin will promise to
/// NATS backlogs across every workload it carries.
///
/// Host-side backlog is not guest memory, but it comes out of the same
/// container, and it is the guests the budget is actually named for. A quarter
/// leaves three for them and is still far more than a subscription that is
/// keeping up ever holds.
const NATS_BACKLOG_BUDGET_DIVISOR: u64 = 4;

/// How many granted subjects one bind will ask the server about when looking
/// for a stream that captures them. See
/// [`WasmcloudNats::warn_on_silently_captured_subjects`].
const MAX_CAPTURE_CHECKS: usize = 32;

/// Per-component subscription state.
pub struct ComponentData {
    pub(super) jetstream_subs: Vec<JetStreamSubscriptionConfig>,
    pub(super) core_subs: Vec<CoreSubscriptionConfig>,
    pub(super) kv_watches: Vec<KvWatchConfig>,
    /// The subscriptions this component picked up from entries that named no
    /// component, in the canonical form [`subscription_spec`] renders. Kept so
    /// the next component of the same workload can tell whether it is about to
    /// pick up the same ones — see [`WasmcloudNats::on_workload_item_bind`].
    pub(super) untargeted_specs: Vec<ConfigValue>,
    pub(super) cancel_token: tokio_util::sync::CancellationToken,
}
/// `wasmcloud:nats` host plugin — NATS-native capabilities split by interface.
pub struct WasmcloudNats {
    pub(super) tracker: Arc<RwLock<WorkloadTracker<(), ComponentData>>>,
    pub(super) connections: Arc<ConnectionRegistry>,
    pub(super) meters: Arc<RwLock<Meters>>,
    /// Subjects the host itself uses, denied to every workload.
    lattice_prefixes: Vec<String>,
    /// How a subscriber loop tells the host its workload has died out of band —
    /// a server-side permission denial parks a subscription that deployed
    /// cleanly, and nothing else would ever move the workload off running.
    failure_sink: arc_swap::ArcSwapOption<WorkloadFailureSink>,
    /// Network ceiling checked before the native client connects.
    egress_policy: arc_swap::ArcSwapOption<PluginEgressPolicy>,
    /// Keeps every connection on its declared `servers`, with or without an
    /// egress policy.
    ignore_discovered_servers: bool,
    /// TLS trust the `allowedHosts` grant declared, by server.
    tls_policy: arc_swap::ArcSwapOption<crate::plugin::PluginTlsPolicy>,
    /// The host's guest-memory budget, when it told this plugin. Subscription
    /// byte budgets are per subscription and were never compared against it:
    /// seven subscriptions at the 32MiB default is 224MiB of potential backlog
    /// on a 256Mi host, before a single guest instantiates.
    memory_budget: Option<u64>,
    /// The ceiling on what every core subscription on this host may hold
    /// between them, enforced at admission rather than partitioned at bind.
    /// See [`subscriber::HostBacklogBudget`] for why a reservation was the
    /// wrong shape.
    host_backlog: Arc<subscriber::HostBacklogBudget>,
    /// Account-budget obligations derived from operator declarations, separate
    /// from the bucket names the workload is permitted to create. Narrowing a
    /// grant cannot remove its budget requirement.
    account_budget_requirements: std::sync::Mutex<AccountBudgetRequirements>,
}

/// Operator account-budget requirements, accumulated across validation calls.
/// These impose constraints; they never authorize a bucket operation.
#[derive(Debug, Default)]
struct AccountBudgetRequirements {
    /// The base grants `*`, so does any binding it is not overridden for.
    base: bool,
    /// Declared binding names.
    declared: std::collections::BTreeSet<String>,
    /// Declared bindings whose own layer grants `*`.
    named: std::collections::BTreeSet<String>,
}

impl AccountBudgetRequirements {
    /// An undeclared label is served the base layer, so it takes the base's
    /// answer.
    fn requires_budget(&self, binding: &str) -> bool {
        self.named.contains(binding) || (self.base && !self.declared.contains(binding))
    }
}

impl Default for WasmcloudNats {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmcloudNats {
    pub fn new() -> Self {
        Self {
            tracker: Arc::new(RwLock::new(WorkloadTracker::default())),
            connections: Arc::new(ConnectionRegistry::default()),
            meters: Arc::new(RwLock::new(Meters::new(MeterKind::Off))),
            lattice_prefixes: Vec::new(),
            failure_sink: arc_swap::ArcSwapOption::empty(),
            egress_policy: arc_swap::ArcSwapOption::empty(),
            ignore_discovered_servers: false,
            tls_policy: arc_swap::ArcSwapOption::empty(),
            memory_budget: None,
            host_backlog: Arc::new(subscriber::HostBacklogBudget::unbounded()),
            account_budget_requirements: std::sync::Mutex::default(),
        }
    }

    /// Tells the plugin what the host's guest-memory budget is, so the total
    /// core backlog every subscription holds between them can be bounded
    /// against it.
    ///
    /// Without this the per-subscription default stands however many
    /// subscriptions a host ends up carrying, and the first sign of the
    /// mismatch is an OOMKill.
    pub fn with_memory_budget(mut self, max_guest_memory: u64) -> Self {
        self.memory_budget = Some(max_guest_memory);
        self.host_backlog = Arc::new(subscriber::HostBacklogBudget::new(
            max_guest_memory / NATS_BACKLOG_BUDGET_DIVISOR,
        ));
        self
    }

    /// Denies the host's own lattice subject space to every workload.
    pub fn with_lattice_prefixes(mut self, prefixes: Vec<String>) -> Self {
        self.lattice_prefixes = prefixes;
        self
    }

    /// Reconnects every workload connection only to its declared `servers`,
    /// never to ones the cluster advertises.
    pub fn with_ignore_discovered_servers(mut self, ignore: bool) -> Self {
        self.ignore_discovered_servers = ignore;
        self
    }

    /// Resolves the connection a plain, unlabeled call goes out on.
    pub(super) async fn conn_for(&self, workload_id: &str) -> Option<Arc<ConnHandle>> {
        self.connections.get(workload_id).await
    }

    fn check_egress(&self, servers: &[String]) -> anyhow::Result<()> {
        match self.egress_policy.load_full() {
            Some(policy) => servers.iter().try_for_each(|s| policy.check_nats_server(s)),
            None => Ok(()),
        }
    }

    /// [`Self::check_egress`], then what each server resolves to now, both
    /// against one load of the policy.
    async fn check_egress_resolved(&self, servers: &[String]) -> anyhow::Result<()> {
        let Some(policy) = self.egress_policy.load_full() else {
            return Ok(());
        };
        servers
            .iter()
            .try_for_each(|s| policy.check_nats_server(s))?;
        policy.check_nats_servers_resolved(servers).await
    }

    /// Derives account-budget requirements before workload narrowing. A
    /// secret-supplied grant conservatively requires a budget because startup
    /// validation cannot inspect its value. Requirements only accumulate,
    /// since per-bind validation may provide a subset of the host's bindings.
    fn record_account_budget_requirements(&self, declared: &crate::plugin::PluginBindingSet) {
        let schema = super::binding_schema();
        let key = schema.canonical("bucket-create-allow");
        let grants_any = |layer: &Config, pending: &std::collections::BTreeSet<String>| {
            pending.contains(&key)
                || super::keys::get(layer, "bucket-create-allow").is_some_and(|v| {
                    v.expose()
                        .split(',')
                        .any(|n| n.trim() == super::config::ANY_BUCKET)
                })
        };
        let base = grants_any(
            declared.base(),
            &declared.pending_secret_keys(UNNAMED_BINDING, &schema),
        );
        let mut grants = self
            .account_budget_requirements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        grants.base |= base;
        for (name, layer, pending) in declared.host_layers(&schema) {
            grants.declared.insert(name.to_string());
            if grants_any(&layer, &pending) {
                grants.named.insert(name.to_string());
            }
        }
    }

    /// Whether the operator's declaration requires an account budget, even
    /// after the workload narrows its permitted bucket names.
    fn operator_requires_account_budget(&self, binding: &str) -> bool {
        self.account_budget_requirements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requires_budget(binding)
    }

    /// A binding that can create buckets must retain the operator's budget
    /// obligation. An effective wildcard also requires a budget when workload
    /// configuration is allowed to supply it.
    fn requires_account_budget(&self, binding: &str, policy: &super::config::PolicySpec) -> bool {
        !policy.bucket_create_allow.is_empty()
            && (policy.creates_any_bucket() || self.operator_requires_account_budget(binding))
    }

    /// The trust the grant declared for `config`'s servers, which one client
    /// shares, so they must agree: all of them under the same `tls` block, or
    /// none. A binding that brings its own `tls-*` keys as well is refused
    /// rather than merged, since the two would each claim the connection.
    fn grant_tls(
        &self,
        config: &NatsConfig,
    ) -> anyhow::Result<Option<Arc<crate::plugin::TlsTrust>>> {
        let Some(policy) = self.tls_policy.load_full() else {
            return Ok(None);
        };
        let mut chosen: Option<(String, Option<Arc<crate::plugin::TlsTrust>>)> = None;
        for server in &config.servers {
            let addr = server
                .parse::<async_nats::ServerAddr>()
                .with_context(|| format!("NATS server {server:?} is invalid"))?;
            // `nats://` and `tls://` are one protocol, which negotiates TLS
            // itself; an entry for any other protocol on this port is not.
            let schemes = &["nats", "tls"];
            let trust = policy
                .for_endpoint(addr.host(), addr.port(), schemes)
                .with_context(|| format!("NATS server {server:?}"))?;
            anyhow::ensure!(
                !policy.requires_tls() || trust.is_some(),
                "NATS server {server:?} has no TLS grant, but the plugin requires TLS"
            );
            match &chosen {
                None => chosen = Some((server.clone(), trust)),
                Some((first, first_trust)) => {
                    let same = match (first_trust, &trust) {
                        (None, None) => true,
                        (Some(a), Some(b)) => a.grant().same_material(b.grant()),
                        _ => false,
                    };
                    anyhow::ensure!(
                        same,
                        "NATS servers {first:?} and {server:?} share one connection but \
                         allowedHosts declares different `tls` for them; declare the same `tls` \
                         block for every server of a binding"
                    );
                }
            }
        }
        let trust = chosen.and_then(|(_, trust)| trust);
        if let Some(trust) = &trust {
            anyhow::ensure!(
                !trust.grant().caller_identity,
                "wasmcloud-nats does not support `callerIdentity` TLS grants"
            );
            anyhow::ensure!(
                config.tls.ca.is_none() && config.tls.cert.is_none() && config.tls.key.is_none(),
                "wasmcloud:nats binding sets `tls-ca`, `tls-cert` or `tls-key` for servers whose \
                 allowedHosts entry already declares `tls`; declare the trust in one place"
            );
        }
        Ok(trust)
    }

    /// Opens one connection per binding name.
    ///
    /// Split out of the bind hook so a failure can be told apart from one that
    /// never reached a live socket: `opened` is set as soon as a connection is
    /// registered, which is what the caller needs to know before it decides
    /// whether there is anything to hand back.
    async fn open_bindings(
        &self,
        workload_id: &str,
        bindings: Vec<(&str, Config)>,
        opened: &mut bool,
    ) -> anyhow::Result<()> {
        for (binding, merged) in bindings {
            // Already resolved: the host's declaration for this binding, the
            // policy check, and the fold across the manifest's entries all
            // happened in `bind_plugins` before this plugin was called. What
            // arrives is one map per binding — which is what `connection_key`
            // needs, since two bindings that both fall back to the same host
            // configuration must read as one connection, not two.
            // A binding is described by the manifest as a whole, and only the
            // entries a component actually matched are folded into `merged`. So
            // the connection settings going missing while other keys survive
            // means they were written on an entry nothing matched — most often
            // an entry naming an *imported* interface, in a workload whose only
            // component receives. Such a component exports the handler and
            // never calls out, so it does not cover that entry, and the entry
            // is dropped along with the servers on it. The bare "requires
            // `servers`" this would otherwise fail with sends authors looking
            // at config they can see is present.
            if super::keys::get(&merged, "servers").is_none() && !merged.is_empty() {
                let present: Vec<String> = merged.keys().map(|key| format!("`{key}`")).collect();
                anyhow::bail!(
                    "wasmcloud:nats binding `{}` of workload `{workload_id}` has no `servers`, \
                     but does set {}. Connection settings only reach the host from an entry one \
                     of the workload's components matches: a component that exports a handler \
                     and imports nothing does not match an entry naming an imported interface. \
                     Move `servers` (and the credentials and grants beside it) onto the entry \
                     that names the handler this workload exports",
                    describe_binding(binding),
                    present.join(", ")
                )
            }

            let mut config = NatsConfig::from_map(&merged).with_context(|| {
                format!(
                    "invalid wasmcloud:nats configuration for workload `{workload_id}` \
                     binding `{}`",
                    describe_binding(binding)
                )
            })?;
            let checked = self.check_egress_resolved(&config.servers).await;
            match super::keys::get(&merged, "servers") {
                Some(servers) => servers.guard("servers", checked)?,
                None => checked?,
            }

            // A stream grant alone reaches nothing: every read of a stored
            // message is checked against the *subject* grant, so a binding
            // granted streams and no subjects returns empty from `scan` and
            // `get-by-sequence` — indistinguishable from an empty stream, and
            // silent. The config can never return a message, so say so once at
            // bind rather than leaving it to be debugged from the outside.
            if !config.policy.stream_allow.is_empty() && config.policy.subject_allow.is_empty() {
                tracing::warn!(
                    workload_id,
                    binding = describe_binding(binding),
                    streams = ?super::keys::get(&merged, "stream-allow"),
                    "wasmcloud:nats binding grants streams but no subjects, so every JetStream \
                     read returns empty: a stored message is checked against `subject-allow` \
                     before it is handed over. Add the subjects those streams store to \
                     `subject-allow`"
                );
            }

            // Scope request-reply to this workload so two workloads on one
            // server cannot observe each other's responses. Named bindings get
            // one prefix each: two connections sharing an inbox prefix would
            // race for each other's replies. A declared prefix is scoped too,
            // never taken as-is — under `Deny` the host's named binding is
            // served to *every* workload that asks for it.
            config.inbox_prefix = Some(match config.inbox_prefix.take() {
                Some(declared) => conn::scope_inbox_prefix(&declared, workload_id),
                None => conn::binding_inbox_prefix(workload_id, binding),
            });

            // An egress policy always excludes unchecked advertised servers.
            let ignore_discovered_servers =
                self.ignore_discovered_servers || self.egress_policy.load().is_some();
            let grant_tls = super::keys::guard_connection(&merged, self.grant_tls(&config))?;

            // One connection per binding *name*, and the entries of a name are
            // already folded into the configuration above, so what is left to
            // catch here is a workload rebinding a name it still holds a
            // connection for under a different configuration. That connection
            // is the one live calls already route to, and rebinding cannot
            // quietly move them onto a new grant.
            let conn_key = config.connection_key().with_grant_tls(grant_tls.as_deref());
            if self
                .connections
                .has_conflicting(workload_id, binding, &conn_key)
                .await
            {
                anyhow::bail!(
                    "workload `{workload_id}` already holds a wasmcloud:nats connection under \
                     `{}` with a different configuration; a capability call carries only its \
                     binding name, so it cannot be attributed to one of them. Give each \
                     configuration its own `(implements ..)` name, or redeploy the workload",
                    describe_binding(binding)
                )
            }

            let acquired = self
                .connections
                .acquire(
                    workload_id,
                    binding,
                    &config,
                    self.lattice_prefixes.clone(),
                    ignore_discovered_servers,
                    grant_tls.as_deref(),
                )
                .await;
            let handle = super::keys::guard_connection(&merged, acquired)?;
            *opened = true;

            // `*` creation is bounded only by the account, so the account has
            // to bound it; NATS then refuses each create past its limits. The
            // operator's `*` counts even when the workload narrowed it to
            // names, or redeploying with new names would escape the budget.
            if self.requires_account_budget(binding, &config.policy) {
                let account = handle.jetstream.query_account().await.with_context(|| {
                    format!(
                        "wasmcloud:nats binding `{}` may create buckets under the operator's \
                         `bucket-create-allow: *`, which needs the JetStream account's limits, \
                         and they could not be read",
                        describe_binding(binding)
                    )
                })?;
                config
                    .policy
                    .check_account_budget(&account)
                    .map_err(|e| anyhow::anyhow!("binding `{}`: {e}", describe_binding(binding)))?;
            }

            debug!(
                workload_id,
                binding = describe_binding(binding),
                servers = ?super::keys::get(&merged, "servers"),
                auth = config.auth.kind(),
                server_version = handle.server_version(),
                "opened NATS connection"
            );
            // The grant, which decides every later denial. Never the merged
            // map itself: it carries creds, tokens and passwords.
            debug!(
                workload_id,
                binding = describe_binding(binding),
                subject_allow = ?super::keys::get(&merged, "subject-allow"),
                stream_allow = ?super::keys::get(&merged, "stream-allow"),
                stream_delete_allow = ?super::keys::get(&merged, "stream-delete-allow"),
                bucket_allow = ?super::keys::get(&merged, "bucket-allow"),
                bucket_create_allow = ?super::keys::get(&merged, "bucket-create-allow"),
                bucket_delete_allow = ?super::keys::get(&merged, "bucket-delete-allow"),
                bucket_max_bytes = ?super::keys::get(&merged, "bucket-max-bytes"),
                bucket_replicas = ?super::keys::get(&merged, "bucket-replicas"),
                bucket_storage_allow = ?super::keys::get(&merged, "bucket-storage-allow"),
                inbox_prefix = ?super::keys::get(&merged, "inbox-prefix"),
                "wasmcloud:nats binding grant"
            );
        }

        Ok(())
    }

    /// Says when this host is carrying more core subscriptions than its
    /// backlog ceiling can hold at once, without narrowing anything.
    ///
    /// The first attempt at bounding the host-wide total *did* narrow it, and
    /// that was the mistake: it partitioned the ceiling at bind, so an
    /// operator who had tuned `subscription-capacity` to 65,536 messages got a
    /// 1MiB buffer — 1.6% of what they asked for — chosen by the order the
    /// bindings happened to resolve in, and the only trace was a line saying
    /// it had "clamped". Configuration the operator wrote must not be
    /// overridden silently; a ceiling that can actually be hit at run time
    /// belongs at admission, where it can be reported with what was queued at
    /// the time. See [`subscriber::HostBacklogBudget`].
    ///
    /// So this is advisory only. It fires when the arithmetic says the
    /// subscriptions *could* collectively exceed the ceiling — not that they
    /// will, since a subscription keeping up holds nothing.
    fn warn_on_oversubscribed_backlog(
        &self,
        workload_id: &str,
        binding: &str,
        handle: &ConnHandle,
        subscriptions: usize,
    ) {
        let Some(budget) = self.memory_budget else {
            return;
        };
        if subscriptions == 0 {
            return;
        }
        let ceiling = self.host_backlog.ceiling();
        let worst_case =
            (handle.limits.subscription_capacity_bytes as u64).saturating_mul(subscriptions as u64);
        if worst_case <= ceiling {
            return;
        }
        tracing::warn!(
            workload_id,
            binding = describe_binding(binding),
            subscriptions,
            host_backlog_ceiling_bytes = ceiling,
            host_budget_bytes = budget,
            "wasmcloud:nats: {subscriptions} core subscriptions at \
             `subscription-capacity-bytes` could exceed \
             the {ceiling} this host allows for NATS backlogs across every workload. Nothing \
             is narrowed — each subscription still buffers what it was configured to — but \
             once the host-wide total is reached, further deliveries shed with \
             `reason=\"host memory budget\"` rather than `reason=\"byte budget\"`. Raise the \
             host's memory budget, lower `subscription-capacity-bytes`, or split the \
             subscriptions across hosts."
        );
    }

    /// Says, once per bind, when a subject this binding may publish to is
    /// captured by a stream whose per-message limit is below the connection's.
    ///
    /// A core publish is fire-and-forget: it resolves once written to the
    /// connection, not once accepted. JetStream refusing it above the stream's
    /// own limit is therefore silent at every layer — the publisher reports
    /// OK, the stream stores nothing, consumers see nothing, this host logs
    /// nothing. The overlap is computable before any traffic, so it is said
    /// before any traffic.
    ///
    /// Best effort throughout: a server without JetStream, a stream that does
    /// not exist yet, or a lookup that fails is not a reason to refuse a bind.
    ///
    /// Detached rather than awaited: it is a round trip to the server for a log
    /// line, and every subscription on the binding would otherwise attach that
    /// much later. Nothing downstream reads its result.
    fn warn_on_silently_captured_subjects(
        workload_id: &str,
        binding: &str,
        handle: Arc<ConnHandle>,
    ) {
        let workload_id = workload_id.to_string();
        let binding = binding.to_string();
        tokio::spawn(async move {
            let (workload_id, binding) = (workload_id.as_str(), binding.as_str());
            Self::report_silently_captured_subjects(workload_id, binding, &handle).await;
        });
    }

    async fn report_silently_captured_subjects(
        workload_id: &str,
        binding: &str,
        handle: &ConnHandle,
    ) {
        let max_payload = handle.max_payload();
        // Enumerate the streams and ask which of *them* this grant can reach,
        // rather than asking the server which stream captures each granted
        // subject. `stream_by_subject` answers for one concrete subject, so
        // the subject-driven version silently checked nothing at all on a
        // deployment whose workloads grant `bench.>` or `fan.*` — which is
        // every workload on the rig this was written for. A stream's
        // `config.subjects` are patterns and the grant is patterns, so the
        // question is whether the two sets intersect.
        let mut streams = handle.jetstream.streams();
        let mut examined = 0usize;
        while let Some(info) = streams.next().await {
            let Ok(info) = info else {
                // No JetStream, no permission to list, a transport blip: none
                // of these are a reason to refuse a bind over an advisory.
                break;
            };
            examined += 1;
            if examined > MAX_CAPTURE_CHECKS {
                debug!(
                    workload_id,
                    binding = describe_binding(binding),
                    examined = MAX_CAPTURE_CHECKS,
                    "stopped checking for silently size-capped streams; this server has more \
                     streams than one bind will enumerate"
                );
                break;
            }
            let limit = info.config.max_message_size;
            // `-1` is the stream deferring to the server, which is the same
            // limit the publish already honours: nothing to warn about.
            if limit <= 0 || limit as u64 >= max_payload {
                continue;
            }
            let Some(captured) = info
                .config
                .subjects
                .iter()
                .find(|subject| handle.policy.overlaps_subject_pattern(subject))
            else {
                continue;
            };
            let stream_name = &info.config.name;
            let grant = handle.policy.granted_subject_patterns().join(",");
            tracing::warn!(
                workload_id,
                binding = describe_binding(binding),
                stream = %stream_name,
                captured_subject = %captured,
                subject_allow = %grant,
                stream_max_message_size = limit,
                connection_max_payload = max_payload,
                "this workload may publish into '{captured}', which stream '{stream_name}' \
                 captures and which refuses messages above {limit} bytes — below this \
                 connection's {max_payload}-byte limit. A core (fire-and-forget) publish over \
                 that size is dropped by JetStream silently: neither the publisher nor this \
                 host observes the loss. Use `jetstream.publish` (acked) for JetStream-bound \
                 subjects."
            );
        }
    }

    /// Starts every subscription declared on one binding, on that binding's
    /// connection.
    ///
    /// Grants are per binding too, so each set is checked against the policy of
    /// the connection it will actually run on.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_binding_subscriptions(
        &self,
        workload: &ResolvedWorkload,
        component_id: &str,
        binding: &str,
        jetstream_subs: Vec<JetStreamSubscriptionConfig>,
        core_subs: Vec<CoreSubscriptionConfig>,
        kv_watches: Vec<KvWatchConfig>,
        cancel_token: tokio_util::sync::CancellationToken,
        guest_meter: crate::observability::GuestMeter,
        warm_set: Arc<subscriber::JetStreamWarmSet>,
    ) -> anyhow::Result<()> {
        let workload_id = workload.id();
        let Some(handle) = self.connections.get_named(workload_id, binding).await else {
            anyhow::bail!(
                "no NATS connection bound for workload `{workload_id}` binding `{}`",
                describe_binding(binding)
            )
        };

        // A subscription outside the grant is a deployment error, not a
        // per-message denial: the workload would otherwise start and silently
        // receive nothing.
        for sub in &core_subs {
            handle
                .policy
                .check_subscription(&sub.subject)
                .map_err(|_| {
                    anyhow::anyhow!(
                        "core subscription `{}` is outside this workload's subject grant",
                        sub.subject
                    )
                })?;
        }
        for sub in &jetstream_subs {
            handle.policy.check_stream(&sub.stream).map_err(|_| {
                anyhow::anyhow!(
                    "jetstream subscription on stream `{}` is outside this workload's stream grant",
                    sub.stream
                )
            })?;
            // A stream grant alone would deliver every subject that stream
            // captures, so the filter has to sit inside the subject grant too.
            handle
                .policy
                .check_filter(&sub.filter_subject)
                .map_err(|_| {
                    anyhow::anyhow!(
                        "jetstream subscription filter `{}` on stream `{}` is outside this \
                         workload's subject grant; add it to `subject-allow`",
                        sub.filter_subject,
                        sub.stream
                    )
                })?;
        }
        // A KV watch filter matches keys within a bucket, not NATS subjects,
        // so `bucket-allow` is the grant that governs it.
        for watch in &kv_watches {
            handle.policy.check_bucket(&watch.bucket).map_err(|_| {
                anyhow::anyhow!(
                    "kv watch on bucket `{}` is outside this workload's bucket grant",
                    watch.bucket
                )
            })?;
        }

        // A loop that discovers its subscription can never deliver has no way
        // back to the deployment that started it, so it carries the sink and
        // reports the workload failed from where the discovery happens.
        let failure_sink = self
            .failure_sink
            .load_full()
            .map(|sink| sink.as_ref().clone());

        debug!(
            workload_id,
            component_id,
            binding = describe_binding(binding),
            jetstream_subscriptions = jetstream_subs.len(),
            core_subscriptions = core_subs.len(),
            kv_watches = kv_watches.len(),
            "starting wasmcloud:nats subscriptions"
        );

        // The per-subscription byte budget is whatever the binding configured;
        // the host-wide ceiling is a second bound applied at admission. This
        // only says when the two are in tension, and never narrows the first.
        self.warn_on_oversubscribed_backlog(workload_id, binding, &handle, core_subs.len());

        // A core publish into a subject a stream captures is refused by
        // JetStream above the stream's own per-message limit, and neither the
        // publisher nor this host observes the loss. Nothing at run time can
        // see it, so it is said here, once, while the coordinates are known.
        Self::warn_on_silently_captured_subjects(workload_id, binding, handle.clone());

        if !jetstream_subs.is_empty() {
            subscriber::spawn_jetstream_subscriptions(
                workload,
                component_id,
                handle.clone(),
                jetstream_subs,
                cancel_token.clone(),
                guest_meter.clone(),
                failure_sink.clone(),
                workload_id,
                warm_set.clone(),
            )
            .await?;
        }
        if !core_subs.is_empty() {
            subscriber::spawn_core_subscriptions(
                workload,
                component_id,
                handle.clone(),
                core_subs,
                cancel_token.clone(),
                failure_sink.clone(),
                workload_id,
                self.host_backlog.clone(),
            )
            .await?;
        }
        if !kv_watches.is_empty() {
            subscriber::spawn_kv_watches(
                workload,
                component_id,
                handle,
                kv_watches,
                cancel_token,
                failure_sink,
                workload_id,
            )
            .await?;
        }

        Ok(())
    }
}

/// Collects this plugin's interfaces out of a bound set.
fn nats_interfaces<'a>(interfaces: &'a WitInterfaces<'_>) -> Vec<&'a WitInterface> {
    interfaces
        .iter()
        .filter(|i| i.namespace == "wasmcloud" && i.package == "nats")
        .collect()
}

/// The binding name an interface routes under, exactly as the generic layer
/// reads it.
///
/// A label equal to the plugin's own id is a workload naming the plugin rather
/// than a backend, so it routes to the unnamed binding. Reading it as a name
/// here would let `(implements wasmcloud-nats)` skip the undeclared-name
/// refusal and open a connection the operator never declared.
fn binding_name(interface: &WitInterface) -> &str {
    match interface.name.as_deref() {
        Some(name) if name != PLUGIN_NATS_ID => name,
        _ => UNNAMED_BINDING,
    }
}

/// Groups the bound entries by binding name.
///
/// The fold that used to live here — the union across every entry of one label,
/// with a key two of them disagree about refused — moved into the generic
/// binding layer, because it has to happen before the operator's host layer
/// lands rather than after. It is also not about NATS: "one label is one
/// config" is a property of every plugin that serves named bindings.
///
/// What remains is the read side. By the time this runs, every entry of a
/// label already carries the same resolved map, so taking the first is taking
/// all of them.
fn bindings_by_name<'a>(bound: &[&'a WitInterface]) -> Vec<(&'a str, Config)> {
    let mut merged: BTreeMap<&str, Config> = BTreeMap::new();
    for interface in bound {
        merged
            .entry(binding_name(interface))
            .or_insert_with(|| interface.config.clone());
    }
    merged.into_iter().collect()
}

fn serves(interface: &WitInterface, names: &[&str]) -> bool {
    interface
        .interfaces
        .iter()
        .any(|name| names.contains(&name.as_str()))
}

#[async_trait::async_trait]
impl HostPlugin for WasmcloudNats {
    /// Retains the declared ceiling and narrows the client to match it.
    ///
    /// Under a declared policy the client also stops following the servers a
    /// cluster advertises: only what the operator wrote passes [`Self::check_egress`],
    /// and a discovered peer arrives on the wire, after it. That costs the
    /// failover an unlisted peer would have given, which is why it is said here
    /// rather than left to be found when a node goes down.
    fn configure_egress_policy(&self, policy: Arc<PluginEgressPolicy>) -> anyhow::Result<()> {
        info!(
            plugin_id = self.id(),
            "wasmcloud:nats connections are limited to the declared `servers`; cluster-advertised \
             servers are not followed. List every member a connection may fail over to"
        );
        self.egress_policy.store(Some(policy));
        Ok(())
    }

    /// A server the grant declares `tls` for is dialled with that trust and
    /// with TLS required, so the client refuses a server that offers none.
    fn configure_tls_policy(
        &self,
        policy: Arc<crate::plugin::PluginTlsPolicy>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !policy.has_caller_identity(),
            "wasmcloud-nats does not support `callerIdentity` TLS grants"
        );
        self.tls_policy.store(Some(policy));
        Ok(())
    }

    fn binding_schema(&self) -> crate::plugin::BindingSchema {
        super::binding_schema()
    }

    /// Parses the operator's declaration with this plugin's own reader, so a
    /// binding an operator wrote wrong fails the host rather than the first
    /// workload that names it.
    fn validate_bindings(&self, declared: &crate::plugin::PluginBindingSet) -> anyhow::Result<()> {
        // `inbox-prefix` on the base layer is every binding's inbox prefix, on
        // every workload the host runs. `conn::scope_inbox_prefix` gives each
        // workload its own token beneath whatever prefix it is handed, so this
        // is refused for what it says rather than for what it would do: one
        // inbox root for every binding on the host is not a thing an operator
        // can have meant. On a named binding it is kept, and scoped.
        if declared
            .base()
            .keys()
            .any(|k| super::keys::canonical(k) == "inbox-prefix")
        {
            anyhow::bail!(
                "`inbox-prefix` cannot be set on a wasmcloud:nats entry's own `config`: it would \
                 give every workload on this host the same inbox, and two workloads sharing an \
                 inbox consume each other's replies. Set it on a single named binding, or leave \
                 it unset — the per-workload default already isolates replies"
            )
        }

        self.record_account_budget_requirements(declared);

        // The base alone is not required to be complete: a host that sets only
        // grants leaves the servers to a workload under `allow`.
        //
        // A key a plugin secret supplies has no value until bind, so it reads
        // as set and its value is checked when a workload binds the layer.
        for (name, layer, pending) in declared.host_layers(&super::binding_schema()) {
            let servers = NatsConfig::check_layer(&layer, &pending)
                .map_err(|e| anyhow::anyhow!("binding `{name}`: {e:#}"))?;
            let checked = self.check_egress(&servers);
            match super::keys::get(&layer, "servers") {
                Some(servers) => servers.guard("servers", checked),
                None => checked,
            }
            .with_context(|| format!("binding `{name}`"))?;
        }
        Ok(())
    }

    /// Whether a workload's grant is inside the one the operator declared.
    ///
    /// The containment function already existed — [`super::policy::NatsSubjectPattern`]
    /// answers exactly this question for subscriptions — so a grant an operator
    /// declares as a ceiling costs the plugin nothing beyond routing each key to
    /// the right comparison.
    fn narrows(&self, key: &str, ceiling: &str, value: &str) -> bool {
        fn split(s: &str) -> impl Iterator<Item = &str> {
            s.split(',').map(str::trim).filter(|s| !s.is_empty())
        }
        match key {
            // Pattern containment: `orders.received` is inside `orders.>`.
            "subject-allow" => {
                let ceiling: Vec<_> = split(ceiling)
                    .map(super::policy::NatsSubjectPattern::parse)
                    .collect();
                split(value)
                    .map(super::policy::NatsSubjectPattern::parse)
                    .all(|v| ceiling.iter().any(|c| c.contains(&v)))
            }
            // Bucket grants are patterns too: an operator's `*` narrows to
            // names, and a name never widens to `*`.
            "bucket-allow" | "bucket-create-allow" | "bucket-delete-allow" => {
                let ceiling: Vec<_> = split(ceiling)
                    .map(super::policy::NatsSubjectPattern::parse)
                    .collect();
                split(value)
                    .map(super::policy::NatsSubjectPattern::parse)
                    .all(|v| ceiling.iter().any(|c| c.contains(&v)))
            }
            // Plain names: subset, not pattern containment.
            "stream-allow" | "stream-delete-allow" => {
                let ceiling: std::collections::HashSet<&str> = split(ceiling).collect();
                split(value).all(|v| ceiling.contains(v))
            }
            // A subset too, but never empty: a blank value reads as unset,
            // which is `file`, whatever the host allowed.
            "bucket-storage-allow" => {
                let ceiling = if ceiling.trim().is_empty() {
                    super::config::BucketStorage::File.as_str()
                } else {
                    ceiling
                };
                let ceiling: std::collections::HashSet<&str> = split(ceiling).collect();
                split(value).next().is_some() && split(value).all(|v| ceiling.contains(v))
            }
            // A size: a smaller positive number narrows, and anything narrows
            // `unlimited`.
            "bucket-max-bytes" => match (ceiling.trim(), value.trim().parse::<u64>()) {
                ("unlimited", _) if value.trim() == "unlimited" => true,
                ("unlimited", Ok(value)) => value > 0,
                (ceiling, Ok(value)) => ceiling
                    .parse::<u64>()
                    .is_ok_and(|c| value > 0 && value <= c),
                _ => false,
            },
            // An empty workload list trivially narrows — deny-all is the
            // narrowest thing there is — and falls out of `all()` above with no
            // special case.
            _ => false,
        }
    }

    fn id(&self) -> &'static str {
        PLUGIN_NATS_ID
    }

    fn world(&self) -> WitWorld {
        const IMPORTS: &str = "wasmcloud:nats/types,core,jetstream,kv,kv-admin";
        const EXPORTS: &str = "wasmcloud:nats/jetstream-handler,core-handler,kv-handler";
        WitWorld {
            imports: HashSet::from([WitInterface::from(
                format!("{IMPORTS}@{NATS_VERSION}").as_str(),
            )]),
            exports: HashSet::from([WitInterface::from(
                format!("{EXPORTS}@{NATS_VERSION}").as_str(),
            )]),
        }
    }

    /// Named (`(implements ..)`) bindings route per label: one connection, one
    /// grant, and one set of subscriptions each, so a component can bridge two
    /// clusters by importing `wasmcloud:nats` twice under different names.
    ///
    fn supports_named_instances(&self) -> bool {
        true
    }

    async fn inject_meters(&self, meters: &Meters) {
        *self.meters.write().await = meters.clone();
    }

    /// A subscription can stop delivering long after it deployed — most often
    /// when the workload's NATS credentials are narrower server-side than the
    /// grants the host checked at bind — and only the subscriber loop is in a
    /// position to notice.
    fn set_workload_failure_sink(&self, sink: WorkloadFailureSink) {
        self.failure_sink.store(Some(Arc::new(sink)));
    }

    /// Validates config, resolves credentials, and opens one connection per
    /// binding name. Failing here fails the deployment rather than the first
    /// call.
    async fn on_workload_bind(
        &self,
        workload: &UnresolvedWorkload,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        let bound = nats_interfaces(&interfaces);
        if bound.is_empty() {
            return Ok(());
        }

        let workload_id = workload.id();
        let bindings = bindings_by_name(&bound);

        // A bind that fails partway has already opened every connection ahead
        // of the failure, and the workload it belongs to will never resolve.
        // The engine unbinds the plugin that failed, but the sockets are this
        // plugin's to close: left registered, each keeps a client and its event
        // task alive until the host restarts, and the next deploy under the
        // same workload id is then refused for conflicting with a connection
        // nothing is using.
        debug!(
            workload_id,
            bindings = bindings
                .iter()
                .map(|(binding, _)| describe_binding(binding))
                .collect::<Vec<_>>()
                .join(","),
            "opening wasmcloud:nats bindings"
        );
        let mut opened = false;
        let result = self.open_bindings(workload_id, bindings, &mut opened).await;
        if result.is_err() && opened {
            self.connections.release(workload_id).await;
        }
        result
    }

    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        let bound = nats_interfaces(&interfaces);
        if bound.is_empty() {
            return Ok(());
        }

        // Labeled (`(implements ..)`) imports route per binding name; a plain
        // import routes to the workload's unnamed binding. A component can do
        // either, and a workload can hold both, so bind only what is asked for:
        // linking the labeled instances into a component that imports plainly
        // (or the reverse) leaves an unsatisfied import.
        let (has_labeled, has_plain) =
            bound
                .iter()
                .fold((false, false), |(labeled, plain), i| match i.name {
                    Some(_) => (true, plain),
                    None => (labeled, true),
                });
        let bindings = self.connections.bindings_for(item.workload_id()).await;
        // Cheap (`Arc`-backed) clone so the immutable borrow ends before the
        // linker's mutable one.
        let component = item.component().clone();

        let linker = item.linker()?;
        {
            use interfaces::bindings::wasmcloud::nats as nats_wit;
            // `types` carries record and error definitions only: nothing to
            // route, so it is bound once either way.
            nats_wit::types::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                linker,
                crate::engine::ctx::extract_active_ctx,
            )?;
            if has_plain {
                nats_wit::core::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    crate::engine::ctx::extract_active_ctx,
                )?;
                nats_wit::jetstream::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    crate::engine::ctx::extract_active_ctx,
                )?;
                nats_wit::kv_admin::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    crate::engine::ctx::extract_active_ctx,
                )?;
            }
            // `kv-admin` returns `kv.bucket`, so a labeled `kv-admin` import
            // brings in plain `kv` for that resource. Its methods act on the
            // handle; a plain `open` with no unnamed binding fails at the call.
            if has_plain || has_labeled {
                nats_wit::kv::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    crate::engine::ctx::extract_active_ctx,
                )?;
            }
            if has_labeled {
                use interfaces::bindings::named_imports::wasmcloud::nats as labeled_nats_wit;
                let route = |label: &str| -> wasmtime::Result<interfaces::NatsId> {
                    bindings.get(label).cloned().ok_or_else(|| {
                        wasmtime::format_err!(
                            "component imports wasmcloud:nats as `{label}`, but the workload \
                             binds no wasmcloud:nats interface under that name"
                        )
                    })
                };
                labeled_nats_wit::core::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    &component,
                    route,
                    crate::engine::ctx::extract_active_ctx,
                )?;
                labeled_nats_wit::jetstream::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    &component,
                    route,
                    crate::engine::ctx::extract_active_ctx,
                )?;
                labeled_nats_wit::kv::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    &component,
                    route,
                    crate::engine::ctx::extract_active_ctx,
                )?;
                labeled_nats_wit::kv_admin::add_to_linker::<_, crate::engine::ctx::SharedCtx>(
                    linker,
                    &component,
                    route,
                    crate::engine::ctx::extract_active_ctx,
                )?;
            }
        }

        let exports_handler = bound.iter().any(|i| {
            serves(
                i,
                &["jetstream-handler", "core-handler", "kv-handler", "handler"],
            )
        });
        if !exports_handler {
            return Ok(());
        }

        // Before the entries are read, not after: a service has no manifest
        // name, so `component:` could only ever match its per-start UUID, and
        // the advice in every error below would be impossible to follow.
        let WorkloadItem::Component(component) = item else {
            anyhow::bail!("wasmcloud:nats handlers are only supported on components")
        };

        let mut jetstream_subs = Vec::new();
        let mut core_subs = Vec::new();
        let mut kv_watches = Vec::new();
        let mut untargeted_specs: Vec<ConfigValue> = Vec::new();

        let component_id = component.id().to_string();
        // The manifest's `components[].name`, alongside the runtime id: a
        // manifest is written before the workload exists, so the id — a fresh
        // UUID per start — is not something an author can name.
        let component_name = component.name().to_string();
        let workload_id = component.workload_id().to_string();

        for interface in &bound {
            let binding = binding_name(interface);
            // Every other key this plugin reads accepts either spelling, so
            // these do too.
            let cfg = |key: &str| -> Option<ConfigStr<'_>> {
                interface
                    .config
                    .iter()
                    .find(|(k, _)| super::keys::canonical(k) == key)
                    .and_then(|(_, v)| v.as_config_str())
            };
            // The runtime hands an unnamed host-interface entry to every
            // component whose world covers it, which for a subscription means
            // every handler in the workload receives every message. `component`
            // is how an author says which handler a subscription was written
            // for; entries that name another component are simply not this
            // component's.
            let targeted = match cfg("component") {
                Some(target)
                    if target.expose() != component_id && target.expose() != component_name =>
                {
                    continue;
                }
                Some(_) => true,
                None => false,
            };
            if serves(interface, &["handler", "jetstream-handler"])
                && let Some(raw) = cfg("jetstream-subscriptions")
            {
                let parsed = parse_jetstream_subscriptions(binding, raw.expose());
                let subs = raw.guard("jetstream-subscriptions", parsed)?;
                if !targeted {
                    untargeted_specs.extend(subs.iter().map(|sub| {
                        let value = match &sub.queue_group {
                            Some(group) => {
                                format!("{}:{}:{group}", sub.stream, sub.filter_subject)
                            }
                            None => format!("{}:{}", sub.stream, sub.filter_subject),
                        };
                        subscription_spec("jetstream-subscriptions", binding, raw, value)
                    }));
                }
                jetstream_subs.extend(subs);
            }
            if serves(interface, &["handler", "core-handler"])
                && let Some(raw) = cfg("core-subscriptions")
            {
                let parsed = parse_core_subscriptions(binding, raw.expose());
                let subs = raw.guard("core-subscriptions", parsed)?;
                if !targeted {
                    untargeted_specs.extend(subs.iter().map(|sub| {
                        let value = match &sub.queue_group {
                            Some(group) => format!("{}:{group}", sub.subject),
                            None => sub.subject.clone(),
                        };
                        subscription_spec("core-subscriptions", binding, raw, value)
                    }));
                }
                core_subs.extend(subs);
            }
            if serves(interface, &["handler", "kv-handler"])
                && let Some(raw) = cfg("kv-watches")
            {
                let parsed = parse_kv_watches(binding, raw.expose());
                let watches = raw.guard("kv-watches", parsed)?;
                if !targeted {
                    untargeted_specs.extend(watches.iter().map(|watch| {
                        subscription_spec(
                            "kv-watches",
                            binding,
                            raw,
                            format!("{}:{}", watch.bucket, watch.filter),
                        )
                    }));
                }
                kv_watches.extend(watches);
            }
        }

        let mut tracker = self.tracker.write().await;

        // Every component of a workload binds in turn, so the second one to
        // pick up a subscription no entry claimed for it finds the first
        // already holding it. Delivering the same subscription to two handlers
        // is never what was meant — each message would be processed twice, and
        // each handler would see traffic written for the other — and there is
        // no way to tell from here which one it belongs to, so the deployment
        // is refused with the fix in hand rather than started wrong.
        if let Some(tracked) = tracker.workloads.get(&workload_id) {
            for (other_id, other) in &tracked.components {
                if other_id == &component_id {
                    continue;
                }
                if let Some(spec) = untargeted_specs
                    .iter()
                    .find(|spec| other.untargeted_specs.contains(spec))
                {
                    anyhow::bail!(
                        "workload `{workload_id}` declares {spec} without naming a component, so \
                         it attaches to both `{other_id}` and `{component_id}` and every message \
                         would be handled twice. Add `component: <name>` to each \
                         subscription-bearing wasmcloud:nats entry"
                    )
                }
            }
        }

        tracker.add_component(
            component,
            ComponentData {
                cancel_token: tokio_util::sync::CancellationToken::new(),
                jetstream_subs,
                core_subs,
                kv_watches,
                untargeted_specs,
            },
        );

        Ok(())
    }

    async fn on_workload_resolved(
        &self,
        workload: &ResolvedWorkload,
        component_id: &str,
    ) -> anyhow::Result<()> {
        let (cancel_token, jetstream_subs, core_subs, kv_watches) = {
            let lock = self.tracker.read().await;
            match lock.get_component_data(component_id) {
                Some(data) => (
                    data.cancel_token.clone(),
                    data.jetstream_subs.clone(),
                    data.core_subs.clone(),
                    data.kv_watches.clone(),
                ),
                None => return Ok(()),
            }
        };

        if jetstream_subs.is_empty() && core_subs.is_empty() && kv_watches.is_empty() {
            return Ok(());
        }

        let guest_meter = self.meters.read().await.guest();

        // Subscriptions run on the binding they were declared on: two named
        // bindings mean two connections, two grants, and two sets of loops
        // dispatching into the same component export.
        let mut bindings: Vec<String> = jetstream_subs
            .iter()
            .map(|s| s.binding.clone())
            .chain(core_subs.iter().map(|s| s.binding.clone()))
            .chain(kv_watches.iter().map(|w| w.binding.clone()))
            .collect();
        bindings.sort_unstable();
        bindings.dedup();

        // Per component, not per binding: `poolSize` is the component's, and
        // the parked stores are interchangeable across its bindings.
        let warm_set = subscriber::jetstream_warm_set(workload, component_id).await;
        // Reported here rather than from the subscription loop, which runs once
        // per binding: the set is the component's, and a component bridging two
        // clusters would otherwise be told about it twice. Only JetStream parks
        // instances, so a component with only core subscriptions or KV watches
        // is not told about a path it does not take.
        if !jetstream_subs.is_empty() && warm_set.keeps_instances() {
            // Resolved out of the macro: holding its `Arguments` across an
            // await makes the whole hook's future non-`Send`.
            let policy = workload.warm_instance_policy(component_id).await;
            debug!(
                component_id,
                ?policy,
                "wasmcloud:nats JetStream deliveries will reuse warm instances; note that on \
                 this path `maxConcurrency` above 1 is served by additional one-shot stores \
                 rather than by concurrent calls on one instance. Core and KV deliveries go \
                 through the engine's pool and do honour it."
            );
        }

        for binding in bindings {
            let jetstream_subs: Vec<_> = jetstream_subs
                .iter()
                .filter(|s| s.binding == binding)
                .cloned()
                .collect();
            let core_subs: Vec<_> = core_subs
                .iter()
                .filter(|s| s.binding == binding)
                .cloned()
                .collect();
            let kv_watches: Vec<_> = kv_watches
                .iter()
                .filter(|w| w.binding == binding)
                .cloned()
                .collect();
            self.spawn_binding_subscriptions(
                workload,
                component_id,
                &binding,
                jetstream_subs,
                core_subs,
                kv_watches,
                cancel_token.clone(),
                guest_meter.clone(),
                warm_set.clone(),
            )
            .await?;
        }

        Ok(())
    }
    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // Taken out under the lock and cancelled after it is released, so an
        // unbind holds the plugin-wide tracker only for the removal itself.
        let removed = self.tracker.write().await.take_workload(workload_id);
        if let Some(removed) = removed {
            for data in removed.components.into_values() {
                data.cancel_token.cancel();
            }
        }

        self.connections.release(workload_id).await;
        debug!(
            workload_id,
            "released every wasmcloud:nats connection and cancelled its subscriptions"
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        // Cancel before draining. A subscriber loop cannot tell a drained
        // client from an outage, so one left running past shutdown retries
        // against a connection that will never come back — warning on every
        // pass and holding its connection and workload graph alive for as long
        // as the process does. Cancelling first sends each loop out through its
        // own cancel arm, and reaches in-flight handlers while their acks can
        // still land; the drain budget then bounds the settle window.
        {
            let mut tracker = self.tracker.write().await;
            for workload in tracker.workloads.values() {
                for data in workload.components.values() {
                    data.cancel_token.cancel();
                }
            }
            tracker.workloads.clear();
            tracker.components.clear();
        }

        self.connections.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::host::allowed_loopback::AllowedLoopbackPort;
    use crate::plugin::{PluginBindingSet, PluginEgressPolicy, WorkloadConfigPolicy};

    #[tokio::test]
    async fn tls_grant_failures_redact_secret_servers() {
        let server = "nats://nats.internal:4222,nats://other.internal:4222";
        for secret in [false, true] {
            let plugin = with_grant_tls("nats.internal:4222");
            let mut config = Config::new();
            if secret {
                config.insert("servers", crate::plugin::SecretValue::new(server));
            } else {
                config.insert("servers", server);
            }
            let mut opened = false;
            let err = plugin
                .open_bindings("test", vec![(UNNAMED_BINDING, config)], &mut opened)
                .await
                .unwrap_err();
            assert!(!opened);
            for rendered in [format!("{err:#}"), format!("{err:?}")] {
                assert_eq!(
                    rendered.contains("nats.internal:4222"),
                    !secret,
                    "{rendered}"
                );
                if secret {
                    assert!(rendered.contains("the reason is withheld"), "{rendered}");
                } else {
                    assert!(rendered.contains("different `tls`"), "{rendered}");
                }
            }
        }
    }

    #[tokio::test]
    async fn connection_failures_redact_secret_servers() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        let server = format!("nats://{addr}");
        for key in ["servers", "SERVERS"] {
            for secret in [false, true] {
                let plugin = WasmcloudNats::new();
                let mut config = Config::new();
                if secret {
                    config.insert(key, crate::plugin::SecretValue::new(server.clone()));
                } else {
                    config.insert(key, server.clone());
                }
                let mut opened = false;
                let err = plugin
                    .open_bindings("test", vec![(UNNAMED_BINDING, config)], &mut opened)
                    .await
                    .unwrap_err();
                assert!(!opened);
                for rendered in [format!("{err:#}"), format!("{err:?}")] {
                    assert_eq!(rendered.contains(&server), !secret, "{rendered}");
                    if secret {
                        assert!(rendered.contains("the reason is withheld"), "{rendered}");
                    } else {
                        assert!(rendered.contains("failed to connect to NATS"), "{rendered}");
                    }
                }
            }
        }
    }

    fn nats_config(server: &str) -> NatsConfig {
        NatsConfig::from_map(&Config::from_iter([(
            "servers".to_string(),
            server.to_string(),
        )]))
        .unwrap()
    }

    /// A host that enforces its gate, so a denied endpoint reads as an error
    /// rather than as a counted one. `host_loopback_enabled` rides along with
    /// the table: the test that supplies one is the one testing loopback.
    fn enforcing_policy(
        host_owned_ports: Option<Arc<crate::host::ports::PortTable>>,
    ) -> crate::sockets::policy::SocketPolicy {
        crate::sockets::policy::SocketPolicy {
            host_loopback_enabled: host_owned_ports.is_some(),
            egress_mode: crate::sockets::policy::EgressMode::Enforce,
            host_owned_ports,
            ..Default::default()
        }
    }

    fn with_grant_tls(host: &str) -> WasmcloudNats {
        crate::init_crypto();
        let plugin = WasmcloudNats::new();
        let policy = crate::plugin::PluginTlsPolicy::from_grants(
            &[crate::plugin::PluginAllowedHost {
                host: host.parse().unwrap(),
                tls: Some(crate::plugin::TlsGrant::default()),
            }],
            &crate::plugin::TlsCatalog::empty().unwrap(),
        )
        .unwrap()
        .unwrap();
        plugin.configure_tls_policy(Arc::new(policy)).unwrap();
        plugin
    }

    #[test]
    fn required_tls_refuses_a_binding_without_declared_trust() {
        let plugin = WasmcloudNats::new();
        let policy = crate::plugin::PluginTlsPolicy::from_grants(
            &[crate::plugin::PluginAllowedHost {
                host: "a.internal".parse().unwrap(),
                tls: Some(crate::plugin::TlsGrant {
                    required: true,
                    ..Default::default()
                }),
            }],
            &crate::plugin::TlsCatalog::empty().unwrap(),
        )
        .unwrap()
        .unwrap();
        plugin.configure_tls_policy(Arc::new(policy)).unwrap();
        assert!(
            plugin
                .grant_tls(&nats_config("nats://b.internal:4222"))
                .is_err()
        );
    }

    #[test]
    fn a_granted_server_gets_the_grant_trust() {
        let plugin = with_grant_tls("nats.internal:4222");
        assert!(
            plugin
                .grant_tls(&nats_config("tls://nats.internal:4222"))
                .unwrap()
                .is_some()
        );
        assert!(
            plugin
                .grant_tls(&nats_config("nats://other:4222"))
                .unwrap()
                .is_none()
        );
    }

    /// `nats://` and `tls://` are one protocol; a grant for another protocol on
    /// the same port does not reach NATS.
    #[test]
    fn a_grant_applies_to_the_nats_schemes_only() {
        let plugin = with_grant_tls("tls://nats.internal:4222");
        for server in ["nats://nats.internal:4222", "tls://nats.internal:4222"] {
            assert!(
                plugin.grant_tls(&nats_config(server)).unwrap().is_some(),
                "{server}"
            );
        }
        let plugin = with_grant_tls("https://broker.internal:8443");
        assert!(
            plugin
                .grant_tls(&nats_config("nats://broker.internal:8443"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn binding_tls_keys_beside_a_grant_are_refused() {
        let plugin = with_grant_tls("nats.internal");
        let mut values = Config::new();
        values.insert("servers", "tls://nats.internal:4222");
        values.insert("tls-ca", "/tmp/ca.pem");
        let config = NatsConfig::from_map(&values).unwrap();
        assert!(plugin.grant_tls(&config).is_err());
    }

    #[test]
    fn servers_of_one_binding_must_agree_on_tls() {
        let plugin = with_grant_tls("a.internal");
        let config = nats_config("tls://a.internal:4222,nats://b.internal:4222");
        assert!(plugin.grant_tls(&config).is_err());
    }

    #[test]
    fn destructive_stream_ceiling_only_allows_subsets() {
        let plugin = WasmcloudNats::new();
        assert!(plugin.narrows("stream-delete-allow", "ORDERS,PAYMENTS", "ORDERS"));
        assert!(plugin.narrows("stream-delete-allow", "ORDERS", ""));
        assert!(!plugin.narrows("stream-delete-allow", "ORDERS", "ORDERS,OTHER"));
        assert!(!plugin.narrows("stream-delete-allow", "", "ORDERS"));
        assert!(!plugin.narrows("stream-delete-allow", "ORDERS", ">"));
    }

    #[test]
    fn bucket_admin_ceilings_only_allow_narrowing() {
        let plugin = WasmcloudNats::new();
        for key in ["bucket-allow", "bucket-create-allow", "bucket-delete-allow"] {
            assert!(plugin.narrows(key, "cache,sessions", "cache"), "{key}");
            assert!(plugin.narrows(key, "cache", ""), "{key}");
            assert!(!plugin.narrows(key, "cache", "cache,other"), "{key}");
            assert!(!plugin.narrows(key, "", "cache"), "{key}");
            assert!(!plugin.narrows(key, "cache", ">"), "{key}");
            // An operator's `*` narrows to names; a name never widens to `*`.
            assert!(plugin.narrows(key, "*", "cache,sessions"), "{key}");
            assert!(plugin.narrows(key, "*", "*"), "{key}");
            assert!(!plugin.narrows(key, "cache", "*"), "{key}");
            assert!(!plugin.narrows(key, "*", ">"), "{key}");
        }
        assert!(plugin.narrows("bucket-max-bytes", "1048576", "1024"));
        assert!(plugin.narrows("bucket-max-bytes", "1048576", "1048576"));
        assert!(!plugin.narrows("bucket-max-bytes", "1048576", "1048577"));
        assert!(!plugin.narrows("bucket-max-bytes", "1048576", "0"));
        assert!(!plugin.narrows("bucket-max-bytes", "1048576", "lots"));
        assert!(!plugin.narrows("bucket-max-bytes", "1048576", "unlimited"));
        assert!(plugin.narrows("bucket-max-bytes", "unlimited", "unlimited"));
        assert!(plugin.narrows("bucket-max-bytes", "unlimited", "1024"));
        assert!(!plugin.narrows("bucket-max-bytes", "unlimited", "0"));
        assert!(plugin.narrows("bucket-storage-allow", "file,memory", "file"));
        assert!(!plugin.narrows("bucket-storage-allow", "file", "memory"));
        assert!(!plugin.narrows("bucket-storage-allow", "memory", ""));
        assert!(!plugin.narrows("bucket-storage-allow", "memory", " , "));
    }

    #[test]
    fn egress_check_uses_nats_endpoint_normalization() {
        let plugin = WasmcloudNats::new();
        plugin
            .configure_egress_policy(Arc::new(PluginEgressPolicy::new(
                Arc::from(["nats://example.com:4222".parse().unwrap()]),
                Arc::from(["example.com".parse().unwrap()]),
                Arc::from([]),
                &enforcing_policy(None),
            )))
            .unwrap();

        plugin
            .check_egress(&nats_config("example.com").servers)
            .expect("a schemeless endpoint uses nats:// and port 4222");
    }

    #[test]
    fn egress_check_rejects_host_owned_loopback() {
        let table = crate::host::ports::PortTable::new();
        let _reservation = table
            .reserve(
                crate::host::declared_port::Protocol::Tcp,
                "127.0.0.1:4222".parse().unwrap(),
                crate::host::ports::PortOwner::Host("test".into()),
            )
            .unwrap();
        let plugin = WasmcloudNats::new();
        plugin
            .configure_egress_policy(Arc::new(PluginEgressPolicy::new(
                Arc::from([]),
                Arc::from([]),
                Arc::from([AllowedLoopbackPort::tcp(4222)]),
                &enforcing_policy(Some(table)),
            )))
            .unwrap();

        assert!(
            plugin
                .check_egress(&nats_config("localhost:4222").servers)
                .is_err()
        );
    }

    fn pending(key: &str) -> std::collections::HashMap<String, crate::plugin::PluginSecretRef> {
        std::collections::HashMap::from([(
            key.to_string(),
            crate::plugin::PluginSecretRef {
                source: "nats-creds".into(),
                plugin: "vault".into(),
                key: format!("nats/{key}").into(),
                grant: crate::plugin::WorkloadGrant::All,
            },
        )])
    }

    fn binding(pairs: &[(&str, &str)]) -> Config {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// An entry-level secret leaves every binding's other keys checked at host
    /// start, and its own key reads as set.
    #[test]
    fn host_start_checks_the_keys_a_plugin_secret_does_not_supply() {
        let plugin = WasmcloudNats::new();
        let set = |orders: &[(&str, &str)]| {
            PluginBindingSet::new(PLUGIN_NATS_ID)
                .with_base(binding(&[("username", "svc")]))
                .with_base_secrets(pending("password"))
                .with_binding("orders", binding(orders))
        };
        plugin
            .validate_bindings(&set(&[("servers", "nats://a:4222")]))
            .expect("the pending password satisfies `username`");
        let err = plugin
            .validate_bindings(&set(&[("servers", "nats://a:4222"), ("ack-mode", "bogus")]))
            .unwrap_err();
        assert!(format!("{err:#}").contains("ack-mode"), "{err:#}");
    }

    /// A typed key a secret supplies has its value checked at bind.
    #[test]
    fn a_pending_typed_key_does_not_fail_host_start() {
        let plugin = WasmcloudNats::new();
        for key in [
            "ack-mode",
            "max-in-flight",
            "request-timeout-ms",
            "jwt-as-token",
        ] {
            let set = PluginBindingSet::new(PLUGIN_NATS_ID)
                .with_binding("orders", binding(&[("servers", "nats://a:4222")]))
                .with_binding_secrets("orders", pending(key));
            plugin
                .validate_bindings(&set)
                .unwrap_or_else(|e| panic!("{key}: {e:#}"));
        }
    }

    /// A `servers` a secret supplies is egress-checked at bind.
    #[test]
    fn a_pending_servers_skips_the_start_egress_check() {
        let plugin = WasmcloudNats::new();
        plugin
            .configure_egress_policy(Arc::new(PluginEgressPolicy::new(
                Arc::from(["nats://example.com:4222".parse().unwrap()]),
                Arc::from(["example.com".parse().unwrap()]),
                Arc::from([]),
                &enforcing_policy(None),
            )))
            .unwrap();
        let set = PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_binding("orders", Config::new())
            .with_binding_secrets("orders", pending("servers"));
        plugin.validate_bindings(&set).unwrap();
    }

    #[test]
    fn resolved_secret_servers_are_checked_without_being_quoted() {
        let plugin = WasmcloudNats::new();
        plugin
            .configure_egress_policy(PluginEgressPolicy::allowing(&["allowed.example:4222"]))
            .unwrap();
        for key in ["servers", "SERVERS"] {
            for secret in [false, true] {
                for server in [
                    "nats://review-secret.invalid:4222",
                    "nats://[review-secret.invalid",
                    "nats://allowed.example:4222",
                ] {
                    let mut config = Config::new();
                    let value = if secret {
                        ConfigValue::Secret(crate::plugin::SecretValue::new(server))
                    } else {
                        ConfigValue::from(server)
                    };
                    config.insert(key, value);
                    let set = PluginBindingSet::new(PLUGIN_NATS_ID).with_binding("orders", config);
                    let result = plugin.validate_bindings(&set);
                    if server == "nats://allowed.example:4222" {
                        result.unwrap();
                        continue;
                    }
                    let err = format!("{:#}", result.unwrap_err());
                    assert!(err.contains("binding `orders`"), "{err}");
                    assert_eq!(err.contains("review-secret.invalid"), !secret, "{err}");
                    if secret {
                        assert!(err.contains("`servers`"), "{err}");
                    }
                }
            }
        }
    }

    /// A pending key still counts toward the rules its presence decides.
    #[test]
    fn a_pending_key_is_checked_for_presence_at_host_start() {
        let plugin = WasmcloudNats::new();
        for (orders, key, expected) in [
            (&[("tls-cert", "/c.pem")][..], "tls-key", None),
            (&[][..], "tls-cert", Some("`tls-cert` and `tls-key`")),
            (
                &[("nkey-seed-file", "/s")][..],
                "nkey-seed",
                Some("both supplied"),
            ),
            (
                &[("token", "t")][..],
                "password",
                Some("conflicting NATS credentials"),
            ),
            (&[][..], "jwt", Some("`jwt` requires")),
        ] {
            let mut config = vec![("servers", "nats://a:4222")];
            config.extend_from_slice(orders);
            let set = PluginBindingSet::new(PLUGIN_NATS_ID)
                .with_binding("orders", binding(&config))
                .with_binding_secrets("orders", pending(key));
            match (plugin.validate_bindings(&set), expected) {
                (Ok(()), None) => {}
                (Err(e), Some(expected)) => {
                    assert!(format!("{e:#}").contains(expected), "{key}: {e:#}")
                }
                (result, expected) => panic!("{key}: {result:?}, expected {expected:?}"),
            }
        }
    }

    #[test]
    fn world_advertises_the_package() {
        let world = WasmcloudNats::new().world();
        let versions = |set: &HashSet<WitInterface>| {
            let mut v: Vec<String> = set
                .iter()
                .map(|i| {
                    i.version
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default()
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(versions(&world.imports), vec!["0.1.4"]);
        assert_eq!(versions(&world.exports), vec!["0.1.4"]);
        for iface in world.exports.iter() {
            assert!(
                iface.interfaces.contains("kv-handler"),
                "export entry lost an interface: {:?}",
                iface.interfaces
            );
        }
    }

    #[test]
    fn world_accepts_the_previous_patch_version() {
        let world = WasmcloudNats::new().world();
        assert!(world.includes_bidirectional(&WitInterface::from("wasmcloud:nats/core@0.1.0")));
        assert!(
            world.includes_bidirectional(&WitInterface::from("wasmcloud:nats/core-handler@0.1.0"))
        );
        assert!(!world.includes_bidirectional(&WitInterface::from("wasmcloud:nats/core@0.2.0")));
    }

    fn entry(spec: &str, name: Option<&str>, config: &[(&str, &str)]) -> WitInterface {
        let mut interface = WitInterface::from(spec);
        interface.name = name.map(str::to_string);
        interface.config = config
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        interface
    }

    /// Run `entries` through the generic binding layer the way `bind_plugins`
    /// does, with nothing declared, then group them the way this plugin does.
    ///
    /// The fold itself lives in [`crate::plugin::bindings`] now; these tests
    /// stay because what they cover is a `wasmcloud:nats` manifest shape — a
    /// binding split across an import entry and a handler entry — and that
    /// shape has to keep working whoever owns the folding.
    fn merge(entries: &[WitInterface]) -> anyhow::Result<Vec<(String, Config)>> {
        // `allow`, the `wash dev` posture: these cover the *fold*, and a
        // manifest that describes its own binding is exactly what the fold is
        // for. Under `deny` the same manifest is refused before the fold is
        // reached — which the policy tests below cover.
        let declared = crate::plugin::PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Allow);
        let set: std::collections::HashSet<WitInterface> = entries.iter().cloned().collect();
        let resolved = declared.resolve_by_name(
            &set,
            &super::super::binding_schema(),
            &|key: &str, host: &str, workload: &str| {
                WasmcloudNats::default().narrows(key, host, workload)
            },
        )?;
        Ok(resolved.into_iter().collect())
    }

    #[test]
    fn split_entries_fold_into_one_binding() {
        let entries = [
            entry(
                "wasmcloud:nats/types,core,jetstream@0.1.4",
                None,
                &[
                    ("servers", "nats://localhost:4222"),
                    ("subject-allow", "orders.>"),
                    ("stream-allow", "ORDERS"),
                ],
            ),
            entry(
                "wasmcloud:nats/jetstream-handler@0.1.4",
                None,
                &[("jetstream-subscriptions", "ORDERS:orders.eu.>")],
            ),
        ];

        let merged = merge(&entries).unwrap();
        assert_eq!(merged.len(), 1, "{merged:?}");
        let (binding, config) = &merged[0];
        assert_eq!(binding, UNNAMED_BINDING);

        let parsed = NatsConfig::from_map(config).unwrap();
        assert_eq!(parsed.servers, vec!["nats://localhost:4222"]);
        assert_eq!(parsed.policy.subject_allow, vec!["orders.>"]);
        assert_eq!(parsed.policy.stream_allow, vec!["ORDERS"]);
        assert_eq!(
            config.get("jetstream-subscriptions"),
            Some("ORDERS:orders.eu.>")
        );
    }

    #[test]
    fn entries_may_repeat_a_key_they_agree_on() {
        let entries = [
            entry(
                "wasmcloud:nats/core@0.1.4",
                None,
                &[("servers", "nats://localhost:4222")],
            ),
            entry(
                "wasmcloud:nats/core-handler@0.1.4",
                None,
                &[
                    ("servers", "nats://localhost:4222"),
                    ("core-subscriptions", "orders.eu.new"),
                ],
            ),
        ];
        assert_eq!(merge(&entries).unwrap().len(), 1);
    }

    /// A label equal to the plugin's own id routes to the unnamed binding, so a
    /// manifest pairing a plain entry with `(implements wasmcloud-nats)` gets
    /// one binding. Read as a name it would skip the undeclared-name refusal
    /// and then open a *second* connection to the same servers, under its own
    /// inbox prefix.
    #[test]
    fn a_label_naming_the_plugin_is_the_unnamed_binding() {
        let plain = entry(
            "wasmcloud:nats/core@0.1.4",
            None,
            &[("servers", "nats://localhost:4222")],
        );
        let labeled = entry(
            "wasmcloud:nats/core-handler@0.1.4",
            Some(super::super::PLUGIN_NATS_ID),
            &[("core-subscriptions", "orders.new")],
        );
        assert_eq!(binding_name(&labeled), UNNAMED_BINDING);

        let merged = merge(&[plain, labeled]).unwrap();
        assert_eq!(
            merged.len(),
            1,
            "one binding, so `open_bindings` opens one connection: {merged:?}"
        );
        assert_eq!(merged[0].0, UNNAMED_BINDING);
    }

    #[test]
    fn conflicting_entries_are_refused_by_key_name() {
        let a = entry(
            "wasmcloud:nats/core@0.1.4",
            None,
            &[
                ("servers", "nats://localhost:4222"),
                ("subject-allow", "orders.eu.>"),
            ],
        );
        let b = entry(
            "wasmcloud:nats/core-handler@0.1.4",
            None,
            &[("subject_allow", "orders.>")],
        );

        // Both orders name the same key: the alias spellings collide, and the
        // fold does not depend on which entry is visited first.
        for entries in [[a.clone(), b.clone()], [b, a]] {
            let err = merge(&entries).unwrap_err().to_string();
            assert!(
                err.contains("conflicting values for `subject-allow`"),
                "{err}"
            );
            assert!(!err.contains("orders."), "message leaks values: {err}");
        }
    }

    #[test]
    fn a_binding_without_servers_is_still_refused() {
        let entries = [entry(
            "wasmcloud:nats/jetstream-handler@0.1.4",
            None,
            &[("jetstream-subscriptions", "ORDERS:orders.>")],
        )];
        let merged = merge(&entries).unwrap();
        let err = NatsConfig::from_map(&merged[0].1).unwrap_err().to_string();
        assert!(err.contains("`servers`"), "{err}");
    }

    #[test]
    fn named_bindings_fold_separately() {
        let entries = [
            entry(
                "wasmcloud:nats/core@0.1.4",
                Some("hub"),
                &[
                    ("servers", "nats://hub:4222"),
                    ("subject-allow", "orders.>"),
                ],
            ),
            entry(
                "wasmcloud:nats/core@0.1.4",
                Some("leaf"),
                &[
                    ("servers", "nats://leaf:4222"),
                    ("subject-allow", "telemetry.>"),
                ],
            ),
        ];

        let merged = merge(&entries).unwrap();
        assert_eq!(
            merged.iter().map(|(b, _)| b.as_str()).collect::<Vec<_>>(),
            vec!["hub", "leaf"]
        );
        let hub = NatsConfig::from_map(&merged[0].1).unwrap();
        let leaf = NatsConfig::from_map(&merged[1].1).unwrap();
        assert_ne!(hub.connection_key(), leaf.connection_key());
    }

    /// The receive-only trap: a component that exports the handler and imports
    /// nothing does not match an entry naming an imported interface, so the
    /// connection settings written there are dropped before the plugin ever
    /// sees them. Failing with a bare "requires `servers`" would send the
    /// author looking at config they can see is present in the manifest.
    #[tokio::test]
    async fn connection_config_on_an_unmatched_entry_says_so() {
        let plugin = WasmcloudNats::new();
        let mut opened = false;
        let merged =
            Config::from_iter([("core-subscriptions".to_string(), "orders.new".to_string())]);

        let err = plugin
            .open_bindings("wl", vec![(UNNAMED_BINDING, merged)], &mut opened)
            .await
            .expect_err("no servers reached the plugin");
        let msg = err.to_string();

        assert!(
            msg.contains("`core-subscriptions`"),
            "the keys that did arrive are named: {msg}"
        );
        assert!(
            msg.contains("exports a handler"),
            "and the message points at the entry the settings belong on: {msg}"
        );
        assert!(!opened, "nothing was opened");
    }

    /// The host's declaration reaches the plugin: a binding that names no
    /// servers of its own gets the host's address and reaches a real connect
    /// attempt rather than the missing-`servers` refusal.
    ///
    /// Resolution is the generic layer's now, so the test drives it the way
    /// `bind_plugins` does and hands the plugin what comes out.
    #[tokio::test]
    async fn the_host_declaration_reaches_open_bindings() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_default_bundle("servers", [("servers", "nats://host:4222")])
            .with_base(Config::from_iter([(
                "subject-allow".to_string(),
                "orders.>".to_string(),
            )]));
        let plugin = WasmcloudNats::new();

        let merged = declared
            .resolve(
                UNNAMED_BINDING,
                &Config::from_iter([("subject-allow".to_string(), "orders.received".to_string())]),
                &super::super::binding_schema(),
                &|key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload),
            )
            .expect("the workload sets only a grant it may narrow into");

        let mut opened = false;
        let err = plugin
            .open_bindings("wl", vec![(UNNAMED_BINDING, merged)], &mut opened)
            .await
            .expect_err("nothing is listening on nats://host:4222");
        let msg = err.to_string();

        assert!(
            !msg.contains("has no `servers`"),
            "the host default satisfied the binding: {msg}"
        );
    }

    /// A workload may take less of a grant than the operator declared, and is
    /// refused for taking more. The predicate is this plugin's; the layer only
    /// asks it.
    #[test]
    fn a_workload_may_narrow_a_grant_but_not_widen_one() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(Config::from_iter([(
                "servers".to_string(),
                "nats://host:4222".to_string(),
            )]))
            .with_binding(
                "orders",
                Config::from_iter([
                    ("subject-allow".to_string(), "orders.>".to_string()),
                    ("stream-allow".to_string(), "ORDERS,PROCESSED".to_string()),
                ]),
            );
        let plugin = WasmcloudNats::new();
        let schema = super::super::binding_schema();
        let narrows = |key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload);

        let resolved = declared
            .resolve(
                "orders",
                &Config::from_iter([
                    ("subject-allow".to_string(), "orders.received".to_string()),
                    ("stream-allow".to_string(), "ORDERS".to_string()),
                ]),
                &schema,
                &narrows,
            )
            .expect("asking for less than the ceiling is the point of a ceiling");
        assert_eq!(
            resolved["subject-allow"], "orders.received",
            "the workload runs with what it asked for, not a computed intersection"
        );
        assert_eq!(resolved["stream-allow"], "ORDERS");

        let err = declared
            .resolve(
                "orders",
                &Config::from_iter([(
                    "subject-allow".to_string(),
                    "orders.received,billing.>".to_string(),
                )]),
                &schema,
                &narrows,
            )
            .expect_err("a workload may never widen a grant")
            .to_string();
        assert!(err.contains("`billing.>` is outside it"), "{err}");
    }

    /// Replication is the operator's: a manifest cannot pick it, even to match.
    #[test]
    fn bucket_replicas_belong_to_the_operator() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(Config::from_iter([
                ("servers".to_string(), "nats://host:4222".to_string()),
                ("bucket-replicas".to_string(), "3".to_string()),
            ]));
        let plugin = WasmcloudNats::new();
        let schema = super::super::binding_schema();
        let narrows = |key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload);

        let resolved = declared
            .resolve("", &Config::new(), &schema, &narrows)
            .expect("the operator's own declaration resolves");
        assert_eq!(resolved["bucket-replicas"], "3");

        let err = declared
            .resolve(
                "",
                &Config::from_iter([("bucket-replicas".to_string(), "1".to_string())]),
                &schema,
                &narrows,
            )
            .expect_err("a manifest may not set the replica count")
            .to_string();
        assert!(err.contains("`bucket-replicas`"), "{err}");
    }

    #[test]
    fn explicit_file_storage_fits_the_hosts_default_under_deny() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(Config::from_iter([
                ("servers".to_string(), "nats://host:4222".to_string()),
                ("bucket-allow".to_string(), "cache".to_string()),
                ("bucket-create-allow".to_string(), "cache".to_string()),
                ("bucket-max-bytes".to_string(), "1048576".to_string()),
            ]));
        let plugin = WasmcloudNats::new();
        let schema = super::super::binding_schema();
        let narrows = |key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload);

        for spelling in ["bucket-storage-allow", "BUCKET_STORAGE_ALLOW"] {
            let manifest =
                |value: &str| Config::from_iter([(spelling.to_string(), value.to_string())]);
            let resolved = declared
                .resolve("", &manifest("file"), &schema, &narrows)
                .expect("explicit file storage fits the host's file-only default");
            assert_eq!(
                NatsConfig::from_map(&resolved)
                    .unwrap()
                    .policy
                    .bucket_storage_allow,
                [super::super::config::BucketStorage::File]
            );
            assert!(
                declared
                    .resolve("", &manifest("memory"), &schema, &narrows)
                    .is_err()
            );
        }
    }

    #[test]
    fn blank_host_storage_keeps_the_file_default_narrowable() {
        let plugin = WasmcloudNats::new();
        let schema = super::super::binding_schema();
        let narrows = |key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload);

        for value in ["", "   "] {
            let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
                .with_workload_config(WorkloadConfigPolicy::Deny)
                .with_base(Config::from_iter([
                    ("servers".to_string(), "nats://host:4222".to_string()),
                    ("bucket-storage-allow".to_string(), value.to_string()),
                ]));
            for storage in [None, Some("file")] {
                let manifest = storage.map_or_else(Config::new, |storage| {
                    Config::from_iter([("bucket-storage-allow".to_string(), storage.to_string())])
                });
                let resolved = declared
                    .resolve("", &manifest, &schema, &narrows)
                    .expect("file matches the host's effective storage default");
                assert_eq!(
                    NatsConfig::from_map(&resolved)
                        .unwrap()
                        .policy
                        .bucket_storage_allow,
                    [super::super::config::BucketStorage::File]
                );
            }
            assert!(
                declared
                    .resolve(
                        "",
                        &Config::from_iter([(
                            "bucket-storage-allow".to_string(),
                            "memory".to_string()
                        )]),
                        &schema,
                        &narrows
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn a_storage_bundle_sets_the_effective_host_ceiling() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_default_bundle(
                "servers",
                [
                    ("servers", "nats://host:4222"),
                    ("bucket-storage-allow", "memory"),
                ],
            );
        let plugin = WasmcloudNats::new();
        let schema = super::super::binding_schema();
        let narrows = |key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload);

        for storage in [None, Some("memory")] {
            let manifest = storage.map_or_else(Config::new, |storage| {
                Config::from_iter([("bucket-storage-allow".to_string(), storage.to_string())])
            });
            let resolved = declared.resolve("", &manifest, &schema, &narrows).unwrap();
            assert_eq!(
                NatsConfig::from_map(&resolved)
                    .unwrap()
                    .policy
                    .bucket_storage_allow,
                [super::super::config::BucketStorage::Memory]
            );
        }
        assert!(
            declared
                .resolve(
                    "",
                    &Config::from_iter([("bucket-storage-allow".to_string(), "file".to_string())]),
                    &schema,
                    &narrows
                )
                .is_err()
        );
    }

    /// A blank storage list reads as unset, which is `file`, so accepting it
    /// would hand a memory-only grant file storage.
    #[test]
    fn a_blank_storage_list_cannot_widen_the_operators() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(Config::from_iter([
                ("servers".to_string(), "nats://host:4222".to_string()),
                ("bucket-storage-allow".to_string(), "memory".to_string()),
            ]));
        let plugin = WasmcloudNats::new();
        let schema = super::super::binding_schema();
        let narrows = |key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload);
        let manifest = |value: &str| {
            Config::from_iter([("bucket-storage-allow".to_string(), value.to_string())])
        };

        for value in ["", " , ", "file"] {
            let err = declared
                .resolve("", &manifest(value), &schema, &narrows)
                .expect_err("a workload cannot widen a memory-only grant to file")
                .to_string();
            assert!(err.contains("`bucket-storage-allow"), "{err}");
        }

        let resolved = declared
            .resolve("", &Config::new(), &schema, &narrows)
            .expect("the operator's own grant resolves");
        let config = NatsConfig::from_map(&resolved).unwrap();
        assert_eq!(
            config.policy.bucket_storage_allow,
            [super::super::config::BucketStorage::Memory]
        );
    }

    /// The operator's `*` is remembered per binding, so narrowing it to names
    /// at bind still requires the account budget. A secret-supplied grant may
    /// be `*`, so it counts too.
    #[test]
    fn operator_account_budget_requirements_are_recorded_per_binding() {
        let layer = |create: &str| {
            Config::from_iter([
                ("servers".to_string(), "nats://host:4222".to_string()),
                ("bucket-allow".to_string(), "*".to_string()),
                ("bucket-create-allow".to_string(), create.to_string()),
                ("bucket-max-bytes".to_string(), "1048576".to_string()),
            ])
        };
        let secret = crate::plugin::PluginSecretRef {
            source: "grants".into(),
            plugin: "vault".into(),
            key: "create".into(),
            grant: crate::plugin::WorkloadGrant::All,
        };
        let plugin = WasmcloudNats::new();
        plugin
            .validate_bindings(
                &PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
                    .with_base(layer("*"))
                    .with_binding("named", layer("cache"))
                    .with_binding("wild", layer("cache,*"))
                    .with_binding("secret", Config::new())
                    .with_binding_secrets(
                        "secret",
                        std::collections::HashMap::from([(
                            "bucket-create-allow".to_string(),
                            secret,
                        )]),
                    ),
            )
            .unwrap();
        assert!(plugin.operator_requires_account_budget(UNNAMED_BINDING));
        assert!(plugin.operator_requires_account_budget("wild"));
        assert!(plugin.operator_requires_account_budget("secret"));
        assert!(!plugin.operator_requires_account_budget("named"));
        // An undeclared label is served the base, and so its `*`.
        assert!(plugin.operator_requires_account_budget("undeclared"));

        // A later, partial validation only adds.
        plugin
            .validate_bindings(
                &PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
                    .with_binding("named", layer("cache")),
            )
            .unwrap();
        assert!(plugin.operator_requires_account_budget("wild"));

        // Without a base `*`, only bindings that grant it are covered.
        let names = WasmcloudNats::new();
        names
            .validate_bindings(
                &PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
                    .with_base(layer("cache"))
                    .with_binding("wild", layer("*")),
            )
            .unwrap();
        assert!(names.operator_requires_account_budget("wild"));
        assert!(!names.operator_requires_account_budget(UNNAMED_BINDING));
        assert!(!names.operator_requires_account_budget("undeclared"));

        // An entry-level secret grant reaches the base and every binding.
        let entry_secret = WasmcloudNats::new();
        let mut base = layer("cache");
        base.remove("bucket-create-allow");
        entry_secret
            .validate_bindings(
                &PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
                    .with_base(base)
                    .with_base_secrets(std::collections::HashMap::from([(
                        "bucket-create-allow".to_string(),
                        crate::plugin::PluginSecretRef {
                            source: "grants".into(),
                            plugin: "vault".into(),
                            key: "create".into(),
                            grant: crate::plugin::WorkloadGrant::All,
                        },
                    )]))
                    .with_binding("inherits", Config::new()),
            )
            .unwrap();
        assert!(entry_secret.operator_requires_account_budget(UNNAMED_BINDING));
        assert!(entry_secret.operator_requires_account_budget("inherits"));
        assert!(entry_secret.operator_requires_account_budget("undeclared"));
    }

    #[test]
    fn bucket_creation_narrowing_preserves_account_budget_requirements() -> anyhow::Result<()> {
        for (operator, workload, allowed, requires_budget) in [
            ("*", None, true, true),
            ("*", Some("cache"), true, true),
            ("*", Some(""), true, false),
            ("cache", None, true, false),
            ("cache", Some("cache"), true, false),
            ("cache", Some("*"), false, false),
        ] {
            let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
                .with_workload_config(WorkloadConfigPolicy::Deny)
                .with_base(binding(&[
                    ("servers", "nats://host:4222"),
                    ("bucket-allow", "*"),
                    ("bucket-create-allow", operator),
                    ("bucket-max-bytes", "1048576"),
                ]));
            let plugin = WasmcloudNats::new();
            plugin.validate_bindings(&declared)?;
            let manifest = workload
                .map(|value| binding(&[("bucket-create-allow", value)]))
                .unwrap_or_default();
            let resolved = declared.resolve(
                UNNAMED_BINDING,
                &manifest,
                &super::super::binding_schema(),
                &|key, host, workload| plugin.narrows(key, host, workload),
            );
            assert_eq!(resolved.is_ok(), allowed, "{operator} -> {workload:?}");
            if !allowed {
                continue;
            }
            let config = NatsConfig::from_map(&resolved?)?;
            assert_eq!(
                plugin.requires_account_budget(UNNAMED_BINDING, &config.policy),
                requires_budget,
                "{operator} -> {workload:?}"
            );
            assert_eq!(config.policy.bucket_max_bytes, Some(1048576));
            assert_eq!(
                config.policy.bucket_storage_allow,
                [super::super::config::BucketStorage::File]
            );
        }
        Ok(())
    }

    /// A grant the operator never declared cannot be narrowed into: an
    /// ungranted allowlist resolves to empty, not to whatever the manifest
    /// wrote.
    #[test]
    fn a_ceiling_nobody_declared_grants_nothing() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_binding("orders", Config::new());
        let plugin = WasmcloudNats::new();

        let err = declared
            .resolve(
                "orders",
                &Config::from_iter([("subject-allow".to_string(), "orders.>".to_string())]),
                &super::super::binding_schema(),
                &|key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload),
            )
            .expect_err("nothing contains a grant that was never declared")
            .to_string();
        assert!(err.contains("declares no ceiling"), "{err}");
    }

    /// A refusal from the host's declaration fails the bind, and names the
    /// binding it came from.
    #[test]
    fn a_refused_workload_key_fails_the_bind() {
        let declared = PluginBindingSet::new(super::super::PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(Config::from_iter([(
                "servers".to_string(),
                "nats://host:4222".to_string(),
            )]))
            .with_binding("orders", Config::new());
        let plugin = WasmcloudNats::new();

        let err = declared
            .resolve(
                "orders",
                &Config::from_iter([("servers".to_string(), "nats://elsewhere:4222".to_string())]),
                &super::super::binding_schema(),
                &|key: &str, host: &str, workload: &str| plugin.narrows(key, host, workload),
            )
            .expect_err("a manifest may not point itself at another cluster")
            .to_string();
        assert!(err.contains("`servers`"), "names the refused key: {err}");
    }
}
