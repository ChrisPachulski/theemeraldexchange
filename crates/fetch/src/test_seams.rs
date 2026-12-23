//! Test seams. Compiled only for this crate's own tests or with the
//! `test-seams` feature, which only `[dev-dependencies]` may enable.
//!
//! Service tests serve fake CDNs and feeds from 127.0.0.1 listeners, which the
//! public check correctly refuses. A test names the exact listener it wants
//! treated as a public host; everything else on loopback stays refused, so the
//! "redirect to loopback is blocked" tests keep meaning what they say.

use std::net::{IpAddr, SocketAddr};
use std::sync::RwLock;

pub use crate::resolve::{Lookup, LookupFuture};

static PUBLIC: RwLock<Vec<(IpAddr, Option<u16>)>> = RwLock::new(Vec::new());

/// Treat the listener at `addr` (ip AND port) as a public host.
pub fn treat_as_public(addr: SocketAddr) {
    PUBLIC.write().unwrap().push((addr.ip(), Some(addr.port())));
}

/// `treat_as_public` for a `http://127.0.0.1:port[/..]` base URL.
pub fn treat_url_as_public(base: &str) {
    let url = crate::Url::parse(base).expect("test base URL parses");
    let ip: IpAddr = url
        .host_str()
        .unwrap()
        .trim_matches(['[', ']'])
        .parse()
        .expect("test base URL is an IP literal");
    treat_as_public(SocketAddr::new(ip, url.port_or_known_default().unwrap()));
}

/// Undo [`treat_url_as_public`]: the list outlives the server that registered a
/// port, and the system hands freed ports out again.
pub fn treat_url_as_private(base: &str) {
    let port = crate::Url::parse(base)
        .expect("test base URL parses")
        .port_or_known_default();
    PUBLIC.write().unwrap().retain(|(_, p)| *p != port);
}

/// Treat `ip` as public when it is a DNS answer (which has no port to match).
/// Written in a URL it stays refused. For scripted-resolver tests.
pub fn treat_ip_as_public(ip: IpAddr) {
    PUBLIC.write().unwrap().push((ip, None));
}

pub(crate) fn exempt(ip: IpAddr, port: Option<u16>) -> bool {
    PUBLIC
        .read()
        .unwrap()
        .iter()
        .any(|(i, p)| *i == ip && *p == port)
}
