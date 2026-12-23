//! The caller's address at the configured proxy trust boundary. Port of
//! services/clientAddress.ts (its socket fallback had no caller).

use std::net::{IpAddr, Ipv6Addr};

use axum::http::HeaderMap;

/// `(source, address)` from CF-Connecting-IP, then True-Client-IP, only when
/// TRUST_CLIENT_IP_HEADERS says the proxy in front sets them. X-Forwarded-For
/// is never read: picking a safe hop needs a validated proxy chain.
pub(crate) fn trusted(
    headers: &HeaderMap,
    trust_proxy_headers: bool,
) -> Option<(&'static str, &str)> {
    if !trust_proxy_headers {
        return None;
    }
    let forwarded = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|a| !a.is_empty())
    };
    forwarded("cf-connecting-ip")
        .map(|a| ("cf", a))
        .or_else(|| forwarded("true-client-ip").map(|a| ("true-client", a)))
}

/// The network a trusted client address is on: an IPv4 address, or an IPv6
/// /64 (the block one household gets). None when the address is untrusted,
/// absent or not an address.
pub(crate) fn network(headers: &HeaderMap, trust_proxy_headers: bool) -> Option<String> {
    let (_, address) = trusted(headers, trust_proxy_headers)?;
    Some(match address.parse::<IpAddr>().ok()?.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_network_is_an_ipv4_address_or_an_ipv6_64() {
        let of = |v: &str, trust| {
            let mut h = HeaderMap::new();
            h.insert("cf-connecting-ip", v.parse().unwrap());
            network(&h, trust)
        };
        assert_eq!(of("198.51.100.7", true).as_deref(), Some("198.51.100.7"));
        assert_eq!(of("::ffff:198.51.100.7", true), of("198.51.100.7", true));
        assert_eq!(of("2001:db8:1:2::9", true), of("2001:db8:1:2:f::1", true));
        assert_ne!(of("2001:db8:1:3::9", true), of("2001:db8:1:2::9", true));
        assert_eq!(of("nonsense", true), None);
        assert_eq!(of("198.51.100.7", false), None);
        assert_eq!(network(&HeaderMap::new(), true), None);
    }

    #[test]
    fn proxy_headers_are_read_only_when_trusted() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "203.0.113.9".parse().unwrap());
        h.insert("true-client-ip", " 198.51.100.7 ".parse().unwrap());
        assert_eq!(trusted(&h, false), None);
        assert_eq!(trusted(&h, true), Some(("true-client", "198.51.100.7")));
        h.insert("cf-connecting-ip", "198.51.100.20".parse().unwrap());
        assert_eq!(trusted(&h, true), Some(("cf", "198.51.100.20")));
        h.insert("cf-connecting-ip", "  ".parse().unwrap());
        assert_eq!(trusted(&h, true), Some(("true-client", "198.51.100.7")));
        h.remove("true-client-ip");
        assert_eq!(trusted(&h, true), None);
    }
}
