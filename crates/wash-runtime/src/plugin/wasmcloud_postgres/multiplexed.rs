//! # Multiplexed `wasmcloud:postgres` (implements-routed)
//!
//! Binds `wasmcloud:postgres` via the component-model `(implements ..)` /
//! `named_imports` mechanism so a single component can import the query/prepared
//! interfaces multiple times and have each import backed by a *different*
//! credentialed connection (e.g. one `query` import as `team-a`, another as
//! `team-b`, each with its own database role).
//!
//! Each named import resolves to a [`PgId`] (the wasmtime "implements id"): a
//! connection pool built from that interface's `url`. Pools are shared across
//! workload binds with the same URL by the [`Multiplexer`]. The shared query
//! helpers (`execute_query`, `pg_error_string`) and the legacy per-component
//! path live in the parent module.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context as _;
use deadpool_postgres::Pool;
use tokio::sync::RwLock;
use url::Url;

use crate::engine::ctx::ActiveCtx;
use crate::plugin::PluginEgressPolicy;
use crate::plugin::multiplex::{BackendProvider, Multiplexer};
use crate::wit::WitInterface;

use super::{
    DEFAULT_MAX_RESULT_BYTES, DEFAULT_POOL_SIZE, PLUGIN_POSTGRES_ID, ParsedPgUrl, PgValue,
    PreparedEntry, PreparedStatementExecError, QueryError, ResultRow, StatementPrepareError,
    WasmcloudPostgres, bindings, build_pool, execute_query, parse_pg_url, pg_error_string,
    wrong_type_message,
};

/// The single `wasmcloud:postgres` backend type. Unlike `wasi:keyvalue` (which
/// multiplexes across redis/NATS/in-memory), every postgres backend is a
/// connection pool built from a URL, so there is one provider and it is the
/// default for any named interface that omits `config.backend`.
const POSTGRES_BACKEND: &str = "postgres";

/// The "implements id" for a named `wasmcloud:postgres` import: the connection
/// pool that import is bound to. Each named host interface's `url` carries its
/// own credentials and database, so two imports for different teams talk to
/// postgres with different roles. Cloning shares the underlying pool (it is
/// `Arc`-backed); all binds the multiplexer routes to the same URL reuse one
/// pool. Prepared statements created through a `PgId` are tracked in the
/// plugin's shared table (tagged with the creating component) so workload unbind
/// reaps them, just like the legacy path.
#[derive(Clone)]
pub struct PgId {
    pool: Pool,
    /// Most bytes one sync `query` result may hold, from the URL's
    /// `max_result_bytes` (default 64 MiB).
    max_result_bytes: usize,
}

/// Parse a named interface's `url` once, through [`Url::parse`] normalization,
/// and hand the result to every consumer. The egress checks and [`build_pool`]
/// must see the same host: normalization resolves dot segments and can move the
/// authority (`postgres://evil:5432/@allowed/../app` becomes
/// `postgres://evil:5432/app`), so checking the raw string while connecting
/// with the normalized one would let a URL pass `allowedHosts` for one host and
/// connect to another.
fn parse_named_url(url: &str) -> anyhow::Result<ParsedPgUrl> {
    let normalized = Url::parse(url).context("failed to parse postgres URL")?;
    parse_pg_url(normalized.as_str())
}

fn check_url_egress(url: &str, policy: &PluginEgressPolicy) -> anyhow::Result<()> {
    let parsed = parse_named_url(url)?;
    super::check_egress(&parsed.config, policy)
}

async fn check_resolved_url_egress(url: &str, policy: &PluginEgressPolicy) -> anyhow::Result<()> {
    let parsed = parse_named_url(url)?;
    super::check_resolved_egress(&parsed.config, policy).await
}

/// Build a [`PgId`] connection pool and sync query limit from a full postgres
/// URL (credentials + database). Unlike the legacy bouncer config, the URL here
/// is complete: the named interface owns its role and target database.
fn pg_id_from_url(url: &str) -> anyhow::Result<PgId> {
    let parsed = parse_named_url(url)?;
    Ok(PgId {
        pool: build_pool(parsed.config, parsed.pool_size, parsed.tls)?,
        max_result_bytes: parsed.max_result_bytes,
    })
}

impl PgId {
    #[cfg(test)]
    pub(super) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Acquire a pooled connection for this named import. `pub(super)` so the
    /// async (`0.2.0`) binding can stream from the same per-credential pool.
    pub(super) async fn client(&self) -> Result<deadpool_postgres::Client, String> {
        self.pool
            .get()
            .await
            .map_err(|e| format!("failed to get connection: {e}"))
    }

