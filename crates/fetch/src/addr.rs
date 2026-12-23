//! The address table: which IPs and names a [`crate::PublicFetcher`] may never
//! reach. One table for the URL check, the connect-time resolver and the raw
//! TCP dialer, so they cannot disagree.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// IPv4 in a private / loopback / link-local / reserved / CGNAT /
/// documentation range. Written out rather than leaning on `Ipv4Addr::is_*`
/// because `is_shared` (CGNAT), `is_benchmarking` and `is_reserved` are still
/// unstable.
pub fn is_private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    match (a, b, c) {
        (10, ..) => true,           // 10.0.0.0/8
        (127, ..) => true,          // loopback
        (0, ..) => true,            // 0.0.0.0/8 "this host" / unspecified
        (169, 254, _) => true,      // link-local incl. cloud metadata
        (172, 16..=31, _) => true,  // 172.16.0.0/12
        (192, 168, _) => true,      // 192.168.0.0/16
        (192, 0, 0) => true,        // IETF protocol assignments 192.0.0.0/24
        (192, 0, 2) => true,        // TEST-NET-1
        (192, 88, 99) => true,      // 6to4 relay anycast 192.88.99.0/24
        (198, 18 | 19, _) => true,  // benchmarking 198.18.0.0/15
        (198, 51, 100) => true,     // TEST-NET-2
        (203, 0, 113) => true,      // TEST-NET-3
        (100, 64..=127, _) => true, // CGNAT 100.64.0.0/10
        (224..=255, ..) => true,    // multicast + reserved + broadcast
        _ => false,
    }
}

/// IPv6 loopback, unspecified, multicast, unique-local, link-local, site-local,
/// documentation, and every form that embeds an IPv4 target: v4-mapped,
/// v4-compatible, IPv4-translated (`::ffff:0:a.b.c.d`), NAT64 (well-known
/// `64:ff9b::/96` and local-use `64:ff9b:1::/48`, refused whole: a NAT64
/// gateway would reach the embedded v4), 6to4 (`2002::/16`) and Teredo
/// (`2001::/32`) when the embedded v4 is private.
pub fn is_private_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    // ::ffff:a.b.c.d and the deprecated ::a.b.c.d both decay to their v4 range.
    if let Some(v4) = ip.to_ipv4() {
        return is_private_v4(v4);
    }
    let s = ip.segments();
    let low_v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    // IPv4-translated ::ffff:0:a.b.c.d (RFC 2765 SIIT).
    if s[..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0 {
        return is_private_v4(low_v4);
    }
    // 6to4: 2002:AABB:CCDD::/48 routes to the v4 address AA.BB.CC.DD.
    if s[0] == 0x2002 {
        let v4 = Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
        return is_private_v4(v4);
    }
    // Teredo 2001:0::/32: the client v4 is the low 32 bits, bit-inverted.
    if s[0] == 0x2001 && s[1] == 0 {
        let o = low_v4.octets();
        return is_private_v4(Ipv4Addr::new(!o[0], !o[1], !o[2], !o[3]));
    }
    (s[0] & 0xff00) == 0xff00                 // multicast ff00::/8
        || (s[0] & 0xfe00) == 0xfc00          // unique-local fc00::/7
        || (s[0] & 0xffc0) == 0xfe80          // link-local fe80::/10
        || (s[0] & 0xffc0) == 0xfec0          // site-local fec0::/10 (deprecated)
        || (s[0] == 0x0064 && s[1] == 0xff9b) // NAT64 64:ff9b::/96 and 64:ff9b:1::/48
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation 2001:db8::/32
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => is_private_v6(v6),
    }
}

/// A single-label name (`recommender`, `localhost`) is compose/service DNS, and
/// `.local` / `.internal` / `.localhost` / `.lan` / `.home.arpa` are LAN
/// suffixes: never a public host. The trailing-dot FQDN form is stripped first
/// so `localhost.` cannot slip past the dot test.
pub fn is_internal_hostname(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h.is_empty()
        || h == "localhost"
        || !h.contains('.')
        || [".local", ".internal", ".localhost", ".lan", ".home.arpa"]
            .iter()
            .any(|s| h.ends_with(s))
}

/// This machine's address on the home network, to print for a person.
/// Connecting a UDP socket sends nothing; it only makes the OS pick the
/// outbound interface (192.0.2.1 is a documentation address).
pub fn lan_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }
    fn v6(s: &str) -> Ipv6Addr {
        s.parse().unwrap()
    }

    #[test]
    fn v4_range_table() {
        for blocked in [
            "10.0.0.1",
            "127.0.0.1",
            "127.255.255.254",
            "0.0.0.0",
            "169.254.169.254", // cloud metadata
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "192.0.0.1",
            "192.0.2.9",
            "192.88.99.1",
            "198.18.0.1",
            "198.19.255.1",
            "198.51.100.7",
            "203.0.113.7",
            "100.64.0.1",
            "100.127.255.255",
            "224.0.0.1",
            "239.255.255.250",
            "255.255.255.255",
        ] {
            assert!(is_private_v4(v4(blocked)), "{blocked} should be blocked");
        }
        for allowed in [
            "8.8.8.8",
            "1.1.1.1",
            "172.15.0.1",
            "172.32.0.1",
            "192.169.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "198.20.0.1",
            "223.255.255.255",
        ] {
            assert!(!is_private_v4(v4(allowed)), "{allowed} should be allowed");
        }
    }

    #[test]
    fn v6_range_table() {
        for blocked in [
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "febf::1",
            "fec0::1",
            "feff::1",
            "ff02::1",
            "ff0e::1",
            "2001:db8::1",
            "64:ff9b::7f00:1",
            "64:ff9b::808:808", // NAT64 refused whole
            "64:ff9b:1::a00:1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0:10.0.0.1",
            "::10.0.0.1",
            "2002:7f00:1::1",                       // 6to4 of 127.0.0.1
            "2002:c0a8:101::1",                     // 6to4 of 192.168.1.1
            "2002:a9fe:a9fe::1",                    // 6to4 of 169.254.169.254
            "2001:0:4136:e378:8000:63bf:f5ff:fffe", // Teredo client 10.0.0.1
        ] {
            assert!(is_private_v6(v6(blocked)), "{blocked} should be blocked");
        }
        for allowed in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
            "2002:808:808::1", // 6to4 of 8.8.8.8
        ] {
            assert!(!is_private_v6(v6(allowed)), "{allowed} should be allowed");
        }
    }

    #[test]
    fn bare_and_lan_hostnames_are_internal() {
        for h in [
            "localhost",
            "LOCALHOST",
            "localhost.", // trailing-dot FQDN form
            "recommender",
            "media-core",
            "nas.local",
            "metadata.internal",
            "a.localhost",
            "plex.lan",
            "printer.home.arpa.",
            "",
        ] {
            assert!(is_internal_hostname(h), "{h} should be internal");
        }
        for h in ["feeds.megaphone.fm", "example.com", "a.b.example.co.uk."] {
            assert!(!is_internal_hostname(h), "{h} should be public");
        }
    }
}
