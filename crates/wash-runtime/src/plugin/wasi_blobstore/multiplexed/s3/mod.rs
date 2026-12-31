//! S3 [`BlobBackend`] for the multiplexed blobstore plugin, on `object_store`.
//!
//! Selected with `backend: s3`. Every other key is one of
//! [`CONFIG_KEYS`](config::CONFIG_KEYS), under the names AWS uses, and all of
//! them are host-owned: each decides where a binding connects or as whom. On
//! `wash host` (`workloadConfig: deny`) an operator declares the binding, with
//! credentials from a secret source, and a workload asks for it by name:
//!
//! ```yaml
//! # host config
//! secrets:
//!   s3-assets:
//!     fromEnv: [AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY]
//! host:
//!   plugins:
//!     - id: wasi-blobstore-multiplexed
//!       bindings:
//!         assets:
//!           config:
//!             backend: s3
//!             region: eu-central-1
//!           secretFrom: [s3-assets]
//!
//! # workload manifest
//! host_interfaces:
//!   - namespace: wasi
//!     package: blobstore
//!     interfaces: [blobstore, container]
//!     name: assets
//! ```
//!
//! A workload that writes any of these keys itself is refused. On `wash dev`
//! (`allow`) they may sit in the manifest's own `config` instead.
//!
//! Every binding names exactly one credential source: static keys,
//! `skip_signature: true` for anonymous access, or `use_host_identity: true`
//! to run as the host (its `AWS_*` environment, then the instance role). One
//! that names none fails to bind rather than inheriting the host's identity.
//!
//! Under a declared egress policy (`allowedHosts`), each bind checks the
//! endpoint the client dials: `endpoint` when set, otherwise
//! `https://s3.{region}.amazonaws.com` (`s3.dualstack.{region}` when the host
//! sets `AWS_USE_DUALSTACK_ENDPOINT`). Virtual-hosted requests are refused
//! there, since their host carries the bucket a guest names later. Combining
//! virtual-hosted requests with an explicit endpoint is unsupported: the client
//! would ignore the guest's bucket and route every container to that endpoint.
//! Not checked: the credential endpoints `use_host_identity`
//! reaches (instance metadata, STS), which come from the host's environment,
//! and redirects the HTTP client follows.
//!
//! Each container is one bucket, provisioned outside wasmCloud:
//! `create_container` and `delete_container` return an error, since
//! `object_store` has no bucket API.
//!
//! Where S3 or `object_store` show through the `wasi:blobstore` surface:
//!
//! - `container_exists` is `false` when a LIST answers 404. A bucket the
//!   credentials cannot list, or in another region, is an error.
//!   `get_container` costs one LIST.
//! - A 404 on a read is `NoSuchObject` even when it is the bucket that is
//!   missing; writes, deletes and listings can tell the two apart.
//! - `copy_object` and `move_object` across buckets go through host memory;
//!   `object_store` only copies within one bucket.
//! - A read and a listing are buffered in host memory, so each is refused
//!   past 64 MiB (of data, or of object names). A larger object is read in
//!   ranges, and a larger cross-bucket copy is refused.
//! - Object names must be nonempty paths without leading/trailing slashes,
//!   empty segments, dot segments or control characters. Unsupported names
//!   are rejected rather than silently rewritten to a different S3 key.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use futures::{StreamExt, TryFutureExt, TryStreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder, AmazonS3ConfigKey};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};
use sha2::{Digest, Sha256};

use crate::host::declared_port::Protocol;
use crate::plugin::PluginEgressPolicy;
use crate::plugin::multiplex::{BACKEND_CONFIG_KEY, BackendProvider};
use crate::wit::Config;

use super::{
    BlobBackend, BlobBackendError, BlobId, BlobResult, ContainerInfo, ObjectInfo, clamp_range,
};

mod config;

pub(crate) use config::host_owned_spellings;
use config::{
    builder_from_config, dualstack, lookup, normalize_key, parses_a_secret, virtual_hosted,
};

