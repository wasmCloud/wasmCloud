# Serverless components with pooled Postgres (http-sqlx-postgres)

Serverless compute and database connection pooling pull in opposite
directions: stateless components can be torn down at any moment, but a
connection pool is only useful if it outlives requests. This template resolves
that by splitting the two across a workload:

- **`users`** and **`todos`** are stateless, serverless components. They run
  completely ordinary **sqlx** with a client-side `PgPool`. They hold **no
  database credentials**.
- **`service`** is the workload's one long-lived component. It owns the
  **shared connection pool**: a bounded set of sessions to the real Postgres,
  authenticated once with the one set of credentials and **reused across both
  backends and across instance churn** (session pooling, as in pgbouncer).

```mermaid
flowchart TB
    client([HTTP client]) -->|"GET /users, GET /todos"| handler

    subgraph workload["Workload"]
        subgraph svc["service (long-lived)"]
            handler["wasi:http/handler<br/>routes by path"]
            pool["wasi:cli/run<br/>shared pool of<br/>pre-authenticated sessions"]
        end
        users["users<br/>stateless, sqlx PgPool"]
        todos["todos<br/>stateless, sqlx PgPool"]
        handler -->|host-linked WIT call| users
        handler -->|host-linked WIT call| todos
        users -->|"loopback 127.0.0.1:6432<br/>in-process, no credentials"| pool
        todos -->|"loopback 127.0.0.1:6432<br/>in-process, no credentials"| pool
    end

    pool -->|"wasi:sockets + optional wasi:tls<br/>password from wasmcloud:secrets"| pg[(Postgres)]
```

## Why this shape

- **Serverless components can't pool.** A stateless instance's in-memory
  `PgPool` dies with it; per-request TCP + auth to Postgres is the classic
  serverless anti-pattern (and what managed poolers like RDS Proxy exist to
  fix). Here the pool lives in the one component whose lifecycle matches it.
- **The loopback hop is nearly free.** The runtime virtualizes `127.0.0.1`
  inside the workload, so a "connection" from `users` to the pool is an
  in-process byte stream with no real TCP, no TLS, and no password. sqlx neither
  knows nor cares: it speaks normal Postgres protocol to `127.0.0.1:6432`.
- **Credentials stay in one place.** Only the `service` holds the database
  password, and it gets it from a wasmCloud secret rather than config. It
  pre-authenticates each pooled session. The stateless components' DSN has no
  secret in it.
- **The real network hop can be encrypted.** The Service can upgrade each
  upstream session to TLS over `wasi:tls`, verifying the server's certificate
  before it sends the password.
- **Both backends share the same pool.** `users` and `todos` queries are
  served over the same bounded set of upstream sessions. When a client
  disconnects (cleanly or because a serverless instance was torn down), the
  session is reset (`DISCARD ALL`) and handed to the next client.

## Prerequisites

- `wasi:tls` turned on in the host, which is off by default.
  `.wash/config.yaml` turns it on for `wash dev` with `dev.wasi_tls: true`;
  pass `--wasi-tls` to `wash host`. The Service imports `wasi:tls` even when
  TLS is off, so a host without it cannot link the component.
- The `wasm32-wasip2` Rust target: `rustup target add wasm32-wasip2`.
- Docker (for the local Postgres).

## Run it

1. **Start Postgres** (seeds `users` and `todos` from `db/init.sql`):

   ```sh
   docker compose up -d
   ```

2. **Point the Service at your host.** The runtime routes `127.0.0.1` /
   `localhost` to the workload's *own* loopback network, not your machine, so
   the Service must reach Postgres at a **non-loopback, host-reachable
   address**. Find your host's LAN IP and set it in `.wash/config.yaml`:

   ```sh
   ipconfig getifaddr en0     # macOS; use `hostname -I` on Linux
   ```

   ```yaml
   # .wash/config.yaml
   workload:
     environment:
       config:
         UPSTREAM_ADDR: "<YOUR_HOST_IP>:5432"
   ```

   The password comes from the `upstream-credentials` entry of the `secrets`
   catalog in the same file, bound to the Service's `upstream-password`
   import. The inline value matches `docker-compose.yml`. Use `fromEnv` or
   `dir` for anything real, so the password stays out of the file.

3. **Run:**

   ```sh
   wash dev
   ```

4. **Call it:**

   ```sh
   curl http://127.0.0.1:8000/users
   curl http://127.0.0.1:8000/todos
   ```

5. **Watch the pool do its job.** Hammer the endpoints, then count the real
   connections Postgres sees. That count is bounded by the pool cap (16), not
   by the number of requests:

   ```sh
   hey -n 500 http://127.0.0.1:8000/users   # or a curl loop
   docker compose exec postgres \
     psql -U app -c "SELECT count(*) FROM pg_stat_activity WHERE usename = 'app'"
   ```

## How it works

- **`service/src/lib.rs`** exports both `wasi:http/handler` (ingress: routes
  `/users` and `/todos` to the backends over host-linked WIT calls) and
  `wasi:cli/run` (the pool). The pool speaks enough Postgres wire protocol to
  own the handshakes on both sides. When a loopback client connects, the pool
  first checks out an upstream session, applies the client's startup
  parameters to it with `set_config`, and only then answers the client's
  startup itself (`AuthenticationOk`; the loopback is only reachable from
  inside the workload) with the parameters the server reported. From there it
  splices the client onto that session. Sessions are dialed and authenticated
  (cleartext password, matching `POSTGRES_HOST_AUTH_METHOD=password` in
  `docker-compose.yml`) up to a cap of 16, with 4 pre-warmed at startup;
  checkouts past the cap wait for a return. A dial that has not authenticated
  within 10 seconds gives up and frees its slot. When a session fails mid-use the
  idle ones are discarded with it: they were dialed to the same upstream, and
  nothing else is watching them, so this turns a database failover into one
  failed request instead of one per parked session.
