//! Per-workload NATS configuration, parsed from a bound interface's config map.
//!
//! The host merges `config` -> `configFrom` -> `secretFrom` (later wins) before
//! a plugin sees this map, so credentials arrive here already resolved and are
//! never read from a manifest by this module.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, bail};
use zeroize::Zeroizing;

use crate::nats_credentials::{AuthHook, Credentials, Secret};
use crate::wit::{Config, ConfigStr, ConfigValue};

/// Default per-consumer in-flight limit.
const DEFAULT_MAX_IN_FLIGHT: usize = 64;
/// Default subscription channel capacity.
const DEFAULT_SUBSCRIPTION_CAPACITY: usize = 1024;
/// Default byte ceiling on a core subscription's host-side backlog.
///
/// `subscription-capacity` counts messages, so it bounds memory only if
/// payloads are small. This is the companion bound in bytes, and binds only
/// when large payloads make the message count a poor proxy.
///
/// Per subscription. The host's own budget bounds the *sum* separately and
/// dynamically — see [`super::subscriber::HostBacklogBudget`] — so this is
/// never narrowed behind an operator's back.
pub const DEFAULT_SUBSCRIPTION_CAPACITY_BYTES: usize = 32 * 1024 * 1024;

/// Default ceiling on how many times a JetStream delivery is retried.
///
/// Unset, the server retries forever, so a handler that traps deterministically
/// — the same input, the same trap — never makes progress and never stops. This
/// is what turns that livelock into a bounded ladder ending in a term, so a
/// poison message reaches a dead-letter state instead of being retried until
/// the stream ages it out. `0` restores the server's own default (unlimited).
const DEFAULT_MAX_DELIVER: usize = 32;

/// The smallest `max_ack_pending` the byte derivation may produce on its own.
///
/// Below this a consumer is not being paced, it is being serialised: at 1 the
/// server will not send a second message until the first settles, so every
/// per-message cost — instantiation included — is on the critical path and
/// throughput collapses silently. 16 is the value the campaign measured clean
/// at the payload that motivated the byte bound in the first place
/// (`mif=8 -> ack_pending 16 -> ~14MiB in flight`).
const MIN_DERIVED_MAX_ACK_PENDING: usize = 16;

/// How a workload authenticates to NATS.
///
/// Seeds are held in `Zeroizing` so they are wiped when the config is dropped.
/// The signing callback built from them stays host-side; the seed never
/// crosses the sandbox boundary. A secret given as a file is reread on every
/// connect, so a rotated one is presented on the next reconnect.
///
/// `jwt_as_token` repeats the user JWT as `auth_token`, for an auth callout
/// behind a server without trusted operators, which never sees the `jwt`.
pub enum NatsAuth {
    Anonymous,
    CredsFile {
        path: PathBuf,
        jwt_as_token: bool,
    },
    JwtNkey {
        jwt: String,
        seed: Secret,
        jwt_as_token: bool,
    },
    NkeySeed(Secret),
    UserPassword {
        username: String,
        password: Secret,
    },
    Token(Secret),
}

impl NatsAuth {
    /// Short label for logs. Never includes credential material.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Anonymous => "anonymous",
            Self::CredsFile { .. } => "creds-file",
            Self::JwtNkey {
                seed: Secret::Value(_),
                ..
            } => "jwt+nkey",
            Self::JwtNkey {
                seed: Secret::File(_),
                ..
            } => "jwt+nkey-file",
            Self::NkeySeed(Secret::Value(_)) => "nkey",
            Self::NkeySeed(Secret::File(_)) => "nkey-file",
            Self::UserPassword {
                password: Secret::Value(_),
                ..
            } => "user-password",
            Self::UserPassword {
                password: Secret::File(_),
                ..
            } => "user-password-file",
            Self::Token(Secret::Value(_)) => "token",
            Self::Token(Secret::File(_)) => "token-file",
        }
    }

    /// What a connection on this binding presents.
    pub fn credentials(&self) -> Credentials {
        match self {
            Self::Anonymous => Credentials::default(),
            Self::CredsFile { path, jwt_as_token } => Credentials {
                credentials: Some(path.clone()),
                hook: jwt_as_token.then(AuthHook::jwt_as_token),
                ..Default::default()
            },
            Self::JwtNkey {
                jwt,
                seed,
                jwt_as_token,
            } => Credentials {
                jwt: Some(jwt.clone()),
                nkey: Some(seed.clone()),
                hook: jwt_as_token.then(AuthHook::jwt_as_token),
                ..Default::default()
            },
            Self::NkeySeed(seed) => Credentials {
                nkey: Some(seed.clone()),
                ..Default::default()
            },
            Self::UserPassword { username, password } => Credentials {
                user: Some(username.clone()),
                password: Some(password.clone()),
                ..Default::default()
            },
            Self::Token(token) => Credentials {
                token: Some(token.clone()),
                ..Default::default()
            },
        }
    }
}

impl std::fmt::Debug for NatsAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NatsAuth({})", self.kind())
    }
}

/// TLS material for the connection.
#[derive(Debug, Default, Clone)]
pub struct TlsConfig {
    pub ca: Option<PathBuf>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub first: bool,
}

/// What a workload is permitted to reach. Empty means deny-all.
#[derive(Debug, Default, Clone)]
pub struct PolicySpec {
    pub subject_allow: Vec<String>,
    pub stream_allow: Vec<String>,
    pub stream_delete_allow: Vec<String>,
    pub bucket_allow: Vec<String>,
    pub bucket_create_allow: Vec<String>,
    pub bucket_delete_allow: Vec<String>,
    /// Largest bucket a workload may create, in bytes. `None` is unlimited,
    /// which a binding that may create buckets must say as `unlimited`.
    pub bucket_max_bytes: Option<u64>,
    /// Replicas for a bucket a workload creates. `None` is the server's
    /// default, a single replica.
    pub bucket_replicas: Option<usize>,
    /// Storage types a workload may create a bucket with.
    pub bucket_storage_allow: Vec<BucketStorage>,
}

/// `bucket-create-allow` value that grants any bucket name.
pub const ANY_BUCKET: &str = "*";

impl PolicySpec {
    /// Whether creation is granted for any bucket name, so only the JetStream
    /// account's limits bound how many buckets there can be.
    #[must_use]
    pub fn creates_any_bucket(&self) -> bool {
        self.bucket_create_allow
            .iter()
            .any(|name| name == ANY_BUCKET)
    }

    /// Checks that the JetStream account bounds what `*` creation can use: a
    /// positive stream limit, and a storage limit for each allowed storage
    /// type. Uses the replica tier's limits when the account has tiers. `Err`
    /// names the limits that are unlimited.
    pub fn check_account_budget(
        &self,
        account: &async_nats::jetstream::account::Account,
    ) -> Result<(), String> {
        let tier = format!("R{}", self.bucket_replicas.unwrap_or(1));
        let limits = account
            .tiers
            .get(&tier)
            .map_or(&account.limits, |t| &t.limits);
        let bounded = |limit: Option<i64>| limit.is_some_and(|n| n > 0);
        let mut unlimited = Vec::new();
        if !bounded(limits.max_streams) {
            unlimited.push("max streams");
        }
        if self.bucket_storage_allow.contains(&BucketStorage::File) && !bounded(limits.max_storage)
        {
            unlimited.push("max file storage");
        }
        if self.bucket_storage_allow.contains(&BucketStorage::Memory) && !bounded(limits.max_memory)
        {
            unlimited.push("max memory storage");
        }
        if unlimited.is_empty() {
            return Ok(());
        }
        Err(format!(
            "the operator's `bucket-create-allow: *` lets workloads create any number of \
             buckets, even when one narrows it to names, so the JetStream account must bound \
             them, but it has no {} limit; set them on the account, or have the operator list \
             bucket names instead of `*`",
            unlimited.join(", ")
        ))
    }
}

/// JetStream's cap on replicas per stream.
pub const MAX_BUCKET_REPLICAS: usize = 5;

/// Where a workload-created bucket may keep its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BucketStorage {
    File,
    Memory,
}

impl BucketStorage {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "file" => Some(Self::File),
            "memory" => Some(Self::Memory),
            _ => None,
        }
    }

    /// The spelling `bucket-storage-allow` takes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Memory => "memory",
        }
    }
}

/// Backpressure and concurrency bounds, all per-workload.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_in_flight: usize,
    pub subscription_capacity: usize,
    pub subscription_capacity_bytes: usize,
    /// What the JetStream push consumer asks the server for, or `None` to
    /// derive it. See [`Limits::effective_max_ack_pending`].
    pub max_ack_pending: Option<usize>,
    /// Ceiling on JetStream redeliveries, or `None` for
    /// [`DEFAULT_MAX_DELIVER`]. See [`Limits::effective_max_deliver`].
    pub max_deliver: Option<usize>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            subscription_capacity: DEFAULT_SUBSCRIPTION_CAPACITY,
            subscription_capacity_bytes: DEFAULT_SUBSCRIPTION_CAPACITY_BYTES,
            max_ack_pending: None,
            max_deliver: None,
        }
    }
}

