#![no_main]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use wash_runtime::host::egress_policy::{EgressAddressPolicy, EgressExemption};
use wash_runtime_fuzz::fuzz_target;

/// Cloud metadata endpoints, which no exemption may open.
const METADATA: [&str; 4] = [
    "169.254.169.254",
    "fd00:ec2::254",
    "168.63.129.16",
    "100.100.100.200",
];

fn check(addr: IpAddr, exemptions: &Arc<[EgressExemption]>) {
    for deny_special in [false, true] {
        for allow_private in [false, true] {
            for allow_metadata in [false, true] {
                let policy = EgressAddressPolicy {
                    deny_special,
                    allow_private,
                    allow_metadata,
                    exemptions: Arc::clone(exemptions),
                };
                let permitted = policy.permits(addr);
                assert_eq!(permitted, policy.permits(addr.to_canonical()));
                if let IpAddr::V4(v4) = addr {
                    assert_eq!(permitted, policy.permits(v4.to_ipv6_mapped().into()));
                }
                if !deny_special && allow_private && allow_metadata {
                    assert!(permitted);
                }
                // Whatever the exemptions, metadata needs its own flag, and the
                // machine's loopback stays closed under the special ranges.
                let canonical = addr.to_canonical();
                if !allow_metadata
                    && METADATA
                        .iter()
                        .any(|m| m.parse::<IpAddr>().unwrap() == canonical)
                {
                    assert!(!permitted);
                }
                if deny_special && (canonical.is_loopback() || canonical.is_unspecified()) {
                    assert!(!permitted);
                }
            }
        }
    }
}

/// Exemptions drawn from the input: an address and a prefix length each, kept
/// only where they parse, as the CLI would.
fn exemptions(data: &[u8]) -> Arc<[EgressExemption]> {
    data.chunks_exact(5)
        .take(4)
        .filter_map(|chunk| {
            let addr = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let prefix = chunk[4] % 33;
            let network =
                u32::from(addr) & u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            format!("{}/{prefix}", Ipv4Addr::from(network)).parse().ok()
        })
        .collect()
}

fuzz_target!(|data: &[u8]| {
    let exempt = exemptions(data.get(16..).unwrap_or_default());
    if let Some(octets) = data.get(..4) {
        check(
            Ipv4Addr::from(<[u8; 4]>::try_from(octets).unwrap()).into(),
            &exempt,
        );
    }
    if let Some(octets) = data.get(..16) {
        check(
            Ipv6Addr::from(<[u8; 16]>::try_from(octets).unwrap()).into(),
            &exempt,
        );
    }
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(addr) = text.parse::<IpAddr>() {
            check(addr, &exempt);
        }
        // Parsing an exemption from arbitrary text never panics.
        let _ = text.parse::<EgressExemption>();
    }
});
