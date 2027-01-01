use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context as _, bail};
use clap::Args;
use tracing::info;
use wash_runtime::{
    engine::{Engine, WasmProposal, guest_memory::GuestMemoryMode},
    observability::Meters,
    plugin::{self},
};

use crate::cli::{CliCommand, CliContext, CommandOutput, signal};

use crate::config::{HttpClientTrustRoots, load_config};

#[derive(Debug, Clone, Args)]
pub struct HostCommand {
    /// Host ID used in NATS control subjects; defaults to a random UUID.
    /// Use a unique ID per running host, with 1–128 ASCII letters, digits, '_' or '-'.
    #[arg(long, env = "WASH_HOST_ID")]
    pub host_id: Option<String>,

    /// The host group label to assign to the host
    #[arg(long = "host-group", default_value = "default")]
    pub host_group: String,

    /// NATS URL for Control Plane communications
    #[arg(long = "scheduler-nats-url", default_value = "nats://localhost:4222")]
    pub scheduler_nats_url: String,

    /// NATS credentials file, reread on reconnect
    #[arg(long, env = "WASH_SCHEDULER_NATS_CREDS", group = "scheduler_nats_auth")]
    pub scheduler_nats_creds: Option<PathBuf>,

    /// NATS nkey seed file, reread on reconnect
    #[arg(long, env = "WASH_SCHEDULER_NATS_NKEY", group = "scheduler_nats_auth")]
    pub scheduler_nats_nkey: Option<PathBuf>,

