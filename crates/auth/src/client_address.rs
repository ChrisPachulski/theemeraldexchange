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

/// The client's rate-limit bucket: its trusted address, an IPv6 client being
/// its /64, the block one subscriber controls. A value that is no address gets
/// one bucket shared by all such values.
pub(crate) fn bucket(headers: &HeaderMap, trust_proxy_headers: bool) -> Option<String> {
    let (_, address) = trusted(headers, trust_proxy_headers)?;
    Some(
        match address.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
            Ok(IpAddr::V4(v4)) => v4.to_string(),
            Ok(IpAddr::V6(v6)) => {
                let [a, b, c, d, ..] = v6.segments();
                format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
            }
            Err(_) => "unparsed".into(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_headers_are_read_only_when_trusted() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "203.0.113.9".parse().unwrap());
        h.insert("true-client-ip", " 198.51.100.7 ".parse().unwrap());
        assert_eq!(bucket(&h, false), None);
        assert_eq!(bucket(&h, true).as_deref(), Some("198.51.100.7"));
        h.insert("cf-connecting-ip", "198.51.100.20".parse().unwrap());
        assert_eq!(bucket(&h, true).as_deref(), Some("198.51.100.20"));
        h.insert("cf-connecting-ip", "  ".parse().unwrap());
        assert_eq!(bucket(&h, true).as_deref(), Some("198.51.100.7"));
        h.remove("true-client-ip");
        assert_eq!(bucket(&h, true), None);
    }

    #[test]
    fn an_ipv6_client_is_its_64_and_junk_shares_one_bucket() {
        let of = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert("cf-connecting-ip", v.parse().unwrap());
            bucket(&h, true).unwrap()
        };
        assert_eq!(of("2001:db8:1:2::1"), "2001:db8:1:2::/64");
        assert_eq!(of("2001:DB8:1:2:ffff:1:2:3"), "2001:db8:1:2::/64");
        assert_ne!(of("2001:db8:1:3::1"), of("2001:db8:1:2::1"));
        assert_eq!(of("::ffff:198.51.100.7"), "198.51.100.7");
        assert_eq!(of("nonsense-1"), of("nonsense-2"));
    }
}