    /// Run a parameterized query on this named import's connection.
    pub async fn query(&self, sql: &str, params: &[PgValue]) -> Result<Vec<ResultRow>, QueryError> {
        let client = self.client().await.map_err(QueryError::Unexpected)?;
        execute_query(client, sql, params, self.max_result_bytes).await
    }

    /// Execute a statement on this named import's connection, returning the
    /// number of rows affected. Convenience for callers (and tests) that only
    /// need success/failure routed to the right per-credential connection.
    pub async fn execute(&self, sql: &str) -> Result<u64, QueryError> {
        let client = self.client().await.map_err(QueryError::Unexpected)?;
        client.execute(sql, &[]).await.map_err(|e| {
            QueryError::InvalidQuery(format!("statement failed: {}", pg_error_string(&e)))
        })
    }

    /// Run a multi-statement batch (no parameters, no row results).
    async fn query_batch(&self, sql: &str) -> Result<(), QueryError> {
        let client = self.client().await.map_err(QueryError::Unexpected)?;
        client.batch_execute(sql).await.map_err(|e| {
            QueryError::InvalidQuery(format!("batch execution failed: {}", pg_error_string(&e)))
        })
    }

    /// Prepare a statement on this connection and register it in the plugin's
    /// shared prepared-statement table, tagged with `workload_id` so the
    /// workload's unbind reaps it. Returns the lookup token. The empty `database`
    /// marks the entry as implements-routed (exec routes by connection, not by
    /// database name).
    async fn prepare(
        &self,
        store: &RwLock<HashMap<String, PreparedEntry>>,
        workload_id: &str,
        statement: String,
    ) -> Result<String, StatementPrepareError> {
        let client = self
            .client()
            .await
            .map_err(StatementPrepareError::Unexpected)?;
        let stmt = client.prepare(&statement).await.map_err(|e| {
            StatementPrepareError::Unexpected(format!("prepare failed: {}", pg_error_string(&e)))
        })?;
        let token = ulid::Ulid::new().to_string();
        store.write().await.insert(
            token.clone(),
            PreparedEntry {
                sql: statement,
                param_types: stmt.params().to_vec(),
                database: String::new(),
                workload_id: workload_id.to_string(),
            },
        );
        Ok(token)
    }

    /// Execute a previously prepared statement by token on this connection.
    async fn exec(
        &self,
        store: &RwLock<HashMap<String, PreparedEntry>>,
        token: &str,
        params: &[PgValue],
    ) -> Result<u64, PreparedStatementExecError> {
        let (sql, param_types) = {
            let store = store.read().await;
            match store.get(token) {
                Some(e) => (e.sql.clone(), e.param_types.clone()),
                None => return Err(PreparedStatementExecError::UnknownPreparedQuery),
            }
        };
        let client = self
            .client()
            .await
            .map_err(PreparedStatementExecError::Unexpected)?;
        let stmt = client
            .prepare_typed(&sql, &param_types)
            .await
            .map_err(|e| {
                PreparedStatementExecError::Unexpected(format!(
                    "re-prepare failed: {}",
                    pg_error_string(&e)
                ))
            })?;
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        client.execute_raw(&stmt, param_refs).await.map_err(|e| {
            PreparedStatementExecError::QueryError(match wrong_type_message(&e) {
                Some(msg) => QueryError::InvalidParams(msg),
                None => QueryError::Unexpected(format!("execute failed: {}", pg_error_string(&e))),
            })
        })
    }
}

/// The sole `wasmcloud:postgres` backend provider: builds a [`PgId`] connection
/// pool from a named interface's `url`. The multiplexer shares one pool across
/// binds with the same URL (its `pool_key`).
struct PostgresProvider;

#[async_trait::async_trait]
impl BackendProvider<PgId> for PostgresProvider {
    fn backend_type(&self) -> &'static str {
        POSTGRES_BACKEND
    }

    fn pool_key(&self, config: &crate::wit::Config) -> Option<String> {
        config.expose("url").map(str::to_string)
    }

    async fn instantiate(
        &self,
        config: &crate::wit::Config,
        _egress: Option<&PluginEgressPolicy>,
    ) -> anyhow::Result<PgId> {
        let url = config.value("url").ok_or_else(|| {
            anyhow::anyhow!("named wasmcloud:postgres interface requires a 'url' config")
        })?;
        url.guard("url", pg_id_from_url(url.expose()))
    }

    fn check_egress(
        &self,
        config: &crate::wit::Config,
        policy: &PluginEgressPolicy,
    ) -> anyhow::Result<()> {
        let Some(url) = config.value("url") else {
            return Ok(());
        };
        url.guard("url", check_url_egress(url.expose(), policy))
    }

    async fn check_resolved_egress(
        &self,
        config: &crate::wit::Config,
        policy: &PluginEgressPolicy,
    ) -> anyhow::Result<()> {
        let Some(url) = config.value("url") else {
            return Ok(());
        };
        url.guard("url", check_resolved_url_egress(url.expose(), policy).await)
    }
}