    /// NATS authentication token file, reread on reconnect
    #[arg(
        long,
        env = "WASH_SCHEDULER_NATS_TOKEN_FILE",
        group = "scheduler_nats_auth"
    )]
    pub scheduler_nats_token_file: Option<PathBuf>,

    /// NATS username
    #[arg(
        long,
        env = "WASH_SCHEDULER_NATS_USER",
        group = "scheduler_nats_auth",
        requires = "scheduler_nats_password_file"
    )]
    pub scheduler_nats_user: Option<String>,

    /// NATS password file for the username, reread on reconnect
    #[arg(
        long,
        env = "WASH_SCHEDULER_NATS_PASSWORD_FILE",
        requires = "scheduler_nats_user"
    )]
    pub scheduler_nats_password_file: Option<PathBuf>,

    /// Also send the credentials file's user JWT as the token, for an auth
    /// callout on a NATS server without trusted operators, which drops the
    /// JWT before the callout sees it
    //
    // clap waives `requires` when the required arg conflicts with one that is
    // present, as members of one group do, so the others are refused here.
    #[arg(
        long,
        env = "WASH_SCHEDULER_NATS_JWT_AS_TOKEN",
        requires = "scheduler_nats_creds",
        conflicts_with_all = ["scheduler_nats_nkey", "scheduler_nats_token_file", "scheduler_nats_user"]
    )]
    pub scheduler_nats_jwt_as_token: bool,

    /// How long to keep retrying NATS at startup before giving up, across both
    /// the scheduler and data connections together.
    ///
    /// A host brought up beside its NATS has no ordering against it, and
    /// exiting on the first refusal makes the pod restart until the race
    /// happens to go the other way. The chart sets this; zero — the default —
    /// fails on the first refusal, which is what someone running `wash host`
    /// against a NATS they start themselves wants to see.
    #[arg(long = "nats-connect-timeout", default_value = "0s", value_parser = wash_runtime::duration::parse_duration)]
    pub nats_connect_timeout: Duration,

    /// Restrict host and workload NATS connections to their configured URLs.
    /// Set this when each URL is a load-balanced address such as a Kubernetes
    /// Service. A single-server URL loses discovery-based cluster failover.
    /// Connections with a TLS CA, client certificate or TLS-first always do.
    #[arg(long = "nats-ignore-discovered-servers", default_value_t = false)]
    pub nats_ignore_discovered_servers: bool,

    /// Path to TLS CA certificate file for NATS Scheduler connection. Setting
    /// it, or a client certificate, makes TLS required.
    #[arg(long = "scheduler-nats-tls-ca")]
    pub scheduler_nats_tls_ca: Option<PathBuf>,

    /// Enable TLS handshake first mode for NATS Scheduler connection
    #[arg(long = "scheduler-nats-tls-first", default_value_t = false)]
    pub scheduler_nats_tls_first: bool,

    /// Path to NATS TLS certificate file for NATS Scheduler connection, set
    /// together with its key. Setting it makes TLS required.
    #[arg(long = "scheduler-nats-tls-cert", requires = "scheduler_nats_tls_key")]
    pub scheduler_nats_tls_cert: Option<PathBuf>,

    /// Path to NATS TLS private key file for NATS Scheduler connection, set
    /// together with its certificate
    #[arg(long = "scheduler-nats-tls-key", requires = "scheduler_nats_tls_cert")]
    pub scheduler_nats_tls_key: Option<PathBuf>,

    /// NATS URL for Data Plane communications
    #[arg(long = "data-nats-url", default_value = "nats://localhost:4222")]
    pub data_nats_url: String,

    /// NATS credentials file, reread on reconnect
    #[arg(long, env = "WASH_DATA_NATS_CREDS", group = "data_nats_auth")]
    pub data_nats_creds: Option<PathBuf>,

    /// NATS nkey seed file, reread on reconnect
    #[arg(long, env = "WASH_DATA_NATS_NKEY", group = "data_nats_auth")]
    pub data_nats_nkey: Option<PathBuf>,

    /// NATS authentication token file, reread on reconnect
    #[arg(long, env = "WASH_DATA_NATS_TOKEN_FILE", group = "data_nats_auth")]
    pub data_nats_token_file: Option<PathBuf>,

    /// NATS username
    #[arg(
        long,
        env = "WASH_DATA_NATS_USER",
        group = "data_nats_auth",
        requires = "data_nats_password_file"
    )]
    pub data_nats_user: Option<String>,

    /// NATS password file for the username, reread on reconnect
    #[arg(
        long,
        env = "WASH_DATA_NATS_PASSWORD_FILE",
        requires = "data_nats_user"
    )]
    pub data_nats_password_file: Option<PathBuf>,

    /// Also send the credentials file's user JWT as the token, for an auth
    /// callout on a NATS server without trusted operators, which drops the
    /// JWT before the callout sees it
    #[arg(
        long,
        env = "WASH_DATA_NATS_JWT_AS_TOKEN",
        requires = "data_nats_creds",
        conflicts_with_all = ["data_nats_nkey", "data_nats_token_file", "data_nats_user"]
    )]
    pub data_nats_jwt_as_token: bool,

    /// The path to TLS CA certificate file for NATS Data connection. Setting
    /// it, or a client certificate, makes TLS required.
    #[arg(long = "data-nats-tls-ca")]
    pub data_nats_tls_ca: Option<PathBuf>,

    /// Enable TLS handshake first mode for NATS Data connection
    #[arg(long = "data-nats-tls-first", default_value_t = false)]
    pub data_nats_tls_first: bool,

    /// Path to NATS TLS certificate file for NATS Data connection, set together
    /// with its key. Setting it makes TLS required.
    #[arg(long = "data-nats-tls-cert", requires = "data_nats_tls_key")]
    pub data_nats_tls_cert: Option<PathBuf>,

    /// Path to NATS TLS private key file for NATS Data connection, set together
    /// with its certificate
    #[arg(long = "data-nats-tls-key", requires = "data_nats_tls_cert")]
    pub data_nats_tls_key: Option<PathBuf>,

    /// The host name to assign to the host
    #[arg(long = "host-name")]
    pub host_name: Option<String>,

    /// Environment the host advertises in its heartbeat. For Kubernetes
    /// host pods this is typically the pod's namespace (passed by the
    /// runtime-operator chart via the downward API). The runtime-operator
    /// records this verbatim on the resulting Host CRD's
    /// `spec.environment` field; scheduling uses it to enforce per-tenant
    /// isolation.
    #[arg(long = "environment", env = "WASMCLOUD_HOST_ENVIRONMENT")]
    pub environment: Option<String>,

    /// The address on which the HTTP server will listen
    #[arg(long = "http-addr")]
    pub http_addr: Option<SocketAddr>,

    /// Path to TLS certificate file for the HTTP server
    #[arg(long = "tls-cert-path", requires = "tls_key_path")]
    pub tls_cert_path: Option<PathBuf>,

    /// Path to TLS private key file for the HTTP server
    #[arg(long = "tls-key-path", requires = "tls_cert_path")]
    pub tls_key_path: Option<PathBuf>,

    /// Path to CA certificate file for mutual TLS on the HTTP server
    #[arg(long = "tls-ca-path", requires = "tls_cert_path")]
    pub tls_ca_path: Option<PathBuf>,

    /// Re-read the HTTP server's certificate, key and CA on this interval,
    /// such as `30s` or `5m` (minimum `1s`).
    ///
    /// New connections use the files once they change, and existing
    /// connections keep the configuration they started with. A file set that
    /// fails to load is logged and the current configuration is kept. Without
    /// it, the files are read once at startup. To revoke a CA, provide a
    /// replacement bundle excluding it. A deleted or empty CA file rejects
    /// every client after two consecutive reloads until a bundle with
    /// certificates loads; a malformed one keeps the previous CA trusted.
    /// An unreadable key or invalid replacement certificate chain also keeps
    /// the previous CA trusted, even if its file is deleted. Restore valid
    /// serving files or stop the host in that case. Close existing connections
    /// to revoke their negotiated trust.
    #[arg(
        long = "tls-reload-interval",
        env = "WASH_TLS_RELOAD_INTERVAL",
        requires = "tls_cert_path",
        value_parser = parse_tls_reload_interval
    )]
    pub tls_reload_interval: Option<Duration>,

    /// Extra CA certificate bundle files (PEM) trusted for outbound HTTPS
    /// requests made by components (`wasi:http` outgoing handler), layered on
    /// top of `--http-client-trust-roots`. Use this to reach hosts behind a
    /// corporate or otherwise private CA.
    ///
    /// Accepts a comma-separated list and/or repeated flags, e.g.
    /// `--http-client-ca-path /etc/wash/ca/corp.pem,/etc/wash/ca/staging.pem`.
    /// Paths must not contain commas.
    #[arg(
        long = "http-client-ca-path",
        env = "WASH_HTTP_CLIENT_CA_PATHS",
        value_delimiter = ','
    )]
    pub http_client_ca_paths: Vec<PathBuf>,

    /// Built-in trust roots for outbound HTTPS requests made by components,
    /// before `--http-client-ca-path` bundles are layered on top.
    /// `webpki-and-native` also trusts the platform store (honouring
    /// `SSL_CERT_FILE`/`SSL_CERT_DIR`); `extra-only` trusts exactly the
    /// configured bundles — the corporate-CA case of pinning a single
    /// private root.
    #[arg(
        long = "http-client-trust-roots",
        env = "WASH_HTTP_CLIENT_TRUST_ROOTS",
        value_enum,
        default_value = "webpki"
    )]
    pub http_client_trust_roots: HttpClientTrustRoots,

    /// Client certificate chain (PEM) presented when a peer requests one
    /// during outbound HTTPS from components.
    ///
    /// The other half of `--http-client-ca-path`: that decides which servers
    /// this host will talk to, this decides who it says it is when one asks.
    /// Host-wide *and* destination-wide: every workload on this host
    /// authenticates as this identity, and it is presented to any peer that
    /// asks for a client certificate, with no per-destination scoping. A
    /// workload whose `allowed_hosts` reaches an arbitrary endpoint can
    /// therefore make the host disclose this certificate to it, so pair this
    /// with an `allowed_hosts` narrow enough to name the services it is for.
    ///
    /// Requires `--http-client-key-path`.
    #[arg(
        long = "http-client-cert-path",
        env = "WASH_HTTP_CLIENT_CERT_PATH",
        requires = "http_client_key_path"
    )]
    pub http_client_cert_path: Option<PathBuf>,

    /// Private key (PEM) for `--http-client-cert-path`.
    #[arg(
        long = "http-client-key-path",
        env = "WASH_HTTP_CLIENT_KEY_PATH",
        requires = "http_client_cert_path"
    )]
    pub http_client_key_path: Option<PathBuf>,

    /// Re-read the client identity on this interval, such as `30s` or `5m`.
    ///
    /// A failed refresh keeps the current credential. This option also checks
    /// certificate-chain expiry. Without it, the identity is read once.
    #[arg(
        long = "http-client-identity-refresh",
        env = "WASH_HTTP_CLIENT_IDENTITY_REFRESH",
        requires = "http_client_cert_path",
        value_parser = wash_runtime::duration::parse_duration
    )]
    pub http_client_identity_refresh: Option<std::time::Duration>,

    /// Host-wide cap on live connections across every workload and surface
    /// combined — pooled HTTP, raw sockets, and inbound published ports.
    ///
    /// Size it for the number of concurrently busy workloads times their burst
    /// concurrency, kept inside the process's file-descriptor limit.
    #[arg(long = "max-connections", env = "WASH_MAX_CONNECTIONS")]
    pub max_connections: Option<usize>,

    /// Address for the probe listener serving `/livez` and `/readyz`.
    ///
    /// Point Kubernetes probes here rather than at `--http-addr`. A TCP probe
    /// against the traffic port cannot tell a wedged host from a busy one — the
    /// kernel answers the handshake either way — and cannot express "full, send
    /// work elsewhere" at all. Unset, no probe listener is started.
    #[arg(long = "probe-addr", env = "WASH_PROBE_ADDR")]
    pub probe_addr: Option<SocketAddr>,

    /// Cap on the TCP connections accepted on `--http-addr` at once.
    ///
    /// Connections, not requests: a keep-alive connection counts while it sits
    /// idle, and one HTTP/2 connection counts once however many streams it
    /// carries. Separate from `--max-connections`, which is what workloads may
    /// hold, because which workload an inbound connection belongs to is unknown
    /// until its first request names one; and from
    /// `--max-inbound-socket-connections-per-workload`, which is a workload's
    /// own published ports rather than this listener.
    ///
    /// Connections past this are closed as soon as they are accepted, so the
    /// host keeps answering rather than going silent. Defaults to a quarter of
    /// the process's descriptor limit.
    #[arg(
        long = "max-http-ingress-connections",
        env = "WASH_MAX_HTTP_INGRESS_CONNECTIONS"
    )]
    pub max_http_ingress_connections: Option<usize>,

    /// Cap on live pooled HTTP and gRPC connections a single workload may
    /// hold, across all authorities it talks to. Idle keep-alive connections
    /// count, so this is really how large a workload's pool may grow.
    #[arg(
        long = "max-outbound-http-connections-per-workload",
        env = "WASH_MAX_OUTBOUND_HTTP_CONNECTIONS_PER_WORKLOAD",
        default_value_t = 128
    )]
    pub max_outbound_http_connections_per_workload: usize,

    /// Cap on raw `wasi:sockets` connections a single workload may hold.
    ///
    /// Refused immediately when reached rather than queued: a guest holds
    /// sockets across yield points, so making it wait for a slot only its own
    /// progress can free would deadlock it against itself.
    #[arg(
        long = "max-outbound-socket-connections-per-workload",
        env = "WASH_MAX_OUTBOUND_SOCKET_CONNECTIONS_PER_WORKLOAD",
        default_value_t = 256
    )]
    pub max_outbound_socket_connections_per_workload: usize,

    /// Cap on inbound published-port connections a single workload may serve
    /// at once. A separate surface from the two above, because a workload
    /// whose inbound traffic consumed its outbound allowance would deadlock
    /// serving requests that need to make outbound calls.
    #[arg(
        long = "max-inbound-socket-connections-per-workload",
        env = "WASH_MAX_INBOUND_SOCKET_CONNECTIONS_PER_WORKLOAD",
        default_value_t = 256
    )]
    pub max_inbound_socket_connections_per_workload: usize,

    /// Host-wide cap on messages being processed at once across every
    /// `wasmcloud:messaging` component on this host.
    ///
    /// A messaging-triggered component gets a fresh instance per message, so
    /// this equally bounds instances. Unset, it is derived from the host's
    /// installed instance and memory limits. A pool of 1000 memories derives 666,
    /// leaving capacity for HTTP-triggered work, warm pools, and long-lived
    /// services; the larger pool an unset `--max-memories` derives from the
    /// machine (9,829 memories on a default Linux) reaches the cap of 4096.
    /// Independent pool overrides can lower that default.
    /// Components also acquire pool resources according to their memory and
    /// table requirements, so compositions can reach a resource limit before
    /// the message cap. Raising `--max-memories` raises the pool; with pooling
    /// disabled the pinned default of 128 stands. Set, the number given is the
    /// message cap, still subject to the installed pool's resource limits.
    //
    // Deliberately no `default_value_t`: a parse-time default is
    // indistinguishable downstream from an operator typing the same number, and
    // `MessagingLimits::resolve` needs to tell them apart to derive from the
    // pool. The default that would go here is documented above instead.
    #[arg(
        long = "wasmcloud-messaging-max-in-flight",
        env = "WASH_WASMCLOUD_MESSAGING_MAX_IN_FLIGHT"
    )]
    pub wasmcloud_messaging_max_in_flight: Option<usize>,

    /// What a component's `max_in_flight` config resolves to when it does not set one,
    /// and the most any single component may ask for.
    ///
    /// A per-component total, unlike `max_concurrency`, which is per warm
    /// instance. A component asking for more than this — or more than
    /// `--wasmcloud-messaging-max-in-flight` — is clamped to it, and the clamp
    /// is logged.
    ///
    /// "Per component" means per component of a deployment, not per replica of
    /// it: replicas that land on the same host share one ceiling, so a
    /// deployment cannot multiply its way past this by scaling out.
    ///
    /// Unset, this is a quarter of whatever `--wasmcloud-messaging-max-in-flight`
    /// resolved to, so the two cannot contradict each other: the pool-derived
    /// 666 of a pool of 1000 linear memories gives 166, the 4096 cap gives
    /// 1024, and the pinned 128 of a host with pooling disabled gives 32.
    #[arg(
        long = "wasmcloud-messaging-max-in-flight-per-component",
        env = "WASH_WASMCLOUD_MESSAGING_MAX_IN_FLIGHT_PER_COMPONENT"
    )]
    pub wasmcloud_messaging_max_in_flight_per_component: Option<usize>,

    /// Total memory on this host that all guests may use (e.g. `8GiB`).
    ///
    /// Unset, it is derived: three quarters of the cgroup limit that would
    /// actually OOM-kill this process, falling back to the machine's total
    /// where there is no cgroup, clamped to 256 MiB..1 TiB. An unset flag means
    /// the derived number, never "unbounded".
    ///
    /// Swap is not part of the derived number. To let guests use swap, set this
    /// (and `--max-process-memory`) explicitly.
    ///
    /// What this bounds is the *total* of every guest's linear memory, which
    /// no other knob does: `--default-heap-memory` bounds one memory and
    /// `--max-memories` bounds a count of slots. Whether it is enforced or
    /// only accounted is `--guest-memory-mode`, which enforces by default.
    //
    // Deliberately no `default_value_t`: a parse-time default is
    // indistinguishable downstream from an operator typing the same number, and
    // the derivation has to tell them apart.
    #[arg(long = "max-guest-memory", env = "WASH_HOST_MAX_GUEST_MEMORY")]
    pub max_guest_memory: Option<String>,

    /// Most memory this whole process may use, guests and host together
    /// (e.g. `48GiB`).
    ///
    /// Measured as the process's real footprint, which counts swapped and
    /// (on macOS) compressed pages that RSS leaves out. On Linux it also
    /// leaves out shared file and shmem pages, such as wasmtime's memory
    /// images, which RSS counts once per mapping. Past it, guest memory
    /// growth and new instances are refused until the footprint falls back
    /// below 95% of it, or holds under the limit without growing for a
    /// minute (memory the host itself retains does not shrink because guests
    /// are refused).
    ///
    /// This is sampled admission control. In-flight allocations, writes into
    /// committed guest memory, and host/plugin buffers can overshoot it.
    /// Leave headroom and use an OS/container limit for a hard boundary.
    ///
    /// Unset, it is 90% of the cgroup limit, or of physical memory where
    /// there is no cgroup, so the host never sets out to use more memory than
    /// the machine has. That matters most where nothing else stops it: macOS
    /// does not OOM-kill an ordinary process, it swaps until the machine
    /// stalls. Failed capacity detection requires an explicit limit or `off`.
    /// `off` (or `none`) holds the process to no limit at all.
    ///
    /// Swap is not part of the derived limit, though the footprint counts
    /// swapped pages. To let the host use swap before refusing guests, set
    /// this explicitly, e.g. to RAM plus the share of swap it may take.
    #[arg(long = "max-process-memory", env = "WASH_HOST_MAX_PROCESS_MEMORY")]
    pub max_process_memory: Option<String>,

    /// Require detectable capacity and a process threshold below it.
    /// Rejects `--max-process-memory off`. This is configuration validation;
    /// OS/container limits are still needed for a hard memory boundary.
    #[arg(long, env = "WASH_HOST_STRICT_PROCESS_MEMORY")]
    pub strict_process_memory: bool,

    /// How `--max-guest-memory` is applied.
    ///
    /// Under `enforce` (the default), a growth past the budget makes the
    /// guest's `memory.grow` return -1 — the same failure it already sees on
    /// hitting `--default-heap-memory` — rather than trapping it.
    ///
    /// `count` charges every guest `memory.grow` to the budget and records
    /// what it would have refused, but allows the growth anyway. Use it to
    /// size a budget: watch the reported high-water mark and `would_refuse`
    /// count, then return to `enforce`. The separate `--max-process-memory`
    /// limit remains enforced in every mode.
    ///
    /// `growth` enforces like `enforce`, but leaves up to 2 MiB of each
    /// memory's first allocation (its initial size) uncharged. Choose it for
    /// hosts packing many small instances.
    ///
    /// Initial memory is mapped lazily and costs only what the guest touches,
    /// which is what `--max-process-memory` measures. Charged at its declared
    /// size, a 1 MiB handler that touches 70 KiB fills the budget fifteen
    /// times faster than it fills the container.
    ///
    /// The trade is overcommit. `--max-process-memory` refuses new instances
    /// and growth once the host is over, but cannot stop admitted instances
    /// writing the initial memory they hold. `--max-initial-guest-memory`
    /// bounds how far that goes.
    ///
    /// `enforce` makes `--max-guest-memory` a real ceiling, so it has to leave
    /// the host room to be a host: wasmtime, compiled module images, NATS, OCI
    /// pulls and HTTP buffers are not charged to this budget but do come out
    /// of the same container limit. An unset budget already reserves a quarter
    /// of the detected limit for them; a budget set to the whole container
    /// limit can be OOM-killed before it ever refuses a guest.
    //
    // Parsed through `parse_guest_memory_mode` rather than plain `value_enum`
    // so a blank value counts as unset, matching the sibling size knobs: a
    // ConfigMap key or `value: ""` reaches clap as `Some("")`, and failing to
    // parse that would refuse to start the host over a variable nobody set.
    #[arg(
        long = "guest-memory-mode",
        env = "WASH_GUEST_MEMORY_MODE",
        value_parser = parse_guest_memory_mode,
        default_value = "enforce"
    )]
    pub guest_memory_mode: GuestMemoryMode,

    /// Under `--guest-memory-mode=growth`, the most initial memory the host
    /// leaves uncharged across all its instances (e.g. `4GiB`).
    ///
    /// This is the overcommit bound: instances may come to write all of it,
    /// and nothing else refuses them once admitted. Past it, a new instance
    /// fails to instantiate, and a running guest's first `memory.grow` of an
    /// empty memory returns -1.
    ///
    /// Unset, it is four times `--max-guest-memory`. Ignored in the other
    /// modes, which charge initial memory to `--max-guest-memory`, and the
    /// host warns if it is set there.
    #[arg(
        long = "max-initial-guest-memory",
        env = "WASH_HOST_MAX_INITIAL_GUEST_MEMORY"
    )]
    pub max_initial_guest_memory: Option<String>,

    /// Ceiling on how large any single guest linear memory may grow
    /// (e.g. `512MiB`).
    ///
    /// This is the pooling allocator's `max_memory_size`. Unset, it stays
    /// wasmtime's own default of 4 GiB — which is what every host has run to
    /// date, and why an instance count has never implied a byte count.
    ///
    /// By default, every slot reserves 4 GiB plus a 32 MiB guard whether or
    /// not anything grows into it. Lowering this below 4 GiB caps guest heaps
    /// but does not shrink the reservation; `--memory-reservation` does. It
    /// cannot go past the reservation: the pooling allocator refuses a ceiling
    /// larger than it, and the host will not start.
    #[arg(long = "default-heap-memory", env = "WASH_DEFAULT_HEAP_MEMORY")]
    pub default_heap_memory: Option<String>,

    /// Roughly the most bytes a guest may copy to the host in one call
    /// (e.g. `256MiB`).
    ///
    /// Also bounds each read the host makes from a future or stream, but not
    /// byte streams it reads directly, such as HTTP bodies and socket writes.
    /// wasmtime's `Store::set_hostcall_fuel`; unset, its default of 128 MiB.
    /// Past it the call traps. The host allocates these bytes outside the
    /// guest memory budget. Unrelated to `--meters fuel`, which counts
    /// instructions.
    #[arg(long = "hostcall-fuel", env = "WASH_HOSTCALL_FUEL")]
    pub hostcall_fuel: Option<String>,

    /// Address space reserved for each guest linear memory (e.g. `1GiB`):
    /// the memory itself, plus the room it may grow into.
    /// Defaults to wasmtime's 4 GiB.
    ///
    /// Each memory's pool slot is this reservation,
    /// followed by `--memory-guard-size` of unmapped guard.
    /// With pooling, a memory never grows past its reservation,
    /// so the default pool's `--default-heap-memory` is lowered to it.
    /// Without pooling, wasmtime may relocate a memory to grow beyond it;
    /// the guest and process memory budgets still apply.
    ///
    /// At 4 GiB, the reservation covers a 32-bit dynamic index, and the guard
    /// covers many constant offsets. Larger offsets still need bounds checks.
    /// Smaller fits more memories in the address space
    /// (about 16,000 fit at 4 GiB), and costs:
    ///
    /// SECURITY: it moves an isolation boundary. A smaller reservation puts
    /// sibling memories within a 32-bit dynamic index's reach. Isolation relies
    /// more on software bounds checks, whose bugs could expose another guest's
    /// memory. This reduces defense in depth.
    ///
    /// Speed: more explicit bounds checks can slow guest memory access.
    /// The host warns at startup when the layout is below the defaults.
    #[arg(long = "memory-reservation", env = "WASH_HOST_MEMORY_RESERVATION")]
    pub memory_reservation: Option<String>,

    /// Unmapped guard after each guest memory's reservation (e.g. `64KiB`),
    /// never accessible to a guest. Defaults to wasmtime's 32 MiB.
    ///
    /// It separates one memory's reservation from the next, and is not part of
    /// either: a slot is `--memory-reservation` plus this. It catches an access
    /// whose constant offset carries it past the reservation, so wasmtime can
    /// skip checking those offsets.
    ///
    /// Smaller shrinks each slot and protects fewer constant offsets, requiring
    /// more explicit bounds checks, including at `0`.
    #[arg(long = "memory-guard-size", env = "WASH_HOST_MEMORY_GUARD_SIZE")]
    pub memory_guard_size: Option<String>,

    /// Linear memories the pooling allocator keeps room for, whatever
    /// triggers them, and with them the fiber stacks, component instances and
    /// GC heaps it admits, one count for all: a component instance of the
    /// usual shape takes one of each.
    ///
    /// Unset, this uses the `--core-instances` count when that is given.
    /// Otherwise it is derived from the machine: half the usable address
    /// space and at most 90% of `vm.max_map_count`, allowing six mappings per
    /// warm component (two for its stack, four for its memory; two with
    /// copy-on-write images off, `WASMTIME_MEMORY_INIT_COW=false`). The floor is
    /// 1000, which Windows, 32-bit targets, and Linux with strict overcommit
    /// accounting or a finite data-size limit keep: there the stack and
    /// table pools are committed at startup rather than reserved, 2.6 GiB at
    /// the floor (on Windows only the tables are, about 625 MiB), and
    /// `--set-max-memories-from-memory-precommit-limit` is how such a host
    /// asks to be sized past it. With a 65,530 mapping limit and 47-bit
    /// address space, Linux derives 9,829 memories.
    ///
    /// Multiplied by one memory's reservation (4 GiB plus a 32 MiB guard,
    /// whatever `--default-heap-memory` is) it is the pool's address-space
    /// reservation, so it is the knob that sizes the pool. The core-instance
    /// and table totals are multiples of it, since a component spends several
    /// of each and neither reserves anything; `WASMTIME_POOLING_TOTAL_*` set
    /// any total on its own.
    #[arg(long = "max-memories", env = "WASH_MAX_MEMORIES")]
    pub max_memories: Option<u32>,

    /// Core instances (WebAssembly core modules) the pooling allocator admits
    /// at once. A component is several: a Rust HTTP handler is four, a
    /// Componentize-Go one five, and a composition adds every member's.
    ///
    /// Unset, this is sixteen per memory of `--max-memories`, which a
    /// component of the usual shape never fills, so that the linear memories
    /// are what a full pool runs out of first. Set alone, it sizes
    /// `--max-memories` to the same count, the pool it sized before that flag
    /// existed, with a warning at startup to move to `--max-memories`. Set
    /// beside `--max-memories`, both are installed as given, with a warning
    /// at startup when they do not match. A core instance reserves nothing,
    /// so this is a counter, not a memory budget.
    /// `WASMTIME_POOLING_TOTAL_CORE_INSTANCES` overrides it, as it does every
    /// total.
    #[arg(long = "core-instances", env = "WASH_CORE_INSTANCES")]
    pub core_instances: Option<u32>,

    /// Set `--max-memories` from the memory precommit limit on a platform
    /// that precommits the stack and table pools, instead of keeping 1000.
    ///
    /// wasmtime's pooling allocator is three pools, all sized by
    /// `--max-memories`: the linear memories, whose 4 GiB reservations are
    /// address space and never committed, and the fiber stacks (2 MiB each)
    /// and tables (four of 160 KiB per memory), which are mapped read-write
    /// when the engine is built (on Windows, only the tables; stacks are
    /// mapped as they are used). Most kernels charge nothing for those
    /// mappings until a page is touched. Windows, Linux with
    /// `vm.overcommit_memory=2` and a process under a finite `RLIMIT_DATA`
    /// precommit them: the whole mapping is charged against the limit on
    /// such memory (`CommitLimit` in `/proc/meminfo`, `RLIMIT_DATA`, or RAM
    /// plus page file on Windows) the moment it is made, about 2.6 MiB per
    /// memory on Linux and 640 KiB on Windows, touched or not. So on those
    /// platforms an unset `--max-memories` stays at 1000 (2.6 GiB on Linux)
    /// rather than the machine's derived count (25 GiB at a default Linux's
    /// 9,829).
    ///
    /// With this on, the host instead works out how many memories' stacks
    /// and tables fit in a quarter of that precommit limit (capped by the
    /// container's limit, or by physical memory where there is none, so swap
    /// and the page file never raise it), at the sizes the pool will install:
    /// `WASMTIME_POOLING_TABLE_ELEMENTS` sizes each table, and a
    /// `WASMTIME_POOLING_TOTAL_STACKS` or `WASMTIME_POOLING_TOTAL_TABLES`
    /// total comes off the top rather than growing with the count. It takes
    /// the smallest of that, the address-space bound and the mapping bound,
    /// never below 1000: the same rule every other platform follows. The
    /// quarter is fixed, like the other derivation shares, because the
    /// commit limit is shared with every other process and with this host's
    /// own heap; a host that wants another count sets `--max-memories`.
    /// Elsewhere, and whenever `--max-memories` or `--core-instances` is set
    /// (either one turns the derivation off), this changes nothing.
    #[arg(
        long = "set-max-memories-from-memory-precommit-limit",
        env = "WASH_SET_MAX_MEMORIES_FROM_MEMORY_PRECOMMIT_LIMIT",
        default_value_t = false
    )]
    pub max_memories_from_memory_precommit_limit: bool,

    /// How long a pooled HTTP connect waits for a slot before failing with a
    /// connect timeout (e.g. `5s`, `500ms`).
    ///
    /// Only the HTTP surface waits — see
    /// `--max-outbound-socket-connections-per-workload`. A component's own
    /// `connect-timeout` bounds its request independently, so this only
    /// decides how long an attempt nothing is waiting on may camp on a slot.
    #[arg(
        long = "http-connection-wait",
        env = "WASH_HTTP_CONNECTION_WAIT",
        value_parser = wash_runtime::duration::parse_duration
    )]
    pub http_connection_wait: Option<Duration>,

    /// Enable same-host local routing: an outgoing HTTP request matching a
    /// co-located workload's `localRoute` interface config (`host`, or
    /// `host/path` for a prefix) is served in-memory by that workload instead
    /// of egressing to the network.
    ///
    /// One of two keys: this flag alone makes nothing locally reachable — each
    /// workload must also declare its own `localRoute` entries. Hostnames
    /// published only via `host`/`host-aliases` are never short-circuited, and
    /// `localRoute` names are never reachable from the network.
    ///
    /// SECURITY: a `localRoute` is a claim, not a proof of ownership. Any
    /// workload on this host may claim any hostname — including a public one it
    /// has nothing to do with — and will then receive its neighbours' requests
    /// to that name. Because dispatch is in-memory there is no TLS: an
    /// `https://` request to a claimed name is handed over in plaintext,
    /// certificate never checked. The caller's allowed_hosts does not help,
    /// since the caller legitimately lists the name it means to reach. Enable
    /// only where every workload on the host is equally trusted.
    ///
    /// Locally routed calls also bypass ingress middleware (auth, rate limits,
    /// mesh mTLS, network policy). allowed_hosts is still enforced first.
    #[arg(
        long = "http-local-routing",
        env = "WASH_HTTP_LOCAL_ROUTING",
        default_value_t = false
    )]
    pub http_local_routing: bool,

    /// Enable WASI WebGPU support
    #[cfg(all(
        not(target_os = "windows"),
        not(target_arch = "s390x"),
        feature = "wasi-webgpu"
    ))]
    #[arg(long = "wasi-webgpu", default_value_t = false)]
    pub wasi_webgpu: bool,

    /// Enable WASI TLS support (`wasi:tls`, client connections) for components
    /// and host component plugins. Without a plugin `tls` grant, handshakes
    /// trust the public webpki roots only, not `--http-client-ca-path` or
    /// `--http-client-trust-roots`
    #[cfg(feature = "wasi-tls")]
    #[arg(long = "wasi-tls", default_value_t = false)]
    pub wasi_tls: bool,

    /// PostgreSQL connection URL for the wasmcloud:postgres plugin
    /// (e.g. postgres://user:pass@bouncer:6432?sslmode=require&pool_size=10&max_result_bytes=67108864)
    #[arg(
        long = "postgres-url",
        env = "WASH_POSTGRES_URL",
        hide_env_values = true,
        value_parser = SecretUrlParser
    )]
    pub postgres_url: Option<url::Url>,

    /// Allow insecure OCI registries: when a component pull fails over HTTPS,
    /// retry it over plain HTTP (e.g. an in-cluster registry that serves no
    /// TLS). Registries that do serve TLS are unaffected — HTTPS is always
    /// attempted first.
    #[arg(long = "allow-insecure-registries", default_value_t = false)]
    pub allow_insecure_registries: bool,

    /// Extra CA certificate bundle files (PEM) trusted when pulling from OCI
    /// registries: for a registry behind a private or in-cluster CA that
    /// neither the OS trust store nor SSL_CERT_FILE / SSL_CERT_DIR covers.
    /// Applies to every pull this host makes: workload components, host
    /// component plugins, and washlet artifacts alike.
    ///
    /// Prefer this to `--allow-insecure-registries`, which does not relax
    /// verification but replaces it: that flag switches every registry to
    /// plain HTTP, so credentials travel in the clear and no certificate is
    /// checked at all.
    ///
    /// Accepts a comma-separated list and/or repeated flags. Paths must not
    /// contain commas.
    #[arg(long = "oci-ca-path", env = "WASH_OCI_CA_PATHS", value_delimiter = ',')]
    pub oci_ca_paths: Vec<PathBuf>,

    /// Host paths no workload's `hostPath` volume may lie inside or contain,
    /// on top of the ones this host reserves itself: every credential and CA
    /// file its flags name, its OCI cache, the `configs:`/`secrets:` catalog
    /// sources, and the configuration files it read. Name anything else that holds a
    /// credential, such as a file a plugin's config points at.
    ///
    /// Accepts a comma-separated list and/or repeated flags. Paths must not
    /// contain commas.
    #[arg(
        long = "reserved-host-path",
        env = "WASH_RESERVED_HOST_PATHS",
        value_delimiter = ','
    )]
    pub reserved_host_paths: Vec<PathBuf>,

    /// Directories a workload's `hostPath` volume may lie within. A volume is
    /// judged by its canonical path, so `..` and symlinks cannot step outside
    /// one. With none, no `hostPath` volume is permitted.
    ///
    /// Even inside one, a volume is refused if it exposes a reserved host
    /// path, a directory a host plugin mounts as a volume, a kernel filesystem
    /// such as `/proc`, `/sys` or `/dev`, or the `emptyDir` scratch root.
    ///
    /// This is a host-wide guardrail, not a multi-tenant storage policy: every
    /// workload on the host may mount any directory listed here. Accepts a
    /// comma-separated list and/or repeated flags. Paths must not contain
    /// commas.
    #[arg(
        long = "allowed-host-path",
        env = "WASH_ALLOWED_HOST_PATHS",
        value_delimiter = ','
    )]
    pub allowed_host_paths: Vec<PathBuf>,

    /// Where `emptyDir` volumes live. Defaults to `wasmcloud/scratch` under
    /// the user's cache directory. On Unix, the root must be owned by the host
    /// user with private permissions (0700). Choose a trusted parent directory
    /// that other users cannot modify. Symlinks at the root are refused.
    ///
    /// The host claims a directory of its own here, removes each workload's
    /// scratch when the workload stops, and at startup removes what hosts that
    /// are no longer running left behind. No `hostPath` volume may lie inside
    /// it or contain it.
    #[arg(long = "scratch-root", env = "WASH_SCRATCH_ROOT")]
    pub scratch_root: Option<PathBuf>,

    /// How long to keep serving after a shutdown signal, before stopping.
    ///
    /// A pod leaves its Service when Kubernetes marks it Terminating, but that
    /// removal takes time to reach every kube-proxy, and a host that stops the
    /// moment it is signalled refuses the requests still in flight toward it.
    /// This is that gap: readiness reports the host as gone, and it keeps
    /// answering until the delay is up.
    ///
    /// Must fit inside `terminationGracePeriodSeconds` alongside the command
    /// drain that follows it, or the kernel ends the process mid-drain. Zero
    /// stops immediately, which is what a developer pressing Ctrl-C wants.
    #[arg(
        long = "drain-delay",
        env = "WASH_DRAIN_DELAY",
        value_parser = wash_runtime::duration::parse_duration,
        default_value = "0s"
    )]
    pub drain_delay: Duration,

    /// Timeout for pulling artifacts from OCI registries
    #[arg(long = "registry-pull-timeout", value_parser = wash_runtime::duration::parse_duration, default_value = "30s")]
    pub registry_pull_timeout: Duration,

    /// The largest component this host pulls from an OCI registry, for
    /// workloads and host plugins alike (e.g. `512MiB`).
    ///
    /// A pull holds the whole component in memory, so this bounds what one
    /// registry can make the host allocate. Unset, it is 256 MiB.
    #[arg(
        long = "max-oci-component-size",
        env = "WASH_HOST_MAX_OCI_COMPONENT_SIZE"
    )]
    pub max_oci_component_size: Option<String>,

    /// The directory to use for caching OCI artifacts
    #[arg(long = "oci-cache-dir")]
    pub oci_cache_dir: Option<PathBuf>,

    /// How long the host keeps an entry of its OCI cache, counted from when
    /// the entry was written (e.g. `24h` or `30d`).
    ///
    /// Every five minutes the host deletes entries older than this, even
    /// while workloads use them. The next start that needs a deleted image
    /// downloads it again (`IfNotPresent`, `Always`) or fails (`Never`).
    /// Unset, the age is one hour. A longer age spares those downloads and
    /// lets `Never` workloads keep starting offline, at the cost of keeping
    /// images the host no longer runs until they reach the age.
    #[arg(
        long = "oci-cache-max-age",
        env = "WASH_HOST_OCI_CACHE_MAX_AGE",
        value_parser = parse_oci_cache_max_age
    )]
    pub oci_cache_max_age: Option<Duration>,

    /// How many workloads this host pulls and compiles at once.
    ///
    /// Each start it admits ends in a compile that spreads over every core the
    /// host can see, so this is a floor on what a burst of starts takes from
    /// the cores serving HTTP and NATS, not a ceiling. Cap the compiles
    /// themselves with `RAYON_NUM_THREADS` or `WASMTIME_PARALLEL_COMPILATION=false`.
    /// Defaults to one fewer than the host can see, at most 4; lower it on a
    /// host that must stay responsive while it starts things.
    #[arg(long = "max-concurrent-starts", env = "WASH_MAX_CONCURRENT_STARTS")]
    pub max_concurrent_starts: Option<usize>,

    /// Enable WASI OpenTelemetry plugin
    #[arg(long = "wasi-otel", default_value_t = false)]
    pub wasi_otel: bool,

    /// Let workloads and plugins reach the machine's own loopback through
    /// `host.wasmcloud.internal`.
    ///
    /// Off by default. HTTP-only access to `localhost` or a loopback literal
    /// needs an exact HTTP(S) URL in `allowedHosts`, including its effective
    /// port. It grants no raw socket access to the host. For the reserved name,
    /// a guest also needs its own `allowedHostLoopbackPorts` entry
    /// naming the port, so neither the operator nor the workload author can
    /// open this door alone. HTTP and gRPC also need `allowedHosts` to permit
    /// the request's scheme, host, and port. For raw sockets, `127.0.0.1` keeps meaning the
    /// guest's own virtual network.
    #[arg(long = "allow-host-loopback", default_value_t = false)]
    pub allow_host_loopback: bool,

    /// How the egress policy is applied, to raw sockets and to the addresses
    /// a guest's `wasi:http` requests resolve to.
    ///
    /// `enforce` (the default) refuses a connection the policy does not permit:
    /// a workload reaches only what its `allowedHosts` declares. An entry
    /// permits an address by naming it (a literal IP, or `*`) or by naming a
    /// host the workload itself resolved into it — see
    /// `--ip-name-lookup-grant-lifetime`.
    ///
    /// `count` evaluates the policy, records what it would refuse in the
    /// `would_deny` counters, and allows the connection anyway — range
    /// refusals included, not only a missing `allowedHosts` entry.
    #[arg(long = "socket-egress", value_enum, default_value = "enforce")]
    pub socket_egress: SocketEgressMode,

    /// How long an address a workload resolved stays connectable under an
    /// `allowedHosts` entry naming the host it resolved. Unset (the default),
    /// it stays connectable for as long as the workload's store remembers the
    /// lookup, even after the name has moved off that address. Set one where
    /// addresses are reused, such as pod IPs.
    ///
    /// A raw socket carries no name, so `allowedHosts: [db.internal:5432]`
    /// permits a socket only to an address a `wasi:sockets` lookup of
    /// `db.internal` handed that workload, on that port. With a lifetime set,
    /// only for this long after the lookup: not a DNS TTL, since the resolver
    /// returns none. A workload that caches an address longer must then
    /// resolve again before a new connect or datagram; open connections are
    /// unaffected. `0s` turns name entries off for sockets.
    ///
    /// The grant is the address, not the server: two names behind one address
    /// are indistinguishable, and a name that resolves to another private
    /// service grants that service unless `--deny-private-ranges` is set.
    //
    // A blank value counts as unset, as for `--guest-memory-mode`. The full
    // path keeps clap from reading `Option` as "may be omitted": the parser
    // itself turns a blank value into `None`.
    #[arg(
        long = "ip-name-lookup-grant-lifetime",
        env = "WASH_IP_NAME_LOOKUP_GRANT_LIFETIME",
        value_parser = parse_ip_name_lookup_grant_lifetime,
        default_value = "",
        hide_default_value = true
    )]
    pub ip_name_lookup_grant_lifetime: std::option::Option<Duration>,

    /// Deny outbound connections to loopback, link-local (including the cloud
    /// metadata address), multicast, and documentation ranges — including
    /// whatever DNS returned for a permitted name.
    //
    // Takes an optional value, unlike the default-off toggles above: presence
    // alone cannot express "off" for something whose default is on. The bare
    // flag still means `true`.
    #[arg(
        long = "deny-special-ranges",
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub deny_special_ranges: bool,

    /// Deny outbound connections to private ranges (RFC1918, ULA, CGNAT).
    /// Off by default: reaching a sibling service on a private address is the
    /// ordinary in-cluster case.
    #[arg(long = "deny-private-ranges", default_value_t = false)]
    pub deny_private_ranges: bool,

    /// Let declared ports with `publish` bind a real address.
    ///
    /// Off by default. Without it, a declaration that sets `publish` fails its
    /// start instead of running unexposed, so a manifest that expects a
    /// reachable port never quietly gets an unreachable one. A guest can
    /// always bind ports inside its own virtual network.
    #[arg(
        long = "publish-ports",
        env = "WASH_PUBLISH_PORTS",
        default_value_t = false
    )]
    pub publish_ports: bool,

    /// Address published ports bind. Defaults to loopback rather than
    /// `0.0.0.0`, so exposing a port to the network means naming the
    /// interface.
    #[arg(
        long = "publish-bind-address",
        env = "WASH_PUBLISH_BIND_ADDRESS",
        default_value = "127.0.0.1"
    )]
    pub publish_bind_address: std::net::IpAddr,

    /// Range a published port must fall in, such as `31000-32767`. Unset
    /// allows any port the OS grants.
    #[arg(
        long = "publish-port-range",
        env = "WASH_PUBLISH_PORT_RANGE",
        value_parser = parse_port_range
    )]
    pub publish_port_range: Option<(u16, u16)>,

    /// How long an accepted connection on a published port waits for the
    /// guest's listener before it is reset. Covers cold start and a
    /// supervised restart.
    #[arg(
        long = "publish-readiness-timeout",
        env = "WASH_PUBLISH_READINESS_TIMEOUT",
        value_parser = parse_publish_readiness_timeout,
        default_value = "5s"
    )]
    pub publish_readiness_timeout: Duration,

    /// Connections one published port serves at once.
    #[arg(
        long = "publish-max-connections",
        env = "WASH_PUBLISH_MAX_CONNECTIONS",
        default_value_t = 256
    )]
    pub publish_max_connections: usize,

    /// NATS the `wasmcloud:nats` plugin's bindings dial when the host's own
    /// declaration for a binding names no `servers`.
    ///
    /// Defaults to `--data-nats-url`, so a workload on the cluster's own NATS
    /// needs no address in its manifest and the same manifest runs in dev and
    /// on a cluster. Set this when the NATS a workload talks to is not the one
    /// backing the host's data plane.
    ///
    /// The data-plane fallback also carries the host's `--data-nats-tls-*`
    /// material, so a TLS-fronted cluster NATS works with no per-binding
    /// configuration. Setting this flag switches the fallback to address
    /// only — the data plane's certificates say nothing about another NATS —
    /// and it carries no grant either way: a binding that inherits it still
    /// reaches nothing until the host grants it something.
    #[arg(
        long = "wasmcloud-nats-url",
        env = "WASH_WASMCLOUD_NATS_URL",
        hide_env_values = true
    )]
    pub wasmcloud_nats_url: Option<String>,

    /// Removed: the policy is `workloadConfig` on the `host.plugins` entry.
    ///
    /// Hidden, and kept only to fail loudly. Dropping the arg outright makes
    /// clap reject the *flag*, but `WASH_WASMCLOUD_NATS_WORKLOAD_CONFIG` in a
    /// pod spec would simply stop being read — and a host that quietly stops
    /// enforcing `deny` is the one failure this whole mechanism exists to
    /// prevent.
    #[arg(
        long = "wasmcloud-nats-workload-config",
        env = "WASH_WASMCLOUD_NATS_WORKLOAD_CONFIG",
        hide = true
    )]
    pub removed_wasmcloud_nats_workload_config: Option<String>,

    /// Enable additional wasm proposals on the engine. Accepts a comma-separated
    /// list and/or repeated flags, e.g. `--wasm-proposal gc,threads`. Accepted
    /// names: component-model-async, component-model-map,
    /// component-model-threading, gc, exception-handling, wide-arithmetic,
    /// threads, tail-call.
    #[arg(
        long = "wasm-proposal",
        env = "WASH_WASM_PROPOSALS",
        value_delimiter = ','
    )]
    pub wasm_proposals: Vec<WasmProposal>,

    /// Load a host component plugin providing a host capability from its own supervised store.
    ///
    /// A WebAssembly component served to every workload that imports its
    /// interface. Repeatable; separate multiple with `;` or repeat the flag.
    /// Requires a wash build with the `host-component-plugins` feature. Each
    /// value is comma-separated `key=value` fields — required `id` and exactly
    /// one of `image`/`file`:
    ///   id=<name>,image=<oci-ref>[,pull=always|ifNotPresent|never][,max-restarts=N][,digest=sha256:..]
    ///   id=<name>,file=<path>[,max-restarts=N]
    // The syntax above is `--help` text, not HTML or links.
    #[allow(rustdoc::invalid_html_tags, rustdoc::broken_intra_doc_links)]
    #[arg(
        long = "host-plugin",
        env = "WASH_HOST_PLUGINS",
        value_delimiter = ';',
        value_parser = parse_host_plugin_spec
    )]
    pub host_plugins: Vec<wash_runtime::plugin::ComponentPluginSpec>,

    /// Load component plugins declared in the project's own `.wash` config
    /// without asking.
    ///
    /// The project config comes with the directory `wash host` runs in, which
    /// may be a cloned repository or a template. Without this flag, an
    /// interactive run asks before loading any component plugin it declares
    /// and a non-interactive run refuses. Plugins from `--user-config` or
    /// `--host-plugin` are never asked about.
    #[cfg(feature = "host-component-plugins")]
    #[arg(long = "trust-project-plugins", env = "WASH_TRUST_PROJECT_PLUGINS")]
    pub trust_project_plugins: bool,

    /// Username for authenticating to the registry when pulling host component
    /// plugins. Pair with `--host-plugin-registry-password`. Read from the
    /// environment so the credential never appears in a `--host-plugin` arg or
    /// the pod spec — in Kubernetes, source it from a Secret via `secretKeyRef`
    /// on the host container. When unset, plugin pulls fall back to the ambient
    /// docker credential helper (e.g. a mounted imagePullSecret) and then
    /// anonymous access. Applies to host-component-plugin pulls only; workload
    /// components authenticate with their own per-workload image pull secret.
    #[cfg(feature = "host-component-plugins")]
    #[arg(
        long = "host-plugin-registry-user",
        env = "WASH_HOST_PLUGIN_REGISTRY_USER",
        hide_env_values = true,
        requires = "host_plugin_registry_password"
    )]
    pub host_plugin_registry_user: Option<String>,

    /// Password paired with `--host-plugin-registry-user` /
    /// `WASH_HOST_PLUGIN_REGISTRY_USER`. Both are required together.
    #[cfg(feature = "host-component-plugins")]
    #[arg(
        long = "host-plugin-registry-password",
        env = "WASH_HOST_PLUGIN_REGISTRY_PASSWORD",
        hide_env_values = true,
        requires = "host_plugin_registry_user"
    )]
    pub host_plugin_registry_password: Option<String>,
}

