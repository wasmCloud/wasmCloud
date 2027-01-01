mod async_p3;

/// Sync (`0.1.1-draft`) `PgValue` <-> tokio-postgres conversions.
///
/// The conversion body lives in `conversions.rs` and is shared verbatim with the
/// async (`0.2.0`) binding (see that file's header). `include!` pastes it here
/// with this binding's generated types in scope; only `into_result_row` (the
/// sync `result-row` of named entries) is specific to this binding.
mod conversions {
    use super::bindings::wasmcloud::postgres0_1_1_draft::query::{PgValue, ResultRow};
    use super::bindings::wasmcloud::postgres0_1_1_draft::types::{
        Date, HashableF64, MacAddressEui48, MacAddressEui64, Offset, ResultRowEntry, Time,
        Timestamp, TimestampTz,
    };

    /// Build a `result-row` (a list of named `result-row-entry`) from a [`Row`].
    ///
    /// A column that does not decode is an error for the guest, not a panic:
    /// `Row::get` panics on any decode failure.
    ///
    /// The row is sized to its column count up front: collecting through a
    /// fallible iterator starts at a capacity of four, which would hold
    /// several entries per row more than the result ceiling charges for.
    pub(super) fn into_result_row(r: Row) -> Result<ResultRow, String> {
        let mut entries = Vec::with_capacity(r.columns().len());
        for (idx, col) in r.columns().iter().enumerate() {
            let value = r
                .try_get(idx)
                .map_err(|e| format!("column {idx} ({}): {e}", col.name()))?;
            entries.push(ResultRowEntry {
                column_name: col.name().into(),
                value,
            });
        }
        Ok(entries)
    }

    include!("conversions.rs");
}

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use futures::TryStreamExt;
use tokio::sync::RwLock;
use tokio_postgres::types::Type as PgType;
use tracing::instrument;
use url::Url;

use crate::engine::ctx::{ActiveCtx, SharedCtx, extract_active_ctx};
use crate::engine::workload::WorkloadItem;
#[cfg(feature = "wasm_component_model_implements")]
use crate::plugin::multiplex::Multiplexer;
use crate::plugin::{HostPlugin, WitInterfaces};
use crate::wit::{WitInterface, WitWorld};

use conversions::into_result_row;

/// `(implements ..)` named per-credential routing: [`PgId`], its provider, the
/// named-import host impls, and the multiplex constructors. The shared query
/// helpers (`execute_query`, `pg_error_string`) and the legacy per-component
/// path stay here in the parent module.
#[cfg(feature = "wasm_component_model_implements")]
mod multiplexed;
#[cfg(feature = "wasm_component_model_implements")]
pub use multiplexed::PgId;

pub(crate) const PLUGIN_POSTGRES_ID: &str = "wasmcloud-postgres";
const DEFAULT_POOL_SIZE: usize = 10;
/// Upper bound on `pool_size` so deadpool's `VecDeque::with_capacity` and
/// `Semaphore::new` cannot panic on an oversized value.
const MAX_POOL_SIZE: usize = 4096;
/// Default ceiling on the bytes one `query` call may return through the sync
/// (`0.1.1-draft`) surface, which hands the guest the whole result at once, and
/// on the bytes of any one row the async (`0.2.0`) surface streams.
/// Operators can change it with the `max_result_bytes` URL parameter.
const DEFAULT_MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;

// Two variants of the same `postgres` world. They generate identical
// `bindings::wasmcloud::postgres0_1_1_draft::{types,query,prepared}` modules (so the legacy
// per-component path and `conversions` are unaffected); the implements variant
// additionally generates `bindings::named_imports::*` for `(implements ..)`
// routing. `types` carries no functions, so it is linked once and left unnamed.
#[cfg(not(feature = "wasm_component_model_implements"))]
mod bindings {
    crate::wasmtime::component::bindgen!({
        world: "postgres",
        imports: { default: async | trappable | tracing },
    });
}

#[cfg(feature = "wasm_component_model_implements")]
mod bindings {
    crate::wasmtime::component::bindgen!({
        world: "postgres",
        imports: { default: async | trappable | tracing },
        // Allow a component to import `wasmcloud:postgres` multiple times via
        // `(implements ..)`, routing each named import to its own credentialed
        // connection pool (the embedder-chosen `id`).
        named_imports: {
            "wasmcloud:postgres/query": super::PgId,
            "wasmcloud:postgres/prepared": super::PgId,
        },
    });
}

use bindings::wasmcloud::postgres0_1_1_draft::prepared;
use bindings::wasmcloud::postgres0_1_1_draft::query;
use bindings::wasmcloud::postgres0_1_1_draft::types;

// `pub` because these appear in `PgId`'s public query/exec API.
pub use query::{PgValue, QueryError, ResultRow};

use prepared::{PreparedStatementExecError, StatementPrepareError};

/// A prepared statement entry stored by the plugin.
/// Contains the original SQL, the inferred parameter types, and the database name.
struct PreparedEntry {
    sql: String,
    param_types: Vec<PgType>,
    database: String,
    /// The workload whose component prepared it, so that workload's unbind
    /// reaps it.
    workload_id: String,
}

/// The database a component's unnamed postgres import is configured for.
struct ComponentDatabase {
    /// The workload the component belongs to, so that workload's unbind
    /// drops the mapping.
    workload_id: String,
    database: String,
}

/// wasmcloud:postgres host plugin.
///
/// Manages postgres connection pools at the host level and routes workload
/// queries to the appropriate database via a connection bouncer pattern.
#[derive(Clone)]
pub struct WasmcloudPostgres {
    /// Base config parsed from URL (no dbname set)
    base_config: tokio_postgres::Config,
    /// Max pool size per database
    pool_size: usize,
    /// Most bytes one sync `query` result, or one async row, may hold, see
    /// [`execute_query`]
    max_result_bytes: usize,
    /// Whether TLS should be used for connections
    tls: bool,
    /// database_name -> Pool
    pools: Arc<RwLock<HashMap<String, Pool>>>,
    /// prepared_statement_token -> PreparedEntry
    prepared_statements: Arc<RwLock<HashMap<String, PreparedEntry>>>,
    /// component_id -> database the component is configured for
    component_databases: Arc<RwLock<HashMap<String, ComponentDatabase>>>,
    /// Notifies the pool reaper that an unbind happened
    pool_reaper_notify: Arc<tokio::sync::Notify>,
    /// Multiplexing core for `(implements ..)` named imports: builds and shares
    /// a per-credential [`PgId`] connection pool per named host interface, keyed
    /// by URL so identical interfaces reuse one pool across workload binds.
    #[cfg(feature = "wasm_component_model_implements")]
    mux: Arc<Multiplexer<PgId>>,
}

impl WasmcloudPostgres {
    /// Create a new WasmcloudPostgres plugin from a postgres URL.
    ///
    /// The URL should contain credentials, host/port, sslmode, and optionally pool_size
    /// and max_result_bytes. The database name should NOT be included - workloads
    /// provide it via config.
    ///
    /// `max_result_bytes` (default 64 MiB) caps the rows one sync `query` call may
    /// return, counted as the host row and entry structs plus each column's name
    /// and decoded value. The async interface streams rows and applies it to each
    /// row instead.
    /// A named import's `url` accepts the same parameter.
    ///
    /// `sslmode=require`, `verify-ca`, and `verify-full` all enable TLS and verify both
    /// the server certificate chain and hostname against public web PKI roots (so
    /// `verify-ca` behaves like `verify-full` with public roots only; `sslrootcert` is
    /// not supported).
    ///
    /// Example: `postgres://user:pass@bouncer:6432?sslmode=require&pool_size=10`
    pub fn new(url: &Url) -> anyhow::Result<Self> {
        let mut parsed = parse_pg_url(url.as_str())?;

        // Strip dbname from the base config - workloads set this via their config
        parsed.config.dbname("");

        Ok(Self::with_base(
            parsed.config,
            parsed.pool_size,
            parsed.max_result_bytes,
            parsed.tls,
        ))
    }

