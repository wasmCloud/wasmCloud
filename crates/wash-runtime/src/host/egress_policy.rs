//! Address-range policy for outbound connections.
//!
//! This is the second of two layers gating egress. Layer 1 is the guest's
//! declared `allowedHosts`, the same matcher `wasi:http` uses — that is what
//! actually closes the hole, because a range policy alone still lets a guest
//! dial the Kubernetes API on an ordinary routable address. Layer 2 is this:
//! applied to every address layer 1 allowed, *including whatever DNS returned
//! for a permitted name*.
//!
//! That second part is the point. A name under an attacker's control resolving
//! to `127.0.0.1` or `169.254.169.254` passes an `allowedHosts` check that only
//! ever saw the name. Re-checking the resolved address is the standard defense
//! and it is what makes an allowlist of names safe to write.
//!
//! Private ranges are permitted by default: in-cluster service traffic is the
//! common case, and denying it would make the policy unusable for the
//! deployments that need it most.
//!
//! Cloud metadata endpoints have a check of their own, separate from the
//! special ranges, so an operator who opens those ranges for one unusual
//! network does not open metadata with them. An operator can also exempt
//! specific CIDRs from the special and private checks, which is narrower still.

use core::fmt;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::str::FromStr;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::host::declared_port::Protocol;
use crate::host::ports::PortTable;
use crate::host::quota::PolicyMeters;
use crate::sockets::DenyReason;
use crate::sockets::policy::{EgressMode, SocketPolicy};

/// Which address ranges an owner may reach once its `allowedHosts` permitted
/// the destination.
///
/// Judged in a fixed order, for the canonical address and again for any IPv4
/// address an IPv6 transition form embeds:
///
/// 1. A cloud metadata endpoint is refused unless `allow_metadata`. No
///    exemption overrides this.
/// 2. An address inside one of `exemptions` is permitted past steps 3 and 4.
/// 3. A special range is refused when `deny_special`.
/// 4. A private range is refused unless `allow_private`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressAddressPolicy {
    /// Deny loopback, unspecified, link-local, multicast, broadcast,
    /// documentation, and reserved (`240.0.0.0/4`) ranges, in every spelling,
    /// including IPv4-mapped IPv6.
    pub deny_special: bool,
    /// Permit RFC1918 / ULA / carrier-grade NAT ranges. On by default: reaching
    /// a sibling service on a private address is the ordinary case.
    pub allow_private: bool,
    /// Permit the cloud metadata endpoints. Off by default, and independent of
    /// `deny_special`: turning the special ranges off does not open metadata.
    /// A metadata endpoint inside a denied range, such as `169.254.169.254` in
    /// link-local, also needs that range permitted.
    pub allow_metadata: bool,
    /// Ranges the operator exempted from the special and private checks.
    pub exemptions: Arc<[EgressExemption]>,
}

impl Default for EgressAddressPolicy {
    fn default() -> Self {
        Self {
            deny_special: true,
            allow_private: true,
            allow_metadata: false,
            exemptions: Arc::from([]),
        }
    }
}

impl EgressAddressPolicy {
    /// A policy that permits everything, for hosts that have not opted into
    /// range filtering.
    pub fn permissive() -> Self {
        Self {
            deny_special: false,
            allow_private: true,
            allow_metadata: true,
            exemptions: Arc::from([]),
        }
    }

    /// Whether `addr` may be dialed.
    ///
    /// Evaluated against both the IPv6 address and any embedded IPv4 address,
    /// including mapped, compatible, well-known NAT64, and 6to4 forms.
    #[must_use]
    pub fn permits(&self, addr: IpAddr) -> bool {
        self.refusal(addr).is_none()
    }

    /// Why `addr` may not be dialed, or `None` when it may.
    #[must_use]
    pub fn refusal(&self, addr: IpAddr) -> Option<RangeRefusal> {
        let addr = addr.to_canonical();
        if !self.allow_metadata && is_metadata(addr) {
            return Some(RangeRefusal {
                addr,
                reason: DenyReason::BlockedMetadata,
                range: "a cloud metadata endpoint",
            });
        }
        // No exemption can be parsed covering loopback or the unspecified
        // address; this holds whatever built the policy.
        let exempt = !addr.is_loopback()
            && !addr.is_unspecified()
            && self.exemptions.iter().any(|e| e.contains(addr));
        if !exempt {
            if self.deny_special
                && let Some(range) = special_range(addr)
            {
                return Some(RangeRefusal {
                    addr,
                    reason: DenyReason::BlockedSpecial,
                    range,
                });
            }
            if !self.allow_private
                && let Some(range) = private_range(addr)
            {
                return Some(RangeRefusal {
                    addr,
                    reason: DenyReason::BlockedPrivate,
                    range,
                });
            }
        }
        match addr {
            IpAddr::V6(v6) => embedded_ipv4(v6).and_then(|v4| self.refusal(v4.into())),
            IpAddr::V4(_) => None,
        }
    }
}

/// An address the range policy refused, and why, in terms an operator can act
/// on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeRefusal {
    /// The address judged: the canonical form, or the IPv4 address an IPv6
    /// transition form carried.
    pub addr: IpAddr,
    /// One of the range reasons ([`DenyReason::is_range`]).
    pub reason: DenyReason,
    /// The range the address fell in, phrased to follow "`addr` is".
    pub range: &'static str,
}