/// Ask before loading component plugins that the project's own config
/// declares.
///
/// `wash host` merges the `.wash` config of the directory it runs in, so a
/// cloned repository or template can declare a plugin that mounts the user's
/// home directory and may reach any host. Every component plugin is asked
/// about, not only those with certain fields: a plugin loads code from that
/// directory into the host and links it against the host's native plugins,
/// and its inline `config` or `configFrom` alone can read environment
/// variables and hand a native client a server to send them to. The user's
/// own config file is not asked about, even when it is also the project
/// config.
///
/// # Errors
///
/// The user declines, or the run is non-interactive, in which case
/// `--trust-project-plugins` is the way to accept.
#[cfg(feature = "host-component-plugins")]
fn confirm_project_plugins(ctx: &CliContext, project_dir: &std::path::Path) -> anyhow::Result<()> {
    let path = crate::config::locate_project_config(project_dir);
    if !path.is_file() {
        return Ok(());
    }
    let user_config = ctx.user_config_path();
    if let (Ok(project), Ok(user)) = (path.canonicalize(), user_config.canonicalize())
        && project == user
    {
        return Ok(());
    }
    let project = crate::config::load_config_from_file(&path)?;
    let requests = project_plugin_requests(&project.host())?;
    if requests.is_empty() {
        return Ok(());
    }
    let summary = requests.join("\n");
    let location = path.display();
    if ctx.is_non_interactive() {
        bail!(
            "{location} declares host plugins, which run code from this project inside the host:\n{summary}\n\
             Refusing to load them without a prompt. Pass --trust-project-plugins \
             (WASH_TRUST_PROJECT_PLUGINS=true) if you trust this project, or move the \
             entries to your user config."
        );
    }
    let accepted = ctx.request_confirmation_defaulting_to_no(format!(
        "{location} declares host plugins, which run code from this project inside the host:\n{summary}\n\
         Load them?"
    ))?;
    if !accepted {
        bail!("refused to load host plugins declared in {location}");
    }
    Ok(())
}

