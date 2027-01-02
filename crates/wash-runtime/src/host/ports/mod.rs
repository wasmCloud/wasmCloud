//! Real ports the host binds on a guest's behalf.
//!
//! A guest never holds a listening socket on a real interface. It binds a port
//! inside its virtual loopback — the same bind it does today — and the host
//! binds the real port and splices each accepted connection into that virtual
//! endpoint. The host therefore owns the port table, which is what makes a
//! collision a startup failure rather than a race between two guests, and what
//! makes revoking exposure a matter of dropping a [`PublishedPort`].
//!
//! The publisher does not know or care whether the endpoint on the other side
//! belongs to a host component plugin or to a workload's service: it takes a
//! virtual network and an address in it. [`PortOwner`] exists only to label
//! logs, metrics, and the conflict error.
//!
//! [`SocketPolicy`](crate::sockets::policy::SocketPolicy) reads the table to
//! refuse a guest that dials a port the host itself published (its own
//! ingress, or another tenant's service) through the host-loopback sentinel.
//!
//! Two properties are load-bearing and easy to lose:
//!
//! - **The guest sees the real peer.** The splice builds its connection with
//!   `loopback::TcpConn::pair`, whose accepted half carries the address the
//!   external client actually connected from. A plugin doing IP allowlisting or
//!   request logging gets the truth, not a synthetic loopback address.
//! - **Backpressure is preserved.** The virtual transport moves
//!   `(Bytes, OwnedSemaphorePermit)` over *unbounded* channels; the permit is
//!   the only thing bounding them. A splice that ignored it would let an
//!   external peer buffer without limit into host memory on behalf of a guest
//!   that is not reading. See `serve::splice`.

use core::net::{IpAddr, SocketAddr};
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};

use crate::host::declared_port::Protocol;
use crate::sockets::loopback;

/// Whether `ip` is an address of this machine: loopback, unspecified, or one
/// assigned to a local interface. The last is asked of the kernel, which lets
/// a socket bind only to an address the machine holds.
fn is_own_address(ip: core::net::IpAddr) -> bool {
    let ip = ip.to_canonical();
    ip.is_loopback()
        || ip.is_unspecified()
        || std::net::UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok()
}

/// Whether a listener on `a` and one on `b`, for the same port, would compete
/// for the same connections.
///
/// `0.0.0.0` overlaps every IPv4 address and `::` every IPv6 address. `::`
/// also overlaps every IPv4 address where an IPv6 wildcard listener is
/// dual-stack by default: the publisher does not set `IPV6_V6ONLY`, so the OS
/// default decides, and Windows and OpenBSD default to IPv6 only. IPv4-mapped
/// IPv6 addresses are compared as the IPv4 address they carry.
fn addresses_overlap(a: IpAddr, b: IpAddr) -> bool {
    const V6_WILDCARD_IS_DUAL_STACK: bool = !cfg!(any(windows, target_os = "openbsd"));
    let (a, b) = (a.to_canonical(), b.to_canonical());
    let covers = |wide: IpAddr, other: IpAddr| match wide {
        IpAddr::V4(v4) => v4.is_unspecified() && other.is_ipv4(),
        IpAddr::V6(v6) => v6.is_unspecified() && (other.is_ipv6() || V6_WILDCARD_IS_DUAL_STACK),
    };
    a == b || covers(a, b) || covers(b, a)
}

/// Who holds a port reservation. Labels only — the publisher's behavior does
/// not branch on it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PortOwner {
    Host(Arc<str>),
    Workload(Arc<str>),
    Plugin(Arc<str>),
}

impl core::fmt::Display for PortOwner {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Host(name) => write!(f, "host {name}"),
            Self::Workload(id) => write!(f, "workload '{id}'"),
            Self::Plugin(id) => write!(f, "host plugin '{id}'"),
        }
    }
}

/// A virtual network that survives its owner being restarted.
///
/// A supervised guest gets a *fresh* [`loopback::Network`] per incarnation, so
/// the new incarnation starts with none of the old one's virtual endpoints.
///
/// The network is replaced on each restart and reached through this handle.
/// A [`PublishedPort`] holds the handle rather than the network, which is what
/// lets the real listener stay bound across a restart: connections arriving
/// while the new incarnation is coming up simply wait out the readiness window
/// against the new network.
#[derive(Clone, Default)]
pub struct NetworkHandle(Arc<arc_swap::ArcSwapOption<Mutex<loopback::Network>>>);

