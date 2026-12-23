//! What a guest with egress reaches: the public internet, and nothing else. Both hosts go by this
//! list, Linux with its packet filter, macOS in the VM host's own network.

use std::net::Ipv4Addr;

/// What `nat` egress never reaches, as address and prefix length: link-local (cloud metadata services
/// at `169.254.169.254`), Azure's WireServer (`168.63.129.16`, its guest agent's channel, on a
/// public address), the RFC 1918 private ranges (the LAN, Docker bridges, a cloud VPC),
/// carrier-grade NAT (`100.64.0.0/10`, Tailscale), loopback, "this network" (`0.0.0.0/8`), the
/// IETF protocol assignments (`192.0.0.0/24`), multicast and the reserved range with the
/// broadcast address. A guest's internet is the public internet only (the ITs' mock network,
/// `198.18.0.0/15`, stays reachable: it is benchmarking space, not a host's).
pub const NAT_BLOCKED: [(Ipv4Addr, u8); 11] = [
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(168, 63, 129, 16), 32),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// Whether `ip` lies in a range `nat` egress never reaches ([`NAT_BLOCKED`]).
pub fn nat_blocked(ip: Ipv4Addr) -> bool {
    NAT_BLOCKED.iter().any(|(net, len)| {
        let mask = u32::MAX << (32 - len);
        ip.to_bits() & mask == net.to_bits()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nat_blocked_covers_metadata_private_cgnat_loopback_and_special_ranges_only() {
        for ip in [
            "169.254.169.254",
            "10.0.0.1",
            "10.201.3.1",
            "172.16.0.1",
            "172.17.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "168.63.129.16",
            "0.0.0.0",
            "192.0.0.170",
            "224.0.0.251",
            "239.255.255.250",
            "255.255.255.255",
        ] {
            assert!(nat_blocked(ip.parse().unwrap()), "{ip}");
        }
        // The public internet and the ITs' mock network (198.18.0.0/15, on the host's INPUT).
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "198.18.0.53",
            "192.169.0.1",
            "168.63.129.17",
            "192.0.2.1",
            "223.255.255.255",
        ] {
            assert!(!nat_blocked(ip.parse().unwrap()), "{ip}");
        }
        for (net, len) in NAT_BLOCKED {
            let mask = u32::MAX << (32 - len);
            assert_eq!(net.to_bits() & !mask, 0, "{net}/{len}");
        }
    }
}