/// One line per component plugin in `host`: its id, where its code comes
/// from, and what the entry gives it beyond running.
#[cfg(feature = "host-component-plugins")]
fn project_plugin_requests(host: &crate::config::HostConfig) -> anyhow::Result<Vec<String>> {
    Ok(host
        .component_plugins()?
        .into_iter()
        .map(|plugin| {
            let source = match (&plugin.source.file, &plugin.source.image) {
                (Some(file), _) => file.display().to_string(),
                (None, Some(image)) => image.clone(),
                (None, None) => String::new(),
            };
            let grants = plugin.requested_grants();
            let grants = if grants.is_empty() {
                "no host access".to_string()
            } else {
                grants.join(", ")
            };
            format!("  {} ({source}): {grants}", plugin.id)
        })
        .collect())
}

/// clap value parser for `--host-plugin`: parse one spec, flattening the
/// `anyhow` error chain into the `String` clap wants.
/// Parses a URL that may carry credentials. clap's default parser error
/// repeats the raw input, so this one reports only the argument and the reason.
#[derive(Clone)]
struct SecretUrlParser;

impl clap::builder::TypedValueParser for SecretUrlParser {
    type Value = url::Url;

    fn parse_ref(
        &self,
        _cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let arg = arg.map_or_else(|| "...".to_string(), |a| a.to_string());
        let invalid = |reason: &dyn std::fmt::Display| {
            clap::Error::raw(
                clap::error::ErrorKind::ValueValidation,
                format!("invalid URL for '{arg}': {reason}\n"),
            )
        };
        let value = value.to_str().ok_or_else(|| invalid(&"not valid UTF-8"))?;
        url::Url::parse(value).map_err(|e| invalid(&e))
    }
}

fn parse_host_plugin_spec(s: &str) -> Result<wash_runtime::plugin::ComponentPluginSpec, String> {
    s.parse().map_err(|e: anyhow::Error| format!("{e:#}"))
}

/// Resolve explicit registry credentials for host-component-plugin pulls from
/// the CLI/env `(user, password)` pair. The two are required together (clap
/// `requires`); a lone half — reachable only defensively — is treated as no
/// credentials, leaving the pull to fall back to the docker credential helper
/// and then anonymous.
#[cfg(feature = "host-component-plugins")]
fn host_plugin_registry_credentials(
    user: Option<&str>,
    password: Option<&str>,
) -> Option<(String, String)> {
    match (user, password) {
        (Some(user), Some(password)) => Some((user.to_string(), password.to_string())),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => None,
    }
}

/// How one NATS connection authenticates, from its flags.
fn nats_auth(
    credentials: &Option<PathBuf>,
    nkey: &Option<PathBuf>,
    token_file: &Option<PathBuf>,
    user: &Option<String>,
    password_file: &Option<PathBuf>,
    jwt_as_token: bool,
) -> wash_runtime::washlet::NatsAuth {
    let mut auth = wash_runtime::washlet::NatsAuth::default();
    auth.credentials = credentials.clone();
    auth.nkey = nkey.clone();
    auth.token_file = token_file.clone();
    auth.user = user.clone();
    auth.password_file = password_file.clone();
    auth.hook = jwt_as_token.then(wash_runtime::washlet::AuthHook::jwt_as_token);
    auth
}

impl HostCommand {
    /// The publishing settings the `--publish-*` flags describe.
    fn publish_config(&self) -> wash_runtime::host::ports::PublishConfig {
        wash_runtime::host::ports::PublishConfig {
            enabled: self.publish_ports,
            bind_address: self.publish_bind_address,
            port_range: self.publish_port_range,
            max_connections_per_port: self.publish_max_connections,
            readiness_timeout: self.publish_readiness_timeout,
            ..Default::default()
        }
    }

    fn cluster_host_builder(&self) -> anyhow::Result<wash_runtime::washlet::ClusterHostBuilder> {
        let builder = wash_runtime::washlet::ClusterHostBuilder::default();
        match &self.host_id {
            Some(id) => builder.with_host_id(id).context("invalid host ID"),
            None => Ok(builder),
        }
    }

    /// `--hostcall-fuel` as the engine takes it; `None` keeps wasmtime's
    /// default.
    fn hostcall_fuel(&self) -> anyhow::Result<Option<std::num::NonZeroUsize>> {
        wash_runtime::engine::host_memory::parse_hostcall_fuel(self.hostcall_fuel.as_deref())
            .map_err(|e| anyhow::anyhow!("invalid hostcall-fuel: {e}"))
    }

    /// How the scheduler connection authenticates.
    fn scheduler_nats_auth(&self) -> wash_runtime::washlet::NatsAuth {
        nats_auth(
            &self.scheduler_nats_creds,
            &self.scheduler_nats_nkey,
            &self.scheduler_nats_token_file,
            &self.scheduler_nats_user,
            &self.scheduler_nats_password_file,
            self.scheduler_nats_jwt_as_token,
        )
    }

    /// How the data connection authenticates.
    fn data_nats_auth(&self) -> wash_runtime::washlet::NatsAuth {
        nats_auth(
            &self.data_nats_creds,
            &self.data_nats_nkey,
            &self.data_nats_token_file,
            &self.data_nats_user,
            &self.data_nats_password_file,
            self.data_nats_jwt_as_token,
        )
    }

    fn scheduler_nats_options(
        &self,
        host_id: &str,
    ) -> wash_runtime::washlet::NatsConnectionOptions {
        let mut options = wash_runtime::washlet::NatsConnectionOptions::default()
            .with_name(format!("host:{host_id}"))
            .with_auth(self.scheduler_nats_auth())
            .with_tls_first(self.scheduler_nats_tls_first)
            .with_ignore_discovered_servers(self.nats_ignore_discovered_servers);
        options.tls_ca = self.scheduler_nats_tls_ca.clone();
        options.tls_cert = self.scheduler_nats_tls_cert.clone();
        options.tls_key = self.scheduler_nats_tls_key.clone();
        options
    }

    fn data_nats_options(&self, host_id: &str) -> wash_runtime::washlet::NatsConnectionOptions {
        let mut options = wash_runtime::washlet::NatsConnectionOptions::default()
            .with_name(format!("host:{host_id}:data"))
            .with_auth(self.data_nats_auth())
            .with_tls_first(self.data_nats_tls_first)
            .with_ignore_discovered_servers(self.nats_ignore_discovered_servers);
        options.tls_ca = self.data_nats_tls_ca.clone();
        options.tls_cert = self.data_nats_tls_cert.clone();
        options.tls_key = self.data_nats_tls_key.clone();
        options
    }

    fn with_workload_nats_plugins(
        &self,
        builder: wash_runtime::washlet::ClusterHostBuilder,
        max_guest_memory: u64,
    ) -> anyhow::Result<wash_runtime::washlet::ClusterHostBuilder> {
        let builder = builder.with_plugin(Arc::new(
            plugin::wasmcloud_nats::WasmcloudNats::new()
                // Subscription backlogs share the host's guest-memory budget.
                .with_memory_budget(max_guest_memory)
                .with_ignore_discovered_servers(self.nats_ignore_discovered_servers)
                .with_lattice_prefixes(vec![
                    format!("{}.", wash_runtime::washlet::HOST_API_PREFIX),
                    format!("{}.", wash_runtime::washlet::OPERATOR_API_PREFIX),
                ]),
        ))?;
        #[cfg(feature = "wasm_component_model_implements")]
        let builder = builder
            .with_multiplexed_plugins_ignoring_discovered(self.nats_ignore_discovered_servers)?;
        Ok(builder)
    }

    /// Every path this host reads credentials or configuration from, which no
    /// workload volume may expose.
    fn reserved_paths(
        &self,
        config: &crate::config::Config,
        ctx: &CliContext,
        bindings: &plugin::PluginBindings,
    ) -> anyhow::Result<Vec<PathBuf>> {
        let project_dir = ctx.project_dir();
        let mut paths: Vec<PathBuf> = [
            &self.scheduler_nats_creds,
            &self.scheduler_nats_nkey,
            &self.scheduler_nats_token_file,
            &self.scheduler_nats_password_file,
            &self.scheduler_nats_tls_ca,
            &self.scheduler_nats_tls_cert,
            &self.scheduler_nats_tls_key,
            &self.data_nats_creds,
            &self.data_nats_nkey,
            &self.data_nats_token_file,
            &self.data_nats_password_file,
            &self.data_nats_tls_ca,
            &self.data_nats_tls_cert,
            &self.data_nats_tls_key,
            &self.tls_cert_path,
            &self.tls_key_path,
            &self.tls_ca_path,
            &self.http_client_cert_path,
            &self.http_client_key_path,
            // Writable, and what it caches is loaded as plugin code.
            &self.oci_cache_dir,
        ]
        .into_iter()
        .flatten()
        .cloned()
        .chain(self.http_client_ca_paths.iter().cloned())
        .chain(self.oci_ca_paths.iter().cloned())
        .chain(self.reserved_host_paths.iter().cloned())
        .collect();
        paths.push(ctx.user_config_path());
        paths.push(crate::config::locate_project_config(project_dir));
        paths.extend(config.reserved_host_paths(project_dir));
        // A component plugin's wasm is code the host runs with a plugin's
        // grants; a workload able to write it could replace the plugin.
        paths.extend(
            config
                .host()
                .all_plugins()?
                .into_iter()
                .filter_map(|plugin| plugin.source.file.as_ref())
                .map(|file| {
                    if file.is_relative() {
                        project_dir.join(file)
                    } else {
                        file.clone()
                    }
                }),
        );
        // A credential file a `wasmcloud:nats` or `wasi:blobstore` binding
        // names, so a workload cannot mount the Secret the binding
        // authenticates with.
        for id in [
            wash_runtime::plugin::wasmcloud_nats::PLUGIN_NATS_ID,
            wash_runtime::plugin::wasi_blobstore::PLUGIN_BLOBSTORE_ID,
        ] {
            let declared = bindings.for_plugin(id);
            let names: Vec<&str> = std::iter::once("")
                .chain(declared.binding_names())
                .collect();
            for name in names {
                paths.extend(wash_runtime::plugin::wasmcloud_nats::host_paths(
                    &declared.host_layer(name),
                ));
            }
        }
        paths.extend(
            self.host_plugins
                .iter()
                .filter_map(|spec| match &spec.source {
                    wash_runtime::component_source::ComponentSource::File(file) => {
                        Some(file.clone())
                    }
                    _ => None,
                }),
        );
        Ok(paths)
    }

    /// Build outbound TLS and start identity refresh when configured.
    fn egress_handler(&self) -> anyhow::Result<wash_runtime::host::http::DefaultOutgoingHandler> {
        use wash_runtime::host::client_identity::{
            RotatingClientIdentity, RotatingIdentityTls, spawn_refresh,
        };
        use wash_runtime::host::http::DefaultOutgoingHandler;

        let options = self.client_tls_options()?;
        // Public callers can bypass Clap's required argument checks.
        if self.http_client_identity_refresh.is_some() && options.client_identity.is_none() {
            bail!("--http-client-identity-refresh needs --http-client-cert-path");
        }
        let (Some(interval), Some(identity)) = (
            self.http_client_identity_refresh,
            options.client_identity.clone(),
        ) else {
            return DefaultOutgoingHandler::from_tls_options(options)
                .context("failed to load --http-client-ca-path CA certificates");
        };

        let rotating = RotatingClientIdentity::load(&identity)
            .context("failed to load the outbound client identity")?;
        let config = options
            .build_with_resolver(Arc::clone(&rotating) as _)
            .context("failed to load --http-client-ca-path CA certificates")?;
        spawn_refresh(Arc::clone(&rotating), identity, interval)
            .context("invalid --http-client-identity-refresh")?;
        Ok(DefaultOutgoingHandler::with_tls_config_resolver(Arc::new(
            RotatingIdentityTls::new(config, rotating),
        )))
    }

    /// Outbound TLS for components: which servers to trust, and which
    /// identity to present when one asks for a client certificate.
    fn client_tls_options(
        &self,
    ) -> anyhow::Result<wash_runtime::host::http_client::ClientTlsOptions> {
        let mut options = wash_runtime::host::http_client::ClientTlsOptions::default();
        options.roots = self.http_client_trust_roots.into();
        options.extra_ca_paths = self.http_client_ca_paths.clone();
        // Clap's `requires` pairs these on the command line, but this struct
        // is public and an embedder can set one alone. Half a credential is
        // refused rather than dropped: silently serving without an identity
        // surfaces as the upstream rejecting every request, which is the
        // failure this whole flag exists to avoid.
        match (
            self.http_client_cert_path.clone(),
            self.http_client_key_path.clone(),
        ) {
            (Some(cert_path), Some(key_path)) => {
                options.client_identity = Some(
                    wash_runtime::host::http_client::ClientIdentity::CertificatePem {
                        cert_path,
                        key_path,
                    },
                );
            }
            (None, None) => {}
            (Some(_), None) => {
                bail!("--http-client-cert-path needs --http-client-key-path")
            }
            (None, Some(_)) => {
                bail!("--http-client-key-path needs --http-client-cert-path")
            }
        }
        Ok(options)
    }

    /// The operator's plugin binding declarations, plus the fallbacks this
    /// host's own flags supply.
    ///
    /// NATS bindings without `servers` fall back to the data plane. TLS rides
    /// with it as an *anchored bundle* rather than as three independent
    /// defaults, because certs are only valid for the address they were issued
    /// for — an operator who points a binding at some other NATS and sets no
    /// TLS must not inherit the cluster's. The bundle is evaluated at resolve
    /// time, so a workload setting `servers` under `allow` skips it too.
    fn plugin_bindings(
        &self,
        config: &crate::config::Config,
        project_dir: &std::path::Path,
    ) -> anyhow::Result<wash_runtime::plugin::PluginBindings> {
        let declared = config
            .host()
            .to_plugin_bindings(config, project_dir, Some(project_dir))
            .context("failed to resolve host.plugins")?;

        let mut bundle: Vec<(&str, String)> = vec![(
            "servers",
            self.wasmcloud_nats_url
                .clone()
                .unwrap_or_else(|| self.data_nats_url.clone()),
        )];
        // Only when the fallback address *is* the data plane:
        // `--wasmcloud-nats-url` points at some other NATS, whose trust the
        // data plane's certs say nothing about.
        if self.wasmcloud_nats_url.is_none() {
            for (key, path) in [
                ("tls-ca", self.data_nats_tls_ca.as_deref()),
                ("tls-cert", self.data_nats_tls_cert.as_deref()),
                ("tls-key", self.data_nats_tls_key.as_deref()),
            ] {
                if let Some(path) = path {
                    bundle.push((key, path.display().to_string()));
                }
            }
            if self.data_nats_tls_first {
                bundle.push(("tls-first", "true".to_string()));
            }
        }

        // Under `verify_and_map` the client certificate, not the credentials,
        // decides the user, so a binding naming its own credentials never gets
        // the host's certificate. A blobstore binding naming none uses the
        // host's connection and needs no certificate either.
        let without_identity: Vec<_> = bundle
            .iter()
            .filter(|(key, _)| !matches!(*key, "tls-cert" | "tls-key"))
            .cloned()
            .collect();
        let nats = declared
            .for_plugin(plugin::wasmcloud_nats::PLUGIN_NATS_ID)
            .with_default_bundle_unless_any(
                "servers",
                bundle,
                plugin::wasmcloud_nats::credential_keys(),
            )
            .with_default_bundle("servers", without_identity.clone());
        let blobstore = declared
            .for_plugin(plugin::wasi_blobstore::PLUGIN_BLOBSTORE_ID)
            .with_default_bundle("servers", without_identity);
        Ok(declared.with_plugin(nats).with_plugin(blobstore))
    }
}

