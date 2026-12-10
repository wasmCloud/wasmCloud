//! Network authority captured from the attested component before a plugin call.

#![cfg_attr(
    not(all(feature = "host-component-plugins", feature = "oci")),
    allow(dead_code)
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::allowed_hosts::AllowedHost;
use super::allowed_ip_name::AllowedIpName;
use super::egress_policy::EgressAddressGate;
use crate::sockets::{Plane, SocketAddrCheck, SocketAddrUse};

/// Host-captured permissions for caller-delegated egress. Guests cannot construct these.
#[derive(Clone)]
pub(crate) struct CallerNetwork {
    pub(crate) hosts: Arc<[AllowedHost]>,
    pub(crate) namespace: Arc<str>,
    pub(crate) owner: Option<crate::types::WorkloadOwner>,
    pub(crate) names: Arc<[AllowedIpName]>,
    pub(crate) gate: EgressAddressGate,
    pub(crate) quota: super::quota::GuestConnectionQuota,
    released: Arc<AtomicBool>,
    sockets: SocketAddrCheck,
}

impl std::fmt::Debug for CallerNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallerNetwork").finish_non_exhaustive()
    }
}

impl CallerNetwork {
    pub(crate) fn new(
        hosts: Arc<[AllowedHost]>,
        names: Arc<[AllowedIpName]>,
        sockets: SocketAddrCheck,
        gate: EgressAddressGate,
        released: Arc<AtomicBool>,
        caller: super::egress_credential::EgressCaller<'_>,
        quota: super::quota::GuestConnectionQuota,
    ) -> Self {
        Self {
            namespace: Arc::from(caller.namespace()),
            owner: caller.owner().cloned(),
            quota,
            hosts,
            names,
            sockets,
            gate,
            released,
        }
    }

    pub(crate) fn active(&self) -> bool {
        !self.released.load(Ordering::SeqCst)
    }

    pub(crate) fn authorize(&self, uri: &http::Uri, raw: bool) -> anyhow::Result<()> {
        anyhow::ensure!(self.active(), "the calling workload has stopped");
        anyhow::ensure!(
            self.hosts.iter().any(|host| host.matches(uri)),
            "the component does not grant this destination"
        );
        if let Some(addrs) = uri.host().and_then(|host| {
            super::http_client::http_loopback_addrs(host, uri.port_u16().unwrap_or(443))
        }) {
            if raw {
                for addr in addrs {
                    self.check_raw_address(addr)?;
                }
            } else {
                anyhow::ensure!(
                    self.hosts.iter().any(|host| host.grants_http_loopback(uri)),
                    "the component does not grant HTTP loopback"
                );
            }
        } else if let Some(addr) = uri.host().and_then(|host| {
            super::http_client::host_loopback_addr(host, uri.port_u16().unwrap_or(443))
        }) {
            self.check_raw_address(addr)?;
        }
        Ok(())
    }

    pub(crate) fn check_raw_address(&self, addr: std::net::SocketAddr) -> anyhow::Result<()> {
        anyhow::ensure!(self.active(), "the calling workload has stopped");
        if addr.ip().to_canonical().is_loopback() {
            let sentinel = std::net::SocketAddr::new(
                crate::sockets::internal_names::HOST_SENTINEL.into(),
                addr.port(),
            );
            let allowed = self.sockets.check(sentinel, SocketAddrUse::TcpConnect)?;
            anyhow::ensure!(
                allowed.plane == Plane::Host
                    && allowed.addr.port() == addr.port()
                    && allowed.addr.ip().is_loopback(),
                "the component does not grant this loopback port"
            );
            self.gate.check_host_loopback(addr)?;
        } else {
            self.gate.filter([addr])?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::sockets::policy::{EgressMode, GuestKind, SocketPolicy};

    fn network(host: &str, ports: &[u16]) -> CallerNetwork {
        let policy = SocketPolicy {
            host_loopback_enabled: true,
            host_loopback: ports
                .iter()
                .map(|port| super::super::allowed_loopback::AllowedLoopbackPort::tcp(*port))
                .collect(),
            egress_mode: EgressMode::Count,
            ..SocketPolicy::for_kind(GuestKind::Component)
        };
        let gate = EgressAddressGate::from_socket_policy(&policy);
        CallerNetwork::new(
            Arc::from([host.parse().unwrap()]),
            Arc::from([]),
            SocketAddrCheck::new(move |addr, reason| policy.decide(reason, addr)),
            gate,
            Arc::new(AtomicBool::new(false)),
            super::super::egress_credential::EgressCaller::new(
                "caller",
                "test",
                None,
                Some("component"),
            ),
            super::super::quota::GuestConnectionQuota::new(Default::default(), None),
        )
    }

    #[test]
    fn resolved_loopback_still_needs_the_callers_raw_port_grant() -> anyhow::Result<()> {
        let without_port = network("tls://endpoint.test:443", &[]);
        without_port.authorize(&"tls://endpoint.test:443".parse()?, true)?;
        for address in ["127.0.0.1:443", "[::1]:443", "[::ffff:127.0.0.1]:443"] {
            assert!(without_port.check_raw_address(address.parse()?).is_err());
            assert!(
                network("tls://endpoint.test:443", &[443])
                    .check_raw_address(address.parse()?)
                    .is_ok()
            );
        }
        Ok(())
    }

    #[test]
    fn http_loopback_needs_an_explicit_url_and_release_removes_authority() -> anyhow::Result<()> {
        let wildcard = network("*", &[443]);
        let uri = "https://127.0.0.1:443".parse()?;
        assert!(wildcard.authorize(&uri, false).is_err());
        let explicit = network("https://127.0.0.1:443", &[]);
        explicit.authorize(&uri, false)?;
        explicit.released.store(true, Ordering::SeqCst);
        assert!(explicit.authorize(&uri, false).is_err());
        Ok(())
    }

    #[test]
    fn host_internal_loopback_requires_the_callers_port_grant() -> anyhow::Result<()> {
        let uri = "https://host.wasmcloud.internal:8443".parse()?;
        let without_port = network("*", &[]);
        assert!(without_port.authorize(&uri, false).is_err());

        let with_port = network("*", &[8443]);
        with_port.authorize(&uri, false)?;
        Ok(())
    }
}
