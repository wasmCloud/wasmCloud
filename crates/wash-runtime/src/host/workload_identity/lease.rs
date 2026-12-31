//! Authentication of scheduling leases before they affect identity state.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use super::{LEASE_CLOCK_SKEW, MAX_LEASE_TTL};
use crate::types::WorkloadOwner;

/// The binding a signed lease must authorize. All values come from the host
/// and the grant the lease comes with, or the one held when only the lease
/// is renewed.
pub struct LeaseRequest<'a> {
    pub(super) host_id: &'a str,
    pub(super) workload_id: &'a str,
    pub(super) namespace: Option<&'a str>,
    pub(super) identity_ref: Option<&'a str>,
    pub(super) approved_digests: &'a [String],
    pub(super) allow_any_digest: bool,
    pub(super) owner: Option<&'a WorkloadOwner>,
}

impl<'a> LeaseRequest<'a> {
    pub fn new(
        host_id: &'a str,
        workload_id: &'a str,
        namespace: Option<&'a str>,
        identity_ref: Option<&'a str>,
        approved_digests: &'a [String],
    ) -> Self {
        Self {
            host_id,
            workload_id,
            namespace,
            identity_ref,
            approved_digests,
            allow_any_digest: false,
            owner: None,
        }
    }

    pub fn with_owner(mut self, owner: &'a WorkloadOwner) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Bind a grant that pins no digests, in place of any approved ones.
    pub fn allowing_any_digest(mut self) -> Self {
        self.approved_digests = &[];
        self.allow_any_digest = true;
        self
    }

    pub fn owner(&self) -> Option<&WorkloadOwner> {
        self.owner
    }

    pub fn host_id(&self) -> &str {
        self.host_id
    }
    pub fn workload_id(&self) -> &str {
        self.workload_id
    }
    pub fn namespace(&self) -> Option<&str> {
        self.namespace
    }
    pub fn identity_ref(&self) -> Option<&str> {
        self.identity_ref
    }
    /// Empty when [`Self::allows_any_digest`].
    pub fn approved_digests(&self) -> &[String] {
        self.approved_digests
    }
    pub fn allows_any_digest(&self) -> bool {
        self.allow_any_digest
    }
}

/// Authenticated claims returned by a trusted [`LeaseVerifier`]. Times are
/// integral Unix seconds. Sequence numbers are scoped to a host/workload pair.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseClaims {
    host_id: String,
    workload_id: String,
    namespace: String,
    identity_ref: String,
    /// Empty only with `allow_any_digest`, when a signer may also leave it out
    /// or send null.
    #[serde(default, deserialize_with = "null_as_empty")]
    approved_digests: Vec<String>,
    /// Left out of a pinned lease, which hosts that predate it still accept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    allow_any_digest: bool,
    owner: Option<LeaseOwner>,
    iat: u64,
    exp: u64,
    seq: u64,
}

fn null_as_empty<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LeaseOwner {
    kind: String,
    name: String,
    uid: String,
}

impl From<&WorkloadOwner> for LeaseOwner {
    fn from(owner: &WorkloadOwner) -> Self {
        Self {
            kind: owner.kind().to_owned(),
            name: owner.name().to_owned(),
            uid: owner.uid().to_owned(),
        }
    }
}