impl WasmcloudPostgres {
    /// Create a postgres plugin with no shared bouncer URL, for deployments that
    /// route purely through `(implements ..)` named imports — each named
    /// interface carries its own full URL. The legacy per-component-database
    /// path is inert until an unnamed interface supplies a `database`, and with
    /// an empty base config such a bind would fail to connect; pure-multiplex
    /// workloads never take that path.
    pub fn multiplex_only() -> Self {
        Self::with_base(
            tokio_postgres::Config::new(),
            DEFAULT_POOL_SIZE,
            DEFAULT_MAX_RESULT_BYTES,
            false,
        )
    }

    /// Build a fresh [`Multiplexer`] for `wasmcloud:postgres` named imports,
    /// registering the single [`PostgresProvider`]. Exposed so tests can route
    /// named interfaces to per-credential pools without a full plugin instance.
    pub fn multiplexer() -> Multiplexer<PgId> {
        Multiplexer::new("wasmcloud", "postgres", POSTGRES_BACKEND)
            .with_provider(Arc::new(PostgresProvider))
    }

    /// Build the per-import connection registry (interface name -> [`PgId`]) for
    /// the named `wasmcloud:postgres` host interfaces, through the shared
    /// multiplexer so identical URLs reuse one pool.
    pub async fn build_named_pools<'i>(
        &self,
        interfaces: impl IntoIterator<Item = &'i WitInterface>,
    ) -> anyhow::Result<HashMap<String, PgId>> {
        // Only named interfaces are multiplexed; an unnamed one keeps the legacy
        // per-component-database path, so filter it out before building.
        let named: Vec<&WitInterface> = interfaces
            .into_iter()
            .filter(|i| i.name.is_some())
            .collect();
        self.mux.build_registry(named).await
    }
}

impl<'a> bindings::named_imports::wasmcloud::postgres0_1_1_draft::query::Host for ActiveCtx<'a> {
    async fn query(
        &mut self,
        id: PgId,
        q: String,
        params: Vec<PgValue>,
    ) -> wasmtime::Result<Result<Vec<ResultRow>, QueryError>> {
        Ok(id.query(&q, &params).await)
    }

    async fn query_batch(
        &mut self,
        id: PgId,
        q: String,
    ) -> wasmtime::Result<Result<(), QueryError>> {
        Ok(id.query_batch(&q).await)
    }
}

impl<'a> bindings::named_imports::wasmcloud::postgres0_1_1_draft::prepared::Host for ActiveCtx<'a> {
    async fn prepare(
        &mut self,
        id: PgId,
        statement: String,
    ) -> wasmtime::Result<Result<String, StatementPrepareError>> {
        let plugin = self.try_get_plugin::<WasmcloudPostgres>(PLUGIN_POSTGRES_ID)?;
        Ok(id
            .prepare(&plugin.prepared_statements, &self.workload_id, statement)
            .await)
    }

    async fn exec(
        &mut self,
        id: PgId,
        stmt_token: String,
        params: Vec<PgValue>,
    ) -> wasmtime::Result<Result<u64, PreparedStatementExecError>> {
        let plugin = self.try_get_plugin::<WasmcloudPostgres>(PLUGIN_POSTGRES_ID)?;
        Ok(id
            .exec(&plugin.prepared_statements, &stmt_token, &params)
            .await)
    }
}

#[cfg(test)]
mod url_option_tests {
    use super::*;

    #[test]
    fn a_named_interface_url_may_set_pool_size_and_verify_sslmode() {
        let policy = PluginEgressPolicy::allowing(&["db.internal:5432"]);

        for url in [
            "postgres://u:p@db.internal/app?pool_size=3",
            "postgres://u:p@db.internal/app?sslmode=verify-ca&pool_size=3",
            "postgres://u:p@db.internal/app?sslmode=verify-full&pool_size=3",
            "postgres://u:p@db.internal/app?sslmode=verify%2Dfull&pool%5Fsize=3#primary",
        ] {
            assert_eq!(
                pg_id_from_url(url).unwrap().pool.status().max_size,
                3,
                "{url}"
            );
            check_url_egress(url, &policy).unwrap();
        }
    }

