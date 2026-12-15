//! Which addresses a guest may bind and connect, and on which plane.
//!
//! One [`SocketPolicy`] per guest, installed as the `socket_addr_check` closure
//! on its [`WasiSocketsCtx`](super::WasiSocketsCtx). Socket creation and every
//! address use go through [`SocketPolicy::decide_for_store`].
//!
//! The order of evaluation for an outbound address, and why:
//!
//! 1. **The host sentinel**, first, because it is the one address whose meaning
//!    is not its value. It resolves to real loopback on [`Plane::Host`], gated
//!    by the guest's own `allowedHostLoopbackPorts` and the host's flag.
//! 2. **Virtual loopback**, which reaches only the guest's own in-process
//!    network and so needs no egress policy at all.
//! 3. **Everything else** is real egress: layer 1 the declared `allowedHosts`,
//!    layer 2 the address-range policy. Layer 1 is what closes the hole — a
//!    range policy alone still permits dialing the Kubernetes API on an
//!    ordinary routable address. An entry satisfies layer 1 by naming the
//!    address (a literal, or `*`) or by naming a host the store resolved into
//!    it — see [`super::resolved_names`].
//!
//! Binds never reach the egress layers: a bind is not a destination.

use core::net::SocketAddr;
use std::sync::Arc;

use super::resolved_names::ResolvedNames;
use super::{AddrDecision, Allowed, DenyReason, Plane, SocketAddrUse, internal_names};
use crate::host::allowed_hosts::{AllowedHost, check_allowed_addr};
use crate::host::allowed_loopback::{AllowedLoopbackPort, check_allowed_loopback};
use crate::host::declared_port::Protocol;
use crate::host::egress_policy::EgressAddressPolicy;
use crate::host::ports::PortTable;

/// A real address a host component plugin is permitted to bind directly,
/// declared by the operator that installed the plugin.
///
/// The address is always concrete: an unspecified address is rejected when the
/// declaration is parsed, so this never grants "every interface". Built from a
/// plugin's declared `ports` entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectBind {
    pub addr: SocketAddr,
    pub udp: bool,
}

impl DirectBind {
    pub fn permits(&self, reason: SocketAddrUse, addr: SocketAddr) -> bool {
        let matches_protocol = match reason {
            SocketAddrUse::TcpBind | SocketAddrUse::TcpListen => !self.udp,
            SocketAddrUse::UdpBind => self.udp,
            _ => return false,
        };
        matches_protocol && self.addr == addr
    }
}

/// What kind of guest a policy belongs to, which is what decides its bind rules.
#[derive(Debug, Clone, Default)]
pub enum GuestKind {
    /// A workload component. Never listens.
    #[default]
    Component,
    /// A workload's long-lived service. Listens, inside the workload's virtual
    /// network only.
    Service,
    /// A host component plugin. Listens inside its own private virtual network,
    /// plus any concrete address the operator declared for it.
    Plugin { direct_binds: Arc<[DirectBind]> },
}

/// How strictly the egress gate is applied.
///
/// The gate refuses socket egress from any guest without a declared
/// `allowedHosts` entry covering it. [`EgressMode::Count`] exists so an
/// operator can see what enforcement refuses without severing that traffic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EgressMode {
    /// Evaluate the policy, log and count what it would refuse, allow it
    /// anyway.
    Count,
    /// Refuse what the policy refuses. The default.
    #[default]
    Enforce,
}

/// The complete socket policy for one guest.
///
/// Built by the host and reinstalled on every incarnation; there is no
/// guest-facing setter, so a guest cannot widen its own reach.
#[derive(Clone, Debug)]
pub struct SocketPolicy {
    pub kind: GuestKind,
    /// Declared egress allowlist, shared with `wasi:http`. Empty denies every
    /// connect under [`EgressMode::Enforce`].
    pub allowed_hosts: Arc<[AllowedHost]>,
    /// Ports on the machine's own loopback this guest may reach through
    /// `host.wasmcloud.internal`. Empty denies every one.
    pub host_loopback: Arc<[AllowedLoopbackPort]>,
    /// Whether the host permits host-loopback access at all. A workload-level
    /// grant is inert without it.
    pub host_loopback_enabled: bool,
    /// Range policy applied to every address layer 1 permitted.
    pub egress_addrs: EgressAddressPolicy,
    /// Ports this host owns. A guest reaching one through the sentinel would be
    /// reaching the host's own ingress or control plane, or another tenant's
    /// published service.
    pub host_owned_ports: Option<Arc<PortTable>>,
    pub egress_mode: EgressMode,
    /// This guest's connection allowance. Bounds its raw sockets here; the
    /// same quota bounds its pooled HTTP and its inbound published ports.
    ///
    /// Minted per guest from the host's registry — see
    /// [`SocketPolicy::for_guest`].
    pub quota: Option<crate::host::quota::GuestConnectionQuota>,
    /// Where [`SocketPolicy::for_guest`] mints a quota from.
    pub quotas: Option<Arc<crate::host::quota::QuotaRegistry>>,
    /// Counters for what the policy decided.
    pub meters: Option<Arc<crate::host::quota::PolicyMeters>>,
    /// Bounds on each store's lookup history, which is what lets an
    /// `allowed_hosts` entry naming a host permit a socket. Configuration only:
    /// the history itself belongs to the store.
    pub resolved_names: super::resolved_names::ResolvedNameLimits,
    /// Refuse the guest's own virtual network too: a connect or datagram to a
    /// loopback or unspecified address, which would reach a sibling.
    pub no_virtual_connect: bool,
}

impl Default for SocketPolicy {
    /// The same policy the `wash` CLI builds when an operator passes no socket
    /// flags: range filtering on, egress gate enforcing, host loopback closed.
    /// An embedder that installs no policy of its own gets what an operator
    /// running the host would get, rather than a permissive one nobody chose.
    ///
    /// No port table: the table is the host's single record of which real ports
    /// are spoken for, so it has to come from the host that owns it. Minting
    /// one here would hand each defaulted policy a private table that nothing
    /// reserves into, and an always-empty table answers "nobody owns that
    /// port" — a denial silently absent rather than absent by `None`.
    fn default() -> Self {
        Self {
            kind: GuestKind::Component,
            allowed_hosts: Arc::from([]),
            host_loopback: Arc::from([]),
            host_loopback_enabled: false,
            egress_addrs: EgressAddressPolicy::default(),
            host_owned_ports: None,
            egress_mode: EgressMode::default(),
            quota: None,
            // The process-wide default, so every policy that takes it shares
            // one ceiling; a host that configures quotas passes its own.
            quotas: Some(crate::host::quota::default_registry()),
            meters: None,
            resolved_names: super::resolved_names::ResolvedNameLimits::default(),
            no_virtual_connect: false,
        }
    }
}

/// Where an outbound address goes, and for how long that answer holds.
struct Route {
    addr: SocketAddr,
    plane: Plane,
    valid_until: Option<std::time::Instant>,
}