    /// Assemble a plugin around an already-parsed base config, fresh shared state
    /// and (under the implements feature) the named-import multiplexer.
    fn with_base(
        base_config: tokio_postgres::Config,
        pool_size: usize,
        max_result_bytes: usize,
        tls: bool,
    ) -> Self {
        Self {
            base_config,
            pool_size,
            max_result_bytes,
            tls,
            pools: Arc::new(RwLock::new(HashMap::new())),
            prepared_statements: Arc::new(RwLock::new(HashMap::new())),
            component_databases: Arc::new(RwLock::new(HashMap::new())),
            pool_reaper_notify: Arc::new(tokio::sync::Notify::new()),
            #[cfg(feature = "wasm_component_model_implements")]
            mux: Arc::new(Self::multiplexer()),
        }
    }

    /// Get or lazily create a connection pool for the given database name.
    async fn get_or_create_pool(&self, database: &str) -> anyhow::Result<Pool> {
        // Fast path: pool already exists
        {
            let pools = self.pools.read().await;
            if let Some(pool) = pools.get(database) {
                return Ok(pool.clone());
            }
        }

        // Slow path: create pool
        let mut pools = self.pools.write().await;
        // Double-check after acquiring write lock
        if let Some(pool) = pools.get(database) {
            return Ok(pool.clone());
        }

        let mut pg_config = self.base_config.clone();
        pg_config.dbname(database);

        let pool = build_pool(pg_config, self.pool_size, self.tls)?;

        pools.insert(database.to_string(), pool.clone());
        Ok(pool)
    }

    /// Look up the database name for a component.
    async fn database_for_component(&self, component_id: &str) -> Option<String> {
        self.component_databases
            .read()
            .await
            .get(component_id)
            .map(|c| c.database.clone())
    }
}

/// Build a deadpool connection pool for `pg_config`, installing the process
/// rustls crypto provider before constructing the TLS connector.
fn build_pool(
    pg_config: tokio_postgres::Config,
    pool_size: usize,
    tls: bool,
) -> anyhow::Result<Pool> {
    let mgr_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };

    if tls {
        crate::init_crypto();
        let tls_config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth();
        let tls = tokio_postgres_rustls::MakeRustlsConnect::new(tls_config);
        let mgr = Manager::from_config(pg_config, tls, mgr_config);
        Pool::builder(mgr)
            .max_size(pool_size)
            .build()
            .context("failed to build TLS connection pool")
    } else {
        let mgr = Manager::from_config(pg_config, tokio_postgres::NoTls, mgr_config);
        Pool::builder(mgr)
            .max_size(pool_size)
            .build()
            .context("failed to build connection pool")
    }
}

/// Parsed postgres connection settings extracted from a single pass over a URL.
struct ParsedPgUrl {
    config: tokio_postgres::Config,
    pool_size: usize,
    max_result_bytes: usize,
    tls: bool,
}

/// Parse a postgres URL into a [`tokio_postgres::Config`], pool size, sync query
/// result limit, and TLS flag.
///
/// `tokio_postgres` rejects a query key or `sslmode` value it does not know,
/// so the options this plugin reads itself are handled before parsing:
/// `pool_size` and `max_result_bytes` are validated and stripped, and `sslmode=verify-ca` / `verify-full`
/// are rewritten to `sslmode=require`. Every TLS connection verifies both the
/// server certificate chain and hostname against the public web PKI roots, so
/// `require` and `verify-ca` behave like `verify-full` with public roots only
/// (`sslrootcert` is not supported).
///
/// Duplicate `pool_size`, `max_result_bytes` or `sslmode` parameters are refused so the plugin's
/// pool/TLS choice can never disagree with `tokio_postgres::Config`.
fn parse_pg_url(url: &str) -> anyhow::Result<ParsedPgUrl> {
    let mut pool_size: Option<usize> = None;
    let mut max_result_bytes: Option<usize> = None;
    let rewritten;
    let config_input = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        // Strip any RFC 3986 fragment before splitting the query string so it
        // cannot bleed into the last query parameter's value.
        let without_fragment = url.split_once('#').map_or(url, |(before, _)| before);
        match without_fragment.split_once('?') {
            Some((base, query)) => {
                let mut params = Vec::new();
                let mut seen_sslmode = false;

                for param in query.split('&') {
                    if param.is_empty() {
                        params.push(param);
                        continue;
                    }

                    let Some((raw_key, raw_value)) = param.split_once('=') else {
                        match percent_decode(param).as_ref() {
                            "pool_size" => {
                                bail!("pool_size must be a positive integer up to {MAX_POOL_SIZE}")
                            }
                            "max_result_bytes" => bail!(MAX_RESULT_BYTES_ERROR),
                            _ => {}
                        }
                        params.push(param);
                        continue;
                    };

                    let key = percent_decode(raw_key);
                    match key.as_ref() {
                        "pool_size" => {
                            let value = percent_decode(raw_value);
                            let parsed = parse_pool_size(&value)?;
                            if pool_size.replace(parsed).is_some() {
                                bail!("duplicate pool_size parameter in postgres URL");
                            }
                        }
                        "max_result_bytes" => {
                            let value = percent_decode(raw_value);
                            let parsed = parse_max_result_bytes(&value)?;
                            if max_result_bytes.replace(parsed).is_some() {
                                bail!("duplicate max_result_bytes parameter in postgres URL");
                            }
                        }
                        "sslmode" => {
                            if seen_sslmode {
                                bail!("duplicate sslmode parameter in postgres URL");
                            }
                            seen_sslmode = true;

                            let value = percent_decode(raw_value);
                            if matches!(value.as_ref(), "verify-ca" | "verify-full") {
                                params.push("sslmode=require");
                            } else {
                                params.push(param);
                            }
                        }
                        _ => params.push(param),
                    }
                }

                rewritten = if params.is_empty() {
                    base.to_string()
                } else {
                    format!("{base}?{}", params.join("&"))
                };
                rewritten.as_str()
            }
            None => without_fragment,
        }
    } else {
        url
    };

    let config: tokio_postgres::Config = config_input
        .parse()
        .context("failed to parse postgres config")?;
    let tls = config.get_ssl_mode() == tokio_postgres::config::SslMode::Require;

    Ok(ParsedPgUrl {
        config,
        pool_size: pool_size.unwrap_or(DEFAULT_POOL_SIZE),
        max_result_bytes: max_result_bytes.unwrap_or(DEFAULT_MAX_RESULT_BYTES),
        tls,
    })
}

/// Validate a decoded `pool_size` query value.
///
/// Rejects zero (which leaves every query waiting forever for a connection),
/// non-numeric or signed strings, and values above [`MAX_POOL_SIZE`] (which
/// would panic deadpool when allocating the pool or semaphore).
fn parse_pool_size(value: &str) -> anyhow::Result<usize> {
    if value.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(size) = value.parse::<usize>()
        && (1..=MAX_POOL_SIZE).contains(&size)
    {
        return Ok(size);
    }
    bail!("pool_size must be a positive integer up to {MAX_POOL_SIZE}")
}

const MAX_RESULT_BYTES_ERROR: &str = "max_result_bytes must be a positive integer";

/// Validate a decoded `max_result_bytes` query value: a positive byte count.
fn parse_max_result_bytes(value: &str) -> anyhow::Result<usize> {
    if value.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(limit) = value.parse::<usize>()
        && limit > 0
    {
        return Ok(limit);
    }
    bail!(MAX_RESULT_BYTES_ERROR)
}

/// Percent-decode a single query key or value using RFC 3986 `%XX` escapes,
/// leaving `+` literal to match `tokio_postgres`.
fn percent_decode(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&b'%') {
        return Cow::Borrowed(input);
    }

    let mut rest = input.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%'
            && let [hi, lo, after @ ..] = tail
            && let (Some(hi), Some(lo)) = (hex_nibble(*hi), hex_nibble(*lo))
        {
            out.push((hi << 4) | lo);
            rest = after;
            continue;
        }
        out.push(byte);
        rest = tail;
    }

    String::from_utf8(out).map_or(Cow::Borrowed(input), Cow::Owned)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Check every address `config` would dial, as `tokio_postgres` picks them: a