impl Limits {
    /// How many deliveries a JetStream push consumer may leave unacked, as the
    /// server's `max_ack_pending`.
    ///
    /// The only backpressure in the stack the server enforces: past this many
    /// outstanding deliveries it stops sending until some settle.
    ///
    /// Unset, it is `max-in-flight` doubled (capped at
    /// `subscription-capacity`) and then **bounded in bytes**: a message count
    /// cannot bound memory, and `128 x 896KiB` is 112MiB of unsettled
    /// deliveries on a host that may only have 256MiB.
    ///
    /// `per_message_bytes` is the denominator, and choosing it badly is worse
    /// than not bounding at all. The server's `max_payload` is a *limit*, not
    /// a prediction: a rig raising it to 64MiB for one XL workload made
    /// `32MiB / 64MiB` floor to zero, and every JetStream consumer on that
    /// host silently serialised at `max_ack_pending = 1`. So the caller passes
    /// the stream's own `max_msg_size` where the stream sets one — that *is* a
    /// statement about this stream's messages — and the derivation never
    /// returns less than [`MIN_DERIVED_MAX_ACK_PENDING`]. Below that a
    /// consumer stops being paced and starts being serialised, which is a
    /// throughput cliff an operator did not ask for and cannot see.
    ///
    /// [`Limits::ack_pending_advisory`] reports the case where the floor is
    /// what decided, since a bound the host quietly declined to apply is
    /// exactly the kind of thing that has to be said out loud.
    ///
    /// `0` hands the decision back to the server, whose default is far above
    /// either.
    pub fn effective_max_ack_pending(&self, per_message_bytes: u64) -> i64 {
        if let Some(explicit) = self.max_ack_pending {
            return i64::try_from(explicit).unwrap_or(i64::MAX);
        }
        let by_count = self
            .max_in_flight
            .saturating_mul(2)
            .min(self.subscription_capacity);
        let derived = by_count
            .min(self.max_ack_pending_by_bytes(per_message_bytes))
            .max(MIN_DERIVED_MAX_ACK_PENDING.min(by_count));
        i64::try_from(derived).unwrap_or(i64::MAX)
    }

    /// Says when the byte derivation was overruled by
    /// [`MIN_DERIVED_MAX_ACK_PENDING`], so the bind can name it.
    ///
    /// `None` when the byte budget genuinely covers the floor, or when the
    /// operator set `max-ack-pending` themselves.
    pub fn ack_pending_advisory(&self, per_message_bytes: u64) -> Option<String> {
        if self.max_ack_pending.is_some() {
            return None;
        }
        let by_bytes = self.max_ack_pending_by_bytes(per_message_bytes);
        let by_count = self
            .max_in_flight
            .saturating_mul(2)
            .min(self.subscription_capacity);
        if by_bytes >= MIN_DERIVED_MAX_ACK_PENDING.min(by_count) {
            return None;
        }
        let applied = self.effective_max_ack_pending(per_message_bytes);
        Some(format!(
            "`subscription-capacity-bytes` of {} against a {}-byte per-message size derives \
             max-ack-pending {by_bytes}, which would serialise delivery; using {applied} \
             instead. Worst-case unsettled bytes are therefore up to {}. Set `max-ack-pending` \
             explicitly, raise `subscription-capacity-bytes`, or set the stream's \
             `max_msg_size` if its messages are smaller than the server's `max_payload`.",
            self.subscription_capacity_bytes,
            per_message_bytes,
            (applied as u64).saturating_mul(per_message_bytes),
        ))
    }

    /// The unsettled-delivery count at which the worst case still fits
    /// `subscription-capacity-bytes`.
    fn max_ack_pending_by_bytes(&self, per_message_bytes: u64) -> usize {
        let per_message = per_message_bytes.max(1);
        usize::try_from(self.subscription_capacity_bytes as u64 / per_message).unwrap_or(usize::MAX)
    }

    /// How many times a JetStream delivery may be retried before the server
    /// stops offering it.
    ///
    /// `-1` is the server's unlimited, which is what an unset `max_deliver`
    /// meant before this: a deterministically trapping handler retried until
    /// the stream aged the message out.
    pub fn effective_max_deliver(&self) -> i64 {
        match self.max_deliver.unwrap_or(DEFAULT_MAX_DELIVER) {
            0 => -1,
            n => i64::try_from(n).unwrap_or(i64::MAX),
        }
    }
}

/// Who acknowledges a JetStream delivery.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AckMode {
    /// Host acks on `ok`, naks on `error` or trap.
    #[default]
    Auto,
    /// Host acks nothing; the guest drives the handle.
    Manual,
}

/// A workload's complete NATS configuration.
///
/// `A` is how it authenticates: [`NatsAuth`] once every value is known, and
/// `Option<NatsAuth>` while a key a plugin secret supplies may decide it.
pub struct NatsConfig<A = NatsAuth> {
    pub secret_keys: BTreeSet<String>,
    pub servers: Vec<String>,
    pub name: Option<String>,
    pub jetstream_domain: Option<String>,
    pub inbox_prefix: Option<String>,
    pub auth: A,
    pub tls: TlsConfig,
    pub policy: PolicySpec,
    pub limits: Limits,
    pub ack_mode: AckMode,
    pub request_timeout: Option<Duration>,
}

/// A config map, and the keys of it a plugin secret supplies at bind.
///
/// A pending key counts as set for every rule its presence decides. Its value
/// is not read, so each rule on a value is checked at bind, once it has one.
struct Layer<'a> {
    cfg: &'a Config,
    pending: &'a BTreeSet<String>,
}