    #[test]
    fn a_named_interface_url_with_invalid_pool_or_duplicate_options_is_refused() {
        for url in [
            "postgres://u:p@db.internal/app?pool_size=0",
            "postgres://u:p@db.internal/app?pool_size=18446744073709551615",
            "postgres://u:p@db.internal/app?pool_size",
        ] {
            let err = pg_id_from_url(url).err().unwrap();
            assert!(
                format!("{err:#}").contains("must be a positive integer"),
                "{url}: {err:#}"
            );
        }

        for url in [
            "postgres://u:p@db.internal/app?pool_size=5&pool_size=10",
            "postgres://u:p@db.internal/app?sslmode=verify-full&sslmode=prefer",
            "postgres://u:p@db.internal/app?max_result_bytes=10&max_result_bytes=20",
        ] {
            assert!(pg_id_from_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_named_interface_url_may_raise_or_lower_max_result_bytes() {
        let policy = PluginEgressPolicy::allowing(&["db.internal:5432"]);

        let default_pg = pg_id_from_url("postgres://u:p@db.internal/app").unwrap();
        assert_eq!(default_pg.max_result_bytes, DEFAULT_MAX_RESULT_BYTES);

        for (url, expected) in [
            (
                "postgres://u:p@db.internal/app?max_result_bytes=134217728",
                128 * 1024 * 1024,
            ),
            (
                "postgres://u:p@db.internal/app?max%5Fresult%5Fbytes=4096&pool_size=3#primary",
                4096,
            ),
            (
                "POSTGRES://u:p@db.internal/app?max_result_bytes=134217728",
                128 * 1024 * 1024,
            ),
        ] {
            assert_eq!(
                pg_id_from_url(url).unwrap().max_result_bytes,
                expected,
                "{url}"
            );
        }

        check_url_egress(
            "postgres://u:p@db.internal/app?max_result_bytes=134217728",
            &policy,
        )
        .unwrap();

        for url in [
            "postgres://u:p@db.internal/app?max_result_bytes=0",
            "postgres://u:p@db.internal/app?max_result_bytes=1MiB",
            "postgres://u:p@db.internal/app?max_result_bytes",
        ] {
            let err = pg_id_from_url(url).err().unwrap();
            assert!(
                format!("{err:#}").contains("max_result_bytes must be a positive integer"),
                "{url}: {err:#}"
            );
        }
    }

    /// The egress checks and the pool must agree on the host. `Url::parse`
    /// resolves `/@allowed.com/..` away, so this URL connects to `evil.com`; a
    /// check on the raw string would see `allowed.com` and let it through.
    #[test]
    fn egress_checks_see_the_host_the_pool_connects_to() {
        let policy = PluginEgressPolicy::allowing(&["allowed.com:5432"]);

        for url in [
            "postgres://evil.com:5432/@allowed.com/../app",
            "postgres://evil.com:5432/x/@allowed.com/../../app",
            "postgres://evil.com/@allowed.com:5432/./../app",
        ] {
            let parsed = parse_named_url(url).unwrap();
            assert_eq!(
                parsed.config.get_hosts(),
                &[tokio_postgres::config::Host::Tcp("evil.com".into())],
                "{url}"
            );
            assert!(check_url_egress(url, &policy).is_err(), "{url}");
        }

        check_url_egress("postgres://u:p@allowed.com:5432/app", &policy).unwrap();
    }
}

#[cfg(test)]
mod secret_url_tests {
    use super::*;

    #[test]
    fn a_refused_url_is_quoted_unless_it_is_a_secret() {
        let policy = PluginEgressPolicy::allowing(&["db.internal:5432"]);
        let url = "postgres://db.internal/app?hunter2=1";

        let text: crate::wit::Config = [("url", url)].into_iter().collect();
        let err = format!(
            "{:#}",
            PostgresProvider.check_egress(&text, &policy).unwrap_err()
        );
        assert!(err.contains("hunter2"), "{err}");

        let mut secret = crate::wit::Config::new();
        secret.insert("url", crate::plugin::SecretValue::new(url));
        let err = format!(
            "{:#}",
            PostgresProvider.check_egress(&secret, &policy).unwrap_err()
        );
        assert!(!err.contains("hunter2"), "{err}");
    }

    /// A permitted name is judged by what it resolves to.
    #[tokio::test]
    async fn a_name_resolving_to_loopback_is_refused() {
        let policy = PluginEgressPolicy::allowing(&["postgres://localhost:5432"]);
        let config: crate::wit::Config =
            [("url", "postgres://localhost/app")].into_iter().collect();
        PostgresProvider
            .check_resolved_egress(&config, &policy)
            .await
            .unwrap_err();
    }
}