/// Ceiling on bucket clients kept per backend, and how long an unused one
/// stays. Each client owns an HTTP connection pool, and a guest can name as
/// many buckets as it likes, so the cache must be bounded. The numbers match
/// the multiplexer's pooled-connection defaults.
const MAX_BUCKET_CLIENTS: u64 = 64;
const BUCKET_CLIENT_IDLE: Duration = Duration::from_secs(300);

/// Most bytes one read, or the object names of one listing, may hold. Both are
/// buffered in host memory outside the guest's budget, and the guest picks the
/// bucket and range.
const MAX_BUFFERED_BYTES: usize = super::DEFAULT_MAX_OBJECT_SIZE;

/// An S3 [`BlobBackend`]: each container is one bucket, which must already exist.
pub struct S3BlobBackend {
    base: AmazonS3Builder,
    redact_errors: bool,
    stores: moka::sync::Cache<String, Arc<AmazonS3>>,
}

impl S3BlobBackend {
    fn new(base: AmazonS3Builder, max_clients: u64, redact_errors: bool) -> Self {
        Self {
            base,
            redact_errors,
            stores: moka::sync::Cache::builder()
                .max_capacity(max_clients)
                .time_to_idle(BUCKET_CLIENT_IDLE)
                .build(),
        }
    }

    /// The bucket-scoped client for `container`, built on first use. Does not
    /// check that the bucket exists; a missing one is a 404 on first use.
    fn store(&self, container: &str) -> BlobResult<Arc<AmazonS3>> {
        // The client interpolates this into a URL without escaping it. Reject
        // URL syntax and dot path segments before even consulting the cache.
        // Leave stricter naming rules to S3-compatible servers (some accept
        // uppercase letters and underscores).
        if container.is_empty()
            || matches!(container, "." | "..")
            || !container
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        {
            return Err(BlobBackendError::other("invalid s3 container name"));
        }
        self.stores
            .try_get_with_by_ref(container, || {
                self.base
                    .clone()
                    .with_bucket_name(container)
                    .build()
                    .map(Arc::new)
                    .map_err(|e| {
                        let context =
                            format!("failed to build s3 client for container '{container}'");
                        if self.redact_errors {
                            BlobBackendError::other(format!(
                                "{context}; details withheld because they may quote a secret"
                            ))
                        } else {
                            BlobBackendError::other(format!("{context}: {e}"))
                        }
                    })
            })
            .map_err(|e| (*e).clone())
    }

    /// `Path::parse` refuses `..`, empty segments and control characters instead
    /// of silently rewriting them like `Path::from` would.
    fn object_path(object: &str) -> BlobResult<Path> {
        let path = Path::parse(object)
            .map_err(|e| BlobBackendError::other(format!("invalid object name '{object}': {e}")))?;
        // Path::parse strips a leading/trailing slash. S3 treats those as
        // distinct keys, so accepting the normalized path risks overwrites.
        if object.is_empty() || path.as_ref() != object {
            return Err(BlobBackendError::other(format!(
                "invalid object name '{object}': expected a nonempty path without leading or trailing slashes"
            )));
        }
        Ok(path)
    }

    fn request_error(&self, error: object_store::Error) -> BlobBackendError {
        if self.redact_errors {
            BlobBackendError::other(
                "s3 request failed; details withheld because they may quote a secret",
            )
        } else {
            BlobBackendError::other(format!("s3 error: {error}"))
        }
    }

    /// Errors from an operation addressed at an object: a 404 is the object.
    fn object_err(&self, e: object_store::Error, object: &str) -> BlobBackendError {
        match e {
            object_store::Error::NotFound { .. } => {
                BlobBackendError::NoSuchObject(object.to_string())
            }
            _ => self.request_error(e),
        }
    }

    /// Errors from an operation addressed at the bucket (put, delete, list): S3
    /// answers 204 for a missing key, so a 404 here is the bucket.
    fn container_err(&self, e: object_store::Error, container: &str) -> BlobBackendError {
        match e {
            object_store::Error::NotFound { .. } => {
                BlobBackendError::NoSuchContainer(container.to_string())
            }
            _ => self.request_error(e),
        }
    }
}

