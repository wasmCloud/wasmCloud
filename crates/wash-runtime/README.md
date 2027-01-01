# wash-runtime

[![Apache 2.0 License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](https://github.com/wasmCloud/wasmCloud/blob/main/LICENSE)

**wash-runtime** is an opinionated Wasmtime wrapper that provides a runtime and workload API for executing WebAssembly components. It offers a simplified interface for embedding Wasm component execution in Rust applications with built-in support for WASI interfaces.

## Features

- **Component Model Runtime**: Native support for WebAssembly Component Model using Wasmtime
- **WASI Interface Support**: Built-in plugins for WASI HTTP, Config, Logging, Blobstore, and Key-Value
- **Workload API**: High-level API for managing and executing component workloads
- **Plugin System**: Extensible architecture for custom capability providers
- **OCI Integration**: Optional support for pulling components from OCI registries
- **Hot-Reload Ready**: Designed for development workflows with fast iteration

## Component plugin secret migration

Host plugins that consume plugin-backed binding secrets must rebuild against
`wasmcloud:host@0.1.6` or later, export `workload-lifecycle`, and import
`binding-secrets`. During `on-workload-bind`, call `binding-secrets.get` for the
binding, read the returned handles through `wasmcloud:secrets/reveal@2.1.0`, and
drop them when done.
Secret keys are omitted from `interface-binding.config`; plain text remains there.

This changes compatibility with plugins that read secrets as config strings.
The host refuses secret-bearing declarations for plugins without these interfaces.
A timed-out bind loses access to its secrets, and the workload ID cannot bind
again until the unfinished hook and its cleanup return. Bind rejections with
secrets withhold guest error details.

## Outgoing HTTP secrets

`EgressSecret` substitutes host-held secrets for guest placeholders only on authorized destinations and routes.
By default, and with `any_route()` or `SecretRoute::new(None, ...)`, methods are limited to
`GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE` and `OPTIONS`, compared with exact case.
To migrate an extension method, use `for_routes` and name it explicitly,
for example `SecretRoute::new(Some(Method::from_bytes(b"PROPFIND")?), "/dav")` with `hyper::Method`.
Only an operator can grant this permission, and the request must match both the method and path prefix.
`TRACE`, `CONNECT`, `TRACK` and `DEBUG` are always refused, regardless of case.
Requests without a placeholder are unaffected by these method restrictions.

## Workload references to plugin secrets

A workload can reference a host catalog entry through `spec.pluginSecretFrom`,
optionally selecting and renaming keys. The operator passes names only; the
host checks the entry's `workloads` grant before asking its secret-source
plugin, and delivers the resolved values only through the built-in
`wasmcloud-secrets` plugin.

```yaml
# Host configuration (pluginSecrets in the Helm chart).
secrets:
  billing-api:
    plugin: vault-secrets
    keys:
      token: apps/billing/token
    workloads:
      - namespace: billing
```

```yaml
# Workload or workload template.
pluginSecretFrom:
  - name: billing-api
    keys:
      - key: token
        as: api-token
```

No `wasmcloud:secrets` entry under `hostInterfaces` is needed: each component's
own WIT imports determine whether it receives opaque `secret` handles
(`wasmcloud:secrets/store` or a labeled `wasmcloud:secrets/secret`) and whether
it can read them (`wasmcloud:secrets/reveal`). Entries named by any other host
plugin (such as a `wasmcloud-postgres` binding) stay reserved for host plugins
and are refused if a workload references them. An unknown entry, an ungranted
entry, and a host-plugin-reserved entry share the same public error, and none
calls the source.

Resolved text values remain `ConfigValue::Secret` through binding policy and
delivery; non-UTF-8 values are refused, matching host-declared binding config.
They remain workload-origin config for ownership checks: `workloadConfig: deny`
still refuses host-owned keys.

### Relationship to identity and credential brokering

A granted workload that imports `wasmcloud:secrets/reveal` can read the value,
matching the reveal exception in the
[credential and secret brokering RFC](https://github.com/wasmCloud/wasmCloud/issues/6007);
this is not the RFC's complete typed-source or presenter policy. Keep
credentials meant only for a host/plugin presenter bound to their host plugin
(never exposed to workload references); presenter-only credentials belong
behind `wasmcloud:credential-broker`, which presents a credential and has no
reveal.

The [workload identity RFC](https://github.com/wasmCloud/wasmCloud/issues/5653)
keeps SVIDs, private keys and tokens in host custody. Those are not entries for
this catalog. `pluginSecretFrom` neither selects an identity nor changes
issuance, scheduling leases, attestation, renewal or egress credential resolution.
The existing namespace/name workload grant is a config-access selector, not a
SPIFFE identity or cryptographically attested principal. A revealed value can
only be withdrawn from a guest by rotating it; stopping a binding cannot erase
copies the guest has already made.

## Usage

### HTTP ingress TLS

Configure a serving certificate and key with `TlsConfig::new`
(or `wash host --http-addr … --tls-cert-path … --tls-key-path …`).
Adding `TlsConfig::with_ca` or `--tls-ca-path` now requires every client to present a certificate issued by that CA.
To migrate, provision certificates for all clients before enabling the CA,
or omit the CA to keep server-only TLS.
The runtime gateway currently connects to workload hosts over plain HTTP.

By default, the host strips `X-Workload-Id` before routing unless the listener verified the peer's client certificate.
Use `IngressBuilder::trusted_gateway` to authorize a specific gateway, for example by matching its verified leaf certificate.
Use `IngressBuilder::protected_gateway_headers` to apply the same check to additional headers, such as a custom routing header.
The gateway must replace client-supplied values for every protected header it sends.
The same policy filters request trailers delivered to workloads.
The host always strips protected header and trailer fields from local-routing requests between workloads.

In this example, `gateway_cert_der` is the gateway's DER-encoded leaf certificate as a `Vec<u8>`, and the listener has a client CA configured.
Pinning the leaf means a gateway certificate rotation requires rebuilding the ingress.

```rust,ignore
let ingress = Ingress::builder(router, addr)
    .tls(TlsConfig::new(cert_path, key_path).with_ca(ca_path))
    .trusted_gateway(move |peer| peer.client_certificate() == Some(gateway_cert_der.as_slice()))
    .protected_gateway_headers([hyper::header::HeaderName::from_static("x-route-id")])
    .build()
    .await?;
```

`TlsConfig::with_reload_interval` returns an error for intervals below `TlsConfig::MIN_RELOAD_INTERVAL` (1s).
Set `--tls-reload-interval=30s` (or `dev.tls_reload_interval` for `wash dev`) to pick up rotated files.
Publish the certificate, key and CA together using an atomic update, such as a Kubernetes Secret volume.
New connections use the replacement configuration.
Removing a trust anchor immediately closes established connections, including in-flight HTTP/1.1 requests and HTTP/2 streams.
Adding trust anchors, reordering a bundle, or refreshing the same anchors preserves existing connections.
Deleting or emptying the client CA bundle rejects every client after two consecutive reloads observe it.
A malformed CA bundle keeps the previous CA trusted.
Client CA and serving certificate/key reloads are independent; each keeps its last valid configuration on failure.
An unreadable key or invalid replacement certificate chain does not block revocation.
A malformed or unreadable CA bundle does not block serving certificate rotation.

### Egress and workload identity for Rust embedders

`HostHandler::egress` returns the `HostEgress` used for address policy, workload credentials, broker authorization and outgoing requests.
A lifecycle wrapper can delegate all of those operations through one method on its `HostHandler` implementation.

```rust,ignore
fn egress(&self) -> &dyn HostEgress {
    self.inner.egress()
}
```

A custom host can implement `HostEgress` directly and return `self`, or return a separate implementation.
The host installs address and credential policy through this accessor, so return the same implementation for the life of the handler.
Standalone transports should apply the host's address gate to their network connections.
An egress implementation without credential support can leave the credential installer empty, return `false` for broker capability,
refuse broker authorization and use `host::http::outgoing_request_without_credentials` for attested requests.
A handler with no outbound HTTP can return the `HostEgress` implementation of `NullServer`.

When implementing `ClientTlsConfigResolver`, return `None` from
`destination_tls` if the resolver has no per-destination credentials.
A wrapper must forward the complete `DestinationTls` value from the inner
resolver so that credential expiry and revocation also close the connection,
and `destination_tls_added`, so that a credential granted later does too.
A resolver whose client certificate can be replaced reports a rising
`rotation` for the workloads that present it; the workload's pooled clients
are then replaced, closing idle connections that presented the old certificate.
A wrapper must add the inner resolver's `rotation` to its own.
`RotatingIdentityTls` does this for one `RotatingClientIdentity` shared by every
workload, as `wash host --http-client-identity-refresh` installs it.
Workload X.509-SVID renewals are reported the same way.
A rotation replaces all of the workload's idle connections, including those that presented no certificate.

When constructing the generated `Workload` message directly, use
`identity: None` for a workload without an identity grant.
Implement the generated `WorkloadService::workload_identity_renew` RPC
when serving workload identities.
Servers without issuer support can return an unimplemented RPC status.
Before cloning a `WorkloadCredentials` store, configure its X.509 trust domain and CA bundle with `with_x509_trust`.
X.509 issuance fails closed without this configuration.
The trust domain is fixed after setup.
Replace the bundle used to validate issued SVIDs with `replace_x509_trust_bundle`; it applies from each workload's next issuance, and retries at once any that failed.
It is separate from `trust_bundles()`, which refreshes peer-verification trust.
To roll over the SPIFFE CA, install a bundle with the old and new CAs before the issuer signs with the new one,
and remove the old CA only after every SVID it signed has been renewed.
Issued certificates must chain to that bundle, name the configured trust domain,
declare `CA=false`, and carry critical digital signature key usage without CA signing permissions.
When extended key usage is present on an issued certificate, it must allow both client and server authentication.
Federated peers must declare `CA=false`, carry critical digital signature key usage without CA signing permissions,
and allow the TLS role being verified when extended key usage is present.
Configure lease authentication with `WorkloadCredentials::with_lease_verifier` before cloning the store.
`Ed25519LeaseVerifier::new` takes key IDs paired with raw 32-byte Ed25519 public keys.
The host obtains its own ID from `HostBuilder`; a lease cannot choose that ID.
Custom `LeaseVerifier` implementations must authenticate the token using locally configured trust and return only authenticated `LeaseClaims`.
Verification is synchronous and must not perform network I/O.

Generated Rust `WorkloadIdentity` and `WorkloadIdentityRenewRequest` struct literals must initialize `signed_lease` (or use `..Default::default()`).
The operator sends `WorkloadIdentity.signed_lease` on starts and `WorkloadIdentityRenewRequest.signed_lease` on renewals.
Native embedders use `SchedulingLease::new(...).with_signed_lease(jws_bytes)` and the signed integral Unix expiry.
The operator and host limit the complete compact JWS to 65,536 bytes.
The compact JWS has protected header `{"alg":"EdDSA","typ":"wasmcloud-lease+jwt","kid":"<configured key ID>"}`.
Claims are `host_id`, `workload_id`, `namespace`, `identity_ref`, `owner`, `approved_digests`, `iat`, `exp`, and positive `seq`.
A lease for a grant that pins no digests sets `"allow_any_digest": true` with an empty `approved_digests`; every other lease leaves the claim out.
The owner is an object with `kind`, `name`, and `uid`; it must match the actual start's owner.
For a native start with no owner, the claim may be absent or null.
Custom verifiers can construct this binding with `LeaseRequest::with_owner`.
Renewals must match the owner stored at start, including its UID.
Names and the digest policy must match the start's grant; `renew_lease` checks the stored binding, and every renewal requires a higher sequence.
`WorkloadCredentials::renew_grant` renews the lease together with a new grant, whose lease is checked against the digests it carries.
The new grant applies at once, including what it leaves out:
a dropped JWT-SVID audience is revoked together with the credentials derived from it
(after granting it again, call `jwt_source` and rebuild them),
connections open to an added, dropped or changed mTLS destination close,
and dropped ingress hosts and peer trust domains stop being served or accepted.
An ingress connection served under a dropped host, or whose X.509 caller's trust domain was dropped, closes with its requests in flight,
unless another replica of the identity still serves that host to that trust domain; each later request is checked against the grant of the workload it routes to.
A dropped mTLS destination becomes an ordinary one, so remove it from `allowedHosts` too if the workload must no longer reach it.
A grant that no longer approves a loaded component, that names another identity, or that leaves out a peer trust domain list the old one had is refused.
It changes nothing, so the workload's lease lapses instead.
Digest order is immaterial. Changing the approved set requires a new start or a `renew_grant` that still approves every loaded component.
`renew_grant` may start pinning digests but never stop: replacing `DigestPolicy::Pinned` with `DigestPolicy::Unpinned` requires a new start.
`WorkloadCredentials::active_identity` reports the namespace, `identity_ref` and lease expiry a workload holds now,
and `None` once it is revoked, released or its lease lapses, so an embedder can gate other capabilities on it.
Its `admitted` is `false` while the start is under way and the components have not yet been checked against the digest policy.
After release, the highest accepted sequence remains reserved for one hour plus 60 seconds.
This replay-protection state is in memory and is lost when the credentials store is recreated or the host restarts.
A new start with the same workload ID must use a higher sequence, including after failed startup cleanup and `release_all`.
Unsigned leases cannot replace that signed identity during the retention window.
The native start's namespace must match the signed grant too.
The authenticated JWS becomes `IssueRequest.scheduling_lease`, so an unsigned opaque token cannot poison issuance.
Issuers must accept this signed lease format and still authorize the requested SVID.
A rejected start stores no grant; a rejected renewal leaves all stored identity state and presentation intact.
Retained X.509 keys and TLS client configurations also check the shared lease deadline and revocation when signing a handshake.
A previously selected key cannot keep authenticating after its lease expires.

The lease covers identity assignment, not the entire start request.
Config, secret grants, `allowedHosts`, volumes and identity presentation policy (JWT audiences, ingress hosts, mTLS destinations and peer trust domains) remain unsigned.
Publishers on the control-plane subjects still control those grants.
The operator sends no lease for workloads without an `identityRef`; ordinary identity-free starts are not authenticated by this mechanism.
Native `workload_start` calls likewise retain their existing trust model.

With a verifier, unsigned leases are refused by default.
For one release, `with_legacy_leases(true)` permits the old token and expiry fields for migration.
Signed requests always authenticate, even during migration; a signed workload cannot renew with an unsigned lease.
Without a verifier, legacy grants keep trusting the control plane; signed requests fail closed.
Configure overlapping verifier keys before rotating the operator key, then restart the operator with its new key.
OAuth token exchange and STS credential sources follow the shared workload lease expiry on every use,
so a renewal updates their deadline and a lapsed lease makes their `current()` calls fail without requiring revocation.
Custom `EgressCredentialSource` wrappers must forward `lease_expires_at()` as well as revocation.
A temporary lease lapse suspends cached OAuth and STS credentials; a valid lease renewal can resume them while their own expiries remain current.

Scheduling leases are refused if they expire more than one hour plus 60 seconds of clock skew after the host's current time.
The skew allowance only affects validation and does not extend a lease's expiry.
Grants may request at most 16 JWT audiences, and successful issuance is renewed no sooner than 30 seconds later.
Issuers should grant lifetimes comfortably above 30 seconds; shorter-lived credentials can expire before renewal.
Lease updates wake a loop waiting for an expired lease, but do not interrupt issuance error backoff, which can delay retry by up to five minutes.
Replacing the X.509 trust bundle does interrupt it for X.509-SVIDs.

Secret-buffer zeroization is best-effort hardening.
It does not erase copies discarded during allocation growth, security tokens retained in HTTP request headers, or original serialized protobuf buffers.

Use `SocketPolicy::default()` to inherit the host's socket defaults when
constructing a policy. Set `no_virtual_connect` to deny virtual connections
for components whose network access is brokered.

`DevRouter::with_secrets` takes the workload ID chosen for the dev session.
The router releases its credential bindings when the workload stops.

### Owner-qualified grants

Hosts advertise workload identity support through heartbeat labels so older operators can register them.
Upgrade the operator before the hosts so identity-aware scheduling recognizes the label and new work placements carry a verified owner.
If the `runtime-operator` chart rolls the operator and hosts in one `helm upgrade`,
new hosts running briefly under the old operator will refuse broker binds until the new operator re-places those workloads.
Roll each deployment after the upgrade so its running replicas receive the owner.

Host component plugins exporting `wasmcloud:host/secret-source` must rebuild against `wasmcloud:host@0.1.7`.
Its `workload` record now carries `owner: option<workload-owner>` (from `wasmcloud:host/types@0.1.7`),
and hosts refuse plugins built against earlier `secret-source` shapes at registration.

In Rust, supply `owner` when constructing `Workload` or `RequestingWorkload`.
Use `None` for a workload without a verified owner.
For an owner-qualified grant, use `WorkloadSelector::owner` and match the caller's
owner kind, name and UID. A workload's grouping name can be shared by several controllers.
Use `CtxBuilder::with_workload_owner` when building the caller context.
For HTTP secret and signer grants, match the verified owner and namespace at workload start.
Bind the resulting grant to the workload ID passed to the router.
Remove it in `Router::on_workload_unbind` so a reused ID needs a new grant.

### Host heartbeat start time

`HostHeartbeat::started_at` uses `std::time::SystemTime`.
Use `started_at.elapsed()` to calculate uptime,
or `started_at.duration_since(std::time::UNIX_EPOCH)` to obtain a Unix timestamp.
Code that formats this field should convert the system time with its chosen date formatter.
Heartbeat messages continue to carry seconds and nonnegative nanoseconds.

### Component digest policy

`IdentityGrant::new` pins a grant to `sha256:<64 lowercase hex>` digests that every loaded component must match, and refuses an empty list.
`IdentityGrant::unpinned` runs whatever components the control plane scheduled,
so whoever can start the workload chooses the code that runs as its identity.
A signed lease for an unpinned grant is built with `LeaseRequest::allowing_any_digest`.
Under either policy the host hashes the bytes it loads, compiles exactly those bytes,
and passes their digests to the issuer in `IssueRequest::loaded_digests`.

`IssueRequest::loaded_components` pairs each component's name (`None` for the service) with the digest of its bytes and,
for an image the host pulled for a control-plane start, its OCI image manifest digest.
A control plane that uses unpinned grants can therefore approve in its issuer by either digest,
and must find one it approves on every entry: a component can have no manifest digest.
Native starts report no manifest digest, since the host did not pull their bytes.
A reference to an image index, by tag or by digest, reports the manifest selected from the index, not the index itself.
A pinned grant always compares the digest of the bytes, never the manifest digest.

On the wire, set `WorkloadIdentity.allow_any_digest` for an unpinned grant.
An empty `approved_digests` without it is refused, and so is setting both.
A host that predates the field refuses the start.
Hosts that accept it report the heartbeat label `runtime.wasmcloud.dev/feature.identity-any-digest=true`.
Generated Rust `WorkloadIdentity` struct literals must initialize `allow_any_digest` (or use `..Default::default()`).

### Federated workload identities

When constructing `IdentityGrant` or the generated `WorkloadIdentity` message,
use an empty `ingress_hosts` list for workloads that only present an outbound identity.
The generated `MtlsDestination` also has a `server_spiffe_id` field.
Leave the string empty to keep DNS-name verification with the host's roots,
or set it to the SPIFFE identity the remote endpoint must present.
Set `IdentityGrant::with_peer_trust_domains`, or the generated `WorkloadIdentity.peer_trust_domains` message,
to accept ingress callers only from the host's own trust domain and the listed peers.
Leave it unset to accept every trust domain the host holds a bundle for.
A host that predates the field refuses a start that sets it.
Hosts that accept it report the heartbeat label `runtime.wasmcloud.dev/feature.identity-peer-trust-domains=true`,
and the operator places a workload whose identity policy sets the field only on those.
Generated Rust `WorkloadIdentity` struct literals must initialize `peer_trust_domains` (or use `..Default::default()`).

### Duration configuration

CLI flags and configuration durations use Jiff's friendly format, such as `500ms`, `1m30s`, or `1.5h`.
Units must appear from largest to smallest without repeats, and a fraction may only appear on the last unit.
A bare `0` is accepted, and days and weeks are fixed multiples of 24 hours.
Months and years are rejected because they require a calendar date; use days or hours for fixed timeouts.
Compared with humantime, rewrite `30m1h` as `1h30m`, `1h1h` as `2h`, and `1.5h30m` as `2h`.
Use `12h` instead of a fractional day such as `0.5d`.
Public timeout values remain `std::time::Duration`.

### Basic Example

```rust
use std::sync::Arc;
use std::collections::HashMap;

use wash_runtime::{
    engine::Engine,
    host::{HostBuilder, HostApi,
      http::{Ingress, DynamicRouter},
  },
    plugin::{
        wasi_config::DynamicConfig,
    },
    types::{WorkloadStartRequest, Workload},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Create a Wasmtime engine
    let engine = Engine::builder().build()?;

    // Configure plugins
    let http_router = DynamicRouter::default();
    let ingress = Ingress::new(http_router, "127.0.0.1:8080".parse()?).await?;
    let wasi_config_plugin = DynamicConfig::default();

    // Build and start the host
    let host = HostBuilder::new()
        .with_engine(engine)
        // if a handler is not provided, a 'deny all' implementation
        // will be used for outgoing http requests
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(wasi_config_plugin))?
        .build()?;

    let host = host.start().await?;

    // Start a workload
    let req = WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            namespace: "test".to_string(),
            name: "test-workload".to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![],
            host_interfaces: vec![],
            volumes: vec![],
            owner: None,
            plugin_secrets: vec![],
        },
    };

    host.workload_start(req).await?;

    Ok(())
}
```

### Custom caches

The runtime has two kinds of retention, each behind its own trait and its own
handle. Replacing one leaves the other on its default.

- `cache::Cache` retains compiled components. An engine takes it:
  `Engine::builder().with_cache(Arc<dyn Cache>)`. The default, `DefaultCache`,
  is bounded and in memory; the engine builder's compilation capacity and idle
  timeout configure it.
- `cache::OciCache` (with the `oci` feature) retains pulled artifacts, completed
  pulls and credential-helper answers. A host takes it:
  `Host::builder().with_oci_cache(Arc<dyn OciCache>)`. The default,
  `DefaultOciCache`, keeps completed pulls and helper answers in memory and,
  given a directory, artifacts in the credential-scoped disk cache.
  `HostConfig::oci_cache_dir` selects that directory for the default backend.

Neither handle's type depends on which features are enabled, so a `Cache`
implementation keeps compiling when another crate in the build turns `oci` on.

Both traits use `async-trait`; storage methods return `anyhow::Result`, with
`Ok(None)` indicating a miss. Every method defaults to no retention.
`Cache::name()` is a synchronous diagnostic label, defaulting to the Rust type
name; names need not be unique and do not determine isolation.

This backend replaces compiled-component retention only. OCI retention is
untouched, so the host still caches artifacts in `oci_cache_dir`:

```rust,no_run
use std::{collections::HashMap, sync::Arc};
use wash_runtime::{
    cache::{Cache, CacheKey, CacheValue},
    engine::Engine,
    host::{Host, HostConfig},
};

/// Illustrative only: a real backend bounds what it keeps.
#[derive(Default)]
struct MemoryCache(tokio::sync::RwLock<HashMap<CacheKey, CacheValue>>);

#[async_trait::async_trait]
impl Cache for MemoryCache {
    async fn get_compiled(&self, key: &CacheKey) -> anyhow::Result<Option<CacheValue>> {
        Ok(self.0.read().await.get(key).cloned())
    }

    async fn put_compiled(&self, key: &CacheKey, value: CacheValue) -> anyhow::Result<()> {
        self.0.write().await.insert(key.clone(), value);
        Ok(())
    }
}

# fn example() -> anyhow::Result<()> {
let engine = Engine::builder()
    .with_cache(Arc::new(MemoryCache::default()))
    .build()?;
let host = Host::builder()
    .with_engine(engine)
    .with_config(HostConfig::default().with_oci_cache_dir(Some("/var/cache/wash/oci".into())))
    .build()?;
# Ok(())
# }
```

A host supplied with an engine uses that engine's `Cache`, and the handle from
`Engine::cache()` stays valid across host construction. `HostBuilder::with_cache`
selects the backend for an engine the host builds itself, and rejects a handle
that differs from a supplied engine's.

An `OciCache` implementation overrides only what it retains; anything left at
its default is not retained at all. To replace one kind of OCI retention and
keep the built-in behaviour for the rest, hold a `DefaultOciCache` and delegate
the other methods to it. An explicit OCI backend owns its storage: building a
host with both `with_oci_cache` and `oci_cache_dir` is an error, not a silently
unused directory. Give the directory to the backend instead
(`DefaultOciCache::default().with_directory(..)`).

`Host::oci_cache()` returns the backend the host pulls through. Standalone OCI
operations accept one with `OciConfig::with_cache`; without it, calls naming
the same `cache_dir` share a default backend with each other and with a host
configured with that `oci_cache_dir`, so plugins pulled before a host is built
need no extra wiring. A backend with scheduled expiry implements `oci_maintain`
and returns true from `oci_needs_maintenance`.

Either kind of backend can keep guests away from its local storage:
`Cache::reserved_paths` is reserved when the engine is built, and
`OciCache::oci_reserved_paths` when the host is. No workload volume may equal,
contain, or lie inside a reserved path. A backend that wraps another
forwards these, and `oci_needs_maintenance`: their defaults reserve and
schedule nothing.

Compiled keys contain a process-local engine identity and a digest. When the
last clone of an engine drops, `Cache::forget_engine` names that identity so
the backend can release its entries, as `DefaultCache` does. Store the
whole `CacheValue`, including its metadata; compiled values cannot be reused
across engines or persisted as arbitrary machine code. Running workloads retain
their compiles independently of eviction. The runtime coordinates concurrent
misses, so a no-retention implementation does not need its own compilation locks.
Host component plugins are compiled once and are not cached.

OCI backends use `ArtifactKey::storage_key` and `credential_proof` with a
backend-owned secret to preserve principal, transport, trust, and offline
credential isolation. Publish bytes and digest together and update credential
proofs only after registry acceptance. Completed pulls expire within five seconds
and helper results within thirty seconds. `Always` bypasses completed-result
retention.

A failing cache costs the work it would have saved, not the operation. An error
from compiled-component, completed-pull or credential retention is logged and
treated as a miss, or as a write that kept nothing: the workload still starts
and the image is still pulled. OCI artifact errors fail the pull or push, as
the disk cache's always have, since an unreadable entry may be the only copy
`Never` is allowed to use. Credential-proof refresh and background maintenance
log their failures.

`Engine::initialize_workload` and `prepare_host_component` are now async: callers
must `.await` them. Exhaustive `OciConfig` literals also need the new `cache`
field (`None` preserves default selection), or a `..Default::default()` tail.
Cache I/O runs asynchronously; hashing and compilation run on blocking workers.
Cancelling a start drops its initial pending cache lookup. After a miss, a shared
task rechecks the cache, compiles if needed, and publishes the result even if the
start is cancelled. A retry reuses the published compile, and callers arriving
while that task is running join it. A compiled-component lookup the backend
does not answer within thirty seconds is treated as a miss. No start waits on
that publication: a write the backend does not finish at once continues on its
own task, for at most thirty seconds, and at most 64 such writes are unfinished
at once across the process; past that, one that does not finish at once is
dropped. OCI pull deadlines include cache I/O, except
keeping a completed pull or a credential answer, which no pull waits on. A
credential lookup in the backend shares the helper deadline, of which it may
use half before the helper is asked. The push timeout
bounds the registry push alone.

Connection pools, quota/accounting state, DNS authorization records, linked
instances, telemetry memoization, and process configuration remain owned by their
existing runtime subsystems. CLI WIT package caching remains with its package
client; it is not host artifact storage.

### Embedded commands

An embedder can resolve a workload and run one of its components as a command:

```rust,ignore
use wash_runtime::engine::command::CommandOptions;

let resolved = engine.initialize_workload("shell-run", workload).await?
    .resolve(Some(&plugins), &bindings, &host_ref, &meters).await?;
let options = CommandOptions::new()
    .args(["agent", "hello"])
    .stdin(wasmtime_wasi::cli::stdin());
let result = resolved.run_command(&component_id, options).await;
let cleanup = resolved.unbind_all_plugins().await;
let exit_code = result?.exit_code;
cleanup?;
```

`run_command` runs a WASIp2 or WASIp3 `wasi:cli/run` exactly once in a fresh
store, using the resolved workload's grants, plugins, environment and volumes.
Arguments include the program name.
Stdin defaults to EOF; stdout and stderr default to the host's streams.
All three accept custom WASI streams, including memory pipes and terminal adapters.
Successful and unsuccessful command returns become exit codes 0 and 1;
`wasi:cli/exit` preserves its exit code, and traps return errors.
Dropping the invocation future drops its store.
Services retain their existing supervision behavior.

### Structured streams across component-plugin stores

Scalar and string stream/future payloads work without configuration.
For application-defined records, variants, lists, options and results,
register the generated Wasmtime binding type before loading plugins or resolving
workloads:

```rust,ignore
// `payload_type` is the Type from a compiled component's StreamType::ty()
// or FutureType::ty(), e.g. the record used by stream<entry>.
engine.stream_payloads().register::<bindings::Entry>(payload_type)?;
```

Registrations belong to the engine and propagate to both workload and plugin
stores, including restarted plugin stores.
The bridge uses the same bounded, backpressured pumps as scalar streams;
it does not collect a stream before returning it.
Wasmtime checks the registered Rust type against each source handle before
transferring it.
Payloads containing resources, nested streams/futures or error contexts are
rejected because their handles belong to the source store.
Native Rust plugins can use their generated typed bindings directly and need
no cross-store registration.

### Cargo Features

The crate supports the following cargo features:

- `oci`: OCI registry integration for pulling components
- `wasi-blobstore` (default): Blob storage interface
- `wasi-config` (default): Runtime configuration interface
- `wasi-http` (default): HTTP client and server support via `wasmtime-wasi-http`
- `wasi-keyvalue` (default): Key-value storage interface
- `wasi-logging` (default): Logging interface
- `wasi-otel` (default): OpenTelemetry interface
- `wasi-tls` (default): `wasi:tls/client` interface, linked only into engines
  built with `EngineBuilder::with_wasi_tls` (`wash host --wasi-tls`)
- `wasi-webgpu` (default): WebGPU interface, served only when the `WebGpu`
  plugin is registered (`wash host --wasi-webgpu`)

### Architecture

wash-runtime provides three main abstractions:

1. **Engine**: Wasmtime configuration and component compilation
2. **Host**: Runtime environment with plugin management
3. **Workload**: High-level API for managing component lifecycles

## Sizing guest memory in containers

The two guest-memory modes charge memory differently:

- `enforce` (the default) charges declared initial memory
  and subsequent growth to `--max-guest-memory`.
- `growth` (opt-in) leaves up to 2 MiB of each memory's first allocation uncharged;
  any excess and subsequent growth are charged.
  A separate `--max-initial-guest-memory` bounds the sum of those uncharged bytes
  across all live stores.
  Memories that start at zero receive the allowance on their first successful allocation.
- In both modes, dropping a store releases its reservations.

Let `C` be the container memory limit, `G` the charged guest budget, and `I` the
initial allowance. The defaults are:

- `G` is 75% of `C`, clamped between 256 MiB and 1 TiB.
- **`I = 4 × G`**, so an explicit `G` also changes the default `I`.
- When the clamp does not apply, that permits `3 × C` in uncharged initial memory,
  plus `0.75 × C` in charged memory.

These are declared byte reservations, not resident-memory measurements.
The factor of four is a density policy for sparse guests;
it does not guarantee that the container can back every admitted page.

For one component, compute `e = sum(min(initial_bytes_per_memory, 2 MiB))`.
If `e > 0`, the initial allowance permits at most `floor(I / e)` such live instances.
Charged memory, pool limits, and the process guard can stop admission earlier.
For a 768 MiB container with default `G = 576 MiB` and `I = 2304 MiB`:

| Initial memory per component | Initial reservation | Charged initial memory | Budget-only instance bound |
| --- | ---: | ---: | ---: |
| One 1 MiB memory | 1 MiB | 0 | 2304 |
| Four 1 MiB memories | 4 MiB | 0 | 576 |
| One 8 MiB memory | 2 MiB | 6 MiB | 96 |

Touching only 64 KiB during a request does not constrain later writes. Several
already admitted guests can make their remaining initial pages resident at
once without calling `memory.grow` or consulting either admission limit.
Copy-on-write (CoW) can share initialized data until a guest writes it;
disabling CoW, data-heavy initialization, and transparent huge pages can move
that physical cost earlier. Include both CoW settings in capacity testing.

### Choosing an initial allowance

Plan against the whole cgroup's peak memory, including sibling processes and
file/shared pages. On Linux the process guard normally measures
`RssAnon + VmSwap` plus page tables (`VmPTE`, and `VmPMD` on 4.x kernels), so
its reading is not interchangeable with cgroup usage.
The default process threshold is 90% of detected memory. It refuses new work
and growth after a sampled crossing; it cannot stop writes to pages already
admitted or enforce a hard physical ceiling. Keep a container limit and reserve
headroom for allocations between samples.

Use this planning inequality, with every term in bytes:

```text
H + B + p × I + R <= C
I <= (C - H - B - R) / p       (p > 0)
```

- `H`: peak memory outside the guest reservations, including runtime metadata,
  host/plugin buffers, allocation rounding, other processes, and shared images
  counted once. Measure it at the planned store count and concurrency, not on
  an empty host.
- `B`: resident cost reserved for charged guest memory. Use the full `G` when
  planning for all authorized charged memory to become resident.
- `p`: a conservative upper bound on physical bytes per uncharged initial byte
  after correlated activity. Use `1` when every initial page can be written,
  with allocation rounding included in `H`. A steady-state average is insufficient.
- `R`: additional headroom for transient allocations and measurement uncertainty.

For the default `I = 4G` and `B = G`, this becomes
`G <= (C - H - R) / (1 + 4p)`. Even with no host overhead or reserve, the default
`G = 0.75C` leaves room for only `p <= 1/12` (about 8.3%) if all charged memory
also becomes resident. If all initial pages may be written, use `G + I + H + R
<= C`, lower the initial allowance, or use `enforce`. A workload-specific lower
`B` requires its own defensible bound.

For example, suppose a 768 MiB container needs `H = 96 MiB`, `B = G = 256 MiB`,
and `R = 128 MiB`. It has 288 MiB left for initial resident pages. A validated
`p <= 0.5` permits `I <= 576 MiB`; `p = 1` permits only `I <= 288 MiB`.
For the latter assumptions, the corresponding host flags are:

```bash
wash host --guest-memory-mode growth \
  --max-guest-memory 256MiB \
  --max-initial-guest-memory 288MiB \
  --max-process-memory 640MiB
```

These numbers illustrate the calculation; measure `H`, `B`, and `R` for the
actual application. The process threshold is still sampled and does not cover
every cgroup charge. Revalidate after changing components, concurrency, CoW,
or kernel memory policy. Measure cold/data-heavy initialization and synchronized
writes as well as sparse steady-state requests. Do not estimate `p` by dividing
raw process RSS by declared initial bytes: repeated CoW mappings can count the
same shared image repeatedly in RSS. Attribute private initial pages separately
from `H` and `B`, or use the conservative `p = 1` bound.

The [container pressure test](https://github.com/wasmCloud/wasmCloud/blob/main/scripts/bench/README.md#95-guest-memory-pressure-test)
compares these shapes and records the actual limits, counters, cgroup memory,
and verified OOM outcomes. Reducing `I` reduces admitted density; it does not
reclaim memory from stores already running.

## Testing

The integration tests and benchmarks load precompiled wasm components from
`tests/wasm/`. Build them once before running them:

```bash
# from the repo root
cargo xtask build-fixtures
```

Re-run it after editing a fixture under [`tests/fixtures/`](https://github.com/wasmCloud/wasmCloud/tree/main/crates/wash-runtime/tests/fixtures/)
(see that directory's README for details).

The opt-in [guest-memory pressure test](https://github.com/wasmCloud/wasmCloud/blob/main/scripts/bench/README.md#95-guest-memory-pressure-test)
runs in disposable Docker containers. It is separate from `cargo test` because
some cases deliberately exhaust their container's memory.

## Plugin TLS grants

A plugin's `allowedHosts` entries can select the TLS a connection to that host
uses: which CAs to verify the server with, and which client identity to
present. The material is declared once, in named catalogs, and a grant names
what it uses, so the egress policy never carries key material:

```yaml
trustBundles:
  nats-ca:
    ca: tls/ca.crt
    roots: replace       # add (the default) keeps the public roots too
identities:
  nats-client:
    cert: tls/client.crt
    key: tls/client.key
    refresh: 30s         # optional: re-read on this interval
host:
  plugins:
    - id: wasmcloud-nats
      allowedHosts:
        - host: "tls://nats.internal:4222"
          tls: { trust: nats-ca, identity: nats-client }   # add `required: true` to enforce; see below
      allowedIpNameLookups: ["nats.internal"]
```

`tls: {}` uses the platform's default roots and presents no identity. A named
identity is offered as the client certificate when the server requests one;
a server that does not ask is not sent one, so whether a connection is
authenticated with it is the server's policy, not the grant's. Relative
paths resolve against the project directory, and every file is read when the
host starts, so a missing or malformed one fails startup rather than the first
connection. With `refresh`, a rewritten certificate reaches new connections
without a restart, and a failed read keeps the running credential. While a
granted identity's certificate has expired, every new connection that would
offer it is refused, and the host logs why; it is never made without the
identity.

Expiry and rotation act on **new handshakes only**. A connection authenticated
before the certificate expired, or before it was rotated, keeps its
authentication for as long as it stays open: a NATS connection, and any
long-lived stream, carries on. Rotation is how a credential is replaced, not
how one is revoked, and certificate expiry does not end a session already
established with it.

A `tls` block covers exactly what its entry grants: the host, and the port and
scheme the entry pins. An identity on `tls://shared.internal:4222` is not
presented to `https://shared.internal:8443`, and two services behind one name
can select different identities. A scheme-pinned entry without a port grants
that scheme's default port, so `https://api.internal` covers 443 and nothing
else. An entry pinned to another protocol's scheme never applies: an
`https://` entry does not reach a NATS connection on the same port, where
`nats://` and `tls://` are the two spellings of one protocol. Where several
entries match, the most specific wins; two entries with the same host, port
and scheme and different `tls` blocks are refused, as are two aliases of one
protocol (`nats://` and `tls://`) that disagree on the same endpoint. A TLS
client that knows only the server name, such as one wrapping a socket the
plugin opened, is answered only by an entry that pins no port and no scheme,
so granting a whole host is always written as such.

An identity is granted to exact hosts only: on any `*.suffix`, including a
public suffix such as `*.co.uk`, it would be presented to servers nobody
vouched for. A trust bundle may cover a `*.suffix` of at least two labels,
such as `*.corp.internal`. `*`, and a one-label suffix such as `*.com`, may
only use `tls: {}`.

An identity on a plugin's grant is the plugin's own service identity. The
plugin authenticates as it for every workload it serves, and the host does not
check which workload asked, so grant one only to a plugin trusted to authorize
its callers' operations itself. Presenting a calling workload's own identity is
a separate, delegated form; see [Egress as the calling workload](#egress-as-the-calling-workload).

A plugin that cannot apply a `tls` block fails to load rather than connecting
without it. A native plugin applies it to its own client (`wasmcloud-nats`
dials the granted servers with that trust and requires TLS). A component
plugin applies it through any of the following; the key never reaches the
guest:

- `wasi:http`: HTTPS requests from both WASI HTTP versions, gRPC included,
  select the grant for their endpoint through the host's TLS resolver, and
  pools are kept apart per plugin and selection. An outgoing handler that
  cannot apply per-caller TLS makes the plugin fail to start rather than send
  without it.
- `wasi:tls/client`: the host runs the handshake over
  the plugin's own socket. It sees only the server name, so only a grant for
  the whole host (no port or scheme) applies, and a handshake no such grant
  declares `tls` for is refused. The plugin owns that socket, so whether it
  runs TLS at all is still its choice.

A component plugin never presents the host's own client identity
(`--http-client-cert-path`). A custom outgoing handler must either apply
per-caller TLS or return `true` from `never_presents_client_identity`; with
neither, a component plugin importing `wasi:http` fails to start. Its HTTPS to
an endpoint without a TLS grant
verifies the server as the host does and presents no certificate, whether or
not the plugin declared `tls` anywhere.

What an identity's expiry and rotation reach depends on the path:

- `wasi:http`: every request is checked when it is dispatched, so while a
  granted identity has expired its requests are refused, even on a pooled
  connection opened earlier. Connections are pooled per rotation of the
  identity: once it rotates, no request reuses a connection that presented
  the replaced certificate, and the first request under the new one closes
  those left idle. A request already sent completes.
- `wasi:tls/client`: expiry and rotation reach the
  plugin's next handshake. A session already established stays authenticated
  until the plugin or the peer closes it.
- Native plugins such as `wasmcloud:nats`: a connection keeps the identity
  it authenticated with until it reconnects.

None of these is revocation: a credential that must stop working now needs the
server to stop accepting it.

Declaring `tls` on an `allowedHosts` entry implicitly requires TLS for that
endpoint: plaintext HTTP to that host and port is refused, and native plugins
such as `wasmcloud:nats` require TLS on connections covered by a `tls` grant.
A component plugin that needs non-HTTP TLS streams builds on `wasi:sockets`
and `wasi:tls/client`.

`wash host` keeps workload `hostPath` volumes away from every file the catalogs
name, as it does for its other credentials, and from kernel filesystems such as
`/proc`, so a workload cannot read a plugin's key from disk or from host
memory. The key does still live in host memory, which a workload that escaped
its sandbox could read. Give a high-value identity a host group of its own, so
it never shares a host with workloads that should not reach it, and keep its
certificate short-lived with `refresh`. A short lifetime bounds how long a
stolen key can open new connections; it does not end connections already made
with it.

### Upgrading a plugin that already imports `wasi:tls`

The host links `wasi:tls` only when it is started with `--wasi-tls`
(`EngineBuilder::with_wasi_tls`); without it, a plugin importing `wasi:tls`
fails to load.

Before plugin TLS grants, a component plugin's `wasi:tls` import (in a build
with the `wasi-tls` feature) trusted the host's default roots. It now takes
its trust from the grant, and a handshake to a host no grant declares `tls`
for is refused. The plugin still loads, with a warning, so the failure shows
up at the first connection. To keep trusting the public roots, add an empty
`tls` block for each host the plugin handshakes with:

```yaml
allowedHosts:
  - host: "api.example.com"
    tls: {}
```

The entry must name the host with no port or scheme. `wasi:tls/client` sees
only the server name, so only a grant for the whole host applies; `api.example.com:443` with `tls: {}` loads but leaves
every handshake refused. The same entry also permits egress to every port of
that host, which is the cost of a handshake that cannot say which port it is
on, and refuses plaintext `http://` requests to that host on every port (for
example `http://api.example.com:8080/health`).

## Egress as the calling workload

A host component plugin can present its active caller's X.509-SVID through its
ordinary `wasi:http/client@0.3.0` (HTTPS and gRPC) import—no separate egress WIT is required.
The operator enables caller identity per destination on the plugin's `allowedHosts` TLS grant:

```yaml
host:
  plugins:
    - id: application-plugin
      file: application-plugin.wasm
      allowedHosts:
        - host: "https://api.internal:443"
          tls: { identity: { caller: true } }
```

`identity: { caller: true }` requires an exact host (never `*` or `*.suffix`) and
cannot be combined with `trust` on the same entry.
The calling component's own `allowedHosts` must grant the destination,
and its workload identity grant must approve the endpoint in `mtls_destinations`.
Delegation intersects the component's and plugin's network permissions,
including resolved address checks, loopback permissions,
and host-owned port exclusions.
Address restrictions remain enforced in count mode.
Connections consume the caller workload's quota and the host-wide quota.

During an active capability invocation, the host resolves the attested caller
from its task registry and retains all private key material.
The guest supplies no caller ID, certificate, or key.
The connection uses the workload's existing identity;
component permissions constrain its use without creating a distinct component SVID.

Connections belong to one invocation.
Completion, cancellation, credential expiration, revocation, and workload teardown close their transports.
There is no cross-request connection pooling.
Streaming operations must finish before the capability invocation returns.
Startup, lifecycle hooks, detached background tasks, and stores shared by linked components without an attested active caller fail closed without falling back to the plugin's or host's static identity.
`wasi:tls/client` and native plugins such as `wasmcloud-nats` refuse `identity: { caller: true }`.

Custom `HostEgress` implementations refuse delegation by default.
`Ingress` requires its `OutgoingHandler` to permit host-owned delegated transports
and checks its router before authorizing a connection.
Raw TLS authorization presents the router with `CONNECT` and a `tls://host:port` URI,
so a policy restricting HTTP methods can refuse an opaque TLS tunnel.
A custom transport that requires a proxy must retain this default unless it can enforce the equivalent policy.

`WorkloadCaller` is now host-constructed only (its internal `network` field is crate-private),
and the captured hooks remove `UnwindSafe` and `RefUnwindSafe` from `WorkloadCaller` and `CallerIdentity`.


## License

This project is licensed under the Apache License 2.0 - see the [LICENSE](https://github.com/wasmCloud/wasmCloud/blob/main/LICENSE) file for details.

### Process memory failures and recovery

If memory capacity cannot be detected, automatic process sizing fails at startup.
Set an explicit `max-process-memory` to supply the missing capacity policy, or
explicitly disable the guard only when another mechanism bounds the process.
Zero is rejected through both the CLI and the engine builder.

Use `--strict-process-memory` (`WASH_HOST_STRICT_PROCESS_MEMORY=true`), or
`EngineBuilder::with_strict_process_memory(true)`, to require detected capacity
and reject a threshold at or above it. Strict mode also rejects disabling the
guard. Without strict mode, explicit swap-backed thresholds remain supported,
with a warning when they leave no headroom below detected capacity.

An unavailable initial footprint blocks starts and guest growth. Five consecutive
failed periodic samples also block admission until a valid reading returns.
`process_memory.readable` is 0 while accounting is unavailable and 1 when it is
readable; alert on sustained 0. The footprint gauge retains its last reading.
On native Linux, missing `VmPTE` or malformed accounting fields invalidate the sample;
absent optional `VmSwap` and `VmPMD` fields still mean zero.
On gVisor (identified by a kernel release ending in `-gvisor`), the guard accepts
absent page-table counters and uses `VmRSS` when `RssAnon` is unavailable.
Present malformed counters still invalidate the sample.
This RSS fallback can count shared mappings repeatedly and excludes Sentry/gofer
memory and outer-kernel page tables.
Reserve headroom and enforce a memory limit outside the sandbox;
the process threshold does not cap total sandbox memory.

If the footprint stays above the threshold after workloads drain, inspect retained
allocator memory and pool page tables. Decommitting a pooled slot can retain its
page tables. After draining, recreate the engine/pool or restart the host to
release those mappings. Refusals remain in force while the footprint is above
the threshold; the approximately one-minute recovery applies only after memory
has fallen within it. Restarting or unmapping an active pool is not automatic.

The measured 9 KiB per instance and roughly 10% page-table overhead are workload
observations, not capacity bounds. Sparse reads can allocate page tables without
allocating private data pages. Include page tables in the host overhead `H` above,
and bound pool size, admitted guest memory, and concurrency for the intended
workload. Reserve enough space that the process threshold plus uncounted memory
and worst-case allocations already admitted remain below the actual capacity.
The default 90% threshold alone cannot establish that bound. Use OS/container
limits to contain total usage and workload isolation where tenant availability
must be independent.