/// `hostaddr` is dialed in place of its `host`, and a single port applies to
/// every host. A unix socket has no host for `allowedHosts` to name.
fn check_egress(
    config: &tokio_postgres::Config,
    policy: &crate::plugin::PluginEgressPolicy,
) -> anyhow::Result<()> {
    let hosts = config.get_hosts();
    let hostaddrs = config.get_hostaddrs();
    let ports = config.get_ports();
    for i in 0..hosts.len().max(hostaddrs.len()) {
        let port = ports
            .get(i)
            .or_else(|| ports.first())
            .copied()
            .unwrap_or(5432);
        match (hostaddrs.get(i), hosts.get(i)) {
            (Some(addr), _) => policy.check_host_port("postgres", &addr.to_string(), port)?,
            (None, Some(tokio_postgres::config::Host::Tcp(host))) => {
                policy.check_host_port("postgres", host, port)?
            }
            #[cfg(unix)]
            (None, Some(tokio_postgres::config::Host::Unix(path))) => bail!(
                "postgres endpoint {path:?} is a unix socket, which allowedHosts cannot permit"
            ),
            (None, None) => {}
        }
    }
    Ok(())
}

/// What each host [`check_egress`] accepted resolves to now. A host with a
/// `hostaddr` is never looked up, so only the others are resolved.
#[cfg(feature = "wasm_component_model_implements")]
async fn check_resolved_egress(
    config: &tokio_postgres::Config,
    policy: &crate::plugin::PluginEgressPolicy,
) -> anyhow::Result<()> {
    let hostaddrs = config.get_hostaddrs();
    let ports = config.get_ports();
    let lookups = config
        .get_hosts()
        .iter()
        .enumerate()
        .filter_map(|(i, host)| match (hostaddrs.get(i), host) {
            (None, tokio_postgres::config::Host::Tcp(host)) => {
                let port = ports
                    .get(i)
                    .or_else(|| ports.first())
                    .copied()
                    .unwrap_or(5432);
                Some(policy.check_resolved(host, port, crate::host::declared_port::Protocol::Tcp))
            }
            _ => None,
        });
    futures::future::try_join_all(lookups).await.map(drop)
}

/// The one database an unnamed import's resolved config selects. A workload
/// that leaves `database` unset under `deny` takes the operator's whole
/// ceiling, which names one database only when the operator listed one.
fn component_database(config: &crate::wit::Config) -> anyhow::Result<String> {
    let Some(database) = config.value("database") else {
        bail!("wasmcloud:postgres requires a 'database' config parameter")
    };
    if database.expose().contains(',') {
        bail!(
            "wasmcloud:postgres `database` resolves to several databases ({database}); set \
             `database` to one of them in the workload's config"
        );
    }
    Ok(database.expose().to_string())
}

// ── Host trait implementations ──────────────────────────────────────────────

impl<'a> types::Host for ActiveCtx<'a> {}

impl<'a> query::Host for ActiveCtx<'a> {
    #[instrument(name = "wasmcloud.postgres.query", skip_all, fields(query = %q))]
    async fn query(
        &mut self,
        q: String,
        params: Vec<PgValue>,
    ) -> wasmtime::Result<Result<Vec<query::ResultRow>, QueryError>> {
        let plugin = self.try_get_plugin::<WasmcloudPostgres>(PLUGIN_POSTGRES_ID)?;

        let component_id = self.component_id.to_string();
        let database = match plugin.database_for_component(&component_id).await {
            Some(db) => db,
            None => {
                return Ok(Err(QueryError::Unexpected(
                    "no database configured for this component".to_string(),
                )));
            }
        };

        let pool = match plugin.get_or_create_pool(&database).await {
            Ok(p) => p,
            Err(e) => {
                return Ok(Err(QueryError::Unexpected(format!(
                    "failed to get connection pool: {e}"
                ))));
            }
        };

        let client = match pool.get().await {
            Ok(c) => c,
            Err(e) => {
                return Ok(Err(QueryError::Unexpected(format!(
                    "failed to get connection: {e}"
                ))));
            }
        };

        Ok(execute_query(client, &q, &params, plugin.max_result_bytes).await)
    }

    #[instrument(name = "wasmcloud.postgres.query_batch", skip_all, fields(query = %q))]
    async fn query_batch(&mut self, q: String) -> wasmtime::Result<Result<(), QueryError>> {
        let plugin = self.try_get_plugin::<WasmcloudPostgres>(PLUGIN_POSTGRES_ID)?;

        let component_id = self.component_id.to_string();
        let database = match plugin.database_for_component(&component_id).await {
            Some(db) => db,
            None => {
                return Ok(Err(QueryError::Unexpected(
                    "no database configured for this component".to_string(),
                )));
            }
        };

        let pool = match plugin.get_or_create_pool(&database).await {
            Ok(p) => p,
            Err(e) => {
                return Ok(Err(QueryError::Unexpected(format!(
                    "failed to get connection pool: {e}"
                ))));
            }
        };

        let client = match pool.get().await {
            Ok(c) => c,
            Err(e) => {
                return Ok(Err(QueryError::Unexpected(format!(
                    "failed to get connection: {e}"
                ))));
            }
        };

        match client.batch_execute(&q).await {
            Ok(()) => Ok(Ok(())),
            Err(e) => Ok(Err(QueryError::InvalidQuery(format!(
                "batch execution failed: {}",
                pg_error_string(&e)
            )))),
        }
    }
}

impl<'a> prepared::Host for ActiveCtx<'a> {
    #[instrument(name = "wasmcloud.postgres.prepare", skip_all)]
    async fn prepare(
        &mut self,
        statement: String,
    ) -> wasmtime::Result<Result<String, StatementPrepareError>> {
        let plugin = self.try_get_plugin::<WasmcloudPostgres>(PLUGIN_POSTGRES_ID)?;

        let database = match plugin.database_for_component(&self.component_id).await {
            Some(db) => db,
            None => {
                return Ok(Err(StatementPrepareError::Unexpected(
                    "no database configured for this component".to_string(),
                )));
            }
        };

        let pool = match plugin.get_or_create_pool(&database).await {
            Ok(p) => p,
            Err(e) => {
                return Ok(Err(StatementPrepareError::Unexpected(format!(
                    "failed to get connection pool: {e}"
                ))));
            }
        };

        let client = match pool.get().await {
            Ok(c) => c,
            Err(e) => {
                return Ok(Err(StatementPrepareError::Unexpected(format!(
                    "failed to get connection: {e}"
                ))));
            }
        };

        let stmt = match client.prepare(&statement).await {
            Ok(s) => s,
            Err(e) => {
                return Ok(Err(StatementPrepareError::Unexpected(format!(
                    "prepare failed: {}",
                    pg_error_string(&e)
                ))));
            }
        };

        let token = ulid::Ulid::new().to_string();
        let param_types = stmt.params().to_vec();

        plugin.prepared_statements.write().await.insert(
            token.clone(),
            PreparedEntry {
                sql: statement,
                param_types,
                database,
                workload_id: self.workload_id.to_string(),
            },
        );

        Ok(Ok(token))
    }

    #[instrument(name = "wasmcloud.postgres.exec", skip_all, fields(stmt_token = %stmt_token))]
    async fn exec(
        &mut self,
        stmt_token: String,
        params: Vec<PgValue>,
    ) -> wasmtime::Result<Result<u64, PreparedStatementExecError>> {
        let plugin = self.try_get_plugin::<WasmcloudPostgres>(PLUGIN_POSTGRES_ID)?;

        let entry = {
            let stmts = plugin.prepared_statements.read().await;
            match stmts.get(&stmt_token) {
                Some(entry) => PreparedEntry {
                    sql: entry.sql.clone(),
                    param_types: entry.param_types.clone(),
                    database: entry.database.clone(),
                    workload_id: entry.workload_id.clone(),
                },
                None => return Ok(Err(PreparedStatementExecError::UnknownPreparedQuery)),
            }
        };

        let pool = match plugin.get_or_create_pool(&entry.database).await {
            Ok(p) => p,
            Err(e) => {
                return Ok(Err(PreparedStatementExecError::Unexpected(format!(
                    "failed to get connection pool: {e}"
                ))));
            }
        };

        let client = match pool.get().await {
            Ok(c) => c,
            Err(e) => {
                return Ok(Err(PreparedStatementExecError::Unexpected(format!(
                    "failed to get connection: {e}"
                ))));
            }
        };

        // Re-prepare via statement cache (deadpool-postgres caches these per connection)
        let stmt = match client.prepare_typed(&entry.sql, &entry.param_types).await {
            Ok(s) => s,
            Err(e) => {
                return Ok(Err(PreparedStatementExecError::Unexpected(format!(
                    "re-prepare failed: {}",
                    pg_error_string(&e)
                ))));
            }
        };

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        match client.execute_raw(&stmt, param_refs).await {
            Ok(n) => Ok(Ok(n)),
            Err(e) => Ok(Err(PreparedStatementExecError::QueryError(
                match wrong_type_message(&e) {
                    Some(msg) => QueryError::InvalidParams(msg),
                    None => {
                        QueryError::Unexpected(format!("execute failed: {}", pg_error_string(&e)))
                    }
                },
            ))),
        }
    }
}