#[async_trait::async_trait]
impl BlobBackend for S3BlobBackend {
    async fn create_container(&self, name: &str) -> BlobResult<()> {
        match self.container_exists(name).await {
            Ok(true) => Err(BlobBackendError::ContainerAlreadyExists(name.to_string())),
            Ok(false) => Err(BlobBackendError::other(format!(
                "s3 blobstore cannot create buckets; create '{name}' outside wasmCloud"
            ))),
            Err(e) => Err(BlobBackendError::other(format!(
                "s3 blobstore cannot create buckets; create '{name}' outside wasmCloud ({e})"
            ))),
        }
    }

    async fn get_container(&self, name: &str) -> BlobResult<()> {
        if self.container_exists(name).await? {
            Ok(())
        } else {
            Err(BlobBackendError::NoSuchContainer(name.to_string()))
        }
    }

    async fn delete_container(&self, name: &str) -> BlobResult<()> {
        Err(BlobBackendError::other(format!(
            "s3 blobstore cannot delete buckets; delete '{name}' outside wasmCloud"
        )))
    }

    async fn container_exists(&self, name: &str) -> BlobResult<bool> {
        let store = self.store(name)?;
        match store.list(None).next().await {
            None | Some(Ok(_)) => Ok(true),
            Some(Err(object_store::Error::NotFound { .. })) => Ok(false),
            Some(Err(e)) => Err(self.container_err(e, name)),
        }
    }

    async fn container_info(&self, name: &str) -> BlobResult<ContainerInfo> {
        self.get_container(name).await?;
        Ok(ContainerInfo {
            name: name.to_string(),
            created_at: 0,
        })
    }

    async fn clear_container(&self, name: &str) -> BlobResult<()> {
        let store = self.store(name)?;
        let locations = store.list(None).map_ok(|meta| meta.location).boxed();
        store
            .delete_stream(locations)
            .try_for_each(|_| futures::future::ok(()))
            .await
            .map_err(|e| self.container_err(e, name))
    }

    async fn get_data(
        &self,
        container: &str,
        object: &str,
        start: u64,
        end: u64,
    ) -> BlobResult<Vec<u8>> {
        let store = self.store(container)?;
        let path = Self::object_path(object)?;
        let meta = store
            .head(&path)
            .await
            .map_err(|e| self.object_err(e, object))?;
        let len = usize::try_from(meta.size).unwrap_or(usize::MAX);
        let range = clamp_range(start, end, len);
        check_read_len(range.len())?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let bytes = store
            .get_range(&path, range.start as u64..range.end as u64)
            .await
            .map_err(|e| self.object_err(e, object))?;
        Ok(bytes.into())
    }

    async fn write_data(&self, container: &str, object: &str, data: Vec<u8>) -> BlobResult<()> {
        let store = self.store(container)?;
        let path = Self::object_path(object)?;
        store
            .put(&path, data.into())
            .await
            .map_err(|e| self.container_err(e, container))?;
        Ok(())
    }

    async fn list_objects(&self, container: &str) -> BlobResult<Vec<String>> {
        let store = self.store(container)?;
        store
            .list(None)
            .map_ok(|meta| meta.location.to_string())
            .try_fold(ListedNames::default(), |names, name| {
                futures::future::ready(names.push(name))
            })
            .map_ok(|names| names.names)
            .await
            .map_err(|e| self.container_err(e, container))
    }

    async fn delete_object(&self, container: &str, object: &str) -> BlobResult<()> {
        let store = self.store(container)?;
        let path = Self::object_path(object)?;
        store
            .delete(&path)
            .await
            .map_err(|e| self.container_err(e, container))?;
        Ok(())
    }

    async fn delete_objects(&self, container: &str, objects: &[String]) -> BlobResult<()> {
        if objects.is_empty() {
            return Ok(());
        }
        let store = self.store(container)?;
        let paths = objects
            .iter()
            .map(|o| Self::object_path(o))
            .collect::<BlobResult<Vec<_>>>()?;
        store
            .delete_stream(futures::stream::iter(paths.into_iter().map(Ok)).boxed())
            .try_for_each(|_| futures::future::ok(()))
            .await
            .map_err(|e| self.container_err(e, container))
    }