impl Layer<'_> {
    /// Reads a key through the plugin's key table, in whichever spelling — or
    /// alias — a manifest used.
    ///
    /// Going through [`super::keys`] rather than reading the map directly is
    /// what keeps this reader and [`super::binding_schema`] from drifting: a key
    /// asked for here that the table does not name trips a debug assertion, and
    /// a key in the table nothing asks for is dead weight the table's own tests
    /// name.
    fn get(&self, key: &str) -> Option<ConfigStr<'_>> {
        super::keys::get(self.cfg, key)
    }

    /// Whether a plugin secret supplies `key`, in any spelling.
    fn is_pending(&self, key: &str) -> bool {
        super::keys::find(key).is_some_and(|row| row.spellings().any(|s| self.pending.contains(s)))
    }

    /// Whether `key` has a value, or will have one at bind.
    fn is_set(&self, key: &str) -> bool {
        self.get(key).is_some() || self.is_pending(key)
    }

    /// Refuses identity keys whose only values are blank, which [`Self::get`]
    /// reads as unset: a secret resolving empty must not change who a binding
    /// connects as.
    fn refuse_blank_identity(&self) -> anyhow::Result<()> {
        let mut blank: Vec<&str> = self
            .cfg
            .iter()
            .filter(|(_, value)| value.expose().is_some_and(|v| v.trim().is_empty()))
            .filter(|(key, _)| {
                super::keys::find(key).is_some_and(|row| {
                    row.identity != super::keys::Identity::None
                        && self.get(row.canonical).is_none()
                        && !self.is_pending(row.canonical)
                })
            })
            .map(|(key, _)| key.as_str())
            .collect();
        if blank.is_empty() {
            return Ok(());
        }
        blank.sort_unstable();
        bail!(
            "NATS identity keys have empty values: `{}`",
            blank.join("`, `")
        )
    }

    /// Splits a comma-separated list, dropping empties.
    fn list(&self, key: &str) -> Vec<String> {
        self.get(key)
            .map(|raw| {
                raw.expose()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn parse_usize(&self, key: &str, default: usize) -> anyhow::Result<usize> {
        match self.get(key) {
            Some(raw) => raw
                .expose()
                .parse()
                .with_context(|| format!("`{key}` must be a positive integer, got `{raw}`")),
            None => Ok(default),
        }
    }

    fn parse_bool(&self, key: &str) -> anyhow::Result<bool> {
        match self.get(key) {
            Some(raw) => raw
                .expose()
                .parse()
                .with_context(|| format!("`{key}` must be `true` or `false`, got `{raw}`")),
            None => Ok(false),
        }
    }

    /// A secret given inline as `key` or as a file named by `file_key`, but
    /// not both. `None` when neither has a value yet.
    fn secret(&self, key: &str, file_key: &str) -> anyhow::Result<Option<Secret>> {
        if self.is_set(key) && self.is_set(file_key) {
            bail!("`{key}` and `{file_key}` were both supplied; set one");
        }
        Ok(match (self.get(key), self.get(file_key)) {
            (Some(value), _) => Some(Secret::Value(Zeroizing::new(value.expose().to_string()))),
            (None, Some(path)) => Some(Secret::File(PathBuf::from(path.expose()))),
            (None, None) => None,
        })
    }
}

/// Selects exactly one auth mechanism, or fails.
///
/// Silently preferring one when several are set hides a misconfiguration until
/// the connection is refused, so a conflict is an error at bind time. `None`
/// when a pending key is part of the mechanism selected.
fn parse_layer_auth(r: &Layer<'_>) -> anyhow::Result<Option<NatsAuth>> {
    // One `get` per setting: aliases are resolved by the key table, so
    // `creds-file` and `creds` are the same lookup rather than two.
    let creds = r.get("creds");
    let jwt = r.get("jwt");
    let seed = r.secret("nkey-seed", "nkey-seed-file")?;
    let username = r.get("username");
    let password = r.secret("password", "password-file")?;
    let token = r.secret("token", "token-file")?;
    let jwt_as_token = r.parse_bool("jwt-as-token")?;
    let jwt_as_token_pending = r.is_pending("jwt-as-token");

    let has_creds = r.is_set("creds");
    let has_jwt = r.is_set("jwt");
    let has_seed = r.is_set("nkey-seed") || r.is_set("nkey-seed-file");
    let has_username = r.is_set("username");
    let has_password = r.is_set("password") || r.is_set("password-file");
    let has_token = r.is_set("token") || r.is_set("token-file");

    let mut selected: Vec<&str> = Vec::new();
    if has_creds {
        selected.push("creds");
    }
    if has_jwt || has_seed {
        selected.push("jwt/nkey-seed");
    }
    if has_username || has_password {
        selected.push("username/password");
    }
    if has_token {
        selected.push("token");
    }

    if selected.len() > 1 {
        bail!(
            "conflicting NATS credentials: {} were all supplied; set exactly one",
            selected.join(", ")
        );
    }

    if has_creds {
        return Ok(match (creds, jwt_as_token_pending) {
            (Some(path), false) => Some(NatsAuth::CredsFile {
                path: PathBuf::from(path.expose()),
                jwt_as_token,
            }),
            _ => None,
        });
    }
    if jwt_as_token && !has_jwt {
        bail!("`jwt-as-token` requires `creds` or `jwt`");
    }
    match (has_jwt, has_seed) {
        (true, true) => {
            return Ok(match (jwt, seed, jwt_as_token_pending) {
                (Some(jwt), Some(seed), false) => Some(NatsAuth::JwtNkey {
                    jwt: jwt.expose().to_string(),
                    seed,
                    jwt_as_token,
                }),
                _ => None,
            });
        }
        (true, false) => bail!("`jwt` requires `nkey-seed` or `nkey-seed-file`"),
        (false, true) => return Ok(seed.map(NatsAuth::NkeySeed)),
        (false, false) => {}
    }
    match (has_username, has_password) {
        (true, true) => {
            return Ok(username
                .zip(password)
                .map(|(username, password)| NatsAuth::UserPassword {
                    username: username.expose().to_string(),
                    password,
                }));
        }
        (true, false) => bail!("`username` requires `password` or `password-file`"),
        (false, true) => bail!("`password` requires `username`"),
        (false, false) => {}
    }
    if has_token {
        return Ok(token.map(NatsAuth::Token));
    }
    Ok(Some(NatsAuth::Anonymous))
}

/// Whether a binding names who it connects as.
#[cfg_attr(not(feature = "wasi-blobstore"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BindingIdentity {
    /// No NATS credentials and no TLS client certificate.
    Absent,
    /// NATS credentials, a TLS client certificate, or both.
    Explicit,
}

/// Classifies a binding's identity after all its secrets have resolved. A blank
/// identity key is an error rather than absent.
#[cfg_attr(not(feature = "wasi-blobstore"), allow(dead_code))]
pub(crate) fn binding_identity(cfg: &Config) -> anyhow::Result<BindingIdentity> {
    let layer = Layer {
        cfg,
        pending: &BTreeSet::new(),
    };
    layer.refuse_blank_identity()?;
    let auth = parse_layer_auth(&layer)?.context("NATS credentials have no value")?;
    Ok(
        if matches!(auth, NatsAuth::Anonymous)
            && !layer.is_set("tls-cert")
            && !layer.is_set("tls-key")
        {
            BindingIdentity::Absent
        } else {
            BindingIdentity::Explicit
        },
    )
}

/// Parses and validates a config layer, leaving its pending keys unread.
/// `auth` settles the credentials `parse_layer_auth` found, `None` when a pending
/// key decides them.
fn read<A>(
    r: &Layer<'_>,
    auth: impl FnOnce(Option<NatsAuth>) -> anyhow::Result<A>,
) -> anyhow::Result<NatsConfig<A>> {
    r.refuse_blank_identity()?;
    let servers = r.list("servers");
    if servers.is_empty() && !r.is_pending("servers") {
        bail!("wasmcloud:nats requires a `servers` config value");
    }
    for server in &servers {
        if server.contains('@') {
            bail!(
                "credentials embedded in `servers` are not applied by the NATS client and \
                 would connect unauthenticated; use `creds`, `jwt`/`nkey-seed`, \
                 `username`/`password`, `token`, or their `-file` keys instead"
            );
        }
        // Without async-nats's `websockets` feature these dial plain TCP and
        // skip the TLS upgrade, `require_tls` included.
        let scheme = server.split_once("://").map(|(scheme, _)| scheme);
        if scheme.is_some_and(|s| s.eq_ignore_ascii_case("ws") || s.eq_ignore_ascii_case("wss")) {
            bail!("`{server}`: WebSocket NATS servers are not supported");
        }
    }

    let ack_mode = match r.get("ack-mode") {
        None => AckMode::Auto,
        Some(raw) => match raw.expose() {
            "auto" => AckMode::Auto,
            "manual" => AckMode::Manual,
            _ => bail!("`ack-mode` must be `auto` or `manual`, got `{raw}`"),
        },
    };

    let request_timeout = match r.get("request-timeout-ms") {
        Some(raw) => Some(Duration::from_millis(raw.expose().parse().with_context(
            || format!("`request-timeout-ms` must be a positive integer, got `{raw}`"),
        )?)),
        None => None,
    };

    let bucket_create_allow = r.list("bucket-create-allow");
    // Names, or `*` on its own: the operator's explicit opt-in to any name,
    // bounded by the JetStream account's limits (checked at bind).
    if let Some(pattern) = bucket_create_allow
        .iter()
        .find(|name| *name != ANY_BUCKET && name.contains(['*', '>']))
    {
        bail!(
            "`bucket-create-allow` takes bucket names, or `*` on its own for any name, got \
             `{pattern}`"
        );
    }
    // Creating storage needs a declared size, so leaving it out never grants
    // unlimited storage.
    if !bucket_create_allow.is_empty() && !r.is_set("bucket-max-bytes") {
        bail!(
            "`bucket-create-allow` needs `bucket-max-bytes`: the largest bucket a workload may \
             create, in bytes, or `unlimited` to leave it to the JetStream account limits"
        );
    }
    let bucket_max_bytes = match r.get("bucket-max-bytes") {
        Some(raw) if raw.expose() == "unlimited" => None,
        Some(raw) => Some(
            raw.expose()
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0 && *n <= i64::MAX as u64)
                .with_context(|| {
                    format!(
                        "`bucket-max-bytes` must be a positive integer or `unlimited`, got `{raw}`"
                    )
                })?,
        ),
        None => None,
    };

    // Memory buckets take server RAM, so they are opt-in.
    let bucket_storage_allow = match r.get("bucket-storage-allow") {
        None => vec![BucketStorage::File],
        Some(_) => r
            .list("bucket-storage-allow")
            .iter()
            .map(|raw| {
                BucketStorage::parse(raw).with_context(|| {
                    format!("`bucket-storage-allow` takes `file` and `memory`, got `{raw}`")
                })
            })
            .collect::<anyhow::Result<_>>()?,
    };

    let bucket_replicas = match r.get("bucket-replicas") {
        Some(raw) => Some(
            raw.expose()
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=MAX_BUCKET_REPLICAS).contains(n))
                .with_context(|| {
                    format!(
                        "`bucket-replicas` must be an integer from 1 to {MAX_BUCKET_REPLICAS}, \
                         got `{raw}`"
                    )
                })?,
        ),
        None => None,
    };

    let limits = Limits {
        max_in_flight: r.parse_usize("max-in-flight", DEFAULT_MAX_IN_FLIGHT)?,
        subscription_capacity: r
            .parse_usize("subscription-capacity", DEFAULT_SUBSCRIPTION_CAPACITY)?,
        subscription_capacity_bytes: r.parse_usize(
            "subscription-capacity-bytes",
            DEFAULT_SUBSCRIPTION_CAPACITY_BYTES,
        )?,
        // Zero is meaningful here -- it is how an operator says "server
        // default" -- so unlike the other two it is not rejected.
        max_ack_pending: match r.get("max-ack-pending") {
            Some(raw) => Some(raw.expose().parse().with_context(|| {
                format!("`max-ack-pending` must be a non-negative integer, got `{raw}`")
            })?),
            None => None,
        },
        // Zero is meaningful here too: it is how an operator asks for the
        // server's unlimited redelivery back.
        max_deliver: match r.get("max-deliver") {
            Some(raw) => Some(raw.expose().parse().with_context(|| {
                format!("`max-deliver` must be a non-negative integer, got `{raw}`")
            })?),
            None => None,
        },
    };
    if limits.max_in_flight == 0 {
        bail!("`max-in-flight` must be greater than zero");
    }
    if limits.subscription_capacity == 0 {
        bail!("`subscription-capacity` must be greater than zero");
    }
    if limits.subscription_capacity_bytes == 0 {
        bail!("`subscription-capacity-bytes` must be greater than zero");
    }
    // Each sizes a semaphore or a bounded channel, which panic above this.
    const MAX_PERMITS: usize = tokio::sync::Semaphore::MAX_PERMITS;
    for (key, value) in [
        ("max-in-flight", limits.max_in_flight),
        ("subscription-capacity", limits.subscription_capacity),
    ] {
        if value > MAX_PERMITS {
            let value = r
                .get(key)
                .map(|value| value.to_string())
                .unwrap_or_default();
            bail!("`{key}` must be at most {MAX_PERMITS}, got {value}");
        }
    }

    let tls = TlsConfig {
        ca: r.get("tls-ca").map(|v| PathBuf::from(v.expose())),
        cert: r.get("tls-cert").map(|v| PathBuf::from(v.expose())),
        key: r.get("tls-key").map(|v| PathBuf::from(v.expose())),
        first: r.parse_bool("tls-first")?,
    };
    if r.is_set("tls-cert") != r.is_set("tls-key") {
        bail!("`tls-cert` and `tls-key` must be set together");
    }

    Ok(NatsConfig {
        secret_keys: r
            .cfg
            .iter()
            .filter(|(_, value)| value.is_secret())
            .map(|(key, _)| super::keys::canonical(key))
            .collect(),
        servers,
        name: r.get("name").map(|v| v.expose().to_string()),
        jetstream_domain: r.get("jetstream-domain").map(|v| v.expose().to_string()),
        inbox_prefix: r.get("inbox-prefix").map(|v| v.expose().to_string()),
        auth: auth(parse_layer_auth(r)?)?,
        tls,
        policy: PolicySpec {
            subject_allow: r.list("subject-allow"),
            stream_allow: r.list("stream-allow"),
            stream_delete_allow: r.list("stream-delete-allow"),
            bucket_allow: r.list("bucket-allow"),
            bucket_create_allow,
            bucket_delete_allow: r.list("bucket-delete-allow"),
            bucket_max_bytes,
            bucket_replicas,
            bucket_storage_allow,
        },
        limits,
        ack_mode,
        request_timeout,
    })
}