impl NetworkHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Point at a network someone else owns, for an owner whose network is not
    /// replaced per incarnation.
    ///
    /// A workload's virtual network is shared by its service *and* its
    /// components — that sharing is what lets a component dial its service — so
    /// it cannot be swapped out when the service restarts the way a plugin's
    /// private one can.
    pub fn pinned(network: Arc<Mutex<loopback::Network>>) -> Self {
        Self(Arc::new(arc_swap::ArcSwapOption::from(Some(network))))
    }

    /// Install a fresh network for a new incarnation and return it, for the
    /// store being built to use directly.
    pub fn replace(&self) -> Arc<Mutex<loopback::Network>> {
        let network = Arc::new(Mutex::new(loopback::Network::default()));
        self.0.store(Some(Arc::clone(&network)));
        network
    }

    /// The network of the current incarnation, if one is running.
    pub fn current(&self) -> Option<Arc<Mutex<loopback::Network>>> {
        self.0.load_full()
    }

    /// Drop the current network, e.g. because the owner stopped for good.
    pub fn clear(&self) {
        self.0.store(None);
    }
}

impl core::fmt::Debug for NetworkHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NetworkHandle")
            .field("live", &self.current().is_some())
            .finish()
    }
}

type PortKey = (Protocol, SocketAddr);

/// The host's single record of which real ports are spoken for.
///
/// Every exposure route reserves here — host-published splices, plugin direct
/// binds, and (once it lands) workload published ports — so one lookup answers
/// "is this port taken, and by whom". A reservation is released when its
/// [`PortReservation`] is dropped.
#[derive(Debug, Default)]
pub struct PortTable {
    reserved: Mutex<BTreeMap<PortKey, PortOwner>>,
}

impl PortTable {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Claim `addr` for `owner`.
    ///
    /// A reservation on an unspecified address overlaps every reservation of
    /// the same port that it would receive traffic for, so `0.0.0.0:p` and
    /// `127.0.0.1:p` conflict even though they are different keys. Letting
    /// both through would hand the port's traffic to whichever listener the
    /// OS prefers: on platforms where `SO_REUSEADDR` permits the second bind,
    /// the more specific address silently takes its share from the wildcard.
    ///
    /// Overlap with a reservation the same owner holds is allowed: the traffic
    /// reaches that owner whichever listener takes it. HTTP ingress relies on
    /// this to reserve each address it may be reached on.
    ///
    /// # Errors
    ///
    /// Fails if `addr` is already reserved, or another owner holds an
    /// overlapping reservation, naming the current holder so the operator can
    /// find the other declaration.
    pub fn reserve(
        self: &Arc<Self>,
        protocol: Protocol,
        addr: SocketAddr,
        owner: PortOwner,
    ) -> Result<PortReservation> {
        let key = (protocol, addr);
        let mut reserved = self
            .reserved
            .lock()
            .map_err(|e| anyhow::anyhow!("port table lock poisoned: {e}"))?;
        if let Some(holder) = reserved.get(&key) {
            bail!("{protocol} port {addr} is already published by {holder}");
        }
        if let Some(((_, held), holder)) =
            reserved.iter().find(|((held_protocol, held), holder)| {
                *held_protocol == protocol
                    && held.port() == addr.port()
                    && **holder != owner
                    && addresses_overlap(held.ip(), addr.ip())
            })
        {
            bail!("{protocol} port {addr} overlaps {held}, which is already published by {holder}");
        }
        reserved.insert(key, owner);
        Ok(PortReservation {
            key,
            table: Arc::clone(self),
        })
    }

    /// Whether `addr` is a port this host published. Once the host-loopback
    /// door of the wider design exists, this is what stops a co-tenant reaching
    /// a published service by dialing the machine's own address.
    ///
    /// A reservation on an unspecified address (`0.0.0.0`, `::`) is a listener
    /// on every interface, so it also covers the port on each of this
    /// machine's own addresses, such as a pod IP, and not only on loopback.
    pub fn is_published(&self, protocol: Protocol, addr: SocketAddr) -> bool {
        let Ok(reserved) = self.reserved.lock() else {
            return false;
        };
        if reserved.contains_key(&(protocol, addr)) {
            return true;
        }
        let on_every_interface = [
            core::net::IpAddr::from(core::net::Ipv4Addr::UNSPECIFIED),
            core::net::IpAddr::from(core::net::Ipv6Addr::UNSPECIFIED),
        ]
        .into_iter()
        .any(|any| reserved.contains_key(&(protocol, SocketAddr::new(any, addr.port()))));
        drop(reserved);
        on_every_interface && is_own_address(addr.ip())
    }

