//! Connect-time pinning: the resolver reqwest dials from IS the address check.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

use crate::error::Blocked;
use crate::{addr, seam_exempt};

pub type LookupFuture = Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send>>;

/// A name lookup. Production has exactly one ([`System`]); tests script one.
pub trait Lookup: Send + Sync + 'static {
    fn lookup(&self, host: String) -> LookupFuture;
}

/// The OS resolver (getaddrinfo on a blocking thread, via tokio).
pub struct System;

impl Lookup for System {
    fn lookup(&self, host: String) -> LookupFuture {
        Box::pin(async move {
            Ok(tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .map(|a| a.ip())
                .collect())
        })
    }
}

/// Look `host` up ONCE and return its records only if every one of them is
/// public. Whoever connects must connect to the returned addresses and never
/// resolve the name again: that is the whole pin.
pub async fn checked(lookup: &dyn Lookup, host: &str) -> Result<Vec<IpAddr>, Blocked> {
    if addr::is_internal_hostname(host) {
        return Err(Blocked::InternalName(host.to_string()));
    }
    let ips = lookup
        .lookup(host.to_string())
        .await
        .map_err(|e| Blocked::DnsFailed {
            host: host.to_string(),
            error: e.to_string(),
        })?;
    if ips.is_empty() {
        return Err(Blocked::NoRecords(host.to_string()));
    }
    // One private record refuses the whole answer: no "try the public one
    // first" for an attacker to race, and no fallback address left unchecked.
    if let Some(ip) = ips
        .iter()
        .find(|ip| addr::is_private_ip(**ip) && !seam_exempt(**ip, None))
    {
        return Err(Blocked::ResolvesPrivate {
            host: host.to_string(),
            ip: *ip,
        });
    }
    Ok(ips)
}

/// reqwest's resolver for a `PublicFetcher`.
pub(crate) struct Pinned {
    lookup: Arc<dyn Lookup>,
}

impl Pinned {
    pub(crate) fn new(lookup: Arc<dyn Lookup>) -> Self {
        Pinned { lookup }
    }
}

impl reqwest::dns::Resolve for Pinned {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let lookup = self.lookup.clone();
        Box::pin(async move {
            let ips = checked(lookup.as_ref(), name.as_str()).await?;
            // reqwest fills in the port; hyper dials only these.
            let addrs: reqwest::dns::Addrs =
                Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}