impl Route {
    /// A route that does not lapse: everything but a grant by resolved name.
    fn standing(addr: SocketAddr, plane: Plane) -> Self {
        Self {
            addr,
            plane,
            valid_until: None,
        }
    }
}

impl SocketPolicy {
    pub fn for_kind(kind: GuestKind) -> Self {
        Self {
            kind,
            ..Default::default()
        }
    }

    /// This host-level policy, specialised for one guest.
    ///
    /// Claims the guest's own allowance from the registry, so a per-guest
    /// ceiling really is per guest. Without this every guest on the host would
    /// share whatever single quota the template happened to carry, making the
    /// number a host-wide cap wearing a per-guest name.
    #[must_use]
    pub fn for_guest(
        &self,
        kind: GuestKind,
        guest_id: &str,
        allowed_hosts: Arc<[AllowedHost]>,
        host_loopback: Arc<[AllowedLoopbackPort]>,
    ) -> Self {
        Self {
            kind,
            allowed_hosts,
            host_loopback,
            quota: self.quota_for(guest_id),
            ..self.clone()
        }
    }

    /// One guest's allowance, without building a whole policy around it.
    ///
    /// The registry hands back the *same* allowance for the same id, so a port
    /// published on a guest's behalf draws on the ceiling that guest's own
    /// sockets and HTTP draw on. `None` when the host configured no registry.
    #[must_use]
    pub fn quota_for(&self, guest_id: &str) -> Option<crate::host::quota::GuestConnectionQuota> {
        self.quotas.as_ref().map(|r| r.for_guest(guest_id))
    }