// ── shared query helpers (used by the legacy and multiplexed paths) ─────────

/// Format a postgres error, surfacing the server-side message (e.g. "permission
/// denied for table ...") since `tokio_postgres::Error`'s `Display` is only the
/// terse "db error". Per-credential routing leans on these messages to show RBAC
/// denials, so make them legible.
fn pg_error_string(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => format!("{}: {}", db.code().code(), db.message()),
        None => e.to_string(),
    }
}

/// The `WrongType` a parameter encoder raised, if that is why `e` happened.
///
/// `tokio_postgres` wraps an encoder failure as a `ToSql` error whose `Display`
/// drops the cause, so the guest would see only "error serializing parameter N".
/// Returns the full message, naming the parameter and the types involved.
fn wrong_type_message(e: &tokio_postgres::Error) -> Option<String> {
    let cause = std::error::Error::source(e)?;
    cause
        .is::<postgres_types::WrongType>()
        .then(|| format!("{e}: {cause}"))
}

/// What decoding one column value will hold in host memory, measured from the
/// raw bytes the server sent without decoding them.
///
/// Accepts every type, so a row can be measured before it is converted into
/// owned guest values. See [`decoded_len`].
struct DecodedLen(usize);

impl<'a> postgres_types::FromSql<'a> for DecodedLen {
    fn from_sql(
        ty: &PgType,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(decoded_len(ty, raw)))
    }

    fn from_sql_null(_: &PgType) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(0))
    }

    fn accepts(_: &PgType) -> bool {
        true
    }
}

/// How one decoded value of a type is laid out in host memory.
enum Layout {
    /// Only its fixed-size struct, of this many bytes.
    Inline(usize),
    /// Its struct plus a heap copy of its wire bytes.
    Copied(usize),
    /// Its struct plus a heap list of points. A point is two `float8`s, 16
    /// bytes on the wire, and two `hashable-f64`s in memory.
    Points(usize),
    /// Its struct plus text formatted from a binary value, at most this long.
    Formatted(usize, usize),
    /// Its struct plus the text of a `numeric`, whose length its header bounds:
    /// a handful of wire bytes can state a weight of thousands of digits.
    Numeric(usize),
}

impl Layout {
    /// How a value of `ty` (or each element of an array of `ty`) decodes.
    ///
    /// Each arm names the type `PgValue::from_sql` builds for that Postgres
    /// type. A type it does not decode fails conversion and is kept nowhere, so
    /// the fallback only needs to be generous.
    fn of(ty: &PgType) -> Self {
        use std::mem::size_of;
        match *ty {
            PgType::BOOL => Self::Inline(size_of::<bool>()),
            PgType::INT2 => Self::Inline(size_of::<i16>()),
            PgType::INT4 => Self::Inline(size_of::<i32>()),
            PgType::INT8 | PgType::PG_LSN => Self::Inline(size_of::<i64>()),
            PgType::FLOAT4 | PgType::FLOAT8 => Self::Inline(size_of::<types::HashableF64>()),
            PgType::POINT => Self::Inline(size_of::<types::Point>()),
            PgType::BOX | PgType::LSEG => Self::Inline(size_of::<(types::Point, types::Point)>()),
            PgType::MACADDR => Self::Inline(size_of::<types::MacAddressEui48>()),
            PgType::MACADDR8 => Self::Inline(size_of::<types::MacAddressEui64>()),
            PgType::DATE => Self::Inline(size_of::<types::Date>()),
            PgType::TIME => Self::Inline(size_of::<types::Time>()),
            PgType::TIMESTAMP => Self::Inline(size_of::<types::Timestamp>()),
            PgType::TIMESTAMPTZ => Self::Inline(size_of::<types::TimestampTz>()),
            PgType::PATH | PgType::POLYGON => Self::Points(size_of::<Vec<types::Point>>()),
            // "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
            PgType::UUID => Self::Formatted(size_of::<String>(), 36),
            PgType::INET | PgType::CIDR => {
                Self::Formatted(size_of::<String>(), conversions::IP_TEXT_LEN)
            }
            PgType::BIT | PgType::CHAR => Self::Copied(size_of::<(u32, Vec<u8>)>()),
            PgType::VARBIT | PgType::VARCHAR => Self::Copied(size_of::<(Option<u32>, Vec<u8>)>()),
            PgType::BYTEA | PgType::INT2_VECTOR => Self::Copied(size_of::<Vec<u8>>()),
            PgType::TEXT | PgType::NAME | PgType::XML | PgType::JSON | PgType::JSONB => {
                Self::Copied(size_of::<String>())
            }
            PgType::NUMERIC => Self::Numeric(size_of::<String>()),
            PgType::MONEY => Self::Formatted(size_of::<String>(), conversions::MONEY_TEXT_LEN),
            _ => Self::Copied(size_of::<PgValue>()),
        }
    }
}

/// The host memory decoding `raw`, a value of `ty`, will hold beyond the
/// `ResultRowEntry` it sits in, and never less than `raw.len()`.
///
/// Arrays and `hstore` values count a struct for each element or entry they
/// state they hold. Those structs are where a result outgrows its wire size:
/// an empty `text` element is 4 bytes on the wire and a 24-byte `String` once
/// decoded. A count that does not parse, or that states more elements or
/// entries than the value's bytes could hold, is not charged: the value fails
/// conversion instead of being reported as an oversized result.
fn decoded_len(ty: &PgType, raw: &[u8]) -> usize {
    let heap = |layout: &Layout, count: usize| match *layout {
        Layout::Inline(_) => 0,
        Layout::Copied(_) => raw.len(),
        Layout::Points(_) => raw.len().saturating_mul(2),
        Layout::Formatted(_, text) => text.saturating_mul(count),
        Layout::Numeric(_) => numeric_text_len(ty, raw),
    };
    let decoded = match ty.kind() {
        postgres_types::Kind::Array(element) => {
            let Ok((count, elements)) = conversions::check_array_count(ty, raw) else {
                return raw.len();
            };
            let layout = Layout::of(element);
            let (each, heap) = match layout {
                Layout::Numeric(size) => (size, numeric_elements_len(element, elements, count)),
                Layout::Inline(size)
                | Layout::Copied(size)
                | Layout::Points(size)
                | Layout::Formatted(size, _) => (size, heap(&layout, count)),
            };
            count.saturating_mul(each).saturating_add(heap)
        }
        postgres_types::Kind::Simple if ty.name() == "hstore" => {
            let count = conversions::check_hstore_count(ty, raw).unwrap_or(0);
            count
                .saturating_mul(std::mem::size_of::<(String, Option<String>)>())
                .saturating_add(raw.len())
        }
        _ => heap(&Layout::of(ty), 1),
    };
    decoded.max(raw.len())
}

/// The longest text a binary `numeric` formats to, or 0 if it is malformed
/// (it then fails conversion).
fn numeric_text_len(ty: &PgType, raw: &[u8]) -> usize {
    conversions::NumericParts::parse(ty, raw).map_or(0, |parts| parts.text_len())
}

/// The summed text length of up to `count` `numeric` elements laid out in
/// `elements`, each an `i32` length (`-1` for null) and its bytes.
///
/// Stops at the first element that runs past the value; such an array fails
/// conversion.
fn numeric_elements_len(element: &PgType, mut elements: &[u8], count: usize) -> usize {
    let mut total = 0usize;
    for _ in 0..count {
        let Some((len, rest)) = elements.split_first_chunk::<4>() else {
            break;
        };
        let Ok(len) = usize::try_from(i32::from_be_bytes(*len)) else {
            // A null element.
            elements = rest;
            continue;
        };
        let Some((value, rest)) = rest.split_at_checked(len) else {
            break;
        };
        total = total.saturating_add(numeric_text_len(element, value));
        elements = rest;
    }
    total
}