    async fn has_object(&self, container: &str, object: &str) -> BlobResult<bool> {
        let store = self.store(container)?;
        let path = Self::object_path(object)?;
        match store.head(&path).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(self.object_err(e, object)),
        }
    }

    async fn object_info(&self, container: &str, object: &str) -> BlobResult<ObjectInfo> {
        let store = self.store(container)?;
        let path = Self::object_path(object)?;
        let meta = store
            .head(&path)
            .await
            .map_err(|e| self.object_err(e, object))?;
        Ok(ObjectInfo {
            name: object.to_string(),
            container: container.to_string(),
            // S3 keeps no creation time; last-modified is the closest it has.
            created_at: u64::try_from(meta.last_modified.timestamp()).unwrap_or(0),
            size: meta.size,
        })
    }

    async fn copy_object(
        &self,
        src_container: &str,
        src_object: &str,
        dest_container: &str,
        dest_object: &str,
    ) -> BlobResult<()> {
        if src_container == dest_container {
            let store = self.store(src_container)?;
            store
                .copy(
                    &Self::object_path(src_object)?,
                    &Self::object_path(dest_object)?,
                )
                .await
                .map_err(|e| self.object_err(e, src_object))?;
        } else {
            let data = self
                .get_data(src_container, src_object, 0, u64::MAX)
                .await?;
            self.write_data(dest_container, dest_object, data).await?;
        }
        Ok(())
    }
}

fn check_read_len(len: usize) -> BlobResult<()> {
    if len > MAX_BUFFERED_BYTES {
        return Err(BlobBackendError::other(format!(
            "a read of {len} bytes is over the {MAX_BUFFERED_BYTES}-byte limit; read the object in smaller ranges"
        )));
    }
    Ok(())
}

/// Object names collected from a listing, up to [`MAX_BUFFERED_BYTES`]
/// counting each name's `String` as well as its bytes.
#[derive(Default)]
struct ListedNames {
    names: Vec<String>,
    bytes: usize,
}

impl ListedNames {
    fn push(mut self, name: String) -> Result<Self, object_store::Error> {
        self.bytes = self
            .bytes
            .saturating_add(name.len() + std::mem::size_of::<String>());
        if self.bytes > MAX_BUFFERED_BYTES {
            return Err(object_store::Error::Generic {
                store: "S3",
                source: format!("listing is over the {MAX_BUFFERED_BYTES}-byte limit on names")
                    .into(),
            });
        }
        self.names.push(name);
        Ok(self)
    }
}

/// Provider for [`S3BlobBackend`], selected by `config.backend = "s3"`.
#[derive(Default)]
pub struct S3BlobProvider;