impl<A> std::fmt::Debug for NatsConfig<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NatsConfig").finish_non_exhaustive()
    }
}

impl NatsConfig {
    /// Checks a binding's layer before bind, with the keys in `pending` still
    /// waiting on a plugin secret, and returns the servers known now.
    pub fn check_layer(cfg: &Config, pending: &BTreeSet<String>) -> anyhow::Result<Vec<String>> {
        Ok(read(&Layer { cfg, pending }, Ok)?.servers)
    }

    /// Parses and validates a workload's config map.
    pub fn from_map(cfg: &Config) -> anyhow::Result<Self> {
        let layer = Layer {
            cfg,
            pending: &BTreeSet::new(),
        };
        // With nothing pending, every mechanism `parse_layer_auth` selects has its
        // values.
        read(&layer, |auth| {
            auth.context("NATS credentials have no value")
        })
    }

    /// Stable key for connection sharing within one workload.
    ///
    /// Two bindings share a connection only when everything that governs a call
    /// on it matches — not just where it points, but the grant it is checked
    /// against and how deliveries are acknowledged. Named bindings made that
    /// load-bearing: `hub` and `leaf` may name the same server with different
    /// `subject-allow`, and sharing there would hand the second binding the
    /// first one's grant.
    ///
    /// Credentials are represented by a hash, never by value, so the key can be
    /// held in a map and logged without leaking material.
    pub fn connection_key(&self) -> ConnKey {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        match &self.auth {
            NatsAuth::Anonymous => 0u8.hash(&mut hasher),
            NatsAuth::CredsFile { path, jwt_as_token } => {
                1u8.hash(&mut hasher);
                path.hash(&mut hasher);
                jwt_as_token.hash(&mut hasher);
            }
            NatsAuth::JwtNkey {
                jwt,
                seed,
                jwt_as_token,
            } => {
                2u8.hash(&mut hasher);
                jwt.hash(&mut hasher);
                hash_secret(seed, &mut hasher);
                jwt_as_token.hash(&mut hasher);
            }
            NatsAuth::NkeySeed(seed) => {
                3u8.hash(&mut hasher);
                hash_secret(seed, &mut hasher);
            }
            NatsAuth::UserPassword { username, password } => {
                4u8.hash(&mut hasher);
                username.hash(&mut hasher);
                hash_secret(password, &mut hasher);
            }
            NatsAuth::Token(token) => {
                5u8.hash(&mut hasher);
                hash_secret(token, &mut hasher);
            }
        }
        self.tls.ca.hash(&mut hasher);
        self.tls.cert.hash(&mut hasher);
        self.tls.key.hash(&mut hasher);
        self.tls.first.hash(&mut hasher);

        // Everything a shared connection would carry into a call: the grant,
        // the ack ownership, the backpressure bounds, the request timeout.
        //
        // An allow-list is a set, not a sequence: two bindings naming the same
        // subjects in a different order describe the same grant, and refusing
        // that deploy would be a false alarm. Sorting a copy keeps ordering out
        // of the identity while leaving the config itself — which the policy
        // engine reads in declaration order — untouched.
        for allow in [
            &self.policy.subject_allow,
            &self.policy.stream_allow,
            &self.policy.stream_delete_allow,
            &self.policy.bucket_allow,
            &self.policy.bucket_create_allow,
            &self.policy.bucket_delete_allow,
        ] {
            let mut sorted = allow.clone();
            sorted.sort_unstable();
            sorted.hash(&mut hasher);
        }
        self.policy.bucket_max_bytes.hash(&mut hasher);
        self.policy.bucket_replicas.hash(&mut hasher);
        self.policy.bucket_storage_allow.hash(&mut hasher);
        self.ack_mode.hash(&mut hasher);
        self.limits.max_in_flight.hash(&mut hasher);
        self.limits.subscription_capacity.hash(&mut hasher);
        self.limits.subscription_capacity_bytes.hash(&mut hasher);
        self.limits.max_ack_pending.hash(&mut hasher);
        self.limits.max_deliver.hash(&mut hasher);
        self.request_timeout.hash(&mut hasher);

        ConnKey {
            servers_secret: self.secret_keys.contains("servers"),
            servers: self.servers.clone(),
            name: self.name.clone(),
            jetstream_domain: self.jetstream_domain.clone(),
            inbox_prefix: self.inbox_prefix.clone(),
            credential_fingerprint: hasher.finish(),
            grant_tls_key: None,
        }
    }
}

/// A file's path stands in for its contents, which change under rotation
/// without changing the binding.
fn hash_secret(secret: &Secret, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash as _;
    match secret {
        Secret::Value(value) => {
            0u8.hash(hasher);
            value.as_str().hash(hasher);
        }
        Secret::File(path) => {
            1u8.hash(hasher);
            path.hash(hasher);
        }
    }
}

/// Identity of a connection within a workload. Never shared across workloads.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ConnKey {
    pub servers_secret: bool,
    pub servers: Vec<String>,
    pub name: Option<String>,
    pub jetstream_domain: Option<String>,
    pub inbox_prefix: Option<String>,
    pub credential_fingerprint: u64,
    pub(crate) grant_tls_key: Option<std::sync::Arc<str>>,
}

impl ConnKey {
    /// Scope this key to the resolved plugin TLS grant, if any.
    #[must_use]
    pub(crate) fn with_grant_tls(mut self, grant_tls: Option<&crate::plugin::TlsTrust>) -> Self {
        self.grant_tls_key = grant_tls.map(|trust| std::sync::Arc::clone(trust.pool_key()));
        self
    }
}

impl std::fmt::Debug for ConnKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnKey").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(super) struct JetStreamSubscriptionConfig {
    /// The binding this subscription was declared on, and whose connection and
    /// grant it runs under. Empty for a plain, unlabeled binding.
    pub binding: String,
    pub stream: String,
    pub filter_subject: String,
    pub deliver_policy: String,
    pub queue_group: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct CoreSubscriptionConfig {
    pub binding: String,
    pub subject: String,
    pub queue_group: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct KvWatchConfig {
    pub binding: String,
    pub bucket: String,
    pub filter: String,
}

/// Refuses a queue group no NATS server would accept.
///
/// Nothing downstream can recover from an illegal group: the core client
/// rejects the subscribe outright, and JetStream fails the create-consumer call
/// on every attempt, which the delivery loop can only keep retrying while the
/// workload reports running and receives nothing. The deploy is the last moment
/// the author is still watching, so the group is checked here.
fn validate_queue_group(entry: &str, group: &str, jetstream: bool) -> anyhow::Result<()> {
    if group.is_empty() {
        anyhow::bail!(
            "subscription `{entry}` has an empty queue group; drop the trailing `:` to \
             subscribe without one"
        )
    }
    if group.chars().any(|c| c.is_ascii_whitespace()) {
        anyhow::bail!("subscription `{entry}` has a queue group containing whitespace")
    }
    // A JetStream group is carried into a durable name and into one token of
    // the push deliver subject, neither of which admits subject syntax or a
    // path separator.
    if jetstream
        && let Some(bad) = group
            .chars()
            .find(|c| matches!(c, '.' | '*' | '>' | '/' | '\\'))
    {
        anyhow::bail!(
            "jetstream subscription `{entry}` has a queue group containing `{bad}`; the group \
             names a durable consumer, so it cannot contain `.`, `*`, `>`, `/` or `\\`"
        )
    }
    Ok(())
}

/// Refuses a subject or filter NATS itself would reject.
///
/// Nothing else checks these, so an illegal subject reaches the server, the
/// subscribe fails, and the subscription parks under a workload that reports
/// running — the same failure the queue-group checks above exist to prevent.
fn validate_subject(entry: &str, subject: &str, what: &str) -> anyhow::Result<()> {
    if subject.chars().any(char::is_whitespace) {
        anyhow::bail!("{what} `{entry}` has a subject containing whitespace")
    }
    if subject.split('.').any(str::is_empty) {
        anyhow::bail!("{what} `{entry}` has a subject with an empty token")
    }
    Ok(())
}

/// Parses `STREAM:filter[:policy[:queue]]`, comma separated. An empty policy
/// slot is the default, so a queue group does not force it to be spelled out.
pub(super) fn parse_jetstream_subscriptions(
    binding: &str,
    raw: &str,
) -> anyhow::Result<Vec<JetStreamSubscriptionConfig>> {
    let subs: Vec<JetStreamSubscriptionConfig> = raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let parts: Vec<&str> = entry.splitn(4, ':').collect();
            let (Some(stream), Some(filter_subject)) = (parts.first(), parts.get(1)) else {
                anyhow::bail!(
                    "invalid jetstream subscription `{entry}`, expected STREAM:filter[:policy[:queue]]"
                )
            };
            if stream.is_empty() || filter_subject.is_empty() {
                anyhow::bail!("jetstream subscription `{entry}` has an empty stream or filter")
            }
            validate_subject(entry, filter_subject, "jetstream subscription")?;
            // An empty slot is the default, so naming a queue group does not
            // force the policy to be spelled out: `STREAM:filter::group`.
            let deliver_policy = match parts.get(2).copied() {
                None | Some("") => "new",
                Some(policy) => policy,
            };
            if !matches!(deliver_policy, "all" | "last" | "last-per-subject" | "new") {
                anyhow::bail!(
                    "jetstream subscription `{entry}` has an unknown deliver policy \
                     `{deliver_policy}`; expected all, last, last-per-subject, or new"
                )
            }
            let queue_group = parts.get(3).copied();
            if let Some(group) = queue_group {
                validate_queue_group(entry, group, true)?;
            }
            Ok(JetStreamSubscriptionConfig {
                binding: binding.to_string(),
                stream: (*stream).to_string(),
                filter_subject: (*filter_subject).to_string(),
                deliver_policy: deliver_policy.to_string(),
                queue_group: queue_group.map(str::to_string),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    // A queue group on a stream names one shared consumer, and the filter and
    // deliver policy belong to that consumer rather than to the entry that
    // declared it. Two entries that disagree about either can never both get
    // the consumer they asked for — whichever is created second either fails or
    // rewrites the first — so the pair is refused rather than left to a
    // retry loop under a workload that reports running.
    for (position, sub) in subs.iter().enumerate() {
        let Some(group) = sub.queue_group.as_deref() else {
            continue;
        };
        for earlier in subs.iter().take(position) {
            if earlier.stream != sub.stream || earlier.queue_group.as_deref() != Some(group) {
                continue;
            }
            if earlier.filter_subject != sub.filter_subject
                || earlier.deliver_policy != sub.deliver_policy
            {
                anyhow::bail!(
                    "jetstream subscriptions on stream `{}` share the queue group `{group}` but \
                     ask for different deliveries (`{}:{}` and `{}:{}`); one group is one \
                     consumer, so give each delivery its own group",
                    sub.stream,
                    earlier.filter_subject,
                    earlier.deliver_policy,
                    sub.filter_subject,
                    sub.deliver_policy
                )
            }
        }
    }

    Ok(subs)
}

/// Parses `subject[:queue]`, comma separated.
pub(super) fn parse_core_subscriptions(
    binding: &str,
    raw: &str,
) -> anyhow::Result<Vec<CoreSubscriptionConfig>> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            // `:` is not special to NATS, so `orders:eu` is a legal subject
            // that this grammar reads as `orders` in queue group `eu`. That
            // one cannot be told apart here; a second `:` always can, and is
            // never what was meant.
            if entry.matches(':').count() > 1 {
                anyhow::bail!(
                    "core subscription `{entry}` has more than one `:`; the grammar is \
                     subject[:queue], so a subject containing `:` cannot be expressed"
                )
            }
            let mut parts = entry.splitn(2, ':');
            let subject = parts.next().unwrap_or_default();
            if subject.is_empty() {
                anyhow::bail!("core subscription `{entry}` has an empty subject")
            }
            validate_subject(entry, subject, "core subscription")?;
            let queue_group = parts.next();
            if let Some(group) = queue_group {
                validate_queue_group(entry, group, false)?;
            }
            Ok(CoreSubscriptionConfig {
                binding: binding.to_string(),
                subject: subject.to_string(),
                queue_group: queue_group.map(str::to_string),
            })
        })
        .collect()
}