/// The bytes `row` contributes to a result: the host row and entry structs plus
/// each column's name and decoded value.
///
/// Counting the struct sizes keeps zero-column rows (`SELECT FROM ...`) and
/// rows full of `NULL` or one-byte values from bypassing the ceiling.
fn row_size(row: &tokio_postgres::Row) -> usize {
    row.columns()
        .iter()
        .enumerate()
        .map(|(idx, col)| {
            let value = row.try_get::<_, DecodedLen>(idx).map_or(0, |len| len.0);
            std::mem::size_of::<types::ResultRowEntry>()
                .saturating_add(col.name().len())
                .saturating_add(value)
        })
        .fold(std::mem::size_of::<ResultRow>(), usize::saturating_add)
}

/// Run a parameterized query on a connection and map rows to WIT result rows.
/// Shared by the legacy per-component path and the named per-credential path.
///
/// The sync surface returns the whole result in one value, so rows are read one
/// at a time and the running size is checked before each row is converted.
/// A result over `max_result_bytes` fails with [`QueryError::Unexpected`]
/// instead of buffering it and discards the connection rather than returning a
/// still-draining session to the pool. The async surface streams, so it
/// applies the limit to each row rather than to the result.
async fn execute_query(
    client: deadpool_postgres::Client,
    q: &str,
    params: &[PgValue],
    max_result_bytes: usize,
) -> Result<Vec<ResultRow>, QueryError> {
    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
        .iter()
        .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let stream =
        client
            .query_raw(q, param_refs)
            .await
            .map_err(|e| match wrong_type_message(&e) {
                Some(msg) => QueryError::InvalidParams(msg),
                None => QueryError::InvalidQuery(format!("query failed: {}", pg_error_string(&e))),
            })?;
    futures::pin_mut!(stream);
    let mut rows = Vec::new();
    let mut total = 0usize;
    while let Some(row) = stream.try_next().await.map_err(|e| {
        QueryError::Unexpected(format!("failed to collect rows: {}", pg_error_string(&e)))
    })? {
        total = total.saturating_add(row_size(&row));
        if total > max_result_bytes {
            // Discard this connection instead of returning it to the pool:
            // dropping `stream` does not cancel the query on PostgreSQL, so a
            // recycled connection would sit draining the remaining rows until
            // ReadyForQuery.
            drop(deadpool_postgres::Object::take(client));
            return Err(QueryError::Unexpected(format!(
                "query result exceeds the host limit of {max_result_bytes} bytes; \
                 select fewer rows or columns, or use the streaming 0.2.0 interface"
            )));
        }
        rows.push(
            into_result_row(row)
                .map_err(|e| QueryError::Unexpected(format!("failed to convert row: {e}")))?,
        );
    }
    Ok(rows)
}

// ── HostPlugin implementation ───────────────────────────────────────────────