    /// The TCP port numbers held by anything other than a workload: host
    /// component plugins and the host's own listeners. A scheduler places
    /// workloads, so it tracks their ports itself; these are the ones it
    /// cannot see. Sorted and deduplicated.
    pub fn tcp_ports_held_outside_workloads(&self) -> Vec<u16> {
        let Ok(reserved) = self.reserved.lock() else {
            return Vec::new();
        };
        let mut ports: Vec<u16> = reserved
            .iter()
            .filter(|((protocol, _), owner)| {
                *protocol == Protocol::Tcp && !matches!(owner, PortOwner::Workload(_))
            })
            .map(|((_, addr), _)| addr.port())
            .collect();
        drop(reserved);
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    fn release(&self, key: &PortKey) {
        if let Ok(mut reserved) = self.reserved.lock() {
            reserved.remove(key);
        }
    }
}

/// A live claim on a real port. Releases on drop.
#[derive(Debug)]
pub struct PortReservation {
    key: PortKey,
    table: Arc<PortTable>,
}

impl PortReservation {
    pub fn addr(&self) -> SocketAddr {
        self.key.1
    }
}

impl Drop for PortReservation {
    fn drop(&mut self) {
        self.table.release(&self.key);
    }
}

/// Host-wide publishing settings.
#[derive(Debug, Clone)]
pub struct PublishConfig {
    /// Whether publishing is permitted. A publish request fails when disabled.
    pub enabled: bool,
    /// Address real listeners bind. Deliberately not the unspecified address:
    /// an operator opting into publishing still says which interface.
    pub bind_address: IpAddr,
    /// Range a `publish` port must fall in, when set.
    pub port_range: Option<(u16, u16)>,
    /// How many connections one published port serves at once.
    ///
    /// A per-port ceiling, distinct from the owner's `inbound` quota surface:
    /// this stops one exposed port monopolising the owner's inbound
    /// allowance, while the quota stops the owner as a whole monopolising the
    /// host.
    pub max_connections_per_port: usize,
    /// How long a spliced connection may go without moving a byte in either
    /// direction before the host closes it.
    ///
    /// Without it, a peer that connects and goes quiet holds a per-port slot
    /// and an `inbound` quota slot forever, so a handful of idle connections
    /// can exhaust a port without sending anything.
    ///
    /// Data the guest has not yet read counts as activity, so a slow guest is
    /// not mistaken for an idle peer. A guest that takes longer than this to
    /// start its reply is cut off, so set it above the longest such pause the
    /// owner's protocol allows. Zero disables the timeout.
    pub idle_timeout: Duration,
    /// How long an accepted connection waits for the guest's virtual listener
    /// to appear and have room in its accept queue. Covers both cold start
    /// and the gap while a supervised guest restarts.
    pub readiness_timeout: Duration,
}

impl Default for PublishConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_address: IpAddr::V4(core::net::Ipv4Addr::LOCALHOST),
            port_range: None,
            max_connections_per_port: 256,
            idle_timeout: Duration::from_secs(300),
            readiness_timeout: Duration::from_secs(5),
        }
    }
}

impl PublishConfig {
    fn check_in_range(&self, port: u16) -> Result<()> {
        if let Some((lo, hi)) = self.port_range
            && !(lo..=hi).contains(&port)
        {
            bail!(
                "published port {port} is outside the host's publish port range {lo}-{hi} \
                 (wash --publish-port-range, chart networking.publishPortRange)"
            );
        }
        Ok(())
    }
}

mod publish;
mod serve;