- **`users/src/lib.rs`** / **`todos/src/lib.rs`** are plain sqlx: a
  `PgPool` against `postgres://app@127.0.0.1:6432/app` (note: no password),
  queried under `block_on` on a current-thread Tokio runtime (the sqlx
  `wasm32-wasip2` pattern). The client pool keeps the loopback connection warm
  while an instance lives; the Service's pool makes even a cold instance's
  first query hit a warm, already-authenticated database session.
- **`.wash/config.yaml`** gives each backend `poolSize: 4`, which keeps that
  many instances warm between calls. See *Warm instances* below for why that
  is where most of the throughput comes from.
- **Session reset**: when a client goes away, the Service sends
  `Sync` + `ROLLBACK` + `DISCARD ALL` and drains until every `ReadyForQuery`
  it still owes has arrived before reusing the session, so no prepared
  statements, transactions, or session GUCs leak between clients. If the
  client left an extended-protocol batch unfinished, the Service fails it
  before the `Sync`, so work the client never saw succeed is rolled back
  rather than committed. A session that fails to reset, or has not finished
  within 30 seconds, is dropped on its own; only an upstream failure also
  drops the idle sessions.
- **`.cargo/config.toml`** sets `--cfg tokio_unstable`, which tokio requires
  to enable `tokio::net` on `wasm32-wasip2`. sqlx's `runtime-tokio` backend
  uses it to open TCP sockets over `wasi:sockets`.
- **WIT** is defined once. All three crates share the single top-level
  [`wit/world.wit`](wit/world.wit), a single `wasmcloud:app` package that
  defines the `users`/`todos` interfaces and a world per crate (`service`,
  `users-backend`, `todos-backend`). `wash build` fetches the WASI 0.3
  dependencies from the registry into the gitignored `wit/deps/`.

One loopback connection, from connect to reuse:

```mermaid
sequenceDiagram
    autonumber
    participant B as users / todos (sqlx)
    participant P as service pool
    participant PG as Postgres

    B->>P: StartupMessage (user, DateStyle, TimeZone, ...)
    alt idle session available
        P->>P: take idle session
    else below the cap of 16
        P->>PG: dial, upgrade to TLS if configured, authenticate with the secret password
        PG-->>P: AuthenticationOk, ParameterStatus, ReadyForQuery
    else at the cap
        P->>P: wait for a session to be returned
    end
    P->>PG: set_config(...) for the client's startup parameters
    PG-->>P: ParameterStatus for each applied value
    P-->>B: AuthenticationOk, ParameterStatus, ReadyForQuery
    loop while the client is connected
        B->>P: queries
        P->>PG: spliced through unchanged
        PG-->>P: results
        P-->>B: spliced back unchanged
    end
    B--xP: Terminate, or the instance is torn down
    P->>PG: Sync, ROLLBACK, DISCARD ALL
    PG-->>P: drain until every owed ReadyForQuery arrives
    alt reset succeeded
        P->>P: return session to the idle list
    else reset failed, overran or timed out
        P->>P: drop only this session
    else upstream failed
        P->>P: drop it and every idle session
    end
```

### Warm instances

By default a component is instantiated per call and its state is ephemeral. For
a backend that means a fresh sqlx pool and a fresh loopback connection every
request. Because that connection is then dropped, the Service has to run
`ROLLBACK` + `DISCARD ALL` on the pooled session before the next request can
use it. That reset costs more than the query it follows: about four upstream
transactions per request where one would do.

`poolSize: 4` on each backend keeps instances warm between calls, so the
loopback connection stays open and the steady state is one upstream
transaction per request. Measured on this template, that roughly doubles peak
throughput.

Two knobs bound it. `maxInvocations` retires an instance after that many calls
if you want to cap how long guest state lives. And the cap arithmetic matters:
each warm instance pins one upstream session for its lifetime, so the
Service's `MAX_SESSIONS` (16) has to stay above the total warm-instance count
(4 + 4), leaving room for requests served by cold instances during a burst.
Raise them together.

### A note on concurrency

sqlx runs on tokio, and tokio's reactor must be driven, so each backend drives
its query under `block_on` and serializes at the query boundary. One warm
instance therefore handles one query at a time; `poolSize` is what gives you
several in flight at once.

### Credentials and TLS

The password is never config. The Service imports a labeled secret,

```wit
import upstream-password: wasmcloud:secrets/secret@2.1.0;
```

and reveals it once at startup. The label is the secret's key, so the host
binds `upstream-password` from whichever catalog entry `.wash/config.yaml`
names.

Set `UPSTREAM_TLS_SERVER_NAME` to encrypt the upstream hop. Each session then
sends Postgres's `SSLRequest`, runs the TLS handshake over `wasi:tls` on the
same connection, and only then authenticates, so the password never crosses
the network in the clear. The server's certificate must match the name you
set. It is verified against the host's `wasi:tls` trust roots, which are the
public web PKI roots. `wash dev` has no setting to add a private CA yet, so a
server whose certificate chains to one (as with RDS or Cloud SQL) fails the
handshake. Only an embedder that supplies its own `wasi:tls` provider can
trust one today. Configure Postgres to require TLS too (`hostssl` in
`pg_hba.conf`), so a misconfigured client fails instead of falling back to
plaintext. The local `docker-compose.yml` runs without TLS.

The loopback hop between the backends and the pool is never encrypted. It is
an in-process stream that only components in the workload can reach.

### Scope

This is session pooling for a template: the `COPY` sub-protocol,
`CancelRequest` and SCRAM authentication are out of scope.