impl fmt::Display for RangeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is {}, which the host's egress address policy denies",
            self.addr, self.range
        )?;
        if let Some(remedy) = self.reason.remedy() {
            write!(f, "; {remedy}")?;
        }
        Ok(())
    }
}

/// How long the same refusal stays quiet after it is logged.
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Refusals remembered at once; a guest cycling through addresses cannot grow
/// this without bound.
const REFUSAL_LOG_CAPACITY: usize = 1024;

static REFUSAL_LOG: LazyLock<Mutex<HashMap<(IpAddr, DenyReason), Instant>>> =
    LazyLock::new(Mutex::default);

/// Log an enforced range refusal for the operator, at most once a minute per
/// address and reason, so a guest retrying in a loop cannot flood the log.
///
/// `path` names the egress path; `target` is what was dialed, as the guest or
/// plugin named it.
pub(crate) fn log_refusal(path: &str, target: &dyn fmt::Display, refusal: &RangeRefusal) {
    if !refusal_log_due(refusal, Instant::now()) {
        return;
    }
    tracing::warn!(
        path,
        %target,
        addr = %refusal.addr,
        range = refusal.range,
        reason = refusal.reason.as_str(),
        "egress address policy refused {target}: {refusal}"
    );
}

fn refusal_log_due(refusal: &RangeRefusal, now: Instant) -> bool {
    let key = (refusal.addr, refusal.reason);
    let Ok(mut seen) = REFUSAL_LOG.lock() else {
        return true;
    };
    if let Some(last) = seen.get(&key)
        && now.duration_since(*last) < REFUSAL_LOG_INTERVAL
    {
        return false;
    }
    if seen.len() >= REFUSAL_LOG_CAPACITY {
        seen.retain(|_, last| now.duration_since(*last) < REFUSAL_LOG_INTERVAL);
        if seen.len() >= REFUSAL_LOG_CAPACITY {
            seen.clear();
        }
    }
    seen.insert(key, now);
    true
}

/// A range an operator exempted from the special and private checks, written
/// as CIDR (`240.10.0.0/16`) or as a single address.
///
/// Parsing refuses what no exemption may open: loopback, the unspecified
/// address, and every address at once (`/0`). A range holding a cloud metadata
/// endpoint parses, but the endpoint stays refused unless metadata is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EgressExemption {
    network: IpAddr,
    prefix: u8,
}

impl EgressExemption {
    /// Whether `addr` falls inside this range. Families never match each
    /// other: an IPv4 range is judged against IPv4 addresses, including the
    /// ones IPv6 transition forms carry.
    #[must_use]
    pub fn contains(&self, addr: IpAddr) -> bool {
        match (self.network, addr) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                mask_v4(u32::from(addr), self.prefix) == u32::from(net)
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                mask_v6(u128::from(addr), self.prefix) == u128::from(net)
            }
            _ => false,
        }
    }

    /// Whether this range holds a cloud metadata endpoint, which stays refused
    /// whatever exempts it.
    #[must_use]
    pub fn contains_metadata(&self) -> bool {
        METADATA_ADDRS.iter().any(|addr| self.contains(*addr))
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.contains(other.network) || other.contains(self.network)
    }
}

impl fmt::Display for EgressExemption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

/// Why an exemption did not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressExemptionError(String);

impl fmt::Display for EgressExemptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EgressExemptionError {}

impl FromStr for EgressExemption {
    type Err = EgressExemptionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let err = |message: String| Err(EgressExemptionError(message));
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let Ok(network) = address.parse::<IpAddr>() else {
            return err(format!(
                "{text:?} is not an IP address or a CIDR range such as 240.10.0.0/16"
            ));
        };
        if let IpAddr::V6(v6) = network
            && let Some(v4) = v6.to_ipv4_mapped()
        {
            return err(format!(
                "{text:?} is an IPv4-mapped IPv6 range; write the IPv4 form, such as {v4}, \
                 which also covers its IPv6 spellings"
            ));
        }
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(prefix) => match prefix.parse::<u8>() {
                Ok(prefix) if prefix <= max => prefix,
                _ => {
                    return err(format!(
                        "{text:?} has an invalid prefix length; it must be 0 to {max}"
                    ));
                }
            },
        };
        if prefix == 0 {
            return err(format!(
                "{text:?} exempts every address; set --deny-special-ranges=false instead, so the \
                 choice is explicit"
            ));
        }
        let masked = match network {
            IpAddr::V4(v4) => IpAddr::V4(mask_v4(u32::from(v4), prefix).into()),
            IpAddr::V6(v6) => IpAddr::V6(mask_v6(u128::from(v6), prefix).into()),
        };
        if masked != network {
            return err(format!(
                "{text:?} has bits set past its prefix; did you mean {masked}/{prefix}?"
            ));
        }
        let exemption = Self { network, prefix };
        for (reserved, what) in NEVER_EXEMPT {
            if exemption.overlaps(&reserved) {
                return err(format!(
                    "{text:?} covers {what}, which no exemption may open; the host's own \
                     loopback is reached with --allow-host-loopback and a workload grant"
                ));
            }
        }
        Ok(exemption)
    }
}