    /// [`Self::decide_for_store`] for a guest that has resolved nothing, so
    /// only literal and `*` entries permit real egress.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn decide(&self, reason: SocketAddrUse, addr: SocketAddr) -> AddrDecision {
        self.decide_inner(reason, addr, None)
    }

    /// The single decision point. See the module docs for the evaluation order.
    ///
    /// `names` is the calling store's lookup history: real egress to an address
    /// it holds under a name `allowed_hosts` grants is permitted as that name.
    pub fn decide_for_store(
        &self,
        reason: SocketAddrUse,
        addr: SocketAddr,
        names: &ResolvedNames,
    ) -> AddrDecision {
        self.decide_inner(reason, addr, Some(names))
    }

    fn decide_inner(
        &self,
        reason: SocketAddrUse,
        addr: SocketAddr,
        names: Option<&ResolvedNames>,
    ) -> AddrDecision {
        let decision = match reason {
            SocketAddrUse::TcpCreate | SocketAddrUse::UdpCreate => {
                self.allow_with_slot(addr, Plane::Host)
            }
            SocketAddrUse::TcpBind | SocketAddrUse::TcpListen | SocketAddrUse::UdpBind => {
                self.decide_bind(reason, addr)
            }
            SocketAddrUse::TcpAccept => self.decide_accept(addr, true),
            SocketAddrUse::TcpAcceptVirtual => self.decide_accept(addr, false),
            // Giving an outgoing datagram a local endpoint is egress, not
            // listening, and its destination is checked separately as
            // `UdpOutgoingDatagram`. Denying it would deny UDP egress outright
            // Socket creation already charged the descriptor.
            SocketAddrUse::UdpImplicitBind => AddrDecision::allow_on(addr, Plane::Host),
            // None of these spends a slot. A connect's socket took one when it
            // was created, and a datagram is not a connection: the socket
            // sending it is one descriptor however many peers it addresses.
            // Charging per datagram would count traffic while bounding nothing.
            SocketAddrUse::TcpConnect => self.decide_connect(addr, Protocol::Tcp, names),
            SocketAddrUse::UdpConnect => self.decide_connect(addr, Protocol::Udp, names),
            SocketAddrUse::UdpOutgoingDatagram => self.decide_connect(addr, Protocol::Udp, names),
            SocketAddrUse::UdpReceive => self.decide_receive(addr),
        };
        if let (Some(meters), AddrDecision::Deny(why)) = (&self.meters, &decision) {
            meters.record_deny(*why);
        }
        decision
    }

    fn decide_bind(&self, reason: SocketAddrUse, addr: SocketAddr) -> AddrDecision {
        let ip = addr.ip();
        // A UDP bind is not listening: binding a local endpoint is the required
        // first step of UDP egress — p2 refuses `stream()` on an unbound
        // socket, and Rust's std does an explicit bind on p3 too — so denying
        // it outright would deny outbound datagrams rather than deny a
        // listener. That first step takes an ephemeral port, which is the only
        // unspecified bind permitted here: `UdpSocket::bind` leaves an
        // unspecified address unspecified at the OS, so a *named* port on it
        // claims a real port of the machine's on every interface, which is a
        // listener whatever the guest calls it. Every kind shares this, so the
        // match below carries only what actually differs between them.
        let udp_egress_bind = matches!(reason, SocketAddrUse::UdpBind)
            && (ip.is_loopback() || (ip.is_unspecified() && addr.port() == 0));
        let permitted = udp_egress_bind
            || match &self.kind {
                // A component never listens.
                GuestKind::Component => false,
                // A service listens inside the workload's virtual network.
                GuestKind::Service => ip.is_loopback(),
                // A plugin's virtual network is private, so a listener in it
                // reaches nothing until the host publishes a real port that
                // splices into it. Beyond that it may bind only an address the
                // operator declared, matched exactly.
                GuestKind::Plugin { direct_binds } => {
                    ip.is_loopback() || direct_binds.iter().any(|b| b.permits(reason, addr))
                }
            };
        if permitted {
            AddrDecision::allow_by_address(addr)
        } else {
            AddrDecision::Deny(DenyReason::BindNotPermitted)
        }
    }

    /// Resolve an outbound address to the address and plane to actually use,
    /// or the reason it is refused.
    ///
    /// **The only place connect policy lives.** Connects and outgoing
    /// datagrams both resolve through here, so every rule applies to both and
    /// neither can drift.
    fn resolve_connect(
        &self,
        addr: SocketAddr,
        protocol: Protocol,
        names: Option<&ResolvedNames>,
    ) -> Result<Route, DenyReason> {
        // 1. The sentinel: the machine's own loopback, by name.
        if internal_names::is_host_sentinel(addr.ip()) {
            return self
                .resolve_host_loopback(addr, protocol)
                .map(|(addr, plane)| Route::standing(addr, plane));
        }

        // 2. The guest's own virtual network. Reaches nothing outside this
        //    process, so no egress policy applies. The unspecified address
        //    names this machine too, so it never reaches the host plane.
        let ip = addr.ip().to_canonical();
        if ip.is_loopback() || ip.is_unspecified() {
            if self.no_virtual_connect {
                return Err(DenyReason::NotPermitted);
            }
            return Ok(Route::standing(addr, Plane::Virtual));
        }

        // 3. Real egress: the declared allowlist, then the address ranges. An
        //    entry permits the address itself (a literal, or `*`), or a name
        //    this store resolved into it. Being allowed to look a name up is
        //    not being allowed to connect to it: only `allowed_hosts` grants.
        //    A decision resting on a name lapses with that name's grant, if
        //    grants have a lifetime.
        //
        //    Both layers are judged before either refuses. Enforcing, the
        //    first refusal is the answer. Counting, every refusal is recorded,
        //    so an operator sees all of what enforcing would say about a
        //    destination and not only the first thing.
        let named = if check_allowed_addr(&self.allowed_hosts, addr) {
            Some(None)
        } else {
            names.and_then(|names| names.permitted_until(&self.allowed_hosts, addr))
        };
        let range = self.egress_addrs.refusal(addr.ip());
        let in_range = range.is_none();
        if named.is_none() {
            self.gate(DenyReason::NotPermitted, addr)?;
        }
        if let Some(refusal) = range {
            if self.egress_mode == EgressMode::Enforce {
                crate::host::egress_policy::log_refusal("socket", &addr, &refusal);
            }
            self.gate(refusal.reason, addr)?;
        }
        // A port the host or a plugin holds on a real address is the host's
        // own, however the guest reached the address: a private-range grant or
        // an operator's exemption covering it does not open the listener. This
        // matches the `wasi:http` gate, which refuses the same ports.
        let target = SocketAddr::new(addr.ip().to_canonical(), addr.port());
        if let Some(table) = &self.host_owned_ports
            && table.is_published(protocol, target)
        {
            self.gate(DenyReason::HostOwnedPort, addr)?;
        }
        Ok(Route {
            addr,
            plane: Plane::Host,
            // A counted refusal is let through as it stands: nothing lapses.
            valid_until: named.flatten().filter(|_| in_range),
        })
    }

    /// Resolve a connect without charging the socket a second time.
    fn decide_connect(
        &self,
        addr: SocketAddr,
        protocol: Protocol,
        names: Option<&ResolvedNames>,
    ) -> AddrDecision {
        match self.resolve_connect(addr, protocol, names) {
            Ok(route) => AddrDecision::Allow(Allowed {
                addr: route.addr,
                plane: route.plane,
                permit: None,
                valid_until: route.valid_until,
            }),
            Err(reason) => AddrDecision::Deny(reason),
        }
    }

    fn decide_accept(&self, addr: SocketAddr, network: bool) -> AddrDecision {
        match self.kind {
            GuestKind::Component => AddrDecision::Deny(DenyReason::NotPermitted),
            GuestKind::Service | GuestKind::Plugin { .. } => {
                let AddrDecision::Allow(mut allowed) = AddrDecision::allow_by_address(addr) else {
                    unreachable!()
                };
                if network && let Some(quota) = &self.quota {
                    let Some(permit) = quota.try_acquire_inbound_socket() else {
                        return AddrDecision::Deny(DenyReason::NoCapacity);
                    };
                    allowed.permit = Some(permit);
                }
                AddrDecision::Allow(allowed)
            }
        }
    }

    /// A datagram that has arrived, judged by where it came from.
    ///
    /// Deliberately *not* the egress allowlist. `allowedHosts` describes where a
    /// guest may send: its entries match a host and, when given, an exact port,
    /// and a wildcard or a DNS name matches no address at all. A reply arrives
    /// from an ephemeral port — and from an address, never a name — so checking
    /// an inbound source against it refuses ordinary replies (a resolver, STUN,
    /// TFTP) as soon as the gate is enforcing. The send side already decided
    /// where this socket could talk to; what keeps an unsolicited datagram out
    /// is the per-socket peer filter, which admits only peers the guest has
    /// actually addressed (see [`crate::sockets::udp`]).
    fn decide_receive(&self, addr: SocketAddr) -> AddrDecision {
        AddrDecision::allow_by_address(addr)
    }

    fn resolve_host_loopback(
        &self,
        addr: SocketAddr,
        protocol: Protocol,
    ) -> Result<(SocketAddr, Plane), DenyReason> {
        if !self.host_loopback_enabled {
            return Err(DenyReason::HostLoopbackNotPermitted);
        }
        if !check_allowed_loopback(&self.host_loopback, addr, protocol) {
            return Err(DenyReason::HostLoopbackNotPermitted);
        }
        let target = internal_names::rewrite_sentinel(addr);
        // A guest reaching a port the host owns would be reaching the host's own
        // ingress or control plane, or another tenant's published service. This
        // is checked after the allowlist so an operator cannot grant it by
        // listing the port.
        if let Some(table) = &self.host_owned_ports
            && table.is_published(protocol, target)
        {
            return Err(DenyReason::HostOwnedPort);
        }
        // Already past an explicit, per-port grant — a stronger check than the
        // range policy, which would deny loopback categorically.
        Ok((target, Plane::Host))
    }

    /// Apply a refusal under the current [`EgressMode`]: deny it, or count it
    /// and let it through so an operator can see the blast radius.
    fn gate(&self, reason: DenyReason, addr: SocketAddr) -> Result<Plane, DenyReason> {
        match self.egress_mode {
            EgressMode::Enforce => Err(reason),
            EgressMode::Count => {
                if let Some(meters) = &self.meters {
                    meters.record_would_deny(reason);
                }
                tracing::debug!(
                    %addr,
                    reason = reason.as_str(),
                    "socket egress policy would refuse this connection; allowing it because the \
                     host is in count mode"
                );
                Ok(Plane::Host)
            }
        }
    }

    fn allow_with_slot(&self, addr: SocketAddr, plane: Plane) -> AddrDecision {
        let Some(quota) = &self.quota else {
            return AddrDecision::allow_on(addr, plane);
        };
        // `try_acquire`, never `.await`: a guest holds sockets across yield
        // points, so waiting for a slot it must make progress to free would
        // deadlock it against itself.
        match quota.try_acquire_outbound_socket() {
            Some(permit) => AddrDecision::Allow(Allowed {
                addr,
                plane,
                permit: Some(permit),
                valid_until: None,
            }),
            None => AddrDecision::Deny(DenyReason::NoCapacity),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::sockets::resolved_names::ResolvedNameLimits;

    fn addr(s: &str) -> SocketAddr {
        s.parse().expect("test address should parse")
    }

    fn plane_of(decision: &AddrDecision) -> Option<Plane> {
        match decision {
            AddrDecision::Allow(a) => Some(a.plane),
            AddrDecision::Deny(_) => None,
        }
    }

    fn denied(decision: &AddrDecision) -> Option<DenyReason> {
        match decision {
            AddrDecision::Deny(r) => Some(*r),
            AddrDecision::Allow(_) => None,
        }
    }

    fn allowed_addr(decision: &AddrDecision) -> Option<SocketAddr> {
        match decision {
            AddrDecision::Allow(a) => Some(a.addr),
            AddrDecision::Deny(_) => None,
        }
    }

    fn enforcing(kind: GuestKind) -> SocketPolicy {
        SocketPolicy {
            egress_mode: EgressMode::Enforce,
            egress_addrs: EgressAddressPolicy::default(),
            ..SocketPolicy::for_kind(kind)
        }
    }

    #[test]
    fn a_component_cannot_listen_at_all() {
        let policy = SocketPolicy::for_kind(GuestKind::Component);
        for a in ["127.0.0.1:8080", "0.0.0.0:8080", "10.0.0.5:8080"] {
            for reason in [SocketAddrUse::TcpBind, SocketAddrUse::TcpListen] {
                assert_eq!(
                    denied(&policy.decide(reason, addr(a))),
                    Some(DenyReason::BindNotPermitted),
                    "component should not listen on {a}"
                );
            }
        }
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpAccept, addr("127.0.0.1:50000"))),
            Some(DenyReason::NotPermitted)
        );
    }

    /// A UDP bind is the required first step of *egress*, not a listener: p2
    /// refuses `stream()` on an unbound socket. Denying it would take away
    /// outbound datagrams, which components have always had.
    #[test]
    fn a_component_binds_udp_for_egress_but_not_a_real_interface() {
        let policy = SocketPolicy::for_kind(GuestKind::Component);
        for a in ["0.0.0.0:0", "127.0.0.1:0", "[::]:0"] {
            assert!(
                plane_of(&policy.decide(SocketAddrUse::UdpBind, addr(a))).is_some(),
                "component should bind {a} to send datagrams"
            );
        }
        // A concrete external address is still a listener on a real interface.
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::UdpBind, addr("10.0.0.5:8080"))),
            Some(DenyReason::BindNotPermitted)
        );
    }

    #[test]
    fn a_service_listens_only_on_its_virtual_loopback() {
        let policy = SocketPolicy::for_kind(GuestKind::Service);
        assert!(plane_of(&policy.decide(SocketAddrUse::TcpBind, addr("127.0.0.1:8080"))).is_some());
        assert!(
            plane_of(&policy.decide(SocketAddrUse::TcpListen, addr("127.0.0.1:8080"))).is_some()
        );
        assert!(
            plane_of(&policy.decide(SocketAddrUse::TcpAccept, addr("10.0.0.5:50000"))).is_some()
        );
        assert!(denied(&policy.decide(SocketAddrUse::TcpBind, addr("10.0.0.5:8080"))).is_some());
        // Unspecified UDP is permitted for egress, which takes an ephemeral
        // port. A named port on it would be a real listener on every
        // interface: `UdpSocket::bind` leaves an unspecified address
        // unspecified at the OS. The service's own fixed-port endpoint is the
        // loopback bind above, inside its virtual network.
        assert!(plane_of(&policy.decide(SocketAddrUse::UdpBind, addr("0.0.0.0:0"))).is_some());
        assert!(plane_of(&policy.decide(SocketAddrUse::UdpBind, addr("127.0.0.1:8080"))).is_some());
        assert!(denied(&policy.decide(SocketAddrUse::UdpBind, addr("0.0.0.0:8080"))).is_some());
        assert!(denied(&policy.decide(SocketAddrUse::UdpBind, addr("10.0.0.5:8080"))).is_some());
    }

    #[test]
    fn network_accepts_hold_inbound_capacity() {
        let quota = crate::host::quota::GuestConnectionQuota::new(
            crate::host::quota::QuotaLimits {
                outbound_http: 1,
                outbound_sockets: 1,
                inbound_sockets: 1,
            },
            None,
        );
        let policy = SocketPolicy {
            quota: Some(quota.clone()),
            ..SocketPolicy::for_kind(GuestKind::Service)
        };
        let peer = addr("10.0.0.5:50000");

        let AddrDecision::Allow(accepted) = policy.decide(SocketAddrUse::TcpAccept, peer) else {
            panic!("first network accept should be allowed");
        };
        assert!(accepted.permit.is_some());
        assert_eq!(quota.inbound_sockets_available(), 0);
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpAccept, peer)),
            Some(DenyReason::NoCapacity)
        );
        assert!(matches!(
            policy.decide(SocketAddrUse::TcpAcceptVirtual, peer),
            AddrDecision::Allow(_)
        ));

        drop(accepted);
        assert_eq!(quota.inbound_sockets_available(), 1);
    }

    #[test]
    fn an_implicit_bind_is_egress_not_listening() {
        let policy = SocketPolicy::for_kind(GuestKind::Component);
        assert!(
            plane_of(&policy.decide(SocketAddrUse::UdpImplicitBind, addr("0.0.0.0:0"))).is_some()
        );
    }

    #[test]
    fn a_plugin_binds_its_own_loopback_and_its_declared_address() {
        let declared: Arc<[DirectBind]> = Arc::from([DirectBind {
            addr: addr("10.0.0.5:9000"),
            udp: false,
        }]);
        let policy = SocketPolicy::for_kind(GuestKind::Plugin {
            direct_binds: declared,
        });

        for ok in ["127.0.0.1:50051", "10.0.0.5:9000"] {
            assert!(
                plane_of(&policy.decide(SocketAddrUse::TcpBind, addr(ok))).is_some(),
                "{ok} should bind"
            );
            assert!(
                plane_of(&policy.decide(SocketAddrUse::TcpListen, addr(ok))).is_some(),
                "{ok} should listen"
            );
        }
        for denied_addr in ["10.0.0.6:9000", "10.0.0.5:9001", "0.0.0.0:9000"] {
            assert!(
                denied(&policy.decide(SocketAddrUse::TcpBind, addr(denied_addr))).is_some(),
                "{denied_addr} should not bind"
            );
        }
        // Same tuple, wrong protocol.
        assert!(denied(&policy.decide(SocketAddrUse::UdpBind, addr("10.0.0.5:9000"))).is_some());
        // UDP needs a local endpoint before it can send anywhere, and that
        // endpoint takes an ephemeral port.
        assert!(plane_of(&policy.decide(SocketAddrUse::UdpBind, addr("0.0.0.0:0"))).is_some());
    }

    /// An unspecified bind reaches the OS unspecified, so a named port on it
    /// claims that port of the machine's on every interface — a listener no
    /// guest kind may open without declaring it.
    #[test]
    fn an_unspecified_udp_bind_may_not_name_a_port() {
        let declared: Arc<[DirectBind]> = Arc::from([DirectBind {
            addr: addr("10.0.0.5:9000"),
            udp: true,
        }]);
        for kind in [
            GuestKind::Component,
            GuestKind::Service,
            GuestKind::Plugin {
                direct_binds: Arc::clone(&declared),
            },
        ] {
            let policy = SocketPolicy::for_kind(kind);
            assert_eq!(
                denied(&policy.decide(SocketAddrUse::UdpBind, addr("0.0.0.0:53"))),
                Some(DenyReason::BindNotPermitted)
            );
            assert!(plane_of(&policy.decide(SocketAddrUse::UdpBind, addr("0.0.0.0:0"))).is_some());
        }
        // A plugin still binds the concrete address an operator declared.
        let policy = SocketPolicy::for_kind(GuestKind::Plugin {
            direct_binds: declared,
        });
        assert!(plane_of(&policy.decide(SocketAddrUse::UdpBind, addr("10.0.0.5:9000"))).is_some());
    }

    #[test]
    fn the_virtual_loopback_needs_no_egress_policy() {
        let policy = enforcing(GuestKind::Component);
        // `allowed_hosts` is empty, yet the guest's own network is reachable.
        let decision = policy.decide(SocketAddrUse::TcpConnect, addr("127.0.0.1:6432"));
        assert_eq!(plane_of(&decision), Some(Plane::Virtual));

        let sealed = SocketPolicy {
            no_virtual_connect: true,
            ..enforcing(GuestKind::Component)
        };
        for to in [
            "127.0.0.1:6432",
            "[::1]:80",
            "0.0.0.0:80",
            "[::ffff:127.0.0.1]:80",
        ] {
            let decision = sealed.decide(SocketAddrUse::TcpConnect, addr(to));
            assert!(plane_of(&decision).is_none(), "{to}");
            let decision = sealed.decide(SocketAddrUse::UdpOutgoingDatagram, addr(to));
            assert!(plane_of(&decision).is_none(), "{to}");
        }
    }

    /// `0.0.0.0` and `::` name this machine, so they stay on the guest's own
    /// network even where `*` and a permissive range policy would admit them.
    #[test]
    fn the_unspecified_address_never_reaches_the_host() {
        let policy = SocketPolicy {
            allowed_hosts: Arc::from(["*".parse().unwrap()]),
            egress_mode: EgressMode::Count,
            egress_addrs: EgressAddressPolicy::permissive(),
            ..SocketPolicy::for_kind(GuestKind::Component)
        };
        for a in ["0.0.0.0:6379", "[::]:6379", "[::ffff:0.0.0.0]:6379"] {
            let decision = policy.decide(SocketAddrUse::TcpConnect, addr(a));
            assert_eq!(plane_of(&decision), Some(Plane::Virtual), "{a}");
        }
    }

    #[test]
    fn real_egress_needs_a_declared_allowlist_when_enforcing() {
        let policy = enforcing(GuestKind::Component);
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("93.184.216.34:443"))),
            Some(DenyReason::NotPermitted)
        );

        let permitted = SocketPolicy {
            allowed_hosts: Arc::from(["93.184.216.34".parse::<AllowedHost>().unwrap()]),
            ..enforcing(GuestKind::Component)
        };
        assert_eq!(
            plane_of(&permitted.decide(SocketAddrUse::TcpConnect, addr("93.184.216.34:443"))),
            Some(Plane::Host)
        );
    }

    /// `*` grants the internet, not the machine the host runs on: the range
    /// policy still refuses what a name might have resolved into.
    #[test]
    fn any_does_not_grant_the_blocked_ranges() {
        let policy = SocketPolicy {
            allowed_hosts: Arc::from([AllowedHost::Any]),
            ..enforcing(GuestKind::Component)
        };
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("169.254.169.254:80"))),
            Some(DenyReason::BlockedMetadata)
        );
        assert_eq!(
            plane_of(&policy.decide(SocketAddrUse::TcpConnect, addr("10.0.0.5:5432"))),
            Some(Plane::Host)
        );
    }

    #[test]
    fn the_sentinel_needs_both_the_host_flag_and_the_workload_grant() {
        let sentinel = addr("127.255.255.254:5432");

        // Neither.
        let none = enforcing(GuestKind::Component);
        assert_eq!(
            denied(&none.decide(SocketAddrUse::TcpConnect, sentinel)),
            Some(DenyReason::HostLoopbackNotPermitted)
        );

        // Host flag only.
        let host_only = SocketPolicy {
            host_loopback_enabled: true,
            ..enforcing(GuestKind::Component)
        };
        assert_eq!(
            denied(&host_only.decide(SocketAddrUse::TcpConnect, sentinel)),
            Some(DenyReason::HostLoopbackNotPermitted)
        );

        // Workload grant only.
        let workload_only = SocketPolicy {
            host_loopback: Arc::from([AllowedLoopbackPort::tcp(5432)]),
            ..enforcing(GuestKind::Component)
        };
        assert_eq!(
            denied(&workload_only.decide(SocketAddrUse::TcpConnect, sentinel)),
            Some(DenyReason::HostLoopbackNotPermitted)
        );

        // Both: allowed, rewritten to real loopback, forced onto the host plane.
        let both = SocketPolicy {
            host_loopback_enabled: true,
            host_loopback: Arc::from([AllowedLoopbackPort::tcp(5432)]),
            ..enforcing(GuestKind::Component)
        };
        let decision = both.decide(SocketAddrUse::TcpConnect, sentinel);
        assert_eq!(plane_of(&decision), Some(Plane::Host));
        assert_eq!(allowed_addr(&decision), Some(addr("127.0.0.1:5432")));
    }

    /// `allowedHosts: ["*"]` must not reach the host's loopback: that needs its
    /// own grant, which is the whole point of the sentinel.
    #[test]
    fn any_does_not_grant_the_sentinel() {
        let policy = SocketPolicy {
            allowed_hosts: Arc::from([AllowedHost::Any]),
            host_loopback_enabled: true,
            ..enforcing(GuestKind::Component)
        };
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("127.255.255.254:5432"))),
            Some(DenyReason::HostLoopbackNotPermitted)
        );
    }

    #[test]
    fn the_sentinel_grant_is_per_protocol() {
        let policy = SocketPolicy {
            host_loopback_enabled: true,
            host_loopback: Arc::from([AllowedLoopbackPort::tcp(53)]),
            ..enforcing(GuestKind::Component)
        };
        let sentinel = addr("127.255.255.254:53");
        assert!(plane_of(&policy.decide(SocketAddrUse::TcpConnect, sentinel)).is_some());
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::UdpConnect, sentinel)),
            Some(DenyReason::HostLoopbackNotPermitted)
        );
    }

    #[test]
    fn a_host_owned_port_is_refused_even_when_granted() {
        let table = PortTable::new();
        let _reservation = table
            .reserve(
                Protocol::Tcp,
                addr("127.0.0.1:8080"),
                crate::host::ports::PortOwner::Workload("other".into()),
            )
            .unwrap();

        let policy = SocketPolicy {
            host_loopback_enabled: true,
            host_loopback: Arc::from([AllowedLoopbackPort::tcp(8080)]),
            host_owned_ports: Some(table),
            ..enforcing(GuestKind::Component)
        };
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("127.255.255.254:8080"))),
            Some(DenyReason::HostOwnedPort)
        );
    }

    /// A plugin that binds a real address holds that port for itself. Neither
    /// a grant covering the address nor an exemption opening its range lets a
    /// workload's raw socket reach it; other ports on the address stay open.
    #[test]
    fn a_plugins_bound_port_is_refused_even_when_its_range_is_exempt() {
        let table = PortTable::new();
        let mut held = Vec::new();
        for bound in ["10.0.0.5:50051", "240.10.0.5:50051"] {
            held.push(
                table
                    .reserve(
                        Protocol::Tcp,
                        addr(bound),
                        crate::host::ports::PortOwner::Plugin("grpc".into()),
                    )
                    .unwrap(),
            );
        }
        let policy = SocketPolicy {
            allowed_hosts: Arc::from([AllowedHost::Any]),
            egress_addrs: EgressAddressPolicy {
                exemptions: Arc::from(["240.10.0.0/16".parse().unwrap()]),
                ..Default::default()
            },
            host_owned_ports: Some(table),
            ..enforcing(GuestKind::Component)
        };
        for owned in [
            "10.0.0.5:50051",
            "240.10.0.5:50051",
            "[::ffff:240.10.0.5]:50051",
        ] {
            assert_eq!(
                denied(&policy.decide(SocketAddrUse::TcpConnect, addr(owned))),
                Some(DenyReason::HostOwnedPort),
                "{owned}"
            );
        }
        for free in ["10.0.0.5:5432", "240.10.0.5:5432"] {
            assert_eq!(
                plane_of(&policy.decide(SocketAddrUse::TcpConnect, addr(free))),
                Some(Plane::Host),
                "{free}"
            );
        }
        // UDP is a different port space.
        assert_eq!(
            plane_of(&policy.decide(SocketAddrUse::UdpOutgoingDatagram, addr("10.0.0.5:50051"))),
            Some(Plane::Host)
        );
    }

    /// Count mode is the opt-out: it must decide exactly as enforce would,
    /// record it, and then let the traffic through.
    #[test]
    fn count_mode_allows_what_enforce_would_refuse_and_counts_it() {
        let meters = Arc::new(crate::host::quota::PolicyMeters::default());
        let policy = SocketPolicy {
            egress_mode: EgressMode::Count,
            egress_addrs: EgressAddressPolicy::default(),
            meters: Some(Arc::clone(&meters)),
            ..SocketPolicy::for_kind(GuestKind::Component)
        };

        assert_eq!(
            plane_of(&policy.decide(SocketAddrUse::TcpConnect, addr("93.184.216.34:443"))),
            Some(Plane::Host),
            "count mode must not sever live traffic"
        );
        assert_eq!(meters.would_deny(DenyReason::NotPermitted), 1);
        assert_eq!(meters.denied(DenyReason::NotPermitted), 0);
    }

    /// A bind refusal is not egress, so count mode must not weaken it.
    #[test]
    fn count_mode_does_not_soften_bind_refusals() {
        let policy = SocketPolicy {
            egress_mode: EgressMode::Count,
            ..SocketPolicy::for_kind(GuestKind::Component)
        };
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpBind, addr("127.0.0.1:8080"))),
            Some(DenyReason::BindNotPermitted)
        );
    }

    /// Creation takes and holds a slot before the OS descriptor is opened.
    #[test]
    fn an_exhausted_quota_denies_with_its_own_reason() {
        let policy = SocketPolicy {
            quota: Some(crate::host::quota::GuestConnectionQuota::new(
                crate::host::quota::QuotaLimits {
                    outbound_http: 1,
                    outbound_sockets: 1,
                    inbound_sockets: 1,
                },
                None,
            )),
            allowed_hosts: Arc::from([AllowedHost::Any]),
            ..enforcing(GuestKind::Component)
        };
        let target = addr("0.0.0.0:0");

        let first = policy.decide(SocketAddrUse::TcpCreate, target);
        assert_eq!(plane_of(&first), Some(Plane::Host));

        // The first decision is still holding its slot.
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpCreate, target)),
            Some(DenyReason::NoCapacity)
        );

        drop(first);
        assert_eq!(
            plane_of(&policy.decide(SocketAddrUse::TcpCreate, target)),
            Some(Plane::Host),
            "dropping a socket must return its slot"
        );
    }

    /// A datagram must spend nothing, *including* to the host sentinel: the
    /// sentinel resolves through the same host-loopback path a connect takes,
    /// and taking a slot there would grant one this caller never releases.
    #[test]
    fn a_datagram_never_spends_a_slot() {
        let quota = crate::host::quota::GuestConnectionQuota::new(
            crate::host::quota::QuotaLimits {
                outbound_http: 1,
                outbound_sockets: 1,
                inbound_sockets: 1,
            },
            None,
        );
        let policy = SocketPolicy {
            quota: Some(quota.clone()),
            allowed_hosts: Arc::from([AllowedHost::Any]),
            host_loopback_enabled: true,
            host_loopback: Arc::from([AllowedLoopbackPort::udp(53)]),
            ..enforcing(GuestKind::Component)
        };

        // Ordinary destination, then the sentinel: neither may consume the
        // guest's single socket slot.
        for target in ["10.0.0.5:53", "127.255.255.254:53"] {
            let decision = policy.decide(SocketAddrUse::UdpOutgoingDatagram, addr(target));
            assert!(
                plane_of(&decision).is_some(),
                "{target} should be permitted"
            );
            assert_eq!(
                quota.outbound_sockets_available(),
                1,
                "sending a datagram to {target} must not spend a slot"
            );
        }

        // The sentinel destination is still rewritten to real loopback.
        let decision = policy.decide(
            SocketAddrUse::UdpOutgoingDatagram,
            addr("127.255.255.254:53"),
        );
        assert_eq!(allowed_addr(&decision), Some(addr("127.0.0.1:53")));
    }

    /// An operator's exemption opens its range to sockets, and refusals say
    /// which range refused.
    #[test]
    fn an_exempted_range_is_reachable_and_its_neighbours_are_not() {
        let policy = SocketPolicy {
            allowed_hosts: Arc::from([AllowedHost::Any]),
            egress_addrs: EgressAddressPolicy {
                exemptions: Arc::from(["240.10.0.0/16".parse().unwrap()]),
                ..Default::default()
            },
            ..enforcing(GuestKind::Component)
        };
        assert_eq!(
            plane_of(&policy.decide(SocketAddrUse::TcpConnect, addr("240.10.0.5:5432"))),
            Some(Plane::Host)
        );
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("240.11.0.5:5432"))),
            Some(DenyReason::BlockedSpecial)
        );
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("169.254.169.254:80"))),
            Some(DenyReason::BlockedMetadata)
        );
    }

    /// The datagram path runs the *same* policy as connect, so a refusal there
    /// is a refusal here. This is what would break if the two ever split again.
    #[test]
    fn a_datagram_is_refused_wherever_a_connect_would_be() {
        let policy = SocketPolicy {
            allowed_hosts: Arc::from([AllowedHost::Any]),
            ..enforcing(GuestKind::Component)
        };
        for (reason, target) in [
            (DenyReason::BlockedMetadata, "169.254.169.254:53"),
            (DenyReason::HostLoopbackNotPermitted, "127.255.255.254:53"),
        ] {
            assert_eq!(
                denied(&policy.decide(SocketAddrUse::UdpOutgoingDatagram, addr(target))),
                Some(reason),
                "{target}"
            );
            assert_eq!(
                denied(&policy.decide(SocketAddrUse::UdpConnect, addr(target))),
                Some(reason),
                "{target} must be refused identically on connect"
            );
        }
    }

    /// Connect checks do not charge again after creation charged the descriptor.
    #[test]
    fn connect_does_not_spend_a_second_quota_slot() {
        let policy = SocketPolicy {
            quota: Some(crate::host::quota::GuestConnectionQuota::new(
                crate::host::quota::QuotaLimits {
                    outbound_http: 1,
                    outbound_sockets: 1,
                    inbound_sockets: 1,
                },
                None,
            )),
            ..enforcing(GuestKind::Component)
        };
        let create = policy.decide(SocketAddrUse::TcpCreate, addr("0.0.0.0:0"));
        assert_eq!(plane_of(&create), Some(Plane::Host));
        let virtual_target = addr("127.0.0.1:6432");
        let held: Vec<_> = (0..8)
            .map(|_| policy.decide(SocketAddrUse::TcpConnect, virtual_target))
            .collect();
        assert!(
            held.iter().all(|d| plane_of(d) == Some(Plane::Virtual)),
            "connect policy must not charge an already-created socket"
        );
    }

    /// Nor is the sentinel: its grant is explicit on both sides, so count mode
    /// must keep it shut.
    #[test]
    fn count_mode_does_not_open_the_host_loopback_door() {
        let policy = SocketPolicy {
            egress_mode: EgressMode::Count,
            ..SocketPolicy::for_kind(GuestKind::Component)
        };
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("127.255.255.254:5432"))),
            Some(DenyReason::HostLoopbackNotPermitted)
        );
    }

    /// An embedder that installs no policy of its own takes this default, so
    /// it has to be the policy `wash host start` builds from its own flag
    /// defaults. Otherwise the library is the weaker of the two and nobody
    /// chose that.
    #[test]
    fn the_default_matches_the_cli_flag_defaults() {
        let policy = SocketPolicy::default();
        // `--deny-special-ranges` defaults on, `--deny-private-ranges` off.
        assert_eq!(policy.egress_addrs, EgressAddressPolicy::default());
        assert!(policy.egress_addrs.deny_special);
        assert!(policy.egress_addrs.allow_private);
        // `--socket-egress enforce`, `--allow-host-loopback` off.
        assert_eq!(policy.egress_mode, EgressMode::Enforce);
        assert!(!policy.host_loopback_enabled);
    }

    /// What a store whose grants last a minute resolved.
    fn resolved(name: &str, addrs: &[&str]) -> ResolvedNames {
        let names = ResolvedNames::new(ResolvedNameLimits {
            lifetime: Some(std::time::Duration::from_secs(60)),
            ..Default::default()
        });
        names.record(
            name,
            addrs.iter().map(|a| a.parse().unwrap()),
            std::time::Instant::now(),
        );
        names
    }

    fn naming(entries: &[&str]) -> SocketPolicy {
        SocketPolicy {
            allowed_hosts: entries.iter().map(|e| e.parse().unwrap()).collect(),
            ..enforcing(GuestKind::Component)
        }
    }

    #[test]
    fn a_name_entry_permits_the_address_its_name_resolved_to() {
        let policy = naming(&["postgres.default.svc:5432"]);
        let names = resolved("postgres.default.svc", &["10.96.12.34"]);
        let connect = |a| policy.decide_for_store(SocketAddrUse::TcpConnect, addr(a), &names);

        assert_eq!(plane_of(&connect("10.96.12.34:5432")), Some(Plane::Host));
        assert_eq!(
            denied(&connect("10.96.12.34:6379")),
            Some(DenyReason::NotPermitted),
            "the entry pins the port"
        );
        assert_eq!(
            denied(&connect("10.96.12.35:5432")),
            Some(DenyReason::NotPermitted),
            "an address the name did not return is not the name"
        );
        assert_eq!(
            denied(&policy.decide(SocketAddrUse::TcpConnect, addr("10.96.12.34:5432"))),
            Some(DenyReason::NotPermitted),
            "a store that resolved nothing holds no grant"
        );
    }

    /// `allowedIpNameLookups` lets a guest resolve; only `allowedHosts` lets it
    /// connect.
    #[test]
    fn resolving_a_name_grants_nothing_without_an_allowlist_entry_for_it() {
        let names = resolved("postgres.default.svc", &["10.96.12.34"]);
        for policy in [naming(&[]), naming(&["other.default.svc"])] {
            assert_eq!(
                denied(&policy.decide_for_store(
                    SocketAddrUse::TcpConnect,
                    addr("10.96.12.34:5432"),
                    &names
                )),
                Some(DenyReason::NotPermitted)
            );
        }
    }

    #[test]
    fn a_wildcard_entry_permits_a_resolved_subdomain() {
        let policy = naming(&["*.default.svc:5432"]);
        let names = resolved("postgres.default.svc", &["10.96.12.34", "10.96.12.35"]);
        for a in ["10.96.12.34:5432", "10.96.12.35:5432"] {
            assert_eq!(
                plane_of(&policy.decide_for_store(SocketAddrUse::TcpConnect, addr(a), &names)),
                Some(Plane::Host)
            );
        }
        let apex = resolved("default.svc", &["10.96.12.36"]);
        assert_eq!(
            denied(&policy.decide_for_store(
                SocketAddrUse::TcpConnect,
                addr("10.96.12.36:5432"),
                &apex
            )),
            Some(DenyReason::NotPermitted)
        );
    }

    /// TCP, UDP connect and an outgoing datagram all resolve through one rule.
    #[test]
    fn every_egress_use_honors_a_resolved_name() {
        let policy = naming(&["dns.internal:53"]);
        let names = resolved("dns.internal", &["10.0.0.53"]);
        for reason in [
            SocketAddrUse::TcpConnect,
            SocketAddrUse::UdpConnect,
            SocketAddrUse::UdpOutgoingDatagram,
        ] {
            assert_eq!(
                plane_of(&policy.decide_for_store(reason, addr("10.0.0.53:53"), &names)),
                Some(Plane::Host),
                "{reason:?}"
            );
            assert_eq!(
                denied(&policy.decide_for_store(reason, addr("10.0.0.54:53"), &names)),
                Some(DenyReason::NotPermitted),
                "{reason:?}"
            );
        }
    }

    /// A granted name does not launder an address the range policy refuses.
    #[test]
    fn a_name_resolving_into_a_blocked_range_is_still_refused() {
        let policy = naming(&["metadata.internal"]);
        let names = resolved("metadata.internal", &["169.254.169.254"]);
        assert_eq!(
            denied(&policy.decide_for_store(
                SocketAddrUse::TcpConnect,
                addr("169.254.169.254:80"),
                &names
            )),
            Some(DenyReason::BlockedMetadata)
        );
    }

    /// The earlier layers decide first, whatever a name resolved to.
    #[test]
    fn a_resolved_name_does_not_reorder_loopback_or_the_sentinel() {
        let policy = naming(&["db.internal"]);
        let names = resolved("db.internal", &["127.0.0.1", "127.255.255.254"]);
        assert_eq!(
            plane_of(&policy.decide_for_store(
                SocketAddrUse::TcpConnect,
                addr("127.0.0.1:5432"),
                &names
            )),
            Some(Plane::Virtual)
        );
        assert_eq!(
            denied(&policy.decide_for_store(
                SocketAddrUse::TcpConnect,
                addr("127.255.255.254:5432"),
                &names
            )),
            Some(DenyReason::HostLoopbackNotPermitted)
        );
    }

    #[test]
    fn a_mapped_destination_matches_the_address_a_name_resolved_to() {
        let policy = naming(&["db.internal:5432"]);
        let names = resolved("db.internal", &["10.0.0.5"]);
        assert_eq!(
            plane_of(&policy.decide_for_store(
                SocketAddrUse::TcpConnect,
                addr("[::ffff:10.0.0.5]:5432"),
                &names
            )),
            Some(Plane::Host)
        );
    }

    /// One policy serves every store of a guest; each store's history is its
    /// own, and a recreated store starts with none.
    #[test]
    fn stores_sharing_a_policy_do_not_share_what_they_resolved() {
        let policy = Arc::new(naming(&["db.internal"]));
        let store = || {
            crate::sockets::WasiSocketsCtx::for_store(
                Arc::clone(&policy),
                Arc::default(),
                Arc::from([]),
            )
        };
        let (first, second) = (store(), store());
        first.resolved_names.record(
            "db.internal",
            ["10.0.0.5".parse().unwrap()],
            std::time::Instant::now(),
        );

        let target = addr("10.0.0.5:5432");
        assert!(
            first
                .socket_addr_check
                .check(target, SocketAddrUse::TcpConnect)
                .is_ok()
        );
        assert!(
            second
                .socket_addr_check
                .check(target, SocketAddrUse::TcpConnect)
                .is_err()
        );
        assert!(
            store()
                .socket_addr_check
                .check(target, SocketAddrUse::TcpConnect)
                .is_err(),
            "a new incarnation inherits nothing"
        );
    }

    fn valid_until(decision: AddrDecision) -> Option<std::time::Instant> {
        match decision {
            AddrDecision::Allow(allowed) => allowed.valid_until,
            AddrDecision::Deny(reason) => panic!("denied: {reason:?}"),
        }
    }

    /// Only a decision resting on a resolved name lapses, and only when
    /// grants have a lifetime. A literal, `*`, virtual loopback and the
    /// sentinel all stand, so a socket connected through them never asks
    /// again.
    #[test]
    fn only_a_decision_resting_on_a_name_carries_a_deadline() {
        let names = resolved("db.internal", &["10.0.0.5"]);
        let connect = |policy: &SocketPolicy, a| {
            valid_until(policy.decide_for_store(SocketAddrUse::UdpConnect, addr(a), &names))
        };

        let named = naming(&["db.internal"]);
        let deadline = connect(&named, "10.0.0.5:5432").expect("a name grant lapses");
        assert!(deadline > std::time::Instant::now());
        assert_eq!(connect(&named, "127.0.0.1:5432"), None);

        let lasting = ResolvedNames::default();
        lasting.record(
            "db.internal",
            [addr("10.0.0.5:0").ip()],
            std::time::Instant::now(),
        );
        let decision =
            named.decide_for_store(SocketAddrUse::UdpConnect, addr("10.0.0.5:5432"), &lasting);
        assert_eq!(
            valid_until(decision),
            None,
            "a grant with no lifetime stands"
        );

        // A literal entry for the same address outranks the name: it stands.
        assert_eq!(
            connect(&naming(&["db.internal", "10.0.0.5"]), "10.0.0.5:5432"),
            None
        );
        assert_eq!(connect(&naming(&["*"]), "10.0.0.5:5432"), None);

        let sentinel = SocketPolicy {
            host_loopback_enabled: true,
            host_loopback: Arc::from([AllowedLoopbackPort::udp(5432)]),
            ..naming(&[])
        };
        assert_eq!(connect(&sentinel, "127.255.255.254:5432"), None);
    }

    /// The send-time check for a connected socket: free until the deadline,
    /// then one policy decision that either extends it or refuses.
    #[test]
    fn a_connected_peer_is_decided_again_only_after_its_deadline() {
        let policy = SocketPolicy {
            resolved_names: ResolvedNameLimits {
                lifetime: Some(std::time::Duration::from_secs(60)),
                ..Default::default()
            },
            ..naming(&["db.internal"])
        };
        let ctx = crate::sockets::WasiSocketsCtx::for_store(
            Arc::new(policy),
            Arc::default(),
            Arc::from([]),
        );
        let check = &ctx.socket_addr_check;
        let peer = addr("10.0.0.5:5432");
        let now = std::time::Instant::now();
        let past = now
            .checked_sub(std::time::Duration::from_millis(1))
            .unwrap_or(now);

        // No deadline, or one still ahead: the policy is not consulted, though
        // it would refuse this peer.
        let mut standing = None;
        assert!(check.refresh_connected(peer, &mut standing).is_ok());
        let mut ahead = Some(now + std::time::Duration::from_secs(60));
        assert!(check.refresh_connected(peer, &mut ahead).is_ok());

        // Past it with nothing resolved: refused.
        let mut lapsed = Some(past);
        assert!(check.refresh_connected(peer, &mut lapsed).is_err());

        // Past it, but the guest resolved again: the socket takes the new
        // deadline and carries on.
        ctx.resolved_names
            .record("db.internal", [peer.ip()], std::time::Instant::now());
        assert!(check.refresh_connected(peer, &mut lapsed).is_ok());
        assert!(lapsed.is_some_and(|deadline| deadline > now));
    }

    /// Count mode is how an operator learns what enforcing would refuse, so a
    /// destination that fails both layers has to be counted under both.
    /// Reporting only the first would have them fix that and then meet the
    /// second for the first time under enforcement.
    #[test]
    fn count_mode_records_every_reason_a_destination_would_be_refused() {
        let meters = Arc::new(crate::host::quota::PolicyMeters::default());
        let policy = SocketPolicy {
            egress_mode: EgressMode::Count,
            meters: Some(Arc::clone(&meters)),
            ..SocketPolicy::for_kind(GuestKind::Component)
        };
        let metadata = addr("169.254.169.254:80");

        assert_eq!(
            plane_of(&policy.decide(SocketAddrUse::TcpConnect, metadata)),
            Some(Plane::Host)
        );
        assert_eq!(meters.would_deny(DenyReason::NotPermitted), 1);
        assert_eq!(meters.would_deny(DenyReason::BlockedMetadata), 1);

        // Enforcing, the first refusal is still the answer.
        assert_eq!(
            denied(&enforcing(GuestKind::Component).decide(SocketAddrUse::TcpConnect, metadata)),
            Some(DenyReason::NotPermitted)
        );
    }
}