#[async_trait::async_trait]
impl HostPlugin for WasmcloudPostgres {
    fn id(&self) -> &'static str {
        PLUGIN_POSTGRES_ID
    }

    /// A named import's `url` carries the role and password it connects
    /// with, so it is the operator's under `workloadConfig: deny`. The unnamed
    /// import's `database` is a ceiling: the operator lists the databases its
    /// connection may select, and a workload names one of them.
    fn binding_schema(&self) -> crate::plugin::BindingSchema {
        crate::plugin::BindingSchema::with_host_owned_keys(["url"])
            .and_host_ceiling_keys(["database"])
    }

    /// A workload's `database` is inside the operator's comma-separated list.
    fn narrows(&self, key: &str, ceiling: &str, value: &str) -> bool {
        key == "database" && ceiling.split(',').map(str::trim).any(|db| db == value)
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::from([
                // Sync (wasip2) and async (wasip3) surfaces are both served by
                // this plugin; a component may import either.
                WitInterface::from("wasmcloud:postgres/types,query,prepared@0.1.1-draft"),
                WitInterface::from("wasmcloud:postgres/types,query,prepared@0.2.0"),
            ]),
            ..Default::default()
        }
    }

    #[cfg(feature = "wasm_component_model_implements")]
    fn supports_named_instances(&self) -> bool {
        true
    }

    /// Checks the operator's base url now, and retains the ceiling for the
    /// url each named import brings.
    fn configure_egress_policy(
        &self,
        policy: Arc<crate::plugin::PluginEgressPolicy>,
    ) -> anyhow::Result<()> {
        check_egress(&self.base_config, &policy).context("the base postgres url")?;
        #[cfg(feature = "wasm_component_model_implements")]
        self.mux.configure_egress_policy(policy)?;
        Ok(())
    }

    async fn start(&self) -> anyhow::Result<()> {
        let pools = Arc::clone(&self.pools);
        let component_databases = Arc::clone(&self.component_databases);
        let notify = Arc::clone(&self.pool_reaper_notify);

        tokio::spawn(async move {
            loop {
                notify.notified().await;
                // Grace period: let rapid restarts re-bind before we clean up
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;

                // Determine which databases are still in use
                let in_use: HashSet<String> = component_databases
                    .read()
                    .await
                    .values()
                    .map(|c| c.database.clone())
                    .collect();

                // Remove pools for databases with no remaining components
                let mut pools_lock = pools.write().await;
                pools_lock.retain(|db, _| {
                    let keep = in_use.contains(db);
                    if !keep {
                        tracing::debug!(database = %db, "Removing idle connection pool");
                    }
                    keep
                });
            }
        });

        Ok(())
    }

    async fn on_workload_item_bind<'a>(
        &self,
        component_handle: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        let pg: Vec<&WitInterface> = interfaces
            .iter()
            .filter(|i| i.namespace == "wasmcloud" && i.package == "postgres")
            .collect();
        if pg.is_empty() {
            return Ok(());
        }

        // Split by package version: `0.1.1-draft` is the sync (wasip2) surface,
        // `0.2.0`+ the async (wasip3) one. Both are served by this plugin off the
        // same pools/prepared-statement registry.
        let async_min = semver::Version::new(0, 2, 0);
        let is_async = |i: &WitInterface| i.version.as_ref().is_some_and(|v| *v >= async_min);
        let pg_async: Vec<&WitInterface> = pg.iter().copied().filter(|i| is_async(i)).collect();
        let pg_sync: Vec<&WitInterface> = pg.iter().copied().filter(|i| !is_async(i)).collect();

        let component_id = component_handle.id().to_string();
        let workload_id = component_handle.workload_id().to_string();
        // Clone the component (cheap, Arc-backed) before taking the mutable
        // linker borrow — named-import linking needs both.
        #[cfg(feature = "wasm_component_model_implements")]
        let component = component_handle.component().clone();
        let linker = component_handle.linker()?;

        // Sync `0.1.1-draft` (wasip2).
        if !pg_sync.is_empty() {
            // A `(implements ..)` import is a *named* postgres interface routed
            // to its own credentialed connection; an unnamed one keeps the
            // per-component-database behavior (one shared bouncer URL, database
            // chosen by config).
            let unnamed = pg_sync.iter().find(|i| i.name.is_none()).copied();

            // `types` carries no functions and is shared by query/prepared; link
            // the instance once regardless of named/unnamed routing.
            bindings::wasmcloud::postgres0_1_1_draft::types::add_to_linker::<_, SharedCtx>(
                linker,
                extract_active_ctx,
            )?;

            if let Some(i) = unnamed {
                let database = component_database(&i.config)?;
                tracing::debug!(
                    component_id = %component_id,
                    database = ?i.config.value("database"),
                    "Binding postgres plugin to component (per-component database)"
                );
                self.component_databases.write().await.insert(
                    component_id.clone(),
                    ComponentDatabase {
                        workload_id: workload_id.clone(),
                        database,
                    },
                );
                bindings::wasmcloud::postgres0_1_1_draft::query::add_to_linker::<_, SharedCtx>(
                    linker,
                    extract_active_ctx,
                )?;
                bindings::wasmcloud::postgres0_1_1_draft::prepared::add_to_linker::<_, SharedCtx>(
                    linker,
                    extract_active_ctx,
                )?;
            }

            #[cfg(feature = "wasm_component_model_implements")]
            if pg_sync.iter().any(|i| i.name.is_some()) {
                let registry = self.build_named_pools(pg_sync.iter().copied()).await?;
                tracing::debug!(
                    imports = ?registry.keys().collect::<Vec<_>>(),
                    "Binding postgres plugin to component (per-credential named imports)"
                );
                bindings::named_imports::wasmcloud::postgres0_1_1_draft::query::add_to_linker::<
                    _,
                    SharedCtx,
                >(
                    linker,
                    &component,
                    |name| self.mux.resolve(&registry, name),
                    extract_active_ctx,
                )?;
                bindings::named_imports::wasmcloud::postgres0_1_1_draft::prepared::add_to_linker::<
                    _,
                    SharedCtx,
                >(
                    linker,
                    &component,
                    |name| self.mux.resolve(&registry, name),
                    extract_active_ctx,
                )?;
            }
        }

        // Async `0.2.0` (wasip3).
        if !pg_async.is_empty() {
            // `types` carries no functions and is shared by query/prepared; link
            // it once regardless of default/named routing.
            async_p3::add_types_to_linker(linker)?;

            // An unnamed import is the default, per-component-database path; a
            // `(implements ..)` import is a named one routed to its own pool.
            if let Some(i) = pg_async.iter().find(|i| i.name.is_none()).copied() {
                let database = component_database(&i.config)?;
                tracing::debug!(
                    component_id = %component_id,
                    database = ?i.config.value("database"),
                    "Binding async postgres plugin to component (per-component database)"
                );
                self.component_databases.write().await.insert(
                    component_id.clone(),
                    ComponentDatabase {
                        workload_id: workload_id.clone(),
                        database,
                    },
                );
                async_p3::add_default_to_linker(linker)?;
            }

            #[cfg(feature = "wasm_component_model_implements")]
            if pg_async.iter().any(|i| i.name.is_some()) {
                let registry = self.build_named_pools(pg_async.iter().copied()).await?;
                tracing::debug!(
                    imports = ?registry.keys().collect::<Vec<_>>(),
                    "Binding async postgres plugin to component (per-credential named imports)"
                );
                async_p3::add_named_to_linker(linker, &component, &registry, &self.mux)?;
            }
        }

        Ok(())
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        tracing::debug!(workload_id = %workload_id, "Unbinding postgres plugin from workload");

        self.component_databases
            .write()
            .await
            .retain(|_, c| c.workload_id != workload_id);

        // Both the per-database path and implements-routed named imports tag
        // each entry with its workload; a pure-multiplex workload never
        // populates `component_databases`, so its statements can't be found
        // through it.
        self.prepared_statements
            .write()
            .await
            .retain(|_, entry| entry.workload_id != workload_id);

        // Signal the pool reaper to check for idle pools
        self.pool_reaper_notify.notify_one();

        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn check(url: &str, hosts: &[&str]) -> anyhow::Result<()> {
        check_egress(
            &url.parse().unwrap(),
            &crate::plugin::PluginEgressPolicy::allowing(hosts),
        )
    }

    /// Every address tokio-postgres would dial is checked, including the ones
    /// a query parameter names instead of the url's authority.
    #[test]
    fn egress_is_checked_at_every_address_postgres_dials() {
        let hosts = ["postgres://db.internal:5432", "10.0.0.7:5432"];
        check("postgres://u:p@db.internal/app", &hosts).expect("the default port is 5432");
        check("postgres://u:p@db.internal/app?hostaddr=10.0.0.7", &hosts)
            .expect("hostaddr is dialed in place of the name");

        let err = check("postgres://u:p@evil.example/app", &hosts).unwrap_err();
        assert!(format!("{err:#}").contains("evil.example"), "{err:#}");
        for url in [
            "postgres://u:p@db.internal/app?hostaddr=10.0.0.9",
            "postgres://u:p@db.internal/app?host=evil.example",
            "postgres://u:p@db.internal,evil.example/app",
            "postgres://u:p@db.internal:6432/app",
            "postgres://u:p@db.internal/app?host=/var/run/postgresql",
        ] {
            assert!(check(url, &hosts).is_err(), "{url}");
        }
    }

    /// The operator lists databases; a workload names exactly one of them.
    #[test]
    fn database_is_a_ceiling_the_workload_narrows() {
        let pg =
            WasmcloudPostgres::new(&Url::parse("postgres://u:p@db.internal/").unwrap()).unwrap();
        assert!(pg.narrows("database", "app, reports", "reports"));
        assert!(!pg.narrows("database", "app, reports", "tenant_b"));
        assert!(!pg.narrows("database", "app, reports", "app, reports"));
        let config = |db: &str| crate::wit::Config::from_iter([("database", db)]);
        assert_eq!(component_database(&config("app")).unwrap(), "app");
        assert!(component_database(&config("app,reports")).is_err());
        assert!(component_database(&crate::wit::Config::new()).is_err());
    }

    /// `postgres` and `postgresql` name one protocol, on either side.
    #[test]
    fn either_postgres_scheme_spelling_permits_the_other() {
        check(
            "postgres://u:p@db.internal/app",
            &["postgresql://db.internal:5432"],
        )
        .unwrap();
        check(
            "postgresql://u:p@db.internal/app",
            &["postgres://db.internal:5432"],
        )
        .unwrap();
    }

    fn plugin(url: &str) -> anyhow::Result<WasmcloudPostgres> {
        WasmcloudPostgres::new(&Url::parse(url).unwrap())
    }

    /// `pool_size` and the `verify-*` sslmodes are read by this plugin, not by
    /// `tokio_postgres`, which rejects a key or value it does not know.
    #[test]
    fn the_documented_url_options_are_read() {
        let pg = plugin("postgres://u:p@bouncer:6432?sslmode=require&pool_size=10").unwrap();
        assert_eq!(pg.pool_size, 10);
        assert!(pg.tls);
        assert_eq!(pg.base_config.get_ports(), &[6432]);

        let pg = plugin("postgres://u:p@bouncer:6432?pool_size=3&application_name=app").unwrap();
        assert_eq!(pg.pool_size, 3);
        assert!(!pg.tls);
        assert_eq!(pg.base_config.get_application_name(), Some("app"));

        let pg = plugin("postgres://u:p@bouncer/").unwrap();
        assert_eq!(pg.pool_size, DEFAULT_POOL_SIZE);
    }

    #[test]
    fn only_sslmodes_that_ask_for_tls_turn_it_on() {
        use tokio_postgres::config::SslMode;

        for mode in ["require", "verify-ca", "verify-full"] {
            let pg = plugin(&format!("postgres://u:p@bouncer/?sslmode={mode}")).unwrap();
            assert!(pg.tls, "{mode}");
            assert_eq!(pg.base_config.get_ssl_mode(), SslMode::Require, "{mode}");
        }
        for (mode, expected) in [("disable", SslMode::Disable), ("prefer", SslMode::Prefer)] {
            let pg = plugin(&format!("postgres://u:p@bouncer/?sslmode={mode}")).unwrap();
            assert!(!pg.tls, "{mode}");
            assert_eq!(pg.base_config.get_ssl_mode(), expected, "{mode}");
        }
        let pg = plugin("postgres://u:p@bouncer/").unwrap();
        assert!(!pg.tls);
        assert_eq!(pg.base_config.get_ssl_mode(), SslMode::Prefer);
        assert!(plugin("postgres://u:p@bouncer/?sslmode=verify-everything").is_err());
    }

    /// A pool of zero connections would make every query wait forever, and an
    /// oversized pool would panic deadpool when building the pool/semaphore.
    #[test]
    fn a_pool_size_outside_the_valid_range_is_refused() {
        let too_large = (MAX_POOL_SIZE + 1).to_string();
        let max_usize = usize::MAX.to_string();
        for size in ["0", "-1", "+1", "ten", "", &too_large, &max_usize] {
            let err = plugin(&format!("postgres://u:p@bouncer/?pool_size={size}"))
                .err()
                .unwrap();
            assert!(
                format!("{err:#}").contains("must be a positive integer"),
                "{size:?}: {err:#}"
            );
        }

        let err = plugin("postgres://u:p@bouncer/?pool_size").err().unwrap();
        assert!(
            format!("{err:#}").contains("must be a positive integer"),
            "{err:#}"
        );

        let pg = plugin(&format!(
            "postgres://u:p@bouncer/?pool_size={MAX_POOL_SIZE}"
        ))
        .unwrap();
        assert_eq!(pg.pool_size, MAX_POOL_SIZE);
    }

    #[test]
    fn percent_encoded_options_fragments_and_literal_plus_are_handled() {
        use tokio_postgres::config::SslMode;

        let pg = plugin("postgres://u:p@bouncer/?pool%5Fsize=7&sslmode=verify%2Dfull").unwrap();
        assert_eq!(pg.pool_size, 7);
        assert!(pg.tls);
        assert_eq!(pg.base_config.get_ssl_mode(), SslMode::Require);

        let pg = plugin("postgres://u:p@bouncer/?sslmode=verify-full#primary").unwrap();
        assert!(pg.tls);
        assert_eq!(pg.base_config.get_ssl_mode(), SslMode::Require);

        let pg = plugin("postgres://u:p@bouncer/?pool_size=4#primary").unwrap();
        assert_eq!(pg.pool_size, 4);

        let pg = plugin("postgres://u:p@bouncer/?pool_size=3&application_name=a+b%20c").unwrap();
        assert_eq!(pg.pool_size, 3);
        assert_eq!(pg.base_config.get_application_name(), Some("a+b c"));

        let parsed =
            parse_pg_url("postgres://u:p@h1:5432,h2:5433/app?pool_size=3&sslmode=verify-ca")
                .unwrap();
        assert_eq!(parsed.pool_size, 3);
        assert!(parsed.tls);
        assert_eq!(parsed.config.get_ports(), &[5432, 5433]);
    }

    /// The sync `query` result ceiling defaults to 64 MiB, and an operator can
    /// raise or lower it with a positive `max_result_bytes`.
    #[test]
    fn max_result_bytes_defaults_to_64_mib_and_is_operator_settable() {
        let pg = plugin("postgres://u:p@bouncer/").unwrap();
        assert_eq!(pg.max_result_bytes, 64 * 1024 * 1024);

        let pg = plugin("postgres://u:p@bouncer/?max_result_bytes=1048576&pool_size=3").unwrap();
        assert_eq!(pg.max_result_bytes, 1_048_576);
        assert_eq!(pg.pool_size, 3);

        let pg = plugin("postgres://u:p@bouncer/?max_result_bytes=134217728").unwrap();
        assert_eq!(pg.max_result_bytes, 128 * 1024 * 1024);

        let pg = plugin("postgres://u:p@bouncer/?max%5Fresult%5Fbytes=4096").unwrap();
        assert_eq!(pg.max_result_bytes, 4096);

        for value in ["0", "-1", "+1", "1MiB", ""] {
            let err = plugin(&format!("postgres://u:p@bouncer/?max_result_bytes={value}"))
                .err()
                .unwrap();
            assert!(
                format!("{err:#}").contains("max_result_bytes must be a positive integer"),
                "{value:?}: {err:#}"
            );
        }
        let err = plugin("postgres://u:p@bouncer/?max_result_bytes")
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("max_result_bytes must be a positive integer"),
            "{err:#}"
        );
        assert!(plugin("postgres://u:p@bouncer/?max_result_bytes=10&max_result_bytes=20").is_err());
    }

    fn wire<T: postgres_types::ToSql>(value: &T, ty: &PgType) -> Vec<u8> {
        let mut buf = bytes::BytesMut::new();
        value.to_sql(ty, &mut buf).unwrap();
        buf.to_vec()
    }

    /// An array of empty elements is a few bytes on the wire per element but a
    /// whole struct per element once decoded. The cap must count the struct,
    /// or one query could hold several times `max_result_bytes`.
    #[test]
    fn array_elements_count_their_decoded_struct_not_their_wire_bytes() {
        const N: usize = 100_000;
        let ty = PgType::TEXT_ARRAY;
        let raw = wire(&vec![String::new(); N], &ty);
        assert!(raw.len() < N * 5, "4 bytes per empty element on the wire");
        let decoded = <PgValue as postgres_types::FromSql>::from_sql(&ty, &raw).unwrap();
        let PgValue::TextArray(texts) = decoded else {
            panic!("decoded {decoded:?}")
        };
        let held = texts.capacity() * std::mem::size_of::<String>();
        assert!(
            decoded_len(&ty, &raw) >= held,
            "{} < {held}",
            decoded_len(&ty, &raw)
        );

        let ty = PgType::BYTEA_ARRAY;
        let raw = wire(&vec![Vec::<u8>::new(); N], &ty);
        assert!(decoded_len(&ty, &raw) >= N * std::mem::size_of::<Vec<u8>>());

        let ty = PgType::UUID_ARRAY;
        let raw = wire(&vec![uuid::Uuid::nil(); N], &ty);
        assert!(decoded_len(&ty, &raw) >= N * (std::mem::size_of::<String>() + 36));

        let ty = PgType::TIMESTAMPTZ_ARRAY;
        let raw = wire(&vec![time::OffsetDateTime::UNIX_EPOCH; N], &ty);
        assert!(decoded_len(&ty, &raw) >= N * std::mem::size_of::<types::TimestampTz>());
    }

    /// An array whose elements decode no larger than they travel keeps the
    /// wire size it was charged before, so results that fit still fit.
    #[test]
    fn compact_arrays_and_scalars_are_charged_their_wire_size() {
        let ty = PgType::INT4_ARRAY;
        let raw = wire(&vec![7i32; 1000], &ty);
        assert_eq!(decoded_len(&ty, &raw), raw.len());

        let ty = PgType::TEXT;
        let raw = wire(&"hello", &ty);
        assert_eq!(decoded_len(&ty, &raw), raw.len());

        let ty = PgType::INT8;
        let raw = wire(&7i64, &ty);
        assert_eq!(decoded_len(&ty, &raw), raw.len());
    }

    /// A path's points are 16 bytes each on the wire and twice that decoded.
    #[test]
    fn points_count_their_decoded_size() {
        let ty = PgType::PATH;
        let points = vec![geo_types::coord! { x: 0.0, y: 0.0 }; 1000];
        let raw = wire(&geo_types::LineString::new(points), &ty);
        assert!(decoded_len(&ty, &raw) >= 1000 * std::mem::size_of::<types::Point>());
    }

    /// Each `hstore` entry decodes to a key and an optional value, however
    /// short they are on the wire.
    #[test]
    fn hstore_entries_count_their_decoded_struct() {
        let ty = PgType::new(
            "hstore".into(),
            16384,
            postgres_types::Kind::Simple,
            "public".into(),
        );
        let map: HashMap<String, Option<String>> =
            (0..1000).map(|i| (i.to_string(), None)).collect();
        let raw = wire(&map, &ty);
        assert!(decoded_len(&ty, &raw) >= 1000 * std::mem::size_of::<(String, Option<String>)>());
    }

    /// A `numeric` of a few wire bytes can state a weight that prints as
    /// 131072 digits. The cap charges the printed text, element by element.
    #[test]
    fn numeric_is_charged_its_printed_text() {
        // ndigits 0, weight 32767, positive, scale 0: prints as "0" padded
        // through 32768 base-10000 groups.
        let huge = [0, 0, 0x7f, 0xff, 0, 0, 0, 0];
        let ty = PgType::NUMERIC;
        let charged = decoded_len(&ty, &huge);
        let PgValue::Numeric(text) =
            <PgValue as postgres_types::FromSql>::from_sql(&ty, &huge).unwrap()
        else {
            panic!()
        };
        assert!(text.len() >= 131_000, "{}", text.len());
        assert!(charged >= text.len(), "{charged} < {}", text.len());

        // The same value, 1000 times in an array, with a null among them.
        let mut raw = vec![
            0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0x06, 0xa4, 0, 0, 0x03, 0xe9, 0, 0, 0, 1,
        ];
        raw.extend_from_slice(&[0xff; 4]);
        for _ in 0..1000 {
            raw.extend_from_slice(&8i32.to_be_bytes());
            raw.extend_from_slice(&huge);
        }
        let ty = PgType::NUMERIC_ARRAY;
        assert!(decoded_len(&ty, &raw) >= 1000 * text.len());
    }

    /// A malformed array header, or one stating more elements than it holds,
    /// does not panic or inflate the estimate; the value is left to fail
    /// conversion.
    #[test]
    fn malformed_array_is_charged_its_wire_size() {
        let ty = PgType::TEXT_ARRAY;
        // The last states i32::MAX elements in a single dimension and holds none.
        let overstated = [
            0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 25, 0x7f, 0xff, 0xff, 0xff, 0, 0, 0, 1,
        ];
        for raw in [&[][..], &[0, 0, 0, 1][..], &[0xff; 12][..], &overstated[..]] {
            assert_eq!(decoded_len(&ty, raw), raw.len());
        }
    }

    /// A Postgres 16 container and a pool of one connection to it, once it
    /// accepts connections. Keep the container alive while the pool is used.
    pub(super) async fn postgres_pool() -> anyhow::Result<(
        testcontainers::ContainerAsync<testcontainers::GenericImage>,
        Pool,
    )> {
        use testcontainers::{
            GenericImage, ImageExt,
            core::{IntoContainerPort, WaitFor},
            runners::AsyncRunner,
        };

        let container = GenericImage::new("postgres", "16-alpine")
            .with_exposed_port(5432.tcp())
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "postgres")
            .start()
            .await?;
        let port = container.get_host_port_ipv4(5432).await?;
        let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
        let parsed = parse_pg_url(&url)?;
        let pool = build_pool(parsed.config, 1, false)?;
        for _ in 0..40 {
            match pool.get().await {
                Ok(_) => return Ok((container, pool)),
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
            }
        }
        anyhow::bail!("postgres did not become ready")
    }

    /// A sync `query` whose rows add up past the ceiling fails before the rest
    /// of the result is read or converted, and one under it is returned whole.
    #[tokio::test]
    #[ignore = "requires Docker (postgres)"]
    async fn a_sync_query_result_over_the_ceiling_is_refused() -> anyhow::Result<()> {
        let (_container, pool) = postgres_pool().await?;
        let client = pool.get().await?;

        // Ten rows of one 1000-byte column named `v`.
        let per_row = std::mem::size_of::<ResultRow>()
            + std::mem::size_of::<types::ResultRowEntry>()
            + 1
            + 1000;
        let sql = "SELECT repeat('x', 1000) AS v FROM generate_series(1, 10)";
        let rows = execute_query(client, sql, &[], 10 * per_row).await;
        assert_eq!(rows.map(|r| r.len()).ok(), Some(10));

        let over_limit = 10 * per_row - 1;
        match execute_query(pool.get().await?, sql, &[], over_limit).await {
            Err(QueryError::Unexpected(msg)) => {
                assert!(
                    msg.contains(&format!("exceeds the host limit of {over_limit} bytes")),
                    "{msg}"
                )
            }
            other => panic!("expected the result to be refused, got {other:?}"),
        }

        // Zero-column rows still count their host row struct and cannot bypass the ceiling.
        let empty_row_sql = "SELECT FROM generate_series(1, 10)";
        let empty_exact = 10 * std::mem::size_of::<ResultRow>();
        let rows = execute_query(pool.get().await?, empty_row_sql, &[], empty_exact).await;
        assert_eq!(rows.map(|r| r.len()).ok(), Some(10));

        match execute_query(pool.get().await?, empty_row_sql, &[], empty_exact - 1).await {
            Err(QueryError::Unexpected(msg)) => {
                assert!(
                    msg.contains(&format!(
                        "exceeds the host limit of {} bytes",
                        empty_exact - 1
                    )),
                    "{msg}"
                )
            }
            other => panic!("expected zero-column result to be refused, got {other:?}"),
        }

        // 100000 empty text elements are about 400 KB on the wire and 2.4 MB
        // of `String`s decoded, so a 1 MiB ceiling refuses them.
        let empty_texts = "SELECT array_fill(''::text, ARRAY[100000]) AS v";
        match execute_query(pool.get().await?, empty_texts, &[], 1 << 20).await {
            Err(QueryError::Unexpected(msg)) => {
                assert!(msg.contains("exceeds the host limit"), "{msg}")
            }
            other => panic!("expected the empty-text array to be refused, got {other:?}"),
        }

        // numeric, money and jsonb decode to the text PostgreSQL prints.
        let sql = "SELECT 1.50::numeric AS n, '-12345.6789'::numeric AS m, \
                   ARRAY[0.001, 1e20]::numeric[] AS na, 'NaN'::numeric AS nan, \
                   '12.34'::money AS cash, '{\"b\": 1, \"a\": 2}'::jsonb AS j";
        let rows = execute_query(pool.get().await?, sql, &[], 1 << 20)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let values: Vec<_> = rows[0].iter().map(|e| e.value.clone()).collect();
        assert!(
            matches!(
                values.as_slice(),
                [
                    PgValue::Numeric(n),
                    PgValue::Numeric(m),
                    PgValue::NumericArray(na),
                    PgValue::Numeric(nan),
                    PgValue::Money(cash),
                    PgValue::Jsonb(j),
                ] if n == "1.50"
                    && m == "-12345.6789"
                    && na == &["0.001", "100000000000000000000"]
                    && nan == "NaN"
                    && cash == "12.34"
                    && j == r#"{"a": 2, "b": 1}"#
            ),
            "{values:?}"
        );
        Ok(())
    }

    #[test]
    fn duplicate_pool_size_and_sslmode_are_refused() {
        for url in [
            "postgres://u:p@bouncer/?sslmode=verify-full&sslmode=prefer",
            "postgres://u:p@bouncer/?sslmode=disable&sslmode=require",
            "postgres://u:p@bouncer/?sslmode=require&sslmode=require",
            "postgres://u:p@bouncer/?pool_size=5&pool_size=0",
            "postgres://u:p@bouncer/?pool_size=5&pool_size=invalid",
            "postgres://u:p@bouncer/?pool_size=5&pool_size=10",
        ] {
            assert!(plugin(url).is_err(), "{url}");
        }
    }

    /// The operator's base url is checked when the ceiling is installed, so a
    /// ceiling that does not cover it fails startup rather than a later query.
    #[test]
    fn the_base_url_is_checked_when_the_ceiling_is_installed() {
        let pg =
            WasmcloudPostgres::new(&Url::parse("postgres://u:p@db.internal/").unwrap()).unwrap();
        pg.configure_egress_policy(crate::plugin::PluginEgressPolicy::allowing(&[
            "postgres://db.internal:5432",
        ]))
        .unwrap();
        assert!(
            pg.configure_egress_policy(crate::plugin::PluginEgressPolicy::allowing(&[
                "postgres://other.internal:5432",
            ]))
            .is_err()
        );
    }

    fn entry(workload_id: &str) -> PreparedEntry {
        PreparedEntry {
            sql: "SELECT 1".to_string(),
            param_types: Vec::new(),
            database: String::new(),
            workload_id: workload_id.to_string(),
        }
    }

    fn database(workload_id: &str, database: &str) -> ComponentDatabase {
        ComponentDatabase {
            workload_id: workload_id.to_string(),
            database: database.to_string(),
        }
    }

    /// Component ids are fresh UUIDs that share nothing with their workload's
    /// id, so unbind must match on the workload each entry was tagged with —
    /// exactly, so a workload whose id prefixes another's leaves it alone.
    #[tokio::test]
    async fn unbind_reaps_only_this_workloads_state() {
        let pg = WasmcloudPostgres::new(&Url::parse("postgres://u:p@localhost/").unwrap()).unwrap();
        let (a, b) = (
            uuid::Uuid::now_v7().to_string(),
            uuid::Uuid::now_v7().to_string(),
        );
        {
            let mut databases = pg.component_databases.write().await;
            databases.insert(a.clone(), database("workload-a", "orders"));
            databases.insert(b.clone(), database("workload-ab", "users"));
        }
        {
            let mut prepared = pg.prepared_statements.write().await;
            prepared.insert("legacy".to_string(), entry("workload-a"));
            prepared.insert("named".to_string(), entry("workload-a"));
            prepared.insert("other".to_string(), entry("workload-ab"));
        }

        let empty = HashSet::new();
        pg.on_workload_unbind("workload-a", WitInterfaces::new(&empty))
            .await
            .unwrap();

        assert_eq!(pg.database_for_component(&a).await, None);
        assert_eq!(
            pg.database_for_component(&b).await.as_deref(),
            Some("users")
        );
        let prepared = pg.prepared_statements.read().await;
        assert!(!prepared.contains_key("legacy"), "legacy entry reaped");
        assert!(!prepared.contains_key("named"), "named entry reaped");
        assert!(
            prepared.contains_key("other"),
            "another workload's entry must survive"
        );
    }
}