#[async_trait::async_trait]
impl BackendProvider<BlobId> for S3BlobProvider {
    fn backend_type(&self) -> &'static str {
        "s3"
    }

    /// Hash of the whole config, length-prefixed: no plaintext secret in the
    /// pool map. Secrets and session tokens are *in* it on purpose, since a
    /// pool hit refreshes `last_used` and would otherwise pin a stale token.
    fn pool_key(&self, config: &Config) -> Option<String> {
        let mut pairs: Vec<(String, &str)> = config
            .iter()
            .filter_map(|(key, value)| {
                let value = value.expose().unwrap_or_default();
                let normalized = normalize_key(key);
                if normalized == BACKEND_CONFIG_KEY {
                    return None;
                }
                let name = lookup(&normalized)
                    .map(|spec| spec.name.to_string())
                    .unwrap_or(normalized);
                Some((name, value))
            })
            .collect();
        pairs.sort();
        let mut hasher = Sha256::new();
        for (name, value) in pairs {
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update((value.len() as u64).to_le_bytes());
            hasher.update(value.as_bytes());
        }
        Some(format!("{:x}", hasher.finalize()))
    }

    async fn instantiate(
        &self,
        config: &Config,
        _egress: Option<&PluginEgressPolicy>,
    ) -> anyhow::Result<BlobId> {
        let base = builder_from_config(config)?;
        // Probe-build so a config error fails the bind, not the first request.
        let probe = base.clone().with_bucket_name("probe").build();
        if parses_a_secret(config) {
            probe.map_err(|_| {
                anyhow::anyhow!(
                    "invalid s3 blobstore config; the reason is withheld because it may quote a \
                     secret"
                )
            })?;
        } else {
            probe.context("invalid s3 blobstore config")?;
        }
        Ok(Arc::new(S3BlobBackend::new(
            base,
            MAX_BUCKET_CLIENTS,
            config.iter().any(|(_, value)| value.is_secret()),
        )))
    }

    /// Checks the endpoint the client dials ([`dialed_endpoint`]).
    fn check_egress(&self, config: &Config, policy: &PluginEgressPolicy) -> anyhow::Result<()> {
        // A config the builder refuses fails in `instantiate`, as the config
        // error it is rather than an egress refusal.
        let Ok(builder) = builder_from_config(config) else {
            return Ok(());
        };
        if virtual_hosted(&builder)? {
            anyhow::bail!(
                "s3 blobstore virtual-hosted requests dial a host per bucket, which allowedHosts \
                 cannot check; use path-style requests"
            );
        }
        withhold_if_secret(
            config,
            policy.check_url(&dialed_endpoint(&builder)?, Protocol::Tcp, 443),
        )
    }

    async fn check_resolved_egress(
        &self,
        config: &Config,
        policy: &PluginEgressPolicy,
    ) -> anyhow::Result<()> {
        let Ok(builder) = builder_from_config(config) else {
            return Ok(());
        };
        let checked = policy
            .check_url_resolved(&dialed_endpoint(&builder)?, Protocol::Tcp, 443)
            .await;
        withhold_if_secret(config, checked)
    }
}

/// The endpoint the client dials, derived as `AmazonS3Builder::build` derives
/// it, without the bucket.
fn dialed_endpoint(builder: &AmazonS3Builder) -> anyhow::Result<String> {
    let get = |key| builder.get_config_value(&key);
    if let Some(endpoint) =
        get(AmazonS3ConfigKey::S3Endpoint).or_else(|| get(AmazonS3ConfigKey::Endpoint))
    {
        return Ok(endpoint);
    }
    let region = get(AmazonS3ConfigKey::Region).unwrap_or_else(|| "us-east-1".into());
    let dualstack = if dualstack(builder)? {
        ".dualstack"
    } else {
        ""
    };
    Ok(format!("https://s3{dualstack}.{region}.amazonaws.com"))
}

/// An egress refusal, without its reason when the config holds a secret the
/// reason may quote.
fn withhold_if_secret(config: &Config, checked: anyhow::Result<()>) -> anyhow::Result<()> {
    if parses_a_secret(config) {
        checked.map_err(|_| {
            anyhow::anyhow!(
                "s3 blobstore endpoint was refused; the reason is withheld because it may quote \
                 a secret"
            )
        })
    } else {
        checked
    }
}

#[cfg(test)]
mod tests {
    use super::config::test_support::{cfg, keyed};
    use super::*;

    #[test]
    fn secret_s3_request_errors_withhold_endpoints_and_keep_not_found() {
        let endpoint = "http://private-storage:9000";
        for secret in [false, true] {
            let backend = S3BlobBackend::new(AmazonS3Builder::new(), 2, secret);
            let error = || object_store::Error::Generic {
                store: "S3",
                source: std::io::Error::other(format!("request failed at {endpoint}")).into(),
            };
            for rendered in [
                backend.container_err(error(), "bucket").to_string(),
                backend.object_err(error(), "key").to_string(),
            ] {
                assert_eq!(rendered.contains(endpoint), !secret, "{rendered}");
            }
            let missing = object_store::Error::NotFound {
                path: "key".to_string(),
                source: std::io::Error::other(endpoint).into(),
            };
            assert!(matches!(
                backend.object_err(missing, "key"),
                BlobBackendError::NoSuchObject(_)
            ));
        }
    }