/// Ranges an exemption may not overlap.
const NEVER_EXEMPT: [(EgressExemption, &str); 4] = [
    (
        EgressExemption {
            network: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)),
            prefix: 8,
        },
        "loopback (127.0.0.0/8)",
    ),
    (
        EgressExemption {
            network: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            prefix: 32,
        },
        "the unspecified address (0.0.0.0)",
    ),
    (
        EgressExemption {
            network: IpAddr::V6(Ipv6Addr::LOCALHOST),
            prefix: 128,
        },
        "loopback (::1)",
    ),
    (
        EgressExemption {
            network: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            prefix: 128,
        },
        "the unspecified address (::)",
    ),
];

fn mask_v4(bits: u32, prefix: u8) -> u32 {
    match prefix {
        0 => 0,
        prefix => bits & (u32::MAX << (32 - u32::from(prefix.min(32)))),
    }
}

fn mask_v6(bits: u128, prefix: u8) -> u128 {
    match prefix {
        0 => 0,
        prefix => bits & (u128::MAX << (128 - u32::from(prefix.min(128)))),
    }
}

/// IPv4 destinations or gateways encoded in standard IPv6 transition forms.
fn embedded_ipv4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = addr.segments();
    let (high, low) = match segments {
        // IPv4-compatible ::/96 and the well-known NAT64 prefix 64:ff9b::/96.
        [0, 0, 0, 0, 0, 0, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => (high, low),
        // 6to4 embeds the IPv4 gateway immediately after 2002::/16.
        [0x2002, high, low, ..] => (high, low),
        _ => return None,
    };
    Some(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)))
}

/// The address half of the egress gate, for callers that resolve a name
/// themselves rather than going through the socket hooks: `wasi:http`.
///
/// Layer 1, the declared `allowedHosts`, has already judged the *name* by the
/// time this runs. This judges each address the name resolved to, with the
/// same range policy, host port table, mode, and counters as the host's
/// [`SocketPolicy`], which is the only place it is built from.
///
/// [`SocketPolicy`]: crate::sockets::policy::SocketPolicy
#[derive(Debug, Clone)]
pub struct EgressAddressGate {
    peer: Option<Arc<EgressAddressGate>>,
    egress_addrs: EgressAddressPolicy,
    egress_mode: EgressMode,
    host_owned_ports: Option<Arc<PortTable>>,
    host_loopback_enabled: bool,
    meters: Option<Arc<PolicyMeters>>,
}

/// Why an address was refused, carried to the transport's error so it can be
/// told apart from a connection refused or a spent quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EgressRefused(pub DenyReason);

impl core::fmt::Display for EgressRefused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "egress address policy refused the destination ({})",
            self.0.as_str()
        )
    }
}

impl std::error::Error for EgressRefused {}

impl EgressAddressGate {
    /// The host's socket policy, as it applies to an address rather than a
    /// socket.
    pub fn from_socket_policy(policy: &SocketPolicy) -> Self {
        Self {
            peer: None,
            egress_addrs: policy.egress_addrs.clone(),
            egress_mode: policy.egress_mode,
            host_owned_ports: policy.host_owned_ports.clone(),
            host_loopback_enabled: policy.host_loopback_enabled,
            meters: policy.meters.clone(),
        }
    }