impl LeaseClaims {
    /// Construct the claims a custom verifier authenticated. A verifier must
    /// authenticate these values from its token before returning them.
    pub fn new(
        request: &LeaseRequest<'_>,
        issued_at: SystemTime,
        expires_at: SystemTime,
        sequence: u64,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            host_id: request.host_id.to_owned(),
            workload_id: request.workload_id.to_owned(),
            namespace: request.namespace.unwrap_or_default().to_owned(),
            identity_ref: request.identity_ref.unwrap_or_default().to_owned(),
            approved_digests: request.approved_digests.to_vec(),
            allow_any_digest: request.allow_any_digest,
            owner: request.owner.map(LeaseOwner::from),
            iat: issued_at.duration_since(UNIX_EPOCH)?.as_secs(),
            exp: expires_at.duration_since(UNIX_EPOCH)?.as_secs(),
            seq: sequence,
        })
    }

    pub(super) fn validate(
        &self,
        request: &LeaseRequest<'_>,
        expires_at: SystemTime,
        now: SystemTime,
    ) -> anyhow::Result<u64> {
        anyhow::ensure!(
            self.host_id == request.host_id,
            "the lease names a different host"
        );
        anyhow::ensure!(
            self.workload_id == request.workload_id,
            "the lease names a different workload"
        );
        anyhow::ensure!(
            self.namespace == request.namespace.unwrap_or_default(),
            "the lease names a different namespace"
        );
        anyhow::ensure!(
            self.identity_ref == request.identity_ref.unwrap_or_default(),
            "the lease names a different identity"
        );
        anyhow::ensure!(
            self.owner == request.owner.map(LeaseOwner::from),
            "the lease names a different workload owner"
        );
        let mut approved: Vec<_> = request.approved_digests.iter().collect();
        let mut signed: Vec<_> = self.approved_digests.iter().collect();
        approved.sort_unstable();
        signed.sort_unstable();
        anyhow::ensure!(
            self.allow_any_digest == request.allow_any_digest && signed == approved,
            "the lease approves different digests"
        );

        let issued = UNIX_EPOCH
            .checked_add(Duration::from_secs(self.iat))
            .context("lease issue time is out of range")?;
        let expires = UNIX_EPOCH
            .checked_add(Duration::from_secs(self.exp))
            .context("lease expiry is out of range")?;
        anyhow::ensure!(
            expires == expires_at,
            "the lease expiry differs from its signed expiry"
        );
        anyhow::ensure!(
            expires > now && expires > issued,
            "the signed lease has expired or has invalid times"
        );
        anyhow::ensure!(
            issued.duration_since(now).unwrap_or_default() <= LEASE_CLOCK_SKEW,
            "the lease was issued in the future"
        );
        anyhow::ensure!(
            expires.duration_since(issued)? <= MAX_LEASE_TTL,
            "the signed lease exceeds the maximum TTL"
        );
        anyhow::ensure!(self.seq > 0, "the lease sequence must be positive");
        Ok(self.seq)
    }
}

/// Authenticates a lease's signature and returns only authenticated claims.
/// Implementations must use locally configured trust, never keys supplied by
/// the token. The host checks every returned claim before storing anything.
/// Called synchronously under a workload's binding lock, so implementations
/// must not do network I/O. Errors must not contain the token.
pub trait LeaseVerifier: Send + Sync + 'static {
    fn verify(&self, signed_lease: &[u8]) -> anyhow::Result<LeaseClaims>;
}

/// Verifies compact JWS leases with Ed25519 and explicitly configured key IDs.
/// The protected header must contain exactly `alg: EdDSA`,
/// `typ: wasmcloud-lease+jwt` and a configured `kid`. No remote key discovery
/// or header extensions are accepted. Preload overlapping keys for rotation.
pub struct Ed25519LeaseVerifier {
    keys: HashMap<String, [u8; 32]>,
}

impl Ed25519LeaseVerifier {
    /// `keys` pairs key IDs with raw 32-byte Ed25519 public keys.
    pub fn new(keys: impl IntoIterator<Item = (String, [u8; 32])>) -> anyhow::Result<Self> {
        let mut configured = HashMap::new();
        for (id, key) in keys {
            anyhow::ensure!(!id.is_empty(), "a lease key ID cannot be empty");
            anyhow::ensure!(
                configured.insert(id, key).is_none(),
                "duplicate lease key ID"
            );
        }
        anyhow::ensure!(
            !configured.is_empty(),
            "at least one lease verification key is required"
        );
        Ok(Self { keys: configured })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    alg: String,
    typ: String,
    kid: String,
}

impl LeaseVerifier for Ed25519LeaseVerifier {
    fn verify(&self, signed_lease: &[u8]) -> anyhow::Result<LeaseClaims> {
        anyhow::ensure!(
            signed_lease.len() <= 64 * 1024,
            "the signed lease is too large"
        );
        let token = std::str::from_utf8(signed_lease).context("invalid lease encoding")?;
        let parts: Vec<_> = token.split('.').collect();
        let [header, payload, signature] = parts.as_slice() else {
            anyhow::bail!("the lease is not a compact JWS");
        };
        let header: Header = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(header)
                .context("invalid lease header encoding")?,
        )
        .context("invalid lease header")?;
        anyhow::ensure!(
            header.alg == "EdDSA" && header.typ == "wasmcloud-lease+jwt",
            "unsupported lease signature or type"
        );
        let key = self
            .keys
            .get(&header.kid)
            .context("unknown lease signing key")?;
        let signed_len = token.len() - signature.len() - 1;
        UnparsedPublicKey::new(&ED25519, key)
            .verify(
                token
                    .as_bytes()
                    .get(..signed_len)
                    .context("invalid signed lease length")?,
                &URL_SAFE_NO_PAD
                    .decode(signature)
                    .context("invalid lease signature encoding")?,
            )
            .map_err(|_| anyhow::anyhow!("invalid lease signature"))?;
        serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(payload)
                .context("invalid lease claims encoding")?,
        )
        .context("invalid lease claims")
    }
}