    fn key(pairs: &[(&str, &str)]) -> String {
        S3BlobProvider.pool_key(&cfg(pairs)).unwrap()
    }

    #[test]
    fn pool_key_folds_spelling_not_values() {
        let a = key(&[("aws_region", "us-east-1")]);
        assert_eq!(a, key(&[("Region", "us-east-1")]));
        assert_eq!(a, key(&[(" aws-region ", "us-east-1")]));
        assert_ne!(a, key(&[("region", "us-west-2")]));
    }

    #[test]
    fn reads_and_listings_are_bounded() {
        assert!(check_read_len(MAX_BUFFERED_BYTES).is_ok());
        assert!(check_read_len(MAX_BUFFERED_BYTES + 1).is_err());

        let names = ListedNames::default()
            .push("a".repeat(MAX_BUFFERED_BYTES - std::mem::size_of::<String>()))
            .unwrap();
        assert!(names.push(String::new()).is_err());
    }

    #[test]
    fn pool_key_ignores_backend() {
        assert_eq!(
            key(&[("region", "x")]),
            key(&[("backend", "s3"), ("region", "x")])
        );
    }

    #[test]
    fn pool_key_is_injective_over_nul() {
        // A naive `k=v\0k=v` join would make these two configs collide.
        assert_ne!(
            key(&[("endpoint", "a\u{0}region=b")]),
            key(&[("endpoint", "a"), ("region", "b")])
        );
    }

    #[test]
    fn pool_key_has_no_plaintext_secret() {
        let k = key(&[("secret_access_key", "hunter2-not-in-key")]);
        assert_eq!(k.len(), 64, "sha-256 hex");
        assert!(k.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!k.contains("hunter2"));
    }

    #[test]
    fn pool_key_changes_with_session_token() {
        // A rotated token must land on a fresh backend, not a pooled stale one.
        assert_ne!(
            key(&[("access_key_id", "AKIA"), ("session_token", "t1")]),
            key(&[("access_key_id", "AKIA"), ("session_token", "t2")])
        );
    }

    #[test]
    fn pool_key_is_some_for_empty_config() {
        assert!(S3BlobProvider.pool_key(&Config::new()).is_some());
    }