    /// Require both policies, even when their ordinary traffic is in count mode.
    #[cfg_attr(
        not(all(feature = "host-component-plugins", feature = "oci")),
        allow(dead_code)
    )]
    pub(crate) fn intersect(mut self, other: Self) -> Self {
        self.egress_mode = EgressMode::Enforce;
        self.peer = Some(Arc::new(match self.peer.take() {
            Some(peer) => (*peer).clone().intersect(other),
            None => other,
        }));
        self
    }

    /// The candidates the connection may be made to, in the order given.
    ///
    /// Under [`EgressMode::Enforce`] a refused candidate is dropped, and when
    /// none survive the first refusal is returned. Under [`EgressMode::Count`]
    /// every candidate is kept and each refusal is counted.
    pub fn filter(
        &self,
        candidates: impl IntoIterator<Item = SocketAddr>,
    ) -> Result<Vec<SocketAddr>, EgressRefused> {
        let mut permitted = Vec::new();
        let mut refused = None;
        for addr in candidates {
            let Err(reason) = self.judge(addr) else {
                permitted.push(addr);
                continue;
            };
            match self.egress_mode {
                EgressMode::Enforce => {
                    if let Some(meters) = &self.meters {
                        meters.record_deny(reason);
                    }
                    let range = reason
                        .is_range()
                        .then(|| self.range_refusal(addr.ip()))
                        .flatten();
                    if reason == DenyReason::BlockedSpecial
                        && addr.ip().to_canonical().is_loopback()
                    {
                        // The usual cause is a backend addressed as
                        // `localhost` or `127.0.0.1` from before the address
                        // policy applied to HTTP. Say how to reach it now.
                        tracing::warn!(
                            %addr,
                            reason = reason.as_str(),
                            "HTTP egress address policy refused a loopback DNS answer; for an \
                             HTTP-only backend, use `localhost` with an exact HTTP(S) URL in \
                             `allowedHosts` and enable `wash host --allow-host-loopback`; for \
                             shared HTTP and raw socket access, use `host.wasmcloud.internal` \
                             with an `allowedHostLoopbackPorts` grant"
                        );
                    } else if let Some(refusal) = range {
                        log_refusal("http", &addr, &refusal);
                    } else {
                        tracing::warn!(
                            %addr,
                            reason = reason.as_str(),
                            "HTTP egress address policy refused a resolved address"
                        );
                    }
                    refused.get_or_insert(reason);
                }
                EgressMode::Count => {
                    if let Some(meters) = &self.meters {
                        meters.record_would_deny(reason);
                    }
                    tracing::debug!(
                        %addr,
                        reason = reason.as_str(),
                        "HTTP egress address policy would refuse a resolved address; allowing it \
                         because the host is in count mode"
                    );
                    permitted.push(addr);
                }
            }
        }
        match (permitted.is_empty(), refused) {
            (true, Some(reason)) => Err(EgressRefused(reason)),
            _ => Ok(permitted),
        }
    }

    /// One address, before the mode is applied.
    fn judge(&self, addr: SocketAddr) -> Result<(), DenyReason> {
        if let Some(peer) = &self.peer {
            peer.judge(addr)?;
        }
        if let Some(refusal) = self.egress_addrs.refusal(addr.ip()) {
            return Err(refusal.reason);
        }
        self.check_host_owned_port(addr)
    }

    /// The range refusal [`Self::judge`] met for `ip`, from whichever policy in
    /// the intersection refused it first.
    fn range_refusal(&self, ip: IpAddr) -> Option<RangeRefusal> {
        self.peer
            .as_ref()
            .and_then(|peer| peer.range_refusal(ip))
            .or_else(|| self.egress_addrs.refusal(ip))
    }

    /// The fixed loopback target of `host.wasmcloud.internal`. The store's
    /// HTTP hook checks its component's port grant on every request, including
    /// pooled reuse; this check retains the host's gate and port reservations
    /// when the transport opens a connection.
    pub(crate) fn check_host_loopback(&self, addr: SocketAddr) -> Result<(), EgressRefused> {
        if let Some(peer) = &self.peer {
            peer.check_host_loopback(addr)?;
        }
        let decision = if self.host_loopback_enabled {
            self.check_host_owned_port(addr)
        } else {
            Err(DenyReason::HostLoopbackNotPermitted)
        };
        decision.map_err(|reason| {
            if let Some(meters) = &self.meters {
                meters.record_deny(reason);
            }
            EgressRefused(reason)
        })
    }

    fn check_host_owned_port(&self, addr: SocketAddr) -> Result<(), DenyReason> {
        // A loopback or unspecified spelling reaches whatever the host
        // bound on loopback, so it is judged as the loopback address the
        // host's own reservations are keyed on.
        if let Some(table) = &self.host_owned_ports {
            let ip = addr.ip().to_canonical();
            let owned =
                |ip: IpAddr| table.is_published(Protocol::Tcp, SocketAddr::new(ip, addr.port()));
            let local = ip.is_loopback() || ip.is_unspecified();
            if owned(ip)
                || (local
                    && (owned(Ipv4Addr::LOCALHOST.into()) || owned(Ipv6Addr::LOCALHOST.into())))
            {
                return Err(DenyReason::HostOwnedPort);
            }
        }
        Ok(())
    }
}

/// Ranges that are never an ordinary egress destination: the machine itself,
/// its link, and addresses that are not unicast. The phrase names the range
/// for an operator reading a refusal.
fn special_range(addr: IpAddr) -> Option<&'static str> {
    match addr {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            Some(if v4.is_loopback() {
                "a loopback address (127.0.0.0/8)"
            } else if v4.is_unspecified() {
                "the unspecified address"
            } else if v4.is_link_local() {
                "a link-local address (169.254.0.0/16)"
            } else if v4.is_multicast() {
                "a multicast address (224.0.0.0/4)"
            } else if v4.is_broadcast() {
                "the broadcast address"
            } else if (o[0], o[1], o[2]) == (192, 0, 2) {
                "a documentation address (192.0.2.0/24)"
            } else if (o[0], o[1], o[2]) == (198, 51, 100) {
                "a documentation address (198.51.100.0/24)"
            } else if (o[0], o[1], o[2]) == (203, 0, 113) {
                "a documentation address (203.0.113.0/24)"
            } else if o[0] >= 240 {
                "a reserved address (240.0.0.0/4)"
            } else {
                return None;
            })
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            Some(if v6.is_loopback() {
                "a loopback address (::1)"
            } else if v6.is_unspecified() {
                "the unspecified address"
            } else if v6.is_multicast() {
                "a multicast address (ff00::/8)"
            } else if (segments[0] & 0xffc0) == 0xfe80 {
                "a link-local address (fe80::/10)"
            } else if segments[0] == 0x2001 && segments[1] == 0x0db8 {
                "a documentation address (2001:db8::/32)"
            } else {
                return None;
            })
        }
    }
}

/// RFC 1918, carrier-grade NAT, and unique local ranges.
fn private_range(addr: IpAddr) -> Option<&'static str> {
    match addr {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            Some(match (o[0], o[1]) {
                (10, _) => "a private address (10.0.0.0/8)",
                (172, 16..=31) => "a private address (172.16.0.0/12)",
                (192, 168) => "a private address (192.168.0.0/16)",
                (100, 64..=127) => "a carrier-grade NAT address (100.64.0.0/10)",
                _ => return None,
            })
        }
        IpAddr::V6(v6) => {
            ((v6.segments()[0] & 0xfe00) == 0xfc00).then_some("a unique local address (fc00::/7)")
        }
    }
}

/// Cloud infrastructure endpoints. They sit in link-local (most providers),
/// ULA (AWS IPv6), carrier-grade NAT (Alibaba), and public space (Azure's
/// WireServer), so the range checks alone cannot cover them once a range is
/// opened.
fn is_metadata(addr: IpAddr) -> bool {
    METADATA_ADDRS.contains(&addr)
}