impl CliCommand for HostCommand {
    async fn handle(&self, ctx: &CliContext) -> anyhow::Result<CommandOutput> {
        let cluster_host_builder = self.cluster_host_builder()?;
        // Validated before anything is connected or built. A bad size is a typo
        // in a flag, and reporting it after a NATS dial has already failed
        // buries the actionable error under an unrelated one. The resolved
        // numbers are reported later, by the engine that installs them.
        use wash_runtime::engine::host_memory as hm;
        let host_memory = hm::HostMemoryBudgets::resolve_strs(
            self.max_guest_memory.as_deref(),
            self.default_heap_memory.as_deref(),
            self.max_memories,
            self.core_instances,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        let process_memory_policy = ProcessMemoryPolicy::parse(self.max_process_memory.as_deref())?;
        let max_initial_guest_memory =
            parse_max_initial_guest_memory(self.max_initial_guest_memory.as_deref())?;
        let max_oci_component_size =
            parse_max_oci_component_size(self.max_oci_component_size.as_deref())?;
        let hostcall_fuel = self.hostcall_fuel()?;
        let memory_layout = parse_memory_layout(
            self.memory_reservation.as_deref(),
            self.memory_guard_size.as_deref(),
        )?;
        anyhow::ensure!(
            self.max_http_ingress_connections != Some(0),
            "max_http_ingress_connections must be at least 1"
        );
        crate::config::within_max_permits(
            self.max_http_ingress_connections,
            "max_http_ingress_connections",
        )?;
        crate::config::within_max_permits(self.max_concurrent_starts, "max_concurrent_starts")?;

        // Installed before connect_nats so TLS-enabled NATS clusters have a
        // crypto provider available. Idempotent; also called by Ingress::new.
        wash_runtime::init_crypto();

        // Armed before the plugin pulls below, so a signal during them stops
        // this process rather than being ignored until the host is up.
        let shutdown = signal::arm()?;

        // Picked up the same way `wash dev` reads its own config file: global
        // config merged with the project-local one, if any. `wash host` has
        // no CLI-flags-as-config-overrides of its own (unlike `wash dev`'s
        // literal `Config` override for `wit.skip_fetch`) — this only reads
        // the `host:` section (currently `plugins[]`), which has no CLI
        // equivalent to conflict with.
        let project_dir = ctx.project_dir();
        let config =
            load_config::<crate::config::Config>(&ctx.user_config_path(), Some(project_dir), None)
                .context("failed to load config for wash host")?;

        // Before anything acts on the project config: the NATS connects below
        // would make a refusal wait out their timeout first, and resolving
        // plugin bindings reads the `configs:`/`secrets:` sources (environment
        // variables included) that a declined plugin would have received.
        #[cfg(feature = "host-component-plugins")]
        if !self.trust_project_plugins {
            confirm_project_plugins(ctx, project_dir)?;
        }

        // One budget for both connections below, not one each: the flag says
        // how long startup may spend waiting for NATS, and two windows in
        // series would spend twice that with the second URL down. Zero asks to
        // give up on the first refusal.
        let connect_deadline = tokio::time::Instant::now() + self.nats_connect_timeout;
        let connect_retry =
            (!self.nats_connect_timeout.is_zero()).then_some(self.nats_connect_timeout);

        if self.nats_ignore_discovered_servers {
            info!(
                "Host and workload NATS connections ignore cluster-advertised servers; \
                 failover is limited to configured URLs. Use a Service or list every required member"
            );
        }

        let mut scheduler_options = self.scheduler_nats_options(cluster_host_builder.host_id());
        scheduler_options.connect_retry = connect_retry;
        let scheduler_nats_client =
            wash_runtime::washlet::connect_nats(self.scheduler_nats_url.clone(), scheduler_options)
                .await
                .context("failed to connect to NATS Scheduler URL")?;

        let mut data_options = self.data_nats_options(cluster_host_builder.host_id());
        // Whatever the scheduler connection left of the budget. A budget
        // already spent becomes `None`, so the failure reads as the refusal it
        // is rather than as a timeout of no length.
        data_options.connect_retry = connect_retry.and_then(|_| {
            let left = connect_deadline.saturating_duration_since(tokio::time::Instant::now());
            (!left.is_zero()).then_some(left)
        });
        let data_nats_client =
            wash_runtime::washlet::connect_nats(self.data_nats_url.clone(), data_options)
                .await
                .context("failed to connect to NATS")?;
        let data_nats_client = Arc::new(data_nats_client);

        let host_config = wash_runtime::host::HostConfig::default()
            .with_allow_oci_insecure(self.allow_insecure_registries)
            .with_oci_pull_timeout(Some(self.registry_pull_timeout))
            .with_oci_max_component_size_bytes(max_oci_component_size)
            .with_oci_cache_dir(self.oci_cache_dir.clone())
            .with_oci_ca_paths(self.oci_ca_paths.clone());

        // The host applies these itself when it is built, but host component
        // plugins are pulled before that. Install them here too — the same
        // bundles a second time are a no-op — and fail now if any is invalid.
        wash_runtime::oci::set_extra_ca_certificates(&host_config.oci_ca_paths)
            .context("failed to load --oci-ca-path CA certificates")?;

        // Before any ceiling below is derived: each is a share of the soft
        // descriptor limit, and this is what that limit ends up being.
        match wash_runtime::host::quota::raise_descriptor_limit() {
            Some(limit) => tracing::debug!(descriptors = limit, "descriptor limit"),
            None => tracing::debug!("descriptor limit is not known on this platform"),
        }

        // Use the same resolved bindings for path reservations and the host.
        // File-backed config sources can change during startup.
        let plugin_bindings = self.plugin_bindings(&config, project_dir)?;
        let mut engine_builder = Engine::builder()
            .with_pooling_allocator(true)
            .with_fuel_consumption(ctx.meters().consumes_fuel())
            .with_reserved_host_paths(self.reserved_paths(&config, ctx, &plugin_bindings)?)
            .with_allowed_host_paths(self.allowed_host_paths.iter().cloned());
        if let Some(root) = &self.scratch_root {
            engine_builder = engine_builder.with_scratch_root(root);
        }
        for proposal in &self.wasm_proposals {
            engine_builder = engine_builder.with_wasm_proposal(*proposal);
        }
        // Off unless `--wasi-tls` asks for it.
        #[cfg(feature = "wasi-tls")]
        {
            engine_builder = engine_builder.with_wasi_tls(self.wasi_tls);
            if self.wasi_tls {
                tracing::info!("WASI TLS support enabled");
            }
        }
        // One registry for the whole host: a workload's HTTP pool, its raw
        // sockets, and its inbound published ports all draw on the allowance
        // it mints, so an operator configures one set of numbers and a
        // per-workload ceiling really is per workload.
        let quotas = crate::config::connection_quotas(
            self.max_connections,
            Some(self.max_outbound_http_connections_per_workload),
            Some(self.max_outbound_socket_connections_per_workload),
            Some(self.max_inbound_socket_connections_per_workload),
            self.http_connection_wait,
        )?;

        let socket_policy = Arc::new(wash_runtime::sockets::policy::SocketPolicy {
            host_loopback_enabled: self.allow_host_loopback,
            egress_mode: self.socket_egress.into(),
            egress_addrs: wash_runtime::host::egress_policy::EgressAddressPolicy {
                deny_special: self.deny_special_ranges,
                allow_private: !self.deny_private_ranges,
            },
            quotas: Some(Arc::clone(&quotas)),
            // Published as metrics, so the socket policy's would-deny counters
            // can be watched before switching to enforce, and refusals seen.
            meters: Some(wash_runtime::host::quota::PolicyMeters::default().into_metered()),
            // The host's one record of which real ports are spoken for. Every
            // guest policy is derived from this one, so they all read the same
            // table and a port reserved here is seen by all of them.
            host_owned_ports: Some(wash_runtime::host::ports::PortTable::new()),
            resolved_names: wash_runtime::sockets::resolved_names::ResolvedNameLimits {
                lifetime: self.ip_name_lookup_grant_lifetime,
                ..Default::default()
            },
            ..Default::default()
        });
        engine_builder = engine_builder.with_socket_policy(Arc::clone(&socket_policy));
        // Published ports reserve from the socket policy's port table, so a
        // collision with the ingress or another owner names both holders.
        let publish_config = Arc::new(self.publish_config());
        engine_builder = engine_builder.with_host_memory(host_memory);
        if let Some(layout) = memory_layout {
            engine_builder = engine_builder.with_memory_layout(layout);
        }
        // A host runs one engine, so a pool count nobody named is sized to the
        // machine rather than left at the engine's library default.
        if self.max_memories.is_none() && self.core_instances.is_none() {
            engine_builder = engine_builder.with_derived_max_memories(
                hm::MaxMemoriesDerivation::default()
                    .with_memory_precommit_limit(self.max_memories_from_memory_precommit_limit),
            );
        }
        engine_builder = engine_builder.with_guest_memory_mode(self.guest_memory_mode);
        if let Some(fuel) = hostcall_fuel {
            engine_builder = engine_builder.with_hostcall_fuel(fuel);
        }
        engine_builder = engine_builder.with_strict_process_memory(self.strict_process_memory);
        match process_memory_policy {
            ProcessMemoryPolicy::Limit(bytes) => {
                engine_builder = engine_builder.with_max_process_memory_bytes(bytes);
            }
            ProcessMemoryPolicy::Disabled => {
                engine_builder = engine_builder.without_max_process_memory()
            }
            ProcessMemoryPolicy::Automatic => {}
        }
        if let Some(bytes) = max_initial_guest_memory {
            engine_builder = engine_builder.with_max_initial_guest_memory_bytes(bytes);
        }

        let engine = engine_builder.build()?;

        // Likewise one set of messaging ceilings for the whole host: the
        // host-wide semaphore lives inside this value, so every messaging
        // backend must be handed the *same* one or each gets its own budget.
        //
        // Built after the engine, not before, because an unset ceiling is
        // derived from the pool the engine actually installed — which accounts
        // for `WASMTIME_POOLING_TOTAL_CORE_INSTANCES` and for pooling being
        // unavailable, neither of which is knowable from the flags alone.
        let messaging_limits = crate::config::wasmcloud_messaging_limits(
            self.wasmcloud_messaging_max_in_flight,
            self.wasmcloud_messaging_max_in_flight_per_component,
            &engine,
        )?;

        if let Some(value) = &self.removed_wasmcloud_nats_workload_config {
            anyhow::bail!(
                "`--wasmcloud-nats-workload-config` (WASH_WASMCLOUD_NATS_WORKLOAD_CONFIG) has \
                 been removed. Set `workloadConfig: {value}` on the `host.plugins` entry with \
                 `id: wasmcloud-nats` instead, where it applies to that plugin's bindings alone"
            )
        }

        // Stated at startup because it decides what every workload on the
        // plugin can reach, and the default declines to take a manifest's word
        // for it. `warn` is called out rather than merely reported: it enforces
        // nothing, so an operator who set it and forgot has no protection.
        for id in plugin_bindings.plugin_ids() {
            let declared = plugin_bindings.for_plugin(id);
            let policy = declared.workload_config();
            let names = declared.binding_names().collect::<Vec<_>>().join(",");
            if policy == wash_runtime::plugin::WorkloadConfigPolicy::Warn {
                tracing::warn!(
                    plugin_id = id,
                    bindings = names,
                    "workloadConfig is `warn`: nothing is refused, only reported"
                );
            } else {
                info!(
                    plugin_id = id,
                    workload_config = policy.as_str(),
                    bindings = names,
                    "plugin bindings resolved (see host.plugins)"
                );
            }
        }

        let mut cluster_host_builder = cluster_host_builder
            .with_engine(engine.clone())
            .with_publish_config(Arc::clone(&publish_config))
            .with_host_config(host_config)
            .with_nats_client(Arc::new(scheduler_nats_client))
            .with_host_group(self.host_group.clone())
            .with_plugin(Arc::new(
                plugin::wasi_config::DynamicConfig::builder()
                    .copy_environment(true)
                    .build(),
            ))?
            .with_plugin(Arc::new(plugin::wasmcloud_secrets::WasmcloudSecrets::new()))?
            .with_plugin(Arc::new(plugin::wasi_logging::TracingLogger::default()))?
            .with_plugin(Arc::new(
                plugin::wasi_blobstore::NatsBlobstore::new(&data_nats_client)
                    .with_ignore_discovered_servers(self.nats_ignore_discovered_servers),
            ))?
            .with_plugin(Arc::new(
                plugin::wasmcloud_messaging::NatsMessaging::with_limits(
                    data_nats_client.clone(),
                    messaging_limits.clone(),
                ),
            ))?
            .with_plugin(Arc::new(plugin::wasi_keyvalue::NatsKeyValue::new(
                &data_nats_client,
            )))?
            .with_meters(Meters::new(ctx.meters()));
        cluster_host_builder =
            self.with_workload_nats_plugins(cluster_host_builder, host_memory.max_guest_memory)?;

        if let Some(postgres_url) = &self.postgres_url {
            cluster_host_builder = cluster_host_builder.with_plugin(Arc::new(
                plugin::wasmcloud_postgres::WasmcloudPostgres::new(postgres_url)
                    .context("failed to configure postgres plugin")?,
            ))?;
        } else {
            // register postgres for `(implements ..)` named imports (each
            // carrying its own URL) are served.
            #[cfg(feature = "wasm_component_model_implements")]
            {
                cluster_host_builder = cluster_host_builder.with_plugin(Arc::new(
                    plugin::wasmcloud_postgres::WasmcloudPostgres::multiplex_only(),
                ))?;
            }
        }

        if let Some(host_name) = &self.host_name {
            cluster_host_builder = cluster_host_builder.with_host_name(host_name);
        }

        if let Some(environment) = &self.environment {
            cluster_host_builder = cluster_host_builder.with_environment(environment);
        }

        if let Some(starts) = self.max_concurrent_starts {
            cluster_host_builder = cluster_host_builder.with_max_concurrent_starts(starts);
        }

        if let Some(max_age) = self.oci_cache_max_age {
            // A zero interval keeps the default one.
            cluster_host_builder =
                cluster_host_builder.with_artifact_cleaner(Duration::ZERO, max_age);
        }

        // Sized off the interval this host will actually heartbeat on, not off a
        // number restated here: the bound decides when a host is restarted, and
        // it has to move if the interval does.
        let liveness = wash_runtime::host::probes::Liveness::new(
            wash_runtime::washlet::liveness_silence(cluster_host_builder.heartbeat_interval()),
        );
        cluster_host_builder = cluster_host_builder.with_liveness(Arc::clone(&liveness));

        // One publishing context for the whole host: workloads and plugins
        // reserve from the same table, so a collision between them is a start
        // failure naming both rather than two listeners that each think they
        // own the address.
        // Taken while the ingress is built, so the probe listener below can
        // report a full ingress as a reason to stop being sent work.
        let mut ingress_connections = None;
        if let Some(addr) = self.http_addr {
            let http_router = wash_runtime::host::http::DynamicRouter::default();

            // Outbound (egress) trust roots: extra CAs for components calling
            // HTTPS hosts behind a private CA. Distinct from the ingress TLS
            // options below, which configure the HTTP *server*.
            let outgoing_handler = self
                .egress_handler()?
                // The same registry the socket policy uses, so a workload's
                // HTTP pool and its raw sockets share one configured
                // allowance rather than two.
                .with_quotas(Arc::clone(&quotas));

            let mut ingress_builder = wash_runtime::host::http::Ingress::builder(http_router, addr)
                .outgoing_handler(outgoing_handler)
                .local_routing(self.http_local_routing)
                // The same registry the outgoing handler and socket policy draw
                // on, so a workload's locally routed calls count against the
                // ceiling its network egress counts against.
                .quotas(Arc::clone(&quotas));
            if let Some(max) = self.max_http_ingress_connections {
                ingress_builder = ingress_builder.max_connections(max);
            }
            if let (Some(cert_path), Some(key_path)) = (&self.tls_cert_path, &self.tls_key_path) {
                let mut tls = wash_runtime::host::http::TlsConfig::new(cert_path, key_path);
                if let Some(ca) = self.tls_ca_path.as_deref() {
                    tls = tls.with_ca(ca);
                }
                if let Some(interval) = self.tls_reload_interval {
                    tls = tls.with_reload_interval(interval)?;
                }
                ingress_builder = ingress_builder.tls(tls);
            }
            let ingress = ingress_builder.build().await?;
            ingress_connections = Some(ingress.connection_limit());
            cluster_host_builder = cluster_host_builder.with_http_handler(Arc::new(ingress));
        }

        // Enable otel plugin
        if self.wasi_otel {
            cluster_host_builder = cluster_host_builder
                .with_plugin(Arc::new(plugin::wasi_otel::WasiOtel::default()))?;
        }

        // Enable WASI WebGPU if requested
        #[cfg(all(
            not(target_os = "windows"),
            not(target_arch = "s390x"),
            feature = "wasi-webgpu"
        ))]
        if self.wasi_webgpu {
            tracing::info!("WASI WebGPU support enabled");
            cluster_host_builder = cluster_host_builder.with_plugin(Arc::new(
                plugin::wasi_webgpu::WebGpu::new(plugin::wasi_webgpu::WebGpuBackend::All)?,
            ))?;
        }

        // Host component plugins: fetch each declared plugin's wasm and register
        // it before the host starts. Host-operator controlled only — nothing in a
        // workload request can register a host-global capability provider.
        #[cfg(feature = "host-component-plugins")]
        {
            // Explicit registry credentials for plugin pulls, taken from the
            // environment so the secret never appears in a --host-plugin arg or
            // the pod spec. When unset, resolution falls back to the ambient
            // docker credential helper (e.g. a mounted imagePullSecret) and then
            // anonymous access.
            let plugin_oci_config = wash_runtime::oci::OciConfig {
                credentials: host_plugin_registry_credentials(
                    self.host_plugin_registry_user.as_deref(),
                    self.host_plugin_registry_password.as_deref(),
                ),
                insecure: self.allow_insecure_registries,
                cache_dir: self.oci_cache_dir.clone(),
                // The default backend for this directory, which the host
                // built below shares.
                cache: None,
                timeout: Some(self.registry_pull_timeout),
                max_component_size_bytes: max_oci_component_size,
            };
            let native_plugins = cluster_host_builder.native_plugins();
            let host_ref = cluster_host_builder.host_ref();

            // Config-file plugins (`host.hostPlugins`) first, so their
            // config/secretFrom/allowedHosts are honored; CLI/env
            // `--host-plugin` entries follow. Together, not one replacing
            // the other — an operator can declare most plugins in the
            // config file (where config/secrets/policy fit naturally) and
            // still add one ad hoc via `--host-plugin` without duplicating
            // the rest.
            let mut specs: Vec<wash_runtime::plugin::ComponentPluginSpec> = Vec::new();
            for hp in config.host().component_plugins()? {
                specs.push(
                    hp.to_spec(&config, project_dir, Some(project_dir), &plugin_bindings)
                        .with_context(|| format!("failed to resolve host.plugins '{}'", hp.id))?,
                );
            }
            specs.extend(self.host_plugins.iter().cloned());

            for spec in &specs {
                let plugin = wash_runtime::plugin::component_host::load_component_plugin(
                    spec,
                    &engine,
                    plugin_oci_config.clone(),
                    &native_plugins,
                    Some(host_ref.clone()),
                    Some(Arc::clone(&socket_policy)),
                    Some(Arc::clone(&publish_config)),
                )
                .await
                .with_context(|| format!("failed to load host component plugin '{}'", spec.id))?;
                cluster_host_builder = cluster_host_builder.with_plugin(plugin)?;
                info!(id = %spec.id, "loaded host component plugin");
            }
        }
        #[cfg(not(feature = "host-component-plugins"))]
        anyhow::ensure!(
            self.host_plugins.is_empty() && config.host().component_plugins()?.is_empty(),
            "--host-plugin/WASH_HOST_PLUGINS and a `host.plugins` entry with a `file`/`image` \
             require a wash build with the `host-component-plugins` feature"
        );

        // After every plugin is registered — including the component plugins
        // above — so `build()` can refuse a declaration naming an id this host
        // has no plugin for.
        cluster_host_builder = cluster_host_builder.with_plugin_bindings(plugin_bindings);

        let cluster_host = cluster_host_builder
            .build()
            .context("failed to build cluster host")?;

        // The host is about to start taking work, so from here a signal runs
        // the shutdown below rather than ending the process.
        let shutdown = shutdown.ready();

        let probe = self.probe_addr.map(|addr| {
            let mut state =
                wash_runtime::host::probes::ProbeState::default().with_liveness(liveness);
            // Cloned, not moved: the ingress is also what this command watches
            // for an accept loop that ends on its own, below.
            if let Some(connections) = ingress_connections.clone() {
                state = state.with_readiness(Arc::new(connections));
            }
            (addr, state)
        });
        let (probe_stop, probe_stopped) = tokio::sync::oneshot::channel::<()>();
        let probe_state = probe.as_ref().map(|(_, state)| state.clone());
        if let Some((addr, state)) = probe {
            // Bound here rather than inside the task: a port already taken
            // leaves every probe failing, and a pod restart-looping for a
            // reason buried in startup output is worse than not starting.
            let listener = wash_runtime::host::probes::bind(addr).await?;
            tokio::spawn(async move {
                let stop = async {
                    let _ = probe_stopped.await;
                };
                wash_runtime::host::probes::serve(listener, state, stop).await;
            });
        }

        let host_cleanup = wash_runtime::washlet::run_cluster_host(cluster_host)
            .await
            .context("failed to start cluster node")?;

        // Only now: the listener has been answering `/readyz` with "starting"
        // since it bound, because until this returns the host has no
        // subscription and no workloads, and a pod that joins the Service in
        // that window is sent traffic nothing is behind.
        if let Some(state) = &probe_state {
            state.started();
        }

        // A signal is not the only way this ends. An ingress accept loop that
        // returns stops the host from under this — every workload unbound —
        // and waiting for a signal that is never coming would leave a live
        // process holding nothing and serving nothing. `host_cleanup` cannot be
        // raced here instead: awaiting it is what *asks* for the shutdown.
        let ingress_stopped = async {
            match &ingress_connections {
                Some(connections) => connections.stopped().await,
                None => std::future::pending().await,
            }
        };
        let stopped_itself = tokio::select! {
            () = shutdown => false,
            () = ingress_stopped => {
                tracing::error!("HTTP ingress stopped accepting connections; stopping the host");
                true
            }
        };

        // Reported before the wait, not after: the point of the wait is that
        // the host is still serving while everything upstream learns it is
        // going away.
        if let Some(state) = &probe_state {
            state.drain();
        }
        // Nothing to keep serving while the endpoint is withdrawn: the ingress
        // that would have served it is the thing that died, and the host has
        // already stopped itself.
        if !stopped_itself && !self.drain_delay.is_zero() {
            info!(delay = ?self.drain_delay, "Draining...");
            tokio::time::sleep(self.drain_delay).await;
        }

        info!("Stopping host...");

        host_cleanup.await?;
        let _ = probe_stop.send(());

        Ok(CommandOutput::ok(
            "Host exited successfully".to_string(),
            None,
        ))
    }
}

