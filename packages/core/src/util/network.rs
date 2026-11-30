//! Network address classification helpers for local-network-only enforcement.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Returns `true` when `ip` belongs to a local-network, link-local, or loopback
/// range, rejecting public WAN, multicast, and unspecified addresses.
///
/// Allowed ranges:
/// - IPv4 loopback (`127.0.0.0/8`)
/// - IPv4 private / RFC 1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`)
/// - IPv4 link-local (`169.254.0.0/16`)
/// - IPv6 loopback (`::1`)
/// - IPv6 link-local (`fe80::/10`)
/// - IPv6 unique local / ULA (`fc00::/7`)
/// - IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) unwrapping to the IPv4 rules
pub fn is_local_network_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_local_v4(v4),
        IpAddr::V6(v6) => is_local_v6(v6),
    }
}

fn is_local_v4(v4: Ipv4Addr) -> bool {
    v4.is_loopback() || v4.is_private() || v4.is_link_local()
}

fn is_local_v6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_local_v4(v4);
    }

    if v6.is_loopback() {
        return true;
    }

    let first_hextet = v6.segments()[0];
    let is_link_local = (first_hextet & 0xffc0) == 0xfe80;
    let is_unique_local = (first_hextet & 0xfe00) == 0xfc00;
    is_link_local || is_unique_local
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn allows_loopback_addresses() {
        assert!(is_local_network_ip(parse("127.0.0.1")));
        assert!(is_local_network_ip(parse("127.255.255.254")));
        assert!(is_local_network_ip(parse("::1")));
        assert!(is_local_network_ip(parse("::ffff:127.0.0.1")));
    }

    #[test]
    fn allows_rfc1918_and_ipv4_link_local() {
        assert!(is_local_network_ip(parse("10.0.0.1")));
        assert!(is_local_network_ip(parse("10.255.255.254")));
        assert!(is_local_network_ip(parse("172.16.0.1")));
        assert!(is_local_network_ip(parse("172.31.255.254")));
        assert!(is_local_network_ip(parse("192.168.0.1")));
        assert!(is_local_network_ip(parse("192.168.255.254")));
        assert!(is_local_network_ip(parse("169.254.1.1")));
    }

    #[test]
    fn allows_ipv6_link_local_and_ula() {
        assert!(is_local_network_ip(parse("fe80::1")));
        assert!(is_local_network_ip(parse("febf:ffff:ffff:ffff::1")));
        assert!(is_local_network_ip(parse("fc00::1")));
        assert!(is_local_network_ip(parse("fd12:3456:789a::1")));
    }

    #[test]
    fn unwraps_ipv4_mapped_ipv6() {
        assert!(is_local_network_ip(parse("::ffff:192.168.1.10")));
        assert!(is_local_network_ip(parse("::ffff:10.0.0.5")));
        assert!(is_local_network_ip(parse("::ffff:172.16.0.5")));
        assert!(is_local_network_ip(parse("::ffff:169.254.10.20")));

        assert!(!is_local_network_ip(parse("::ffff:8.8.8.8")));
        assert!(!is_local_network_ip(parse("::ffff:0.0.0.0")));
        assert!(!is_local_network_ip(parse("::ffff:224.0.0.167")));
    }

    #[test]
    fn rejects_public_wan_multicast_and_unspecified() {
        assert!(!is_local_network_ip(parse("8.8.8.8")));
        assert!(!is_local_network_ip(parse("1.1.1.1")));
        assert!(!is_local_network_ip(parse("172.15.255.255")));
        assert!(!is_local_network_ip(parse("172.32.0.1")));
        assert!(!is_local_network_ip(parse("192.167.1.1")));
        assert!(!is_local_network_ip(parse("0.0.0.0")));
        assert!(!is_local_network_ip(parse("224.0.0.167")));
        assert!(!is_local_network_ip(parse("255.255.255.255")));

        assert!(!is_local_network_ip(parse("::")));
        assert!(!is_local_network_ip(parse("2001:4860:4860::8888")));
        assert!(!is_local_network_ip(parse("ff02::1")));
        assert!(!is_local_network_ip(parse("ff12::fd3a:e420")));
        assert!(!is_local_network_ip(parse("fec0::1")));
    }
}