pub use publish::{PublishRequest, PublishedPort, close_all, publish};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use core::net::{IpAddr, Ipv4Addr};

    /// One of this machine's own non-loopback addresses, if it has one: the
    /// source address the kernel would pick for a route out. No packet is sent.
    pub(crate) fn own_interface_address() -> Option<IpAddr> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:9").ok()?;
        let ip = socket.local_addr().ok()?.ip();
        (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
    }

    /// Passes on something a test needs from the machine's network. Panics
    /// without it where `WASH_TEST_REQUIRE_NETWORK` is `true`: the CI jobs
    /// that prepare their runner's network set it, since a test that skips
    /// itself there would go unnoticed. Any other machine, another project's
    /// CI included, may simply not have it.
    pub(crate) fn expect_network<T>(found: Option<T>, what: &str) -> Option<T> {
        if found.is_none() {
            assert!(
                std::env::var("WASH_TEST_REQUIRE_NETWORK").as_deref() != Ok("true"),
                "WASH_TEST_REQUIRE_NETWORK is set and this machine has no {what}"
            );
            eprintln!("this machine has no {what}; skipping what needs one");
        }
        found
    }

    /// A listener on every interface is reached through any of the machine's
    /// addresses, not only loopback, and never through another machine's.
    #[test]
    fn a_wildcard_reservation_covers_every_own_address() {
        let table = PortTable::new();
        let _held = table
            .reserve(
                Protocol::Tcp,
                SocketAddr::from(([0, 0, 0, 0], 9191)),
                PortOwner::Host("test".into()),
            )
            .unwrap();
        let at = |ip: IpAddr, port| table.is_published(Protocol::Tcp, SocketAddr::new(ip, port));
        assert!(at(Ipv4Addr::LOCALHOST.into(), 9191));
        assert!(at("::ffff:127.0.0.1".parse().unwrap(), 9191));
        assert!(!at(Ipv4Addr::LOCALHOST.into(), 9192));
        // TEST-NET-1 is never assigned to a machine.
        assert!(!at("192.0.2.10".parse().unwrap(), 9191));
        assert!(!table.is_published(Protocol::Udp, SocketAddr::from(([127, 0, 0, 1], 9191))));
        if let Some(own) = own_interface_address() {
            assert!(at(own, 9191), "{own} is this machine's own address");
        }
    }

    /// A reservation on one address covers that address only.
    #[test]
    fn an_exact_reservation_covers_only_its_address() {
        let table = PortTable::new();
        let _held = table
            .reserve(
                Protocol::Tcp,
                SocketAddr::from(([127, 0, 0, 1], 9191)),
                PortOwner::Host("test".into()),
            )
            .unwrap();
        assert!(table.is_published(Protocol::Tcp, SocketAddr::from(([127, 0, 0, 1], 9191))));
        if let Some(own) = own_interface_address() {
            assert!(!table.is_published(Protocol::Tcp, SocketAddr::new(own, 9191)));
        }
    }

    pub(super) fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    pub(super) fn test_config() -> PublishConfig {
        PublishConfig {
            enabled: true,
            bind_address: IpAddr::V4(core::net::Ipv4Addr::LOCALHOST),
            readiness_timeout: Duration::from_millis(300),
            ..Default::default()
        }
    }

    #[test]
    fn a_reservation_conflict_names_the_holder() {
        let table = PortTable::new();
        let _first = table
            .reserve(
                Protocol::Tcp,
                addr("127.0.0.1:31000"),
                PortOwner::Plugin("gateway".into()),
            )
            .unwrap();

        let err = table
            .reserve(
                Protocol::Tcp,
                addr("127.0.0.1:31000"),
                PortOwner::Workload("w-1".into()),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("host plugin 'gateway'"), "got: {err}");
    }

    /// A wildcard reservation and a specific one for the same port would split
    /// the port's traffic between two owners, so the second is refused in
    /// either order.
    #[test]
    fn a_wildcard_and_a_specific_reservation_of_one_port_conflict() {
        let owner = || PortOwner::Plugin("gateway".into());
        let mut pairs = vec![
            ("0.0.0.0:31000", "127.0.0.1:31000"),
            ("[::]:31000", "[::1]:31000"),
            ("0.0.0.0:31000", "[::ffff:127.0.0.1]:31000"),
        ];
        if !cfg!(any(windows, target_os = "openbsd")) {
            pairs.extend([
                ("[::]:31000", "127.0.0.1:31000"),
                ("[::]:31000", "0.0.0.0:31000"),
            ]);
        }
        for (a, b) in pairs {
            for (first, second) in [(a, b), (b, a)] {
                let table = PortTable::new();
                let _held = table.reserve(Protocol::Tcp, addr(first), owner()).unwrap();
                let err = table
                    .reserve(
                        Protocol::Tcp,
                        addr(second),
                        PortOwner::Workload("w-1".into()),
                    )
                    .expect_err(&format!("{second} should conflict with {first}"))
                    .to_string();
                assert!(err.contains("host plugin 'gateway'"), "got: {err}");
            }
        }
    }

    /// Only ports a scheduler cannot already see are reported: a workload's
    /// are left out, and each port appears once.
    #[test]
    fn ports_held_outside_workloads_leave_workloads_out() {
        let table = PortTable::new();
        let _plugin = table
            .reserve(
                Protocol::Tcp,
                addr("127.0.0.1:31001"),
                PortOwner::Plugin("gateway".into()),
            )
            .unwrap();
        let _ingress_v4 = table
            .reserve(
                Protocol::Tcp,
                addr("0.0.0.0:8000"),
                PortOwner::Host("HTTP ingress".into()),
            )
            .unwrap();
        let _ingress_v6 = table
            .reserve(
                Protocol::Tcp,
                addr("[::]:8000"),
                PortOwner::Host("HTTP ingress".into()),
            )
            .unwrap();
        let _workload = table
            .reserve(
                Protocol::Tcp,
                addr("127.0.0.1:31002"),
                PortOwner::Workload("w-1".into()),
            )
            .unwrap();
        let _udp = table
            .reserve(
                Protocol::Udp,
                addr("127.0.0.1:31003"),
                PortOwner::Plugin("dns".into()),
            )
            .unwrap();
        assert_eq!(table.tcp_ports_held_outside_workloads(), vec![8000, 31001]);
    }

    /// Overlap is about addresses that would share traffic, not about ports
    /// alone. The owners differ, because one owner may always overlap itself.
    #[test]
    fn reservations_that_cannot_share_traffic_do_not_conflict() {
        let cases = [
            (Protocol::Tcp, "127.0.0.1:31000", "127.0.0.2:31000"),
            (Protocol::Tcp, "0.0.0.0:31000", "[::1]:31000"),
            (Protocol::Tcp, "0.0.0.0:31000", "0.0.0.0:31001"),
            (Protocol::Udp, "0.0.0.0:31000", "127.0.0.1:31000"),
        ];
        for (second_protocol, first, second) in cases {
            let table = PortTable::new();
            let _held = table
                .reserve(
                    Protocol::Tcp,
                    addr(first),
                    PortOwner::Plugin("gateway".into()),
                )
                .unwrap();
            table
                .reserve(
                    second_protocol,
                    addr(second),
                    PortOwner::Workload("w-1".into()),
                )
                .unwrap_or_else(|e| {
                    panic!("{second_protocol} {second} should not conflict with TCP {first}: {e}")
                });
        }
    }

    /// One owner may hold overlapping reservations, as HTTP ingress does for
    /// each address it can be reached on, but not the same one twice.
    #[test]
    fn one_owner_may_hold_overlapping_reservations() {
        let table = PortTable::new();
        let owner = PortOwner::Host("HTTP ingress".into());
        let _held: Vec<_> = [
            "127.0.0.1:31000",
            "[::1]:31000",
            "0.0.0.0:31000",
            "[::]:31000",
        ]
        .into_iter()
        .map(|a| {
            table
                .reserve(Protocol::Tcp, addr(a), owner.clone())
                .unwrap()
        })
        .collect();

        let err = table
            .reserve(Protocol::Tcp, addr("0.0.0.0:31000"), owner)
            .unwrap_err()
            .to_string();
        assert!(err.contains("already published"), "got: {err}");
        let err = table
            .reserve(
                Protocol::Tcp,
                addr("127.0.0.2:31000"),
                PortOwner::Workload("w-1".into()),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP ingress"), "got: {err}");
    }

    #[test]
    fn releasing_a_reservation_frees_the_port() {
        let table = PortTable::new();
        let owner = PortOwner::Plugin("gateway".into());
        let reservation = table
            .reserve(Protocol::Tcp, addr("127.0.0.1:31000"), owner.clone())
            .unwrap();
        assert!(table.is_published(Protocol::Tcp, addr("127.0.0.1:31000")));

        drop(reservation);
        assert!(!table.is_published(Protocol::Tcp, addr("127.0.0.1:31000")));
        // And the port can be claimed again.
        table
            .reserve(Protocol::Tcp, addr("127.0.0.1:31000"), owner)
            .unwrap();
    }

    #[test]
    fn tcp_and_udp_reservations_do_not_collide() {
        let table = PortTable::new();
        let owner = PortOwner::Plugin("gateway".into());
        let _tcp = table
            .reserve(Protocol::Tcp, addr("127.0.0.1:31000"), owner.clone())
            .unwrap();
        table
            .reserve(Protocol::Udp, addr("127.0.0.1:31000"), owner)
            .unwrap();
    }

    pub(super) fn quota(inbound: usize) -> crate::host::quota::GuestConnectionQuota {
        crate::host::quota::GuestConnectionQuota::new(
            crate::host::quota::QuotaLimits {
                outbound_http: 8,
                outbound_sockets: 8,
                inbound_sockets: inbound,
            },
            None,
        )
    }

    pub(super) async fn wait_for_available_slots(
        quota: &crate::host::quota::GuestConnectionQuota,
        expected: usize,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while quota.inbound_sockets_available() != expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("inbound quota did not reach the expected value");
    }
}