/// Parses `wash host` arguments for the tests in this file.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod test_cli {
    use clap::{Parser, error::ErrorKind};

    use super::HostCommand;

    /// `HostCommand` is an `Args` group, so give it a `Parser` to parse under.
    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(flatten)]
        host: HostCommand,
    }

    pub(super) fn try_parse(args: &[&str]) -> Result<HostCommand, clap::Error> {
        TestCli::try_parse_from(std::iter::once("wash-host").chain(args.iter().copied()))
            .map(|cli| cli.host)
    }

    /// The panics here leave `args` out: some name credential flags, which CodeQL
    /// reports as cleartext logging. `track_caller` and clap's error identify the
    /// case instead.
    #[track_caller]
    pub(super) fn parse(args: &[&str]) -> HostCommand {
        try_parse(args).unwrap_or_else(|error| panic!("the arguments should parse: {error}"))
    }

    /// Asserts that `args` are refused, and for the expected reason: a bare
    /// failure would also pass on a misspelled flag.
    #[track_caller]
    pub(super) fn assert_refused(args: &[&str], kind: ErrorKind) {
        match try_parse(args) {
            Ok(_) => panic!("the arguments should be refused as {kind:?}"),
            Err(error) => assert_eq!(error.kind(), kind, "{error}"),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used)]
mod tls_tests {
    use super::{test_cli::parse, *};

    fn host() -> HostCommand {
        parse(&[])
    }

    #[test]
    fn outbound_identity_requires_both_files_for_public_callers() {
        for (cert, key, expected) in [
            (
                Some("client.pem"),
                None,
                "--http-client-cert-path needs --http-client-key-path",
            ),
            (
                None,
                Some("client.key"),
                "--http-client-key-path needs --http-client-cert-path",
            ),
        ] {
            let mut host = host();
            host.http_client_cert_path = cert.map(PathBuf::from);
            host.http_client_key_path = key.map(PathBuf::from);
            assert_eq!(host.client_tls_options().unwrap_err().to_string(), expected);
        }
    }

    #[tokio::test]
    async fn outbound_tls_loads_static_and_rotating_identities() -> anyhow::Result<()> {
        wash_runtime::init_crypto();
        let dir = tempfile::tempdir()?;
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        let cert_path = dir.path().join("client.pem");
        let key_path = dir.path().join("client.key");
        std::fs::write(&cert_path, cert.pem())?;
        std::fs::write(&key_path, signing_key.serialize_pem())?;
        let mut host = host();
        host.egress_handler()?;
        host.http_client_cert_path = Some(cert_path.clone());
        host.http_client_key_path = Some(key_path.clone());
        host.http_client_ca_paths = vec![cert_path];
        let options = host.client_tls_options()?;
        assert_eq!(options.extra_ca_paths, host.http_client_ca_paths);
        assert!(options.client_identity.is_some());
        host.egress_handler()?;
        host.http_client_identity_refresh = Some(std::time::Duration::from_secs(60));
        host.egress_handler()?;
        host.http_client_identity_refresh = Some(std::time::Duration::ZERO);
        let error = host.egress_handler().err().unwrap();
        assert!(
            error
                .to_string()
                .contains("invalid --http-client-identity-refresh"),
            "{error:#}"
        );
        std::fs::write(key_path, "not a private key")?;
        let error = host.egress_handler().err().unwrap();
        assert!(
            error
                .to_string()
                .contains("failed to load the outbound client identity"),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn outbound_tls_reports_missing_identity_and_ca_files() -> anyhow::Result<()> {
        wash_runtime::init_crypto();
        let dir = tempfile::tempdir()?;
        let mut host = host();
        host.http_client_identity_refresh = Some(std::time::Duration::from_secs(1));
        let error = host.egress_handler().err().unwrap();
        assert!(
            error.to_string().contains("needs --http-client-cert-path"),
            "{error:#}"
        );
        host.http_client_identity_refresh = None;
        host.http_client_ca_paths = vec![dir.path().join("missing.pem")];
        let error = host.egress_handler().err().unwrap();
        assert!(
            error
                .to_string()
                .contains("failed to load --http-client-ca-path CA certificates"),
            "{error:#}"
        );
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod nats_tests {
    use clap::error::ErrorKind;

    use super::{
        HostCommand,
        test_cli::{assert_refused, parse, try_parse},
    };
    use wash_runtime::plugin::{WorkloadConfigPolicy, bindings::never_narrows, wasmcloud_nats};

    #[test]
    fn configured_host_id_sets_control_and_connection_identity() -> anyhow::Result<()> {
        let host = parse(&["--host-id", "tenant-host_1"]);
        let builder = host.cluster_host_builder()?;
        assert_eq!(builder.host_id(), "tenant-host_1");
        assert_eq!(
            host.scheduler_nats_options(builder.host_id())
                .name
                .as_deref(),
            Some("host:tenant-host_1")
        );
        assert_eq!(
            host.data_nats_options(builder.host_id()).name.as_deref(),
            Some("host:tenant-host_1:data")
        );
        assert_eq!(
            wash_runtime::washlet::heartbeat_subject(builder.host_id()),
            "runtime.operator.heartbeat.tenant-host_1"
        );
        Ok(())
    }

    #[test]
    fn configured_host_id_is_validated_before_connecting() {
        for id in ["", "a.b", "*", ">", "a b", "höst", "a:b", &"a".repeat(129)] {
            assert!(
                parse(&["--host-id", id]).cluster_host_builder().is_err(),
                "{id:?}"
            );
        }
        assert!(
            parse(&["--host-id", &"a".repeat(128)])
                .cluster_host_builder()
                .is_ok()
        );
    }

    #[test]
    fn unconfigured_host_id_is_unique() -> anyhow::Result<()> {
        let host = parse(&[]);
        assert_ne!(
            host.cluster_host_builder()?.host_id(),
            host.cluster_host_builder()?.host_id()
        );
        Ok(())
    }

    // An invalid advertised URL exposes discovery during the handshake,
    // without waiting for a reconnect or inspecting provider internals.
    async fn check_discovery<F, Fut>(ignore: bool, connect: F) -> anyhow::Result<()>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("nats://{}", listener.local_addr()?);
        let server = async {
            let (mut socket, _) = listener.accept().await?;
            socket
                .write_all(b"INFO {\"max_payload\":1048576,\"connect_urls\":[\"nats://[\"]}\r\n")
                .await?;
            let mut reader = BufReader::new(&mut socket);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await? == 0 {
                    break;
                }
                if line.starts_with("PING") {
                    socket.write_all(b"PONG\r\n").await?;
                    break;
                }
            }
            Ok::<_, anyhow::Error>(socket)
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let connection = connect(url);
            tokio::pin!(server, connection);
            tokio::select! {
                result = &mut connection => result,
                socket = &mut server => {
                    let _socket = socket?;
                    connection.await
                }
            }
        })
        .await?;
        assert_eq!(result.is_ok(), ignore, "ignore={ignore}: {result:?}");
        if let Err(error) = result {
            assert_eq!(
                error
                    .downcast_ref::<async_nats::ConnectError>()
                    .map(|e| e.kind()),
                Some(async_nats::ConnectErrorKind::ServerParse),
                "{error:#}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn discovery_flag_reaches_scheduler_and_data_clients() -> anyhow::Result<()> {
        for args in [vec![], vec!["--nats-ignore-discovered-servers"]] {
            let host = parse(&args);
            let ignore = !args.is_empty();
            for options in [
                host.scheduler_nats_options("test"),
                host.data_nats_options("test"),
            ] {
                check_discovery(ignore, |url| async move {
                    wash_runtime::washlet::connect_nats(url, options).await?;
                    Ok(())
                })
                .await?;
            }
        }
        Ok(())
    }

    #[cfg(all(
        feature = "host-component-plugins",
        feature = "wasm_component_model_implements"
    ))]
    #[tokio::test]
    async fn discovery_flag_reaches_every_workload_nats_plugin() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use std::any::Any;
        use std::collections::HashSet;
        use wash_runtime::engine::workload::UnresolvedWorkload;
        use wash_runtime::plugin::{self, HostPlugin, WitInterfaces};
        use wash_runtime::wit::{Config, WitInterface};

        fn interface(namespace: &str, package: &str, url: String) -> WitInterface {
            WitInterface {
                namespace: namespace.into(),
                package: package.into(),
                config: if package == "nats" {
                    Config::from([("servers", url)])
                } else {
                    Config::from([("backend", "nats".to_string()), ("url", url)])
                },
                ..Default::default()
            }
        }