const METADATA_ADDRS: [IpAddr; 4] = [
    IpAddr::V4(METADATA_V4),
    IpAddr::V6(METADATA_V6),
    IpAddr::V4(ALIBABA_METADATA_V4),
    IpAddr::V4(AZURE_WIRESERVER_V4),
];

/// The cloud instance-metadata address, called out because it is the single
/// most valuable target a guest can reach by resolving a name it controls.
pub const METADATA_V4: Ipv4Addr = Ipv4Addr::new(169, 254, 169, 254);

/// The IPv6 instance-metadata address used by AWS.
pub const METADATA_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254);

/// Alibaba Cloud's metadata endpoint, within the carrier-grade NAT range.
const ALIBABA_METADATA_V4: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);

/// Azure's WireServer endpoint, outside the private and link-local ranges.
const AZURE_WIRESERVER_V4: Ipv4Addr = Ipv4Addr::new(168, 63, 129, 16);

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("test address should parse")
    }

    #[test]
    fn delegation_enforces_both_policies_even_in_count_mode() -> anyhow::Result<()> {
        let permissive = SocketPolicy {
            egress_mode: EgressMode::Count,
            egress_addrs: EgressAddressPolicy {
                deny_special: false,
                ..Default::default()
            },
            host_loopback_enabled: true,
            ..Default::default()
        };
        let restricted = SocketPolicy {
            egress_mode: EgressMode::Count,
            ..Default::default()
        };
        let permitted = EgressAddressGate::from_socket_policy(&permissive);
        let denied = EgressAddressGate::from_socket_policy(&restricted);
        for gate in [
            permitted.clone().intersect(denied.clone()),
            denied.intersect(permitted),
        ] {
            assert!(gate.filter(["169.254.169.254:80".parse()?]).is_err());
            assert!(
                gate.filter(["[::ffff:169.254.169.254]:80".parse()?])
                    .is_err()
            );
            assert!(gate.check_host_loopback("127.0.0.1:443".parse()?).is_err());
            assert_eq!(gate.filter(["93.184.216.34:443".parse()?])?.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn delegated_gate_intersections_retain_every_host_policy() -> anyhow::Result<()> {
        let permissive = EgressAddressGate::from_socket_policy(&SocketPolicy {
            egress_addrs: EgressAddressPolicy {
                deny_special: false,
                ..Default::default()
            },
            ..Default::default()
        });
        let ordinary = EgressAddressGate::from_socket_policy(&SocketPolicy::default());
        let private = EgressAddressGate::from_socket_policy(&SocketPolicy {
            egress_addrs: EgressAddressPolicy {
                deny_special: false,
                allow_private: false,
                ..Default::default()
            },
            ..Default::default()
        });
        let gate = permissive.intersect(ordinary).intersect(private);
        for address in ["169.254.169.254:80", "10.0.0.1:443"] {
            assert!(gate.filter([address.parse()?]).is_err(), "{address}");
        }
        assert!(gate.filter(["93.184.216.34:443".parse()?]).is_ok());
        Ok(())
    }

    #[test]
    fn the_default_denies_the_machine_and_its_link() {
        let policy = EgressAddressPolicy::default();
        for denied in [
            "127.0.0.1",
            "127.255.255.254",
            "0.0.0.0",
            "169.254.169.254",
            "169.254.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.10",
            "203.0.113.10",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
        ] {
            assert!(!policy.permits(ip(denied)), "{denied} should be denied");
        }
    }

    /// The mapped spellings are where this kind of check is usually bypassed.
    #[test]
    fn mapped_ipv6_spellings_are_judged_as_the_ipv4_address() {
        let policy = EgressAddressPolicy::default();
        for denied in [
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0.0.0.0",
        ] {
            assert!(!policy.permits(ip(denied)), "{denied} should be denied");
        }
        assert!(policy.permits(ip("::ffff:93.184.216.34")));
    }

    #[test]
    fn embedded_ipv4_spellings_obey_the_address_policy() -> anyhow::Result<()> {
        let default = EgressAddressPolicy::default();
        let strict = EgressAddressPolicy {
            allow_private: false,
            ..default.clone()
        };
        let private_only = EgressAddressPolicy {
            deny_special: false,
            ..strict.clone()
        };
        for (address, special, private, metadata) in [
            ("127.0.0.1", true, false, false),
            ("0.0.0.0", true, false, false),
            ("169.254.169.254", true, false, true),
            ("100.100.100.200", false, true, true),
            ("168.63.129.16", false, false, true),
            ("224.0.0.1", true, false, false),
            ("192.0.2.1", true, false, false),
            ("240.0.0.1", true, false, false),
            ("10.0.0.1", false, true, false),
            ("172.16.0.1", false, true, false),
            ("192.168.0.1", false, true, false),
            ("100.64.0.1", false, true, false),
            ("93.184.216.34", false, false, false),
        ] {
            let v4: Ipv4Addr = address.parse()?;
            let [first, second, third, fourth] = v4.octets();
            let high = u16::from_be_bytes([first, second]);
            let low = u16::from_be_bytes([third, fourth]);
            for encoded in [
                v4.to_ipv6_mapped(),
                Ipv6Addr::new(0, 0, 0, 0, 0, 0, high, low),
                Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, high, low),
                Ipv6Addr::new(0x2002, high, low, 1, 2, 3, 4, 5),
            ] {
                assert_eq!(
                    default.permits(encoded.into()),
                    !(special || metadata),
                    "{encoded}"
                );
                assert_eq!(
                    strict.permits(encoded.into()),
                    !(special || private || metadata),
                    "{encoded}"
                );
                assert_eq!(
                    private_only.permits(encoded.into()),
                    !(private || metadata),
                    "{encoded}"
                );
                assert!(
                    EgressAddressPolicy::permissive().permits(encoded.into()),
                    "{encoded}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn private_ranges_are_permitted_by_default_and_deniable() {
        let default = EgressAddressPolicy::default();
        let strict = EgressAddressPolicy {
            allow_private: false,
            ..Default::default()
        };
        for private in [
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "fd00::1",
        ] {
            assert!(default.permits(ip(private)), "{private} should be allowed");
            assert!(!strict.permits(ip(private)), "{private} should be denied");
        }
    }

    #[test]
    fn ordinary_routable_addresses_pass() {
        let policy = EgressAddressPolicy::default();
        for ok in [
            "93.184.216.34",
            "8.8.8.8",
            "100.100.100.199",
            "100.100.100.201",
            "168.63.129.15",
            "168.63.129.17",
            "2001:4860::a00:1",
            "2001:4860::7f00:1",
            "64:ff9b:0:1::a00:1",
            "2606:2800:220:1:248:1893:25c8:1946",
        ] {
            assert!(policy.permits(ip(ok)), "{ok} should be allowed");
        }
    }

    #[test]
    fn the_permissive_policy_allows_what_the_default_denies() {
        let policy = EgressAddressPolicy::permissive();
        assert!(policy.permits(ip("127.0.0.1")));
        assert!(policy.permits(ip("169.254.169.254")));
    }

    #[test]
    fn the_metadata_addresses_are_denied_by_default() {
        let policy = EgressAddressPolicy::default();
        assert!(!policy.permits(IpAddr::V4(METADATA_V4)));
        assert!(!policy.permits(IpAddr::V6(METADATA_V6)));
        for address in [ALIBABA_METADATA_V4, AZURE_WIRESERVER_V4] {
            assert!(!policy.permits(address.into()));
            assert!(EgressAddressPolicy::permissive().permits(address.into()));
        }
    }

    fn sock(s: &str) -> SocketAddr {
        s.parse().expect("test socket address should parse")
    }

    fn gate(
        mode: EgressMode,
        egress_addrs: EgressAddressPolicy,
        host_owned_ports: Option<Arc<PortTable>>,
    ) -> (EgressAddressGate, Arc<PolicyMeters>) {
        let meters = Arc::new(PolicyMeters::default());
        let gate = EgressAddressGate::from_socket_policy(&SocketPolicy {
            egress_mode: mode,
            egress_addrs,
            host_owned_ports,
            meters: Some(Arc::clone(&meters)),
            ..Default::default()
        });
        (gate, meters)
    }

    #[test]
    fn the_gate_keeps_permitted_addresses_and_drops_the_rest() {
        let (gate, meters) = gate(EgressMode::Enforce, EgressAddressPolicy::default(), None);
        // A name resolving to both the metadata service and a real host is
        // dialed only at the real host, in the order the resolver gave.
        let permitted = gate
            .filter([
                sock("169.254.169.254:80"),
                sock("93.184.216.34:80"),
                sock("[::1]:80"),
                sock("[2606:2800:220:1:248:1893:25c8:1946]:80"),
            ])
            .unwrap();
        assert_eq!(
            permitted,
            [
                sock("93.184.216.34:80"),
                sock("[2606:2800:220:1:248:1893:25c8:1946]:80")
            ]
        );
        assert_eq!(meters.denied(DenyReason::BlockedMetadata), 1);
        assert_eq!(meters.denied(DenyReason::BlockedSpecial), 1);
    }

    #[test]
    fn the_gate_refuses_when_nothing_survives() {
        let (gate, _) = gate(EgressMode::Enforce, EgressAddressPolicy::default(), None);
        for (denied, reason) in [
            ("127.0.0.1:80", DenyReason::BlockedSpecial),
            ("[::1]:80", DenyReason::BlockedSpecial),
            ("169.254.169.254:80", DenyReason::BlockedMetadata),
            ("[::ffff:169.254.169.254]:80", DenyReason::BlockedMetadata),
            ("[fd00:ec2::254]:80", DenyReason::BlockedMetadata),
        ] {
            assert_eq!(
                gate.filter([sock(denied)]),
                Err(EgressRefused(reason)),
                "{denied} should be refused"
            );
        }
    }

    /// Count mode is the default rollout posture: nothing is severed, and
    /// every refusal enforcement would make is on the counter.
    #[test]
    fn count_mode_keeps_everything_and_counts_what_it_would_refuse() {
        let (gate, meters) = gate(EgressMode::Count, EgressAddressPolicy::default(), None);
        let candidates = [sock("127.0.0.1:80"), sock("169.254.169.254:80")];
        assert_eq!(gate.filter(candidates).unwrap(), candidates);
        assert_eq!(meters.would_deny(DenyReason::BlockedSpecial), 1);
        assert_eq!(meters.would_deny(DenyReason::BlockedMetadata), 1);
        assert_eq!(meters.denied(DenyReason::BlockedSpecial), 0);
        assert_eq!(meters.denied(DenyReason::BlockedMetadata), 0);
    }

    /// With special ranges permitted, the host's own ports still are not:
    /// whatever loopback spelling reaches them, and an exact address a plugin
    /// bound directly.
    #[test]
    fn host_owned_ports_are_refused_whatever_reaches_them() {
        let table = PortTable::new();
        let _ingress = table
            .reserve(
                Protocol::Tcp,
                sock("127.0.0.1:8000"),
                crate::host::ports::PortOwner::Host("ingress".into()),
            )
            .unwrap();
        let _direct = table
            .reserve(
                Protocol::Tcp,
                sock("10.0.0.5:50051"),
                crate::host::ports::PortOwner::Plugin("grpc".into()),
            )
            .unwrap();
        let (gate, meters) = gate(
            EgressMode::Enforce,
            EgressAddressPolicy::permissive(),
            Some(table),
        );
        for owned in [
            "127.0.0.1:8000",
            "127.0.0.2:8000",
            "[::1]:8000",
            "[::ffff:127.0.0.1]:8000",
            "0.0.0.0:8000",
            "10.0.0.5:50051",
        ] {
            assert_eq!(
                gate.filter([sock(owned)]),
                Err(EgressRefused(DenyReason::HostOwnedPort)),
                "{owned} should be refused"
            );
        }
        assert_eq!(meters.denied(DenyReason::HostOwnedPort), 6);
        for free in ["127.0.0.1:9000", "10.0.0.5:8000", "10.0.0.6:50051"] {
            assert!(gate.filter([sock(free)]).is_ok(), "{free} should pass");
        }
    }

    /// Ingress bound to every interface is reached through the machine's own
    /// interface address, such as a pod IP, which the default range policy
    /// allows as private. A name resolving there is refused like loopback.
    #[test]
    fn a_wildcard_listener_is_refused_at_the_machines_own_address() {
        let table = PortTable::new();
        let _ingress = table
            .reserve(
                Protocol::Tcp,
                sock("0.0.0.0:8000"),
                crate::host::ports::PortOwner::Host("ingress".into()),
            )
            .unwrap();
        let (gate, _) = gate(
            EgressMode::Enforce,
            EgressAddressPolicy::default(),
            Some(table),
        );
        // The source address the kernel picks for a route out; nothing is sent.
        let own = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr()))
            .map(|a| a.ip())
            .ok()
            .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
        let Some(own) = own else {
            eprintln!("no non-loopback interface address; nothing to check");
            return;
        };
        assert_eq!(
            gate.filter([SocketAddr::new(own, 8000)]),
            Err(EgressRefused(DenyReason::HostOwnedPort)),
            "{own}:8000 is this machine's ingress"
        );
        assert!(gate.filter([SocketAddr::new(own, 8001)]).is_ok());
    }
    fn exemptions(entries: &[&str]) -> Arc<[EgressExemption]> {
        entries
            .iter()
            .map(|e| e.parse().expect("test exemption should parse"))
            .collect()
    }

    /// Turning the special ranges off no longer opens metadata with them.
    #[test]
    fn metadata_stays_refused_when_special_ranges_are_off() {
        let open = EgressAddressPolicy {
            deny_special: false,
            ..Default::default()
        };
        for metadata in METADATA_ADDRS {
            assert_eq!(
                open.refusal(metadata).map(|r| r.reason),
                Some(DenyReason::BlockedMetadata),
                "{metadata}"
            );
        }
        for spelling in ["::ffff:169.254.169.254", "64:ff9b::a9fe:a9fe"] {
            assert!(!open.permits(ip(spelling)), "{spelling}");
        }
        // The rest of link-local, and the other special ranges, open.
        for special in ["169.254.1.1", "240.10.0.5", "192.0.2.1", "fe80::1"] {
            assert!(open.permits(ip(special)), "{special}");
        }
    }

    /// Allowing metadata opens only what no denied range still covers.
    #[test]
    fn allowing_metadata_leaves_the_ranges_around_it_in_force() {
        let policy = EgressAddressPolicy {
            allow_metadata: true,
            ..Default::default()
        };
        // Azure's WireServer is public and Alibaba's is CGNAT, which the
        // default permits; AWS IPv6 is ULA, likewise.
        for open in ["168.63.129.16", "100.100.100.200", "fd00:ec2::254"] {
            assert!(policy.permits(ip(open)), "{open}");
        }
        assert_eq!(
            policy.refusal(ip("169.254.169.254")).map(|r| r.reason),
            Some(DenyReason::BlockedSpecial)
        );
        let exempted = EgressAddressPolicy {
            exemptions: exemptions(&["169.254.169.254"]),
            ..policy
        };
        assert!(exempted.permits(ip("169.254.169.254")));
    }

    #[test]
    fn an_exemption_opens_its_range_and_nothing_else() {
        let policy = EgressAddressPolicy {
            allow_private: false,
            exemptions: exemptions(&["240.10.0.0/16", "169.254.20.0/24", "10.1.0.0/16"]),
            ..Default::default()
        };
        for open in [
            "240.10.0.5",
            "240.10.255.255",
            "169.254.20.7",
            "10.1.2.3",
            "::ffff:240.10.0.5",
            "64:ff9b::f00a:5",
        ] {
            assert!(policy.permits(ip(open)), "{open}");
        }
        for (closed, reason) in [
            ("240.11.0.5", DenyReason::BlockedSpecial),
            ("169.254.21.7", DenyReason::BlockedSpecial),
            ("10.2.0.1", DenyReason::BlockedPrivate),
            ("127.0.0.1", DenyReason::BlockedSpecial),
        ] {
            assert_eq!(
                policy.refusal(ip(closed)).map(|r| r.reason),
                Some(reason),
                "{closed}"
            );
        }
    }

    /// An exemption that covers a metadata endpoint parses, but never opens it.
    #[test]
    fn no_exemption_opens_metadata() {
        let wide = exemptions(&[
            "169.254.0.0/16",
            "168.63.0.0/16",
            "100.64.0.0/10",
            "fd00::/8",
        ]);
        assert!(wide.iter().all(EgressExemption::contains_metadata));
        let policy = EgressAddressPolicy {
            exemptions: wide,
            ..Default::default()
        };
        for metadata in METADATA_ADDRS {
            assert_eq!(
                policy.refusal(metadata).map(|r| r.reason),
                Some(DenyReason::BlockedMetadata),
                "{metadata}"
            );
        }
        assert!(policy.permits(ip("169.254.1.1")));
    }

    /// A policy assembled by hand cannot exempt loopback either.
    #[test]
    fn loopback_is_never_exempt_whatever_built_the_policy() {
        let policy = EgressAddressPolicy {
            exemptions: Arc::from([EgressExemption {
                network: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)),
                prefix: 8,
            }]),
            ..Default::default()
        };
        assert!(!policy.permits(ip("127.0.0.1")));
        assert!(!policy.permits(ip("::ffff:127.0.0.1")));
    }

    #[test]
    fn exemptions_parse_cidrs_and_single_addresses() {
        for (text, shown) in [
            ("240.10.0.0/16", "240.10.0.0/16"),
            (" 10.1.2.3 ", "10.1.2.3/32"),
            ("fd12:3456::/32", "fd12:3456::/32"),
            ("2001:db8::1", "2001:db8::1/128"),
        ] {
            let exemption: EgressExemption = text.parse().expect(text);
            assert_eq!(exemption.to_string(), shown);
        }
    }

    #[test]
    fn exemptions_refuse_what_no_operator_should_open() {
        for (text, says) in [
            ("0.0.0.0/0", "every address"),
            ("::/0", "every address"),
            ("127.0.0.0/8", "loopback"),
            ("127.0.0.1", "loopback"),
            ("64.0.0.0/2", "loopback"),
            ("0.0.0.0/8", "unspecified"),
            ("::1", "loopback"),
            ("::/96", "loopback"),
            ("::ffff:10.0.0.0/104", "IPv4-mapped"),
            ("240.10.0.1/16", "did you mean 240.10.0.0/16"),
            ("10.0.0.0/33", "prefix length"),
            ("10.0.0.0/x", "prefix length"),
            ("db.internal", "not an IP address"),
        ] {
            let error = text.parse::<EgressExemption>().expect_err(text).to_string();
            assert!(error.contains(says), "{text}: {error}");
        }
    }

    #[test]
    fn a_refusal_names_the_range_and_the_fix() {
        let policy = EgressAddressPolicy::default();
        let reserved = policy.refusal(ip("240.10.0.5")).unwrap().to_string();
        assert!(reserved.contains("240.10.0.5 is a reserved address (240.0.0.0/4)"));
        assert!(reserved.contains("--allow-egress-cidr"), "{reserved}");
        let metadata = policy.refusal(ip("169.254.169.254")).unwrap().to_string();
        assert!(metadata.contains("cloud metadata endpoint"), "{metadata}");
        assert!(metadata.contains("--allow-metadata-egress"), "{metadata}");
        // An embedded address is named as the IPv4 address the operator would
        // exempt.
        let embedded = policy.refusal(ip("64:ff9b::f00a:5")).unwrap();
        assert_eq!(embedded.addr, ip("240.10.0.5"));
    }

    #[test]
    fn the_same_refusal_is_logged_once_a_minute() {
        // An address no other test refuses, since the log is process-wide.
        let refusal = EgressAddressPolicy::default()
            .refusal(ip("198.51.100.77"))
            .unwrap();
        let now = Instant::now();
        assert!(refusal_log_due(&refusal, now));
        assert!(!refusal_log_due(&refusal, now + Duration::from_secs(1)));
        assert!(refusal_log_due(
            &refusal,
            now + REFUSAL_LOG_INTERVAL + Duration::from_secs(1)
        ));
    }

    #[test]
    fn the_gate_reports_which_range_refused() {
        let (gate, meters) = gate(
            EgressMode::Enforce,
            EgressAddressPolicy {
                allow_private: false,
                exemptions: exemptions(&["240.10.0.0/16"]),
                ..Default::default()
            },
            None,
        );
        assert!(gate.filter([sock("240.10.0.5:5432")]).is_ok());
        assert_eq!(
            gate.filter([sock("240.11.0.5:5432")]),
            Err(EgressRefused(DenyReason::BlockedSpecial))
        );
        assert_eq!(
            gate.filter([sock("10.0.0.5:5432")]),
            Err(EgressRefused(DenyReason::BlockedPrivate))
        );
        assert_eq!(meters.denied(DenyReason::BlockedSpecial), 1);
        assert_eq!(meters.denied(DenyReason::BlockedPrivate), 1);
    }
}