    #[test]
    fn bucket_clients_are_bounded() {
        // A guest can name any number of buckets; the per-bucket clients it
        // leaves behind must not grow without limit. `build()` is local, so
        // this needs no server.
        let base = builder_from_config(&keyed(&[])).unwrap();
        let backend = S3BlobBackend::new(base, 2, false);
        for name in ["probe-1", "probe-2", "probe-3", "probe-4"] {
            backend.store(name).unwrap();
        }
        backend.stores.run_pending_tasks();
        assert!(
            backend.stores.entry_count() <= 2,
            "cache holds {} clients, expected at most 2",
            backend.stores.entry_count()
        );
        // A hit returns the same client rather than rebuilding it.
        let a = backend.store("hit").unwrap();
        let b = backend.store("hit").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn bucket_names_cannot_change_the_request_url() {
        // In virtual-hosted mode, a slash would turn everything after the
        // container into a path and send signed requests to a guest's host.
        for virtual_hosted in ["false", "true"] {
            let base =
                builder_from_config(&keyed(&[("virtual_hosted_style_request", virtual_hosted)]))
                    .unwrap();
            let backend = S3BlobBackend::new(base, 2, false);
            for invalid in [
                "",
                ".",
                "..",
                "attacker.example/",
                "bucket/../other",
                "bucket?query",
                "bucket#fragment",
                "bucket@attacker.example",
                "bucket:443",
                "bucket\\other",
                "bucket%2fother",
                "bucket\n",
            ] {
                assert!(backend.store(invalid).is_err(), "accepted {invalid:?}");
            }
            assert_eq!(backend.stores.entry_count(), 0);
            for valid in ["assets", "assets.example", "legacy_Bucket-1"] {
                assert!(backend.store(valid).is_ok(), "rejected {valid:?}");
            }
        }
    }

    #[test]
    fn object_names_are_never_silently_rewritten() {
        for invalid in ["", "/", "/key", "key/", "/key/", "a//b", "../x", "a/./b"] {
            assert!(
                S3BlobBackend::object_path(invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
        for valid in ["key", "a/b.txt", "a b", "a%2Fb", "写真.png"] {
            assert_eq!(S3BlobBackend::object_path(valid).unwrap().as_ref(), valid);
        }
    }

    #[tokio::test]
    async fn fixed_virtual_hosted_endpoints_fail_the_bind() {
        // A client with this combination ignores with_bucket_name(container),
        // making assets/key and archive/key overwrite or delete one another.
        for value in ["true", "TRUE", "yes", "1", "on", "y"] {
            for endpoint_key in ["endpoint", "AWS_ENDPOINT_URL"] {
                let config = keyed(&[
                    ("virtual_hosted_style_request", value),
                    (endpoint_key, "https://assets.s3.eu-central-1.amazonaws.com"),
                ]);
                let Err(err) = S3BlobProvider.instantiate(&config, None).await else {
                    panic!("fixed virtual-hosted endpoint must fail the bind");
                };
                assert!(err.to_string().contains("use path-style requests"), "{err}");
            }
        }
    }

    #[tokio::test]
    async fn instantiate_fails_bind_on_bad_config() {
        // A malformed boolean must fail before a guest can name a bucket.
        let Err(err) = S3BlobProvider
            .instantiate(&keyed(&[("virtual_hosted_style_request", "maybe")]), None)
            .await
        else {
            panic!("a bad bool must fail the bind");
        };
        let err = err.to_string();
        assert!(err.contains("invalid s3 blobstore config"), "{err}");
    }

    #[tokio::test]
    async fn a_secret_object_store_parses_is_never_quoted() {
        use crate::plugin::SecretValue;

        // Secret credentials are passed through as given, so the reason stays.
        let mut config = cfg(&[("allow_http", "maybe")]);
        config.insert("access_key_id", SecretValue::new("AKIA-SECRET"));
        config.insert("secret_access_key", SecretValue::new("s"));
        let Err(err) = S3BlobProvider.instantiate(&config, None).await else {
            panic!("a bad bool must fail the bind");
        };
        assert!(format!("{err:#}").contains("maybe"), "{err:#}");

        // A secret object_store parses could be quoted, so the reason goes.
        let mut config = keyed(&[]);
        config.insert("allow_http", SecretValue::new("SECRET-MUST-NOT-LEAK"));
        let Err(err) = S3BlobProvider.instantiate(&config, None).await else {
            panic!("a bad bool must fail the bind");
        };
        assert!(!format!("{err:#}").contains("MUST-NOT-LEAK"), "{err:#}");

        let mut config = keyed(&[]);
        config.insert(
            "endpoint",
            SecretValue::new("http://secret-must-not-leak.internal:9000"),
        );
        let policy = PluginEgressPolicy::allowing(&[]);
        let err = egress(&config, &policy).expect_err("an unlisted endpoint is refused");
        assert!(!format!("{err:#}").contains("must-not-leak"), "{err:#}");
    }

    /// A permitted name is judged by what it resolves to.
    #[tokio::test]
    async fn an_endpoint_resolving_to_loopback_is_refused() {
        let policy = PluginEgressPolicy::allowing(&["http://localhost:9000"]);
        let config = keyed(&[
            ("endpoint", "http://localhost:9000"),
            ("allow_http", "true"),
        ]);
        S3BlobProvider
            .check_resolved_egress(&config, &policy)
            .await
            .unwrap_err();
    }

    fn egress(config: &Config, policy: &PluginEgressPolicy) -> anyhow::Result<()> {
        S3BlobProvider.check_egress(config, policy)
    }

    #[test]
    fn egress_is_checked_at_the_endpoint_s3_dials() {
        let policy = PluginEgressPolicy::allowing(&[
            "https://s3.eu-central-1.amazonaws.com",
            "http://rustfs.internal:9000",
        ]);
        // No endpoint: path-style requests go to the regional endpoint.
        egress(&keyed(&[("region", "eu-central-1")]), &policy).unwrap();
        egress(&keyed(&[("aws_region", "eu-central-1")]), &policy).unwrap();
        // `default_region` fills `Region` inside the builder.
        egress(&keyed(&[("default_region", "eu-central-1")]), &policy).unwrap();
        assert!(egress(&keyed(&[("region", "us-west-2")]), &policy).is_err());
        // An endpoint, under any spelling, is dialed instead of the region's.
        egress(
            &keyed(&[("endpoint", "http://rustfs.internal:9000")]),
            &policy,
        )
        .unwrap();
        egress(
            &keyed(&[("aws_endpoint_url", "http://rustfs.internal:9000")]),
            &policy,
        )
        .unwrap();
        let err = egress(
            &keyed(&[
                ("region", "eu-central-1"),
                ("endpoint", "https://evil.example"),
            ]),
            &policy,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("evil.example"), "{err:#}");
    }

    /// The host's `AWS_USE_DUALSTACK_ENDPOINT` reaches the builder through
    /// `from_env`, so the endpoint is derived from the builder directly.
    #[test]
    fn the_dualstack_endpoint_is_the_one_checked() {
        let builder = |value: &str| {
            AmazonS3Builder::new()
                .with_region("eu-central-1")
                .with_config(AmazonS3ConfigKey::UseDualstackEndpoint, value)
        };
        for value in ["true", "1", "ON"] {
            assert_eq!(
                dialed_endpoint(&builder(value)).unwrap(),
                "https://s3.dualstack.eu-central-1.amazonaws.com"
            );
        }
        assert_eq!(
            dialed_endpoint(&builder("false")).unwrap(),
            "https://s3.eu-central-1.amazonaws.com"
        );
        assert_eq!(
            dialed_endpoint(&builder("true").with_endpoint("https://minio:9000")).unwrap(),
            "https://minio:9000"
        );
        let err = dialed_endpoint(&builder("maybe")).unwrap_err();
        assert!(
            err.to_string().contains("AWS_USE_DUALSTACK_ENDPOINT"),
            "{err}"
        );
    }

    #[test]
    fn egress_refuses_virtual_hosted_requests_without_an_endpoint() {
        // The host would be `{bucket}.s3.…`, and the guest names the bucket
        // after the bind.
        let policy = PluginEgressPolicy::allowing(&["https://s3.eu-central-1.amazonaws.com"]);
        for value in ["true", "TRUE", "yes", "1", "on", "y"] {
            let config = keyed(&[
                ("region", "eu-central-1"),
                ("virtual_hosted_style_request", value),
            ]);
            let builder = builder_from_config(&config).unwrap();
            // These spellings must also be accepted by the pinned client.
            builder.with_bucket_name("assets").build().unwrap();
            let err = egress(&config, &policy).unwrap_err();
            assert!(
                format!("{err:#}").contains("use path-style requests"),
                "{err:#}"
            );
        }
        for value in ["false", "FALSE", "no", "0", "off", "n"] {
            egress(
                &keyed(&[
                    ("region", "eu-central-1"),
                    ("virtual_hosted_style_request", value),
                ]),
                &policy,
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn egress_leaves_a_bad_config_to_instantiate() {
        // No credential source: refused by the bind as a config error, not
        // reported as an egress refusal.
        let policy = PluginEgressPolicy::allowing(&[]);
        let config = cfg(&[("region", "eu-central-1")]);
        egress(&config, &policy).unwrap();
        assert!(
            S3BlobProvider
                .instantiate(&config, Some(&policy))
                .await
                .is_err()
        );
    }

    #[test]
    fn egress_refusal_does_not_echo_credentials() {
        let policy = PluginEgressPolicy::allowing(&["https://s3.eu-central-1.amazonaws.com"]);
        let err = egress(
            &cfg(&[
                ("region", "us-west-2"),
                ("access_key_id", "AKIA-OPERATOR"),
                ("secret_access_key", "operator-secret"),
            ]),
            &policy,
        )
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(!err.contains("AKIA-OPERATOR"), "{err}");
        assert!(!err.contains("operator-secret"), "{err}");
    }
}