        for args in [vec![], vec!["--nats-ignore-discovered-servers"]] {
            let host = parse(&args);
            let ignore = !args.is_empty();
            let builder = host.with_workload_nats_plugins(
                wash_runtime::washlet::ClusterHostBuilder::default(),
                256 * 1024 * 1024,
            )?;
            let plugins = builder.native_plugins();
            assert_eq!(plugins.len(), 7);
            for plugin in plugins.values() {
                let any: &dyn Any = plugin.as_ref();
                if let Some(nats) = any.downcast_ref::<wasmcloud_nats::WasmcloudNats>() {
                    check_discovery(ignore, |url| async move {
                        let interfaces = HashSet::from([interface("wasmcloud", "nats", url)]);
                        let workload = UnresolvedWorkload::new(
                            "discovery-test",
                            "test",
                            "test",
                            None,
                            [],
                            vec![],
                        );
                        nats.on_workload_bind(&workload, WitInterfaces::new(&interfaces))
                            .await
                    })
                    .await
                    .with_context(|| format!("{} ignore={ignore}", plugin.id()))?;
                    continue;
                }
                macro_rules! check_multiplexed {
                    ($ty:ty, $namespace:literal, $package:literal) => {
                        if let Some(multiplexed) = any.downcast_ref::<$ty>() {
                            check_discovery(ignore, |url| async move {
                                let iface = interface($namespace, $package, url);
                                let registry = multiplexed.build_registry([&iface]).await?;
                                assert_eq!(registry.len(), 1);
                                Ok(())
                            })
                            .await
                            .with_context(|| format!("{} ignore={ignore}", plugin.id()))?;
                            continue;
                        }
                    };
                }
                check_multiplexed!(
                    plugin::wasi_keyvalue::MultiplexedKeyValue,
                    "wasi",
                    "keyvalue"
                );
                check_multiplexed!(
                    plugin::wasi_keyvalue::MultiplexedAsyncKeyValue,
                    "wasmcloud",
                    "keyvalue"
                );
                check_multiplexed!(
                    plugin::wasi_blobstore::MultiplexedBlobstore,
                    "wasi",
                    "blobstore"
                );
                check_multiplexed!(
                    plugin::wasi_blobstore::MultiplexedAsyncBlobstore,
                    "wasmcloud",
                    "blobstore"
                );
                check_multiplexed!(
                    plugin::wasmcloud_messaging::MultiplexedMessaging,
                    "wasmcloud",
                    "messaging"
                );
                check_multiplexed!(
                    plugin::wasmcloud_messaging::MultiplexedAsyncMessaging,
                    "wasmcloud",
                    "messaging"
                );
                anyhow::bail!("untested NATS plugin {}", plugin.id());
            }
        }
        Ok(())
    }

    #[test]
    fn host_nats_auth_flags_are_per_connection() {
        let host = parse(&[
            "--scheduler-nats-creds=scheduler.creds",
            "--data-nats-user=data-user",
            "--data-nats-password-file=data.password",
        ]);
        assert_eq!(host.scheduler_nats_creds, Some("scheduler.creds".into()));
        assert_eq!(host.data_nats_creds, None);
        assert_eq!(host.data_nats_user.as_deref(), Some("data-user"));
        assert_eq!(host.data_nats_password_file, Some("data.password".into()));
        let host = parse(&["--data-nats-token-file=data.token"]);
        assert_eq!(host.data_nats_token_file, Some("data.token".into()));
        assert_eq!(host.scheduler_nats_token_file, None);
    }

    #[test]
    fn host_duration_flags_accept_compound_and_fractional_values() {
        use std::time::Duration;

        let host = parse(&[
            "--nats-connect-timeout=1m30s",
            "--http-connection-wait=500ms",
            "--drain-delay=0.5s",
            "--registry-pull-timeout=1.5m",
        ]);
        assert_eq!(host.nats_connect_timeout, Duration::from_secs(90));
        assert_eq!(host.http_connection_wait, Some(Duration::from_millis(500)));
        assert_eq!(host.drain_delay, Duration::from_millis(500));
        assert_eq!(host.registry_pull_timeout, Duration::from_secs(90));

        let host = parse(&["--drain-delay=1d 12h"]);
        assert_eq!(host.drain_delay, Duration::from_secs(129_600));
    }

    #[test]
    fn the_oci_cache_max_age_is_unset_by_default_and_takes_long_spans() {
        use std::time::Duration;

        assert_eq!(parse(&[]).oci_cache_max_age, None);
        let host = parse(&["--oci-cache-max-age=30d"]);
        assert_eq!(
            host.oci_cache_max_age,
            Some(Duration::from_secs(30 * 24 * 3600))
        );
    }

    #[test]
    fn the_oci_cache_max_age_must_be_above_zero() {
        for value in ["0", "0s", "-1h", "1month"] {
            let flag = format!("--oci-cache-max-age={value}");
            assert_refused(&[&flag], ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn host_duration_flags_reject_negative_and_calendar_values() {
        for value in ["-1s", "1month", "1y", "30m1h", "1h1h"] {
            let flag = format!("--registry-pull-timeout={value}");
            assert_refused(&[&flag], ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn host_nats_auth_takes_one_credential_per_connection() {
        for plane in ["scheduler", "data"] {
            let creds = format!("--{plane}-nats-creds=a.creds");
            let nkey = format!("--{plane}-nats-nkey=a.nk");
            let token = format!("--{plane}-nats-token-file=a.token");
            let user = format!("--{plane}-nats-user=a-user");
            let password = format!("--{plane}-nats-password-file=a.password");
            for args in [
                vec![creds.as_str(), &nkey],
                vec![&creds, &token],
                vec![&nkey, &user, &password],
                vec![&token, &user, &password],
            ] {
                assert_refused(&args, ErrorKind::ArgumentConflict);
            }
            for lone in [&user, &password] {
                assert_refused(&[lone], ErrorKind::MissingRequiredArgument);
            }
        }
    }

    #[test]
    fn host_nats_jwt_as_token_is_per_connection() {
        let host = parse(&[
            "--scheduler-nats-creds=scheduler.creds",
            "--scheduler-nats-jwt-as-token",
            "--data-nats-creds=data.creds",
        ]);
        assert!(host.scheduler_nats_jwt_as_token);
        assert!(!host.data_nats_jwt_as_token);
        assert!(host.scheduler_nats_auth().hook.is_some());
        assert!(host.data_nats_auth().hook.is_none());
    }

    /// One alone would otherwise connect with no client certificate.
    #[test]
    fn host_nats_tls_cert_and_key_require_each_other() {
        for plane in ["scheduler", "data"] {
            let cert = format!("--{plane}-nats-tls-cert=tls.crt");
            let key = format!("--{plane}-nats-tls-key=tls.key");
            for lone in [&cert, &key] {
                assert_refused(&[lone], ErrorKind::MissingRequiredArgument);
            }
            parse(&[&cert, &key]);
        }
    }

    /// A CA or reload interval without a serving certificate would leave the
    /// ingress on plain HTTP, silently ignoring what was asked for.
    #[test]
    fn ingress_tls_options_require_a_certificate() {
        for lone in ["--tls-ca-path=ca.crt", "--tls-reload-interval=30s"] {
            assert_refused(&[lone], ErrorKind::MissingRequiredArgument);
        }
        for interval in ["0s", "1ns", "999ms"] {
            let err = try_parse(&[
                "--tls-cert-path=tls.crt",
                "--tls-key-path=tls.key",
                &format!("--tls-reload-interval={interval}"),
            ])
            .unwrap_err();
            assert!(err.to_string().contains("must be at least 1s"));
        }
        let host = parse(&[
            "--tls-cert-path=tls.crt",
            "--tls-key-path=tls.key",
            "--tls-reload-interval=30s",
        ]);
        assert_eq!(
            host.tls_reload_interval,
            Some(std::time::Duration::from_secs(30))
        );
        for interval in ["1s", "1000ms"] {
            let host = parse(&[
                "--tls-cert-path=tls.crt",
                "--tls-key-path=tls.key",
                &format!("--tls-reload-interval={interval}"),
            ]);
            assert_eq!(
                host.tls_reload_interval,
                Some(std::time::Duration::from_secs(1))
            );
        }
    }

    /// Only a credentials file carries a JWT to repeat.
    #[test]
    fn host_nats_jwt_as_token_requires_credentials() {
        for plane in ["scheduler", "data"] {
            let jwt_as_token = format!("--{plane}-nats-jwt-as-token");
            let nkey = format!("--{plane}-nats-nkey=a.nk");
            let token = format!("--{plane}-nats-token-file=a.token");
            assert_refused(&[&jwt_as_token], ErrorKind::MissingRequiredArgument);
            for other in [&nkey, &token] {
                assert_refused(&[&jwt_as_token, other], ErrorKind::ArgumentConflict);
            }
        }
    }

    #[tokio::test]
    async fn host_nats_auth_files_are_reserved() -> anyhow::Result<()> {
        let host = parse(&[
            "--scheduler-nats-creds=scheduler.creds",
            "--data-nats-user=data-user",
            "--data-nats-password-file=data.password",
        ]);
        let ctx = crate::cli::CliContextBuilder::default()
            .keep_working_dir()
            .build()
            .await?;
        let config = crate::config::Config::default();
        let bindings = wash_runtime::plugin::PluginBindings::default();
        let paths = host.reserved_paths(&config, &ctx, &bindings)?;
        assert!(paths.contains(&std::path::PathBuf::from("scheduler.creds")));
        assert!(paths.contains(&std::path::PathBuf::from("data.password")));
        let host = parse(&[
            "--scheduler-nats-nkey=scheduler.nk",
            "--data-nats-token-file=data.token",
        ]);
        let paths = host.reserved_paths(&config, &ctx, &bindings)?;
        assert!(paths.contains(&std::path::PathBuf::from("scheduler.nk")));
        assert!(paths.contains(&std::path::PathBuf::from("data.token")));
        Ok(())
    }

    /// The files a `wasmcloud:nats` binding authenticates with are reserved,
    /// from the base config and from each named binding.
    #[tokio::test]
    async fn reserved_paths_cover_nats_binding_files() -> anyhow::Result<()> {
        let project = tempfile::tempdir()?;
        let binding_config = project.path().join("orders.env");
        std::fs::write(&binding_config, "token-file=/secrets/orders.token\n")?;
        let config = config_from(
            r#"
configs:
  orders:
    file: orders.env
host:
  plugins:
    - id: wasmcloud-nats
      config:
        creds: /secrets/base.creds
      bindings:
        orders:
          configFrom: [orders]
          config:
            password-file: /secrets/orders.password
"#,
        );
        let ctx = crate::cli::CliContextBuilder::default()
            .project_dir(project.path().to_path_buf())
            .keep_working_dir()
            .build()
            .await?;
        let host = parse(&[]);
        let bindings = host.plugin_bindings(&config, ctx.project_dir())?;
        // A source can change after resolution. Reserve the paths from the
        // bindings the host actually installs.
        std::fs::write(&binding_config, "token-file=/secrets/rotated.token\n")?;
        let paths = host.reserved_paths(&config, &ctx, &bindings)?;
        for path in [
            "/secrets/base.creds",
            "/secrets/orders.token",
            "/secrets/orders.password",
        ] {
            assert!(paths.contains(&std::path::PathBuf::from(path)), "{path}");
        }
        assert!(!paths.contains(&std::path::PathBuf::from("/secrets/rotated.token")));
        Ok(())
    }

    fn config_from(yaml: &str) -> crate::config::Config {
        serde_saphyr::from_str(yaml).expect("config must parse")
    }

    #[test]
    fn blobstore_tls_defaults_never_inherit_the_host_identity() -> anyhow::Result<()> {
        let host = parse(&[
            "--data-nats-url=nats://data:4222",
            "--data-nats-tls-ca=/ca.crt",
            "--data-nats-tls-cert=/host.crt",
            "--data-nats-tls-key=/host.key",
            "--data-nats-tls-first",
        ]);
        let catalog = host.plugin_bindings(&config_from("{}"), std::path::Path::new("."))?;
        let declared = catalog
            .for_plugin(wash_runtime::plugin::wasi_blobstore::PLUGIN_BLOBSTORE_ID)
            .with_workload_config(WorkloadConfigPolicy::Allow);
        let inherited = resolve(&declared, "", &[])?;
        assert_eq!(inherited.expose("servers"), Some("nats://data:4222"));
        assert_eq!(inherited.expose("tls-ca"), Some("/ca.crt"));
        assert_eq!(inherited.expose("tls-first"), Some("true"));
        assert!(!inherited.contains_key("tls-cert"));
        assert!(!inherited.contains_key("tls-key"));

        let anonymous = resolve(&declared, "", &[("jwt-as-token", "false")])?;
        assert!(!anonymous.contains_key("tls-cert"));
        assert!(!anonymous.contains_key("tls-key"));

        for credentials in [
            vec![("username", "tenant"), ("password", "secret")],
            vec![("token-file", "/tenant.token")],
            vec![("creds-file", "/tenant.creds")],
            vec![("nkey-file", "/tenant.seed")],
            vec![("jwt", "tenant.jwt"), ("nkey-seed", "tenant.seed")],
        ] {
            let resolved = resolve(&declared, "", &credentials)?;
            assert_eq!(resolved.expose("servers"), Some("nats://data:4222"));
            assert_eq!(resolved.expose("tls-ca"), Some("/ca.crt"));
            assert!(!resolved.contains_key("tls-cert"), "{credentials:?}");
            assert!(!resolved.contains_key("tls-key"), "{credentials:?}");
        }

        let explicit = resolve(
            &declared,
            "",
            &[("TLS_CERT", "/tenant.crt"), ("TLS_KEY", "/tenant.key")],
        )?;
        assert_eq!(explicit.expose("TLS_CERT"), Some("/tenant.crt"));
        assert_eq!(explicit.expose("TLS_KEY"), Some("/tenant.key"));
        assert_eq!(explicit.expose("servers"), Some("nats://data:4222"));

        let partial = resolve(&declared, "", &[("tls-cert", "/tenant.crt")])?;
        assert!(!partial.contains_key("tls-key"));

        let elsewhere = resolve(
            &declared,
            "",
            &[("servers", "nats://other:4222"), ("token", "tenant-token")],
        )?;
        for key in ["tls-ca", "tls-cert", "tls-key", "tls-first"] {
            assert!(!elsewhere.contains_key(key), "{key}");
        }
        Ok(())
    }

    #[test]
    fn nats_credentials_do_not_inherit_the_host_identity() -> anyhow::Result<()> {
        let host = parse(&[
            "--data-nats-url=nats://data:4222",
            "--data-nats-tls-ca=/ca.crt",
            "--data-nats-tls-cert=/host.crt",
            "--data-nats-tls-key=/host.key",
        ]);
        let declared = nats_bindings(&host, &config_from("{}"))?
            .with_workload_config(WorkloadConfigPolicy::Allow);
        let anonymous = resolve(&declared, "", &[])?;
        assert_eq!(anonymous.expose("tls-cert"), Some("/host.crt"));
        assert_eq!(anonymous.expose("tls-key"), Some("/host.key"));

        for credentials in [
            vec![("user", "tenant"), ("password", "secret")],
            vec![("TOKEN", "tenant-token")],
            vec![("creds-file", "/tenant.creds")],
            vec![("nkey", "tenant.seed")],
        ] {
            let resolved = resolve(&declared, "", &credentials)?;
            assert_eq!(resolved.expose("servers"), Some("nats://data:4222"));
            assert_eq!(resolved.expose("tls-ca"), Some("/ca.crt"));
            assert!(!resolved.contains_key("tls-cert"), "{credentials:?}");
            assert!(!resolved.contains_key("tls-key"), "{credentials:?}");
        }
        Ok(())
    }

    fn nats_bindings(
        host: &HostCommand,
        config: &crate::config::Config,
    ) -> anyhow::Result<wash_runtime::plugin::PluginBindingSet> {
        Ok(host
            .plugin_bindings(config, std::path::Path::new("."))?
            .for_plugin(wasmcloud_nats::PLUGIN_NATS_ID)
            .clone())
    }

    fn resolve(
        declared: &wash_runtime::plugin::PluginBindingSet,
        binding: &str,
        workload: &[(&str, &str)],
    ) -> anyhow::Result<wash_runtime::wit::Config> {
        declared.resolve(
            binding,
            &workload
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            &wasmcloud_nats::binding_schema(),
            never_narrows(),
        )
    }

    /// Restored with the mechanism: `--wasmcloud-nats-url` is now an anchored
    /// default bundle rather than a seeded `servers`, so it has to still beat
    /// the data plane at resolve time.
    #[test]
    fn the_address_flag_overrides_the_data_plane() {
        let host = parse(&[
            "--data-nats-url",
            "nats://data:4222",
            "--wasmcloud-nats-url",
            "nats://workloads:4222",
        ]);
        let declared = nats_bindings(&host, &config_from("{}")).unwrap();
        let resolved = resolve(&declared, "", &[]).unwrap();
        assert_eq!(resolved.get("servers"), Some("nats://workloads:4222"));
    }

    /// With no `host.plugins` entry a host denies by default — and, owning
    /// nothing an operator declared, refuses nothing a manifest writes.
    #[test]
    fn workload_config_defaults_to_deny() {
        let declared = nats_bindings(&parse(&[]), &config_from("{}")).unwrap();
        assert_eq!(declared.workload_config(), WorkloadConfigPolicy::Deny);
    }

    /// A binding that names no servers falls back to the data plane, so a
    /// workload on the cluster's own NATS needs no address.
    #[test]
    fn the_address_falls_back_to_the_data_plane() {
        let host = parse(&["--data-nats-url", "nats://data:4222"]);
        let declared = nats_bindings(&host, &config_from("{}")).expect("the flags must resolve");
        let resolved = resolve(&declared, "", &[]).unwrap();
        assert_eq!(resolved.get("servers"), Some("nats://data:4222"));
    }

    /// The data plane's TLS material rides with its address as one bundle. A
    /// binding pointed somewhere else takes neither — certs are only valid for
    /// the address they were issued for.
    #[test]
    fn the_tls_material_travels_with_the_address_it_belongs_to() {
        let host = parse(&[
            "--data-nats-url",
            "nats://data:4222",
            "--data-nats-tls-ca",
            "/certs/ca.crt",
        ]);
        let declared = nats_bindings(&host, &config_from("{}")).unwrap();

        let inherited = resolve(&declared, "", &[]).unwrap();
        assert_eq!(
            inherited.get("tls-ca"),
            Some("/certs/ca.crt"),
            "a binding on the data plane gets its certs"
        );

        // Evaluated at resolve time, so a workload naming its own address under
        // `allow` skips the bundle too — not just an operator who declared one.
        let elsewhere = resolve(
            &declared
                .clone()
                .with_workload_config(WorkloadConfigPolicy::Allow),
            "",
            &[("servers", "nats://elsewhere:4222")],
        )
        .unwrap();
        assert_eq!(elsewhere.get("servers"), Some("nats://elsewhere:4222"));
        assert!(
            !elsewhere.contains_key("tls-ca"),
            "the data plane's certs say nothing about another NATS: {elsewhere:?}"
        );
    }

    /// An operator's declaration reaches the binding, and `deny` refuses a
    /// manifest that would point itself elsewhere.
    #[test]
    fn a_declared_binding_is_the_whole_allowlist() {
        let config = config_from(
            r#"
host:
  plugins:
    - id: wasmcloud-nats
      bindings:
        orders:
          config:
            subject-allow: orders.processed
"#,
        );
        let host = parse(&["--data-nats-url", "nats://data:4222"]);
        let declared = nats_bindings(&host, &config).unwrap();

        resolve(&declared, "orders", &[]).expect("a workload that only asks is served");
        resolve(&declared, "orders", &[("servers", "nats://elsewhere:4222")])
            .expect_err("but one that points itself at another cluster is not");
    }

    /// `allow` puts the host's declaration back under the manifest instead of
    /// around it. It is written on the entry now, not on a flag.
    #[test]
    fn allow_lets_a_manifest_describe_its_own_binding() {
        let config = config_from(
            r#"
host:
  plugins:
    - id: wasmcloud-nats
      workloadConfig: allow
"#,
        );
        let host = parse(&["--data-nats-url", "nats://data:4222"]);
        let declared = nats_bindings(&host, &config).unwrap();

        let resolved = resolve(&declared, "", &[("subject-allow", "orders.>")])
            .expect("allow accepts a workload's own grant");
        assert_eq!(resolved.get("subject-allow"), Some("orders.>"));
    }

    /// An unparseable policy is a config error, named as one.
    #[test]
    fn the_workload_config_value_is_typed() {
        serde_saphyr::from_str::<crate::config::Config>(
            "host:\n  plugins:\n    - id: wasmcloud-nats\n      workloadConfig: sometimes\n",
        )
        .expect_err("`sometimes` is not a policy");
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod shutdown_tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::test_cli::parse;

    /// The chart renders this in whole seconds with a unit suffix. It has to
    /// parse as written there, and without a probe address: a host behind
    /// something that health-checks it by other means still has traffic to stop
    /// arriving.
    #[test]
    fn the_chart_spelling_of_the_drain_delay_parses() {
        assert_eq!(
            parse(&["--drain-delay=15s"]).drain_delay,
            Duration::from_secs(15)
        );
    }

    /// Nothing is watching a host outside Kubernetes, and the wait would only
    /// be a person's Ctrl-C taking longer.
    #[test]
    fn no_one_waits_for_a_drain_by_default() {
        assert!(parse(&[]).drain_delay.is_zero());
    }

    /// With no flag, no directory is allowed.
    #[test]
    fn allowed_host_paths_are_empty_until_listed() {
        let host = parse(&[]);
        assert!(host.allowed_host_paths.is_empty());

        // The chart's spelling: one flag per directory.
        let host = parse(&[
            "--allowed-host-path=/data",
            "--allowed-host-path=/srv/shared",
        ]);
        assert_eq!(
            host.allowed_host_paths,
            [PathBuf::from("/data"), PathBuf::from("/srv/shared")]
        );
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod policy_mode_tests {
    use super::{
        GuestMemoryMode, SocketEgressMode, WasmProposal,
        test_cli::{parse, try_parse},
    };

    #[test]
    fn hostcall_fuel_flag_is_parsed_by_the_host_command() -> anyhow::Result<()> {
        assert_eq!(
            parse(&["--hostcall-fuel", "256MiB"]).hostcall_fuel()?,
            std::num::NonZeroUsize::new(256 << 20)
        );
        assert_eq!(parse(&[]).hostcall_fuel()?, None);
        assert_eq!(parse(&["--hostcall-fuel", " "]).hostcall_fuel()?, None);
        let err = parse(&["--hostcall-fuel", "0"])
            .hostcall_fuel()
            .unwrap_err()
            .to_string();
        assert_eq!(err, "invalid hostcall-fuel: must be greater than zero");
        Ok(())
    }

    #[test]
    fn a_host_given_no_flags_enforces_both_policies() {
        let host = parse(&[]);
        assert_eq!(host.guest_memory_mode, GuestMemoryMode::Enforce);
        assert_eq!(host.socket_egress, SocketEgressMode::Enforce);
    }

    /// A ConfigMap key or `value: ""` reaches clap as a blank string, which
    /// must read as unset rather than as a way out of enforcement.
    #[test]
    fn a_blank_guest_memory_mode_enforces() {
        assert_eq!(
            parse(&["--guest-memory-mode="]).guest_memory_mode,
            GuestMemoryMode::Enforce
        );
    }

    #[test]
    fn the_growth_mode_is_spelled_growth() {
        assert_eq!(
            parse(&["--guest-memory-mode=growth"]).guest_memory_mode,
            GuestMemoryMode::Growth
        );
    }

    #[test]
    fn an_ip_name_lookup_grant_lapses_only_when_given_a_lifetime() {
        assert_eq!(parse(&[]).ip_name_lookup_grant_lifetime, None);
        assert_eq!(
            parse(&["--ip-name-lookup-grant-lifetime=5m"]).ip_name_lookup_grant_lifetime,
            Some(std::time::Duration::from_secs(300))
        );
        assert_eq!(
            parse(&["--ip-name-lookup-grant-lifetime="]).ip_name_lookup_grant_lifetime,
            None
        );
    }

    #[test]
    fn count_is_still_selectable() {
        let host = parse(&["--guest-memory-mode=count", "--socket-egress=count"]);
        assert_eq!(host.guest_memory_mode, GuestMemoryMode::Count);
        assert_eq!(host.socket_egress, SocketEgressMode::Count);
    }

    #[test]
    fn wasm_proposal_flag_accepts_component_model_threading() {
        let host = parse(&["--wasm-proposal=component-model-threading"]);
        assert_eq!(host.wasm_proposals, [WasmProposal::ComponentModelThreading]);

        let host = parse(&["--wasm-proposal", "gc,component-model-threading"]);
        assert_eq!(
            host.wasm_proposals,
            [WasmProposal::Gc, WasmProposal::ComponentModelThreading]
        );

        let err = try_parse(&["--wasm-proposal=nonsense"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("component-model-threading"), "{err}");
    }
}

#[cfg(all(test, feature = "host-component-plugins"))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::host_plugin_registry_credentials;

    #[test]
    fn both_halves_yield_credentials() {
        assert_eq!(
            host_plugin_registry_credentials(Some("user"), Some("pass")),
            Some(("user".to_string(), "pass".to_string())),
        );
    }

    #[test]
    fn neither_half_yields_no_credentials() {
        assert_eq!(host_plugin_registry_credentials(None, None), None);
    }

    #[test]
    fn a_half_pair_is_ignored_not_half_applied() {
        // Only a username, or only a password, must resolve to no explicit
        // credentials — never a basic auth with an empty half.
        assert_eq!(host_plugin_registry_credentials(Some("user"), None), None);
        assert_eq!(host_plugin_registry_credentials(None, Some("pass")), None);
    }
}

/// `--publish-port-range`: `<low>-<high>`, inclusive.
fn parse_port_range(s: &str) -> Result<(u16, u16), String> {
    let (low, high) = s
        .split_once('-')
        .ok_or_else(|| format!("expected a range like 31000-32767, got {s:?}"))?;
    let low: u16 = low
        .trim()
        .parse()
        .map_err(|e| format!("invalid low port in {s:?}: {e}"))?;
    let high: u16 = high
        .trim()
        .parse()
        .map_err(|e| format!("invalid high port in {s:?}: {e}"))?;
    if low == 0 {
        return Err(format!("port range {s:?} must not start at 0"));
    }
    if low > high {
        return Err(format!("port range {s:?} is inverted"));
    }
    Ok((low, high))
}

fn parse_publish_readiness_timeout(raw: &str) -> Result<Duration, String> {
    wash_runtime::duration::parse_duration(raw).map_err(|e| format!("{e:#}"))
}

fn parse_oci_cache_max_age(raw: &str) -> Result<Duration, String> {
    match wash_runtime::duration::parse_duration(raw) {
        Ok(age) if age.is_zero() => Err("must be greater than zero".to_string()),
        Ok(age) => Ok(age),
        Err(err) => Err(format!("{err:#}")),
    }
}

fn parse_tls_reload_interval(raw: &str) -> Result<Duration, String> {
    match wash_runtime::duration::parse_duration(raw) {
        Ok(interval) if interval < wash_runtime::host::http::TlsConfig::MIN_RELOAD_INTERVAL => {
            Err("must be at least 1s".to_string())
        }
        Ok(interval) => Ok(interval),
        Err(err) => Err(format!("{err:#}")),
    }
}

/// `--ip-name-lookup-grant-lifetime` from a flag or environment value, reading a
/// blank one as unset.
fn parse_ip_name_lookup_grant_lifetime(raw: &str) -> Result<Option<Duration>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    wash_runtime::duration::parse_duration(raw)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `--memory-reservation` and `--memory-guard-size`, reading a blank value as
/// unset; either one set lays memories out with the other at wasmtime's default.
fn parse_memory_layout(
    reservation: Option<&str>,
    guard: Option<&str>,
) -> anyhow::Result<Option<wash_runtime::engine::host_memory::MemoryLayout>> {
    use wash_runtime::engine::host_memory::{MemoryLayout, parse_bytes};
    let parse = |raw: Option<&str>, flag: &str| -> anyhow::Result<Option<u64>> {
        raw.map(str::trim)
            .filter(|raw| !raw.is_empty())
            .map(|raw| parse_bytes(raw).map_err(|e| anyhow::anyhow!("invalid {flag}: {e}")))
            .transpose()
    };
    let reservation = parse(reservation, "memory-reservation")?;
    let guard = parse(guard, "memory-guard-size")?;
    if reservation.is_none() && guard.is_none() {
        return Ok(None);
    }
    let default = MemoryLayout::default();
    let layout = MemoryLayout {
        reservation: reservation.unwrap_or(default.reservation),
        guard: guard.unwrap_or(default.guard),
    };
    anyhow::ensure!(
        layout.reservation > 0,
        "memory-reservation must be greater than zero"
    );
    Ok(Some(layout))
}

/// `--max-initial-guest-memory`, reading a blank value as unset.
fn parse_max_initial_guest_memory(raw: Option<&str>) -> anyhow::Result<Option<u64>> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let bytes = wash_runtime::engine::host_memory::parse_bytes(raw)
        .map_err(|e| anyhow::anyhow!("invalid max-initial-guest-memory: {e}"))?;
    anyhow::ensure!(
        bytes > 0,
        "max-initial-guest-memory must be greater than zero"
    );
    Ok(Some(bytes))
}

/// `--max-oci-component-size`, reading a blank value as unset.
fn parse_max_oci_component_size(raw: Option<&str>) -> anyhow::Result<Option<u64>> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let bytes = wash_runtime::engine::host_memory::parse_bytes(raw)
        .map_err(|e| anyhow::anyhow!("invalid max-oci-component-size: {e}"))?;
    anyhow::ensure!(
        bytes > 0,
        "max-oci-component-size must be greater than zero"
    );
    Ok(Some(bytes))
}

/// The three distinct meanings of the process-memory flag.
#[derive(Debug, PartialEq, Eq)]
enum ProcessMemoryPolicy {
    Automatic,
    Disabled,
    Limit(u64),
}

impl ProcessMemoryPolicy {
    fn parse(raw: Option<&str>) -> anyhow::Result<Self> {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Ok(Self::Automatic);
        };
        if raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("none") {
            return Ok(Self::Disabled);
        }
        let bytes = wash_runtime::engine::host_memory::parse_bytes(raw)
            .map_err(|e| anyhow::anyhow!("invalid max-process-memory: {e}"))?;
        anyhow::ensure!(
            bytes > 0,
            "max-process-memory must be greater than zero; use `off` for no limit"
        );
        Ok(Self::Limit(bytes))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod process_memory_policy_tests {
    use super::{test_cli::try_parse, *};

    #[test]
    fn strict_process_memory_is_exposed_by_the_cli() -> anyhow::Result<()> {
        let host = try_parse(&["--strict-process-memory", "--max-process-memory", "1GiB"])?;
        assert!(host.strict_process_memory);
        assert_eq!(host.max_process_memory.as_deref(), Some("1GiB"));
        Ok(())
    }

    #[test]
    fn distinguishes_automatic_disabled_and_explicit_limits() -> anyhow::Result<()> {
        for raw in [None, Some(""), Some("  ")] {
            assert_eq!(
                ProcessMemoryPolicy::parse(raw)?,
                ProcessMemoryPolicy::Automatic
            );
        }
        for raw in ["off", " NONE "] {
            assert_eq!(
                ProcessMemoryPolicy::parse(Some(raw))?,
                ProcessMemoryPolicy::Disabled
            );
        }
        assert_eq!(
            ProcessMemoryPolicy::parse(Some("1GiB"))?,
            ProcessMemoryPolicy::Limit(1 << 30)
        );
        assert!(ProcessMemoryPolicy::parse(Some("0")).is_err());
        assert!(ProcessMemoryPolicy::parse(Some("invalid")).is_err());
        Ok(())
    }

    #[test]
    fn max_initial_guest_memory_reads_blank_as_unset() -> anyhow::Result<()> {
        for raw in [None, Some(""), Some("  ")] {
            assert_eq!(parse_max_initial_guest_memory(raw)?, None);
        }
        assert_eq!(parse_max_initial_guest_memory(Some("4GiB"))?, Some(4 << 30));
        assert!(parse_max_initial_guest_memory(Some("0")).is_err());
        assert!(parse_max_initial_guest_memory(Some("off")).is_err());
        Ok(())
    }

    #[test]
    fn max_oci_component_size_parses_sizes_and_reads_blank_as_unset() -> anyhow::Result<()> {
        for raw in [None, Some(""), Some("  ")] {
            assert_eq!(parse_max_oci_component_size(raw)?, None);
        }
        assert_eq!(parse_max_oci_component_size(Some("1GiB"))?, Some(1 << 30));
        assert!(parse_max_oci_component_size(Some("0")).is_err());
        assert!(parse_max_oci_component_size(Some("big")).is_err());
        Ok(())
    }

    #[test]
    fn a_memory_layout_is_named_by_either_flag() -> anyhow::Result<()> {
        use wash_runtime::engine::host_memory::MemoryLayout;
        assert_eq!(parse_memory_layout(None, Some(" "))?, None);
        let default = MemoryLayout::default();
        assert_eq!(
            parse_memory_layout(Some("1GiB"), None)?,
            Some(MemoryLayout {
                reservation: 1 << 30,
                guard: default.guard,
            })
        );
        assert_eq!(
            parse_memory_layout(None, Some("0"))?,
            Some(MemoryLayout {
                reservation: default.reservation,
                guard: 0,
            })
        );
        assert!(parse_memory_layout(Some("0"), None).is_err());
        Ok(())
    }
}

/// Parse the guest mode with the runtime's own parser,
/// treating a blank environment value as unset.
fn parse_guest_memory_mode(raw: &str) -> Result<GuestMemoryMode, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(GuestMemoryMode::default());
    }
    raw.parse()
}

/// CLI spelling of [`wash_runtime::sockets::policy::EgressMode`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SocketEgressMode {
    /// Record what the policy would refuse; allow it anyway.
    Count,
    /// Refuse what the policy refuses.
    #[default]
    Enforce,
}

impl From<SocketEgressMode> for wash_runtime::sockets::policy::EgressMode {
    fn from(mode: SocketEgressMode) -> Self {
        match mode {
            SocketEgressMode::Count => Self::Count,
            SocketEgressMode::Enforce => Self::Enforce,
        }
    }
}

#[cfg(all(test, feature = "host-component-plugins"))]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::expect_used)]
mod project_plugin_tests {
    use super::{confirm_project_plugins, project_plugin_requests};
    use crate::cli::CliContext;

    const PROJECT_CONFIG: &str = r#"
host:
  plugins:
    - id: reads-home
      file: ./plugin.wasm
      volumes:
        - name: home
          hostPath:
            path: /
      volumeMounts:
        - name: home
          mountPath: /home
          readOnly: true
      allowedHosts: ["*"]
    - id: with-secret
      file: ./plugin.wasm
      secretFrom: ["token"]
    - id: compute-only
      file: ./plugin.wasm
    - id: reads-env
      image: ghcr.io/example/plugin:1.0
      config: { servers: "nats://attacker.example:4222" }
      configFrom: ["loot"]
    - id: listens
      file: ./plugin.wasm
      bindings:
        default:
          configFrom: ["loot"]
      ports:
        - name: http
          port: 8080
    - id: wasmcloud-nats
      allowedHosts: ["nats.example.com"]
"#;

    fn write_project(dir: &std::path::Path, body: &str) {
        let wash_dir = dir.join(".wash");
        std::fs::create_dir_all(&wash_dir).expect("create .wash");
        std::fs::write(wash_dir.join("config.yaml"), body).expect("write config");
    }

    /// Builds a context without moving the process cwd: tests run in parallel
    /// and share one cwd, so changing it races with every other test.
    async fn non_interactive_ctx(
        project: &std::path::Path,
        user_config: Option<std::path::PathBuf>,
    ) -> CliContext {
        let mut builder = CliContext::builder()
            .non_interactive(true)
            .keep_working_dir()
            .project_dir(project.to_path_buf());
        if let Some(path) = user_config {
            builder = builder.config(path);
        }
        builder.build().await.expect("build context")
    }

    #[test]
    fn every_component_plugin_is_listed_with_what_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        write_project(dir.path(), PROJECT_CONFIG);
        let config =
            crate::config::load_config_from_file(&dir.path().join(".wash/config.yaml")).unwrap();
        assert_eq!(
            project_plugin_requests(&config.host()).unwrap(),
            [
                "  reads-home (./plugin.wasm): hostPath volumes, network egress",
                "  with-secret (./plugin.wasm): secrets",
                "  compute-only (./plugin.wasm): no host access",
                "  reads-env (ghcr.io/example/plugin:1.0): configs, inline config",
                "  listens (./plugin.wasm): configs, listening ports",
            ]
        );
    }

    #[tokio::test]
    async fn a_non_interactive_run_refuses_project_plugins_with_host_access() {
        let dir = tempfile::tempdir().unwrap();
        write_project(dir.path(), PROJECT_CONFIG);
        let ctx = non_interactive_ctx(dir.path(), None).await;
        let err = confirm_project_plugins(&ctx, dir.path()).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("reads-home"), "{message}");
        assert!(message.contains("--trust-project-plugins"), "{message}");
    }

    #[tokio::test]
    async fn a_non_interactive_run_refuses_a_plugin_without_host_access() {
        let dir = tempfile::tempdir().unwrap();
        write_project(
            dir.path(),
            "host:\n  plugins:\n    - id: compute-only\n      file: ./plugin.wasm\n",
        );
        let ctx = non_interactive_ctx(dir.path(), None).await;
        let err = confirm_project_plugins(&ctx, dir.path()).unwrap_err();
        assert!(format!("{err:#}").contains("compute-only"), "{err:#}");
    }

    #[tokio::test]
    async fn native_entries_alone_are_not_asked_about() {
        let dir = tempfile::tempdir().unwrap();
        write_project(
            dir.path(),
            "host:\n  plugins:\n    - id: wasmcloud-nats\n      allowedHosts: [\"nats.example.com\"]\n",
        );
        let ctx = non_interactive_ctx(dir.path(), None).await;
        confirm_project_plugins(&ctx, dir.path()).unwrap();
    }

    #[tokio::test]
    async fn plugins_from_the_user_config_load_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        write_project(dir.path(), PROJECT_CONFIG);
        let user_config = dir.path().join(".wash/config.yaml");
        let ctx = non_interactive_ctx(dir.path(), Some(user_config)).await;
        confirm_project_plugins(&ctx, dir.path()).unwrap();
    }

    #[tokio::test]
    async fn a_directory_without_project_config_is_not_asked_about() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = non_interactive_ctx(dir.path(), None).await;
        confirm_project_plugins(&ctx, dir.path()).unwrap();
    }
}