/// Parses `bucket[:filter]`, comma separated. An omitted filter is `>`.
pub(super) fn parse_kv_watches(binding: &str, raw: &str) -> anyhow::Result<Vec<KvWatchConfig>> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            // A bare bucket watches all of it, which is what `>` means.
            let (bucket, filter) = match entry.split_once(':') {
                Some((bucket, filter)) => (bucket, filter),
                None => (entry, ">"),
            };
            if bucket.is_empty() || filter.is_empty() {
                anyhow::bail!("kv watch `{entry}` has an empty bucket or filter")
            }
            validate_subject(entry, filter, "kv watch")?;
            Ok(KvWatchConfig {
                binding: binding.to_string(),
                bucket: bucket.to_string(),
                filter: filter.to_string(),
            })
        })
        .collect()
}

/// One declared subscription as the author wrote it, used both to recognise the
/// same subscription arriving on a second component and to name it in the error
/// that refuses the pair.
pub(super) fn subscription_spec(
    key: &str,
    binding: &str,
    source: ConfigStr<'_>,
    value: String,
) -> ConfigValue {
    let spec = if binding.is_empty() {
        format!("`{key}: {value}`")
    } else {
        format!("`{key}: {value}` on binding `{binding}`")
    };
    if source.is_secret() {
        ConfigValue::Secret(crate::plugin::SecretValue::new(spec))
    } else {
        ConfigValue::Text(spec)
    }
}
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn binding_identity_classifies_resolved_config() -> anyhow::Result<()> {
        for absent in [
            map(&[]),
            map(&[("servers", "nats://data:4222"), ("tls-ca", "/ca.crt")]),
            map(&[("jwt-as-token", "false")]),
        ] {
            assert_eq!(binding_identity(&absent)?, BindingIdentity::Absent);
        }
        for explicit in [
            map(&[("user", "tenant"), ("password", "secret")]),
            map(&[("TLS_CERT", "/tenant.crt"), ("TLS_KEY", "/tenant.key")]),
            map(&[("token", "tenant"), ("tls-cert", "/c"), ("tls-key", "/k")]),
        ] {
            assert_eq!(binding_identity(&explicit)?, BindingIdentity::Explicit);
        }
        assert!(binding_identity(&map(&[("username", "tenant")])).is_err());
        assert!(
            binding_identity(&map(&[
                ("username", "tenant"),
                ("password", "secret"),
                ("token", "other")
            ]))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn websocket_servers_are_refused() {
        for server in ["ws://data:443", "wss://data:443", "WSS://data:443"] {
            let cfg = map(&[("servers", &format!("nats://ok:4222, {server}"))]);
            let error = NatsConfig::from_map(&cfg).err().unwrap().to_string();
            assert!(error.contains("WebSocket"), "{error}");
            assert!(NatsConfig::check_layer(&cfg, &BTreeSet::new()).is_err());
        }
        for server in ["nats://data:4222", "tls://data:4222", "data:4222"] {
            NatsConfig::from_map(&map(&[("servers", server)])).unwrap();
        }
    }

    #[test]
    fn blank_identity_keys_are_refused() {
        for blank in [
            map(&[("token", "")]),
            map(&[("TOKEN_FILE", " \t")]),
            map(&[("creds-file", "")]),
            map(&[("tls-cert", ""), ("tls-key", "")]),
            map(&[("username", "tenant"), ("password", "")]),
        ] {
            let error = binding_identity(&blank).unwrap_err().to_string();
            assert!(error.contains("empty values"), "{error}");
        }
        assert_eq!(
            binding_identity(&map(&[("name", ""), ("tls-ca", "")])).unwrap(),
            BindingIdentity::Absent
        );
        assert_eq!(
            binding_identity(&map(&[("creds", "/tenant.creds"), ("creds-file", "")])).unwrap(),
            BindingIdentity::Explicit
        );
    }

    #[test]
    fn nats_bindings_refuse_blank_identity_keys() {
        let cfg = map(&[("servers", "nats://data:4222"), ("token", " ")]);
        let error = NatsConfig::from_map(&cfg).err().unwrap().to_string();
        assert!(error.contains("empty values: `token`"), "{error}");
        assert!(NatsConfig::check_layer(&cfg, &BTreeSet::new()).is_err());
        NatsConfig::check_layer(&cfg, &pending(&["token"])).unwrap();
    }

    #[test]
    fn oversized_secret_limits_are_not_quoted() {
        for key in ["max-in-flight", "subscription-capacity"] {
            let value = usize::MAX.to_string();
            for secret in [false, true] {
                let mut config = map(&[("servers", "nats://localhost:4222")]);
                if secret {
                    config.insert(key, crate::plugin::SecretValue::new(value.clone()));
                } else {
                    config.insert(key, value.clone());
                }
                let error = NatsConfig::from_map(&config).unwrap_err().to_string();
                assert_eq!(error.contains(&value), !secret, "{error}");
            }
        }
    }

    fn map(pairs: &[(&str, &str)]) -> Config {
        pairs.iter().copied().collect()
    }

    fn pending(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|k| k.to_string()).collect()
    }

    fn read_pending(
        cfg: &Config,
        pending: &BTreeSet<String>,
    ) -> anyhow::Result<NatsConfig<Option<NatsAuth>>> {
        read(&Layer { cfg, pending }, Ok)
    }

    /// A layer whose credentials wait on a secret reads, with no credentials
    /// yet; one whose secret supplies only an unrelated key keeps its own.
    #[test]
    fn a_pending_key_leaves_its_credentials_unresolved() {
        let layer = map(&[("servers", "nats://a:4222"), ("username", "svc")]);
        let read = read_pending(&layer, &pending(&["password"])).unwrap();
        assert!(read.auth.is_none());

        let layer = map(&[("servers", "nats://a:4222"), ("token", "t")]);
        let read = read_pending(&layer, &pending(&["name"])).unwrap();
        assert!(matches!(read.auth, Some(NatsAuth::Token(_))));
        assert_eq!(read.name, None);
    }

    /// A pending alias is the same key as its canonical spelling.
    #[test]
    fn a_pending_alias_reads_as_set() {
        let layer = map(&[("servers", "nats://a:4222")]);
        let read = read_pending(&layer, &pending(&["creds-file"])).unwrap();
        assert!(read.auth.is_none());
        let err = read_pending(
            &map(&[("servers", "nats://a:4222"), ("token", "t")]),
            &pending(&["creds-file"]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("conflicting"), "{err:#}");
    }

    /// A pending `servers` satisfies the requirement and contributes no
    /// address.
    #[test]
    fn a_pending_servers_is_present_with_no_address() {
        let read = read_pending(&map(&[]), &pending(&["servers"])).unwrap();
        assert!(read.servers.is_empty());
        assert!(matches!(read.auth, Some(NatsAuth::Anonymous)));
    }

    #[test]
    fn stream_delete_grant_is_deny_by_default_and_part_of_connection_identity() {
        let base = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        assert!(base.policy.stream_delete_allow.is_empty());
        let grant = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("stream-delete-allow", "ORDERS"),
        ]))
        .unwrap();
        assert_eq!(grant.policy.stream_delete_allow, ["ORDERS"]);
        assert_ne!(base.connection_key(), grant.connection_key());
    }

    #[test]
    fn bucket_admin_grants_are_deny_by_default_and_part_of_connection_identity() {
        let base = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        assert!(base.policy.bucket_create_allow.is_empty());
        assert!(base.policy.bucket_delete_allow.is_empty());
        assert_eq!(base.policy.bucket_max_bytes, None);
        assert_eq!(base.policy.bucket_replicas, None);
        assert_eq!(base.policy.bucket_storage_allow, [BucketStorage::File]);
        for pairs in [
            &[
                ("bucket-create-allow", "cache"),
                ("bucket-max-bytes", "unlimited"),
            ][..],
            &[("bucket-delete-allow", "cache")],
            &[("bucket-max-bytes", "1048576")],
            &[("bucket-replicas", "3")],
            &[("bucket-storage-allow", "file,memory")],
        ] {
            let mut config = vec![("servers", "nats://localhost:4222")];
            config.extend_from_slice(pairs);
            let grant = NatsConfig::from_map(&map(&config)).unwrap();
            assert_ne!(base.connection_key(), grant.connection_key(), "{pairs:?}");
        }
        let grant = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("bucket-create-allow", "cache,sessions"),
            ("bucket-max-bytes", "1048576"),
        ]))
        .unwrap();
        assert_eq!(grant.policy.bucket_create_allow, ["cache", "sessions"]);
        assert_eq!(grant.policy.bucket_max_bytes, Some(1_048_576));
    }

    #[test]
    fn bucket_max_bytes_must_be_a_positive_integer() {
        let unlimited = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("bucket-max-bytes", "unlimited"),
        ]))
        .unwrap();
        assert_eq!(unlimited.policy.bucket_max_bytes, None);
        for bad in ["0", "-1", "lots", "9223372036854775808"] {
            let err = NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("bucket-max-bytes", bad),
            ]))
            .unwrap_err();
            assert!(
                err.to_string().contains("bucket-max-bytes"),
                "{bad}: {err:#}"
            );
        }
    }

    #[test]
    fn bucket_replicas_must_be_within_jetstreams_range() {
        for (good, want) in [("1", 1), ("3", 3), ("5", 5)] {
            let config = NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("bucket-replicas", good),
            ]))
            .unwrap();
            assert_eq!(config.policy.bucket_replicas, Some(want));
        }
        for bad in ["0", "6", "-1", "three"] {
            let err = NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("bucket-replicas", bad),
            ]))
            .unwrap_err();
            assert!(
                err.to_string().contains("bucket-replicas"),
                "{bad}: {err:#}"
            );
        }
    }

    #[test]
    fn a_create_grant_needs_a_declared_size() {
        let err = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("bucket-create-allow", "cache"),
        ]))
        .unwrap_err();
        assert!(
            err.to_string().contains("needs `bucket-max-bytes`"),
            "{err:#}"
        );
        // A size a plugin secret supplies at bind counts as declared.
        let layer = map(&[
            ("servers", "nats://localhost:4222"),
            ("bucket-create-allow", "cache"),
        ]);
        assert!(read_pending(&layer, &pending(&["bucket-max-bytes"])).is_ok());
        // `unlimited` is the explicit way to say no ceiling.
        let unlimited = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("bucket-create-allow", "cache"),
            ("bucket-max-bytes", "unlimited"),
        ]))
        .unwrap();
        assert_eq!(unlimited.policy.bucket_max_bytes, None);
    }

    #[test]
    fn a_create_grant_lists_names_or_any() {
        for wildcard in [">", "cache,>", "tenant-*", "a.*"] {
            let err = NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("bucket-create-allow", wildcard),
                ("bucket-max-bytes", "1024"),
            ]))
            .unwrap_err();
            assert!(
                err.to_string().contains("`*` on its own"),
                "{wildcard}: {err:#}"
            );
        }
        // `*` on its own is the operator's opt-in to any name.
        for any in ["*", "cache,*"] {
            let config = NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("bucket-create-allow", any),
                ("bucket-max-bytes", "1024"),
            ]))
            .unwrap();
            assert!(config.policy.creates_any_bucket(), "{any}");
        }
        let named = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("bucket-create-allow", "cache"),
            ("bucket-max-bytes", "1024"),
        ]))
        .unwrap();
        assert!(!named.policy.creates_any_bucket());
        // Reading and deleting may still use patterns.
        assert!(
            NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("bucket-allow", ">"),
                ("bucket-delete-allow", ">"),
            ]))
            .is_ok()
        );
    }

    #[test]
    fn any_bucket_creation_needs_a_bounded_account() {
        use async_nats::jetstream::account::{Account, Limits, Tier};
        let limits = |streams, file, memory| Limits {
            max_streams: streams,
            max_storage: file,
            max_memory: memory,
            ..Default::default()
        };
        let account = |l| Account {
            limits: l,
            ..Default::default()
        };
        let spec = |storage: &[BucketStorage], replicas| PolicySpec {
            bucket_create_allow: vec![ANY_BUCKET.to_string()],
            bucket_storage_allow: storage.to_vec(),
            bucket_replicas: replicas,
            ..Default::default()
        };
        let file = spec(&[BucketStorage::File], None);

        assert!(
            file.check_account_budget(&account(limits(Some(10), Some(1 << 20), None)))
                .is_ok()
        );
        // Unlimited (`-1`, read as none) or zero is no bound.
        let err = file
            .check_account_budget(&account(limits(None, Some(0), None)))
            .unwrap_err();
        assert!(err.contains("max streams, max file storage"), "{err}");
        // Memory is only required when memory buckets are allowed.
        let both = spec(&[BucketStorage::File, BucketStorage::Memory], None);
        let err = both
            .check_account_budget(&account(limits(Some(10), Some(1 << 20), None)))
            .unwrap_err();
        assert!(err.contains("max memory storage"), "{err}");

        // A tiered account is checked at the replica count's tier.
        let mut tiered = account(limits(None, None, None));
        tiered.tiers.insert(
            "R3".to_string(),
            Tier {
                limits: limits(Some(5), Some(1 << 20), None),
                ..Default::default()
            },
        );
        assert!(
            spec(&[BucketStorage::File], Some(3))
                .check_account_budget(&tiered)
                .is_ok()
        );
        assert!(file.check_account_budget(&tiered).is_err());
    }

    #[test]
    fn bucket_storage_allow_defaults_to_file() {
        let read = |value: &str| {
            NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("bucket-storage-allow", value),
            ]))
        };
        assert_eq!(
            read("memory").unwrap().policy.bucket_storage_allow,
            [BucketStorage::Memory]
        );
        assert_eq!(
            read("file, memory").unwrap().policy.bucket_storage_allow,
            [BucketStorage::File, BucketStorage::Memory]
        );
        let err = read("ram").unwrap_err();
        assert!(err.to_string().contains("bucket-storage-allow"), "{err:#}");
    }

    #[test]
    fn servers_are_required() {
        let err = NatsConfig::from_map(&map(&[])).unwrap_err();
        assert!(err.to_string().contains("`servers`"));
    }

    #[test]
    fn accepts_snake_case_aliases() {
        let cfg = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("subject_allow", "orders.>"),
            ("inbox_prefix", "_INBOX_x"),
        ]))
        .unwrap();
        assert_eq!(cfg.policy.subject_allow, vec!["orders.>"]);
        assert_eq!(cfg.inbox_prefix.as_deref(), Some("_INBOX_x"));
    }

    #[test]
    fn url_userinfo_is_rejected_not_ignored() {
        let err = NatsConfig::from_map(&map(&[("servers", "nats://user:pass@localhost:4222")]))
            .unwrap_err();
        assert!(err.to_string().contains("unauthenticated"));
    }

    #[test]
    fn conflicting_credentials_fail() {
        let err = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("token", "t"),
            ("username", "u"),
            ("password", "p"),
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("conflicting NATS credentials"));
    }

    #[test]
    fn jwt_without_seed_fails() {
        let err = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("jwt", "eyJ0"),
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("requires `nkey-seed`"));
    }

    #[test]
    fn username_without_password_fails() {
        let err = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("username", "u"),
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("requires `password`"));
    }

    /// Each inline secret has a `-file` key, so a Secret can be mounted and
    /// rotated rather than resolved into the binding once.
    #[test]
    fn secrets_may_be_files() {
        let auth = |pairs: &[(&str, &str)]| {
            let mut pairs = pairs.to_vec();
            pairs.push(("servers", "nats://localhost:4222"));
            NatsConfig::from_map(&map(&pairs)).map(|cfg| cfg.auth)
        };
        let file = |secret: &Secret| match secret {
            Secret::File(path) => Some(path.clone()),
            Secret::Value(_) => None,
        };

        let token = auth(&[("token-file", "/s/token")]).unwrap();
        assert_eq!(token.kind(), "token-file");
        assert!(matches!(&token, NatsAuth::Token(t) if file(t) == Some("/s/token".into())));

        let seed = auth(&[("nkey-file", "/s/seed")]).unwrap();
        assert_eq!(seed.kind(), "nkey-file");
        assert!(matches!(&seed, NatsAuth::NkeySeed(s) if file(s) == Some("/s/seed".into())));

        let jwt = auth(&[("jwt", "eyJ0"), ("nkey-seed-file", "/s/seed")]).unwrap();
        assert_eq!(jwt.kind(), "jwt+nkey-file");
        assert!(matches!(&jwt, NatsAuth::JwtNkey { seed, .. } if file(seed).is_some()));

        let user = auth(&[("username", "u"), ("password-file", "/s/pass")]).unwrap();
        assert_eq!(user.kind(), "user-password-file");
        assert!(
            matches!(&user, NatsAuth::UserPassword { password, .. } if file(password).is_some())
        );
    }

    #[test]
    fn jwt_as_token_needs_a_jwt() {
        let parse = |pairs: &[(&str, &str)]| {
            let mut pairs = pairs.to_vec();
            pairs.push(("servers", "nats://localhost:4222"));
            pairs.push(("jwt-as-token", "true"));
            NatsConfig::from_map(&map(&pairs))
        };
        let creds = parse(&[("creds", "/s/creds")]).unwrap();
        assert!(matches!(
            creds.auth,
            NatsAuth::CredsFile {
                jwt_as_token: true,
                ..
            }
        ));
        let jwt = parse(&[("jwt", "eyJ0"), ("nkey-seed-file", "/s/seed")]).unwrap();
        assert!(matches!(
            jwt.auth,
            NatsAuth::JwtNkey {
                jwt_as_token: true,
                ..
            }
        ));
        for pairs in [&[("token", "t")][..], &[("nkey-seed-file", "/s/seed")], &[]] {
            let err = parse(pairs).unwrap_err();
            assert!(
                err.to_string().contains("requires `creds` or `jwt`"),
                "{err}"
            );
        }
    }

    #[test]
    fn connection_key_separates_jwt_as_token() {
        let key = |pairs: &[(&str, &str)]| {
            let mut pairs = pairs.to_vec();
            pairs.push(("servers", "nats://localhost:4222"));
            pairs.push(("creds", "/s/creds"));
            NatsConfig::from_map(&map(&pairs)).unwrap().connection_key()
        };
        assert_eq!(key(&[]), key(&[("jwt-as-token", "false")]));
        assert_ne!(key(&[]), key(&[("jwt-as-token", "true")]));
    }

    #[test]
    fn a_secret_and_its_file_conflict() {
        for (key, file_key) in [
            ("token", "token-file"),
            ("password", "password-file"),
            ("nkey-seed", "nkey-seed-file"),
        ] {
            let err = NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                ("username", "u"),
                (key, "inline"),
                (file_key, "/s/file"),
            ]))
            .unwrap_err();
            assert!(
                err.to_string().contains("were both supplied"),
                "{key}: {err}"
            );
        }
        let err = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("creds", "/s/creds"),
            ("token-file", "/s/token"),
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("conflicting NATS credentials"));
    }

    /// A file's path is its identity: two bindings reading one file share a
    /// connection, and a value is never mistaken for a path that spells it.
    #[test]
    fn connection_key_separates_secret_files() {
        let key = |pairs: &[(&str, &str)]| {
            let mut pairs = pairs.to_vec();
            pairs.push(("servers", "nats://localhost:4222"));
            NatsConfig::from_map(&map(&pairs)).unwrap().connection_key()
        };
        assert_eq!(key(&[("token-file", "/a")]), key(&[("token-file", "/a")]));
        assert_ne!(key(&[("token-file", "/a")]), key(&[("token-file", "/b")]));
        assert_ne!(key(&[("token-file", "/a")]), key(&[("token", "/a")]));
    }

    #[test]
    fn tls_cert_requires_key() {
        let err = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("tls-cert", "/tmp/c.pem"),
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("must be set together"));
    }

    /// A server whose `max_payload` is small enough that the message-count
    /// derivation is the binding one.
    const SMALL_PAYLOAD: u64 = 16 * 1024;

    #[test]
    fn max_ack_pending_defaults_to_twice_max_in_flight() {
        let cfg = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        // 32MiB / 16KiB = 2048, so the count derivation is what binds here.
        assert_eq!(cfg.limits.effective_max_ack_pending(SMALL_PAYLOAD), 128);
    }

    #[test]
    fn max_ack_pending_is_bounded_in_bytes_not_only_in_messages() {
        // The regression this exists for: 128 unsettled deliveries of a
        // 896KiB payload is 112MiB in flight, on a host that may have 256MiB
        // in total. The byte budget has to be what decides, not the count.
        let cfg = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        let max_payload = 1024 * 1024;
        let derived = cfg.limits.effective_max_ack_pending(max_payload);
        assert_eq!(derived, 32, "32MiB of budget / 1MiB max payload");
        assert!(
            derived as u64 * max_payload <= cfg.limits.subscription_capacity_bytes as u64,
            "worst-case in-flight bytes must fit the byte budget"
        );
    }

    #[test]
    fn max_ack_pending_never_derives_to_the_servers_unlimited() {
        // A byte budget smaller than one max-size message divides to zero, and
        // zero is how the server spells "no limit" — the opposite of the ask.
        let cfg = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("subscription-capacity-bytes", "1048576"),
        ]))
        .unwrap();
        assert!(cfg.limits.effective_max_ack_pending(64 * 1024 * 1024) > 0);
    }

    #[test]
    fn max_ack_pending_never_derives_to_a_serialised_consumer() {
        // The regression the floor exists for: a rig raising the server's
        // `max_payload` to 64MiB for one XL workload made `32MiB / 64MiB`
        // floor to zero, and `.max(1)` turned that into `max_ack_pending=1` —
        // the server sending one message at a time, on every JetStream
        // consumer on that host, silently.
        let cfg = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        assert_eq!(
            cfg.limits.effective_max_ack_pending(64 * 1024 * 1024),
            MIN_DERIVED_MAX_ACK_PENDING as i64,
            "a raised server max_payload must not serialise delivery"
        );
    }

    #[test]
    fn a_derivation_overruled_by_the_floor_says_so() {
        let cfg = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        // 32MiB / 1MiB = 32, comfortably above the floor: nothing to say.
        assert!(cfg.limits.ack_pending_advisory(1024 * 1024).is_none());

        // 32MiB / 64MiB = 0: the floor decided, and the operator has to know
        // both that it did and what the resulting worst case is.
        let advisory = cfg
            .limits
            .ack_pending_advisory(64 * 1024 * 1024)
            .expect("the floor overruled the byte budget");
        assert!(
            advisory.contains("serialise"),
            "missing delivery-floor guidance"
        );
        assert!(
            advisory.contains("max-ack-pending"),
            "missing configuration key"
        );

        // An operator who set it themselves is not second-guessed.
        let explicit = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("max-ack-pending", "4"),
        ]))
        .unwrap();
        assert!(
            explicit
                .limits
                .ack_pending_advisory(64 * 1024 * 1024)
                .is_none()
        );
        assert_eq!(
            explicit.limits.effective_max_ack_pending(64 * 1024 * 1024),
            4
        );
    }

    #[test]
    fn the_floor_never_raises_a_deliberately_small_handler_pool() {
        // `max-in-flight=1` is a request for one delivery at a time. The floor
        // exists to stop the *byte* derivation serialising a consumer, not to
        // overrule a count the operator chose.
        let cfg = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("max-in-flight", "1"),
        ]))
        .unwrap();
        assert_eq!(cfg.limits.effective_max_ack_pending(64 * 1024 * 1024), 2);
    }

    #[test]
    fn max_deliver_defaults_to_a_bounded_ladder_and_zero_restores_unlimited() {
        let cfg = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        assert_eq!(cfg.limits.effective_max_deliver(), 32);

        let unlimited = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("max-deliver", "0"),
        ]))
        .unwrap();
        assert_eq!(unlimited.limits.effective_max_deliver(), -1);

        let explicit = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("max-deliver", "5"),
        ]))
        .unwrap();
        assert_eq!(explicit.limits.effective_max_deliver(), 5);
    }

    /// The configured byte budget reaches the subscription untouched. The
    /// host-wide ceiling is a second bound applied at admission (see
    /// `HostBacklogBudget`); nothing narrows what the operator wrote, because
    /// the version that did chose 1MiB over a configured 65,536-message
    /// buffer by bind order and said only that it had "clamped".
    #[test]
    fn a_configured_byte_budget_is_never_narrowed() {
        let cfg = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("subscription-capacity-bytes", "67108864"),
            ("subscription-capacity", "65536"),
        ]))
        .unwrap();
        assert_eq!(cfg.limits.subscription_capacity_bytes, 64 * 1024 * 1024);
        assert_eq!(cfg.limits.subscription_capacity, 65536);
    }

    #[test]
    fn max_ack_pending_never_exceeds_the_buffer_it_lands_in() {
        // Doubling 2000 would let the server keep 4000 deliveries outstanding
        // for a subscription buffer that holds 1024, which is exactly the
        // overflow this bound exists to prevent.
        let cfg = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("max-in-flight", "2000"),
            ("subscription-capacity", "1024"),
        ]))
        .unwrap();
        assert_eq!(cfg.limits.effective_max_ack_pending(SMALL_PAYLOAD), 1024);
    }

    #[test]
    fn max_ack_pending_is_overridable_and_zero_means_server_default() {
        let explicit = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("max-ack-pending", "5000"),
        ]))
        .unwrap();
        assert_eq!(
            explicit.limits.effective_max_ack_pending(SMALL_PAYLOAD),
            5000
        );

        let deferred = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("max-ack-pending", "0"),
        ]))
        .unwrap();
        assert_eq!(deferred.limits.effective_max_ack_pending(SMALL_PAYLOAD), 0);
    }

    #[test]
    fn backpressure_knobs_are_part_of_connection_identity() {
        // Two bindings that buffer differently cannot share a connection:
        // `subscription-capacity` is a connect option, and the byte budget and
        // ack ceiling are read off the handle every subscription uses.
        let base = &[("servers", "nats://localhost:4222")][..];
        let key = |extra: &[(&str, &str)]| {
            let mut all = base.to_vec();
            all.extend_from_slice(extra);
            NatsConfig::from_map(&map(&all)).unwrap().connection_key()
        };
        assert_ne!(key(&[]), key(&[("subscription-capacity-bytes", "1048576")]));
        assert_ne!(key(&[]), key(&[("max-ack-pending", "128")]));
    }

    #[test]
    fn zero_limits_fail() {
        for key in [
            "max-in-flight",
            "subscription-capacity",
            "subscription-capacity-bytes",
        ] {
            let err =
                NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222"), (key, "0")]))
                    .unwrap_err();
            assert!(
                err.to_string().contains("greater than zero"),
                "{key}: {err}"
            );
        }
    }

    /// Workload config, so a huge value must fail the bind rather than panic
    /// the host in `Semaphore::new` or `mpsc::channel`.
    #[test]
    fn limits_above_what_a_semaphore_holds_fail() {
        let max = tokio::sync::Semaphore::MAX_PERMITS;
        for key in ["max-in-flight", "subscription-capacity"] {
            for value in [(max + 1).to_string(), usize::MAX.to_string()] {
                let err = NatsConfig::from_map(&map(&[
                    ("servers", "nats://localhost:4222"),
                    (key, &value),
                ]))
                .unwrap_err();
                assert!(err.to_string().contains("at most"), "{key}={value}: {err}");
            }
            NatsConfig::from_map(&map(&[
                ("servers", "nats://localhost:4222"),
                (key, &max.to_string()),
            ]))
            .unwrap_or_else(|e| panic!("{key}={max}: {e}"));
        }
    }

    #[test]
    fn bad_ack_mode_fails() {
        let err = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("ack-mode", "sometimes"),
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("`ack-mode`"));
    }

    #[test]
    fn defaults_are_deny_all() {
        let cfg = NatsConfig::from_map(&map(&[("servers", "nats://localhost:4222")])).unwrap();
        assert!(cfg.policy.subject_allow.is_empty());
        assert!(cfg.policy.stream_allow.is_empty());
        assert!(cfg.policy.bucket_allow.is_empty());
        assert_eq!(cfg.ack_mode, AckMode::Auto);
    }

    #[test]
    fn connection_key_separates_credentials() {
        let base = [("servers", "nats://localhost:4222")];
        let a = NatsConfig::from_map(&map(&[base[0], ("token", "one")]))
            .unwrap()
            .connection_key();
        let b = NatsConfig::from_map(&map(&[base[0], ("token", "two")]))
            .unwrap()
            .connection_key();
        assert_ne!(a, b);
    }

    #[test]
    fn connection_key_matches_for_identical_config() {
        let pairs = [("servers", "nats://localhost:4222"), ("token", "same")];
        let a = NatsConfig::from_map(&map(&pairs)).unwrap().connection_key();
        let b = NatsConfig::from_map(&map(&pairs)).unwrap().connection_key();
        assert_eq!(a, b);
    }

    #[test]
    fn connection_key_separates_subject_grants() {
        let a = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("subject-allow", "orders.>"),
        ]))
        .unwrap()
        .connection_key();
        let b = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("subject-allow", ">"),
        ]))
        .unwrap()
        .connection_key();
        assert_ne!(a, b);
    }

    #[test]
    fn connection_key_separates_ack_modes() {
        let a = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("ack-mode", "auto"),
        ]))
        .unwrap()
        .connection_key();
        let b = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("ack-mode", "manual"),
        ]))
        .unwrap()
        .connection_key();
        assert_ne!(a, b);
    }

    #[test]
    fn connection_key_ignores_allow_list_order() {
        let a = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("subject-allow", "orders.>,payments.>"),
            ("stream-allow", "ORDERS,PAYMENTS"),
            ("bucket-allow", "CONFIG,SECRETS"),
        ]))
        .unwrap()
        .connection_key();
        let b = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("subject-allow", "payments.>,orders.>"),
            ("stream-allow", "PAYMENTS,ORDERS"),
            ("bucket-allow", "SECRETS,CONFIG"),
        ]))
        .unwrap()
        .connection_key();
        assert_eq!(a, b);
    }

    #[test]
    fn auth_debug_never_leaks() {
        let cfg = NatsConfig::from_map(&map(&[
            ("servers", "nats://localhost:4222"),
            ("token", "super-secret"),
        ]))
        .unwrap();
        assert!(!format!("{cfg:?}").contains("super-secret"));
        let auth = format!("{:?}", cfg.auth);
        assert!(!auth.contains("super-secret"));
        assert!(
            auth.contains("token"),
            "missing token field in debug output"
        );
    }
    #[test]
    fn jetstream_subs_basic() {
        let subs = parse_jetstream_subscriptions("", "ORDERS:orders.*:new").unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].stream, "ORDERS");
        assert_eq!(subs[0].filter_subject, "orders.*");
        assert_eq!(subs[0].deliver_policy, "new");
        assert_eq!(subs[0].queue_group, None);
    }

    #[test]
    fn jetstream_subs_with_queue() {
        let subs = parse_jetstream_subscriptions(
            "",
            "ORDERS:orders.*:new:workers,EVENTS:evt.>:all:group-a",
        )
        .unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].queue_group.as_deref(), Some("workers"));
        assert_eq!(subs[1].stream, "EVENTS");
        assert_eq!(subs[1].queue_group.as_deref(), Some("group-a"));
    }

    #[test]
    fn jetstream_subs_reject_illegal_queue_groups() {
        for entry in [
            "S:f:new:team.a",
            "S:f:new:has space",
            "S:f:new:a>b",
            "S:f:new:a/b",
        ] {
            let err = parse_jetstream_subscriptions("", entry)
                .unwrap_err()
                .to_string();
            assert!(err.contains("queue group"), "{entry}: {err}");
        }
    }

    #[test]
    fn subs_reject_trailing_colon_queue_group() {
        let err = parse_jetstream_subscriptions("", "STREAM:filter:new:")
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty queue group"), "{err}");

        let err = parse_core_subscriptions("", "subject:")
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty queue group"), "{err}");

        assert!(parse_core_subscriptions("", "subject:workers").is_ok());
    }

    #[test]
    fn core_subs_reject_queue_group_with_whitespace() {
        let err = parse_core_subscriptions("", "subj:bad group")
            .unwrap_err()
            .to_string();
        assert!(err.contains("whitespace"), "{err}");
    }

    #[test]
    fn jetstream_subs_reject_conflicting_queue_group() {
        let err = parse_jetstream_subscriptions(
            "",
            "ORDERS:orders.us.*:new:workers,ORDERS:orders.eu.*:new:workers",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("share the queue group `workers`"), "{err}");

        let err = parse_jetstream_subscriptions(
            "",
            "ORDERS:orders.*:new:workers,ORDERS:orders.*:all:workers",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("share the queue group `workers`"), "{err}");

        // The same delivery declared twice is a duplicate, not a conflict, and
        // a group on another stream is a different consumer entirely.
        assert!(
            parse_jetstream_subscriptions(
                "",
                "ORDERS:orders.*:new:workers,ORDERS:orders.*:new:workers,EVENTS:evt.>:new:workers"
            )
            .is_ok()
        );
    }

    #[test]
    fn jetstream_subs_reject_malformed() {
        assert!(parse_jetstream_subscriptions("", "ORDERS").is_err());
        assert!(parse_jetstream_subscriptions("", ":orders.*").is_err());
    }

    #[test]
    fn jetstream_subs_reject_unknown_deliver_policy() {
        let err = parse_jetstream_subscriptions("", "ORDERS:orders.*:evrything").unwrap_err();
        assert!(err.to_string().contains("unknown deliver policy"));
    }

    /// A queue group must not force the policy to be spelled out, which is
    /// what an empty slot being an error amounted to.
    #[test]
    fn an_empty_deliver_policy_slot_is_the_default() {
        let subs = parse_jetstream_subscriptions("", "ORDERS:orders.>::workers").unwrap();
        assert_eq!(subs[0].deliver_policy, "new");
        assert_eq!(subs[0].queue_group.as_deref(), Some("workers"));
    }

    /// `:` is legal in a NATS subject, so this grammar cannot express one that
    /// contains it. A second `:` is the case that can always be told apart.
    #[test]
    fn a_core_subject_with_two_colons_is_refused() {
        let err = parse_core_subscriptions("", "orders:eu:west").unwrap_err();
        assert!(err.to_string().contains("more than one `:`"));
    }

    #[test]
    fn subjects_nats_would_reject_are_refused() {
        assert!(parse_core_subscriptions("", "orders..eu").is_err());
        assert!(parse_core_subscriptions("", "orders eu").is_err());
        assert!(parse_jetstream_subscriptions("", "ORDERS:orders..eu").is_err());
    }

    #[test]
    fn core_subs_basic() {
        let subs = parse_core_subscriptions("", "events.*,metrics.>:stats").unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].subject, "events.*");
        assert_eq!(subs[0].queue_group, None);
        assert_eq!(subs[1].subject, "metrics.>");
        assert_eq!(subs[1].queue_group.as_deref(), Some("stats"));
    }

    #[test]
    fn kv_watches_basic() {
        let watches = parse_kv_watches("", "config:*,secrets:prod.>").unwrap();
        assert_eq!(watches.len(), 2);
        assert_eq!(watches[0].bucket, "config");
        assert_eq!(watches[0].filter, "*");
        assert_eq!(watches[1].bucket, "secrets");
        assert_eq!(watches[1].filter, "prod.>");
    }

    /// A bare bucket watches all of it: `>` is the only thing it could mean,
    /// and `subscriptions` defaults its own optional slot the same way.
    #[test]
    fn a_kv_watch_without_a_filter_watches_the_whole_bucket() {
        let watches = parse_kv_watches("", "config").unwrap();
        assert_eq!(watches.len(), 1);
        assert_eq!(watches[0].bucket, "config");
        assert_eq!(watches[0].filter, ">");
    }

    #[test]
    fn kv_watches_reject_malformed() {
        // An explicit `:` still promises a filter, so an empty one is a typo.
        assert!(parse_kv_watches("", "config:").is_err());
        assert!(parse_kv_watches("", "config:a..b").is_err());
        assert!(parse_kv_watches("", "config:a b").is_err());
    }
}
