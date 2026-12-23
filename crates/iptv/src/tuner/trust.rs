//! The addresses a known tuner is reached at.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use emerald_fetch::Url;

use crate::egress::authority;

/// The `host[:port]` authorities of known tuner devices: each device's HTTP
/// API and its stream port, as its own discover.json and lineup report them.
/// A stream is only ever read from one of them. An authority is an exact match,
/// so trusting `10.0.0.5:5004` says nothing about `10.0.0.5:22` or `10.0.0.6`.
#[derive(Clone, Default)]
pub struct DeviceTrust(Arc<RwLock<HashSet<String>>>);

impl DeviceTrust {
    /// Replace the whole set (the registry reloads it from `tuner_devices`).
    pub fn replace(&self, authorities: impl IntoIterator<Item = String>) {
        *self.0.write().unwrap() = authorities.into_iter().filter(|a| !a.is_empty()).collect();
    }

    /// True for a plain-http URL whose authority is a known device's.
    pub fn allows(&self, url: &Url) -> bool {
        url.scheme() == "http" && self.0.read().unwrap().contains(&authority(url))
    }

    pub fn list(&self) -> Vec<String> {
        let mut v: Vec<String> = self.0.read().unwrap().iter().cloned().collect();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tuner_is_known_by_its_exact_address_over_plain_http() {
        let trust = DeviceTrust::default();
        let known = |u: &str| trust.allows(&Url::parse(u).unwrap());
        assert!(!known("http://tuner.test:5004/auto/v5.1"));
        trust.replace(["tuner.test:5004".into(), String::new()]);
        assert!(known("http://tuner.test:5004/auto/v5.1"));
        for other in [
            "http://tuner.test/auto/v5.1",
            "http://tuner.test:22/",
            "http://other.test:5004/",
            "https://tuner.test:5004/",
        ] {
            assert!(!known(other), "{other}");
        }
        trust.replace([]);
        assert!(!known("http://tuner.test:5004/auto/v5.1"));
    }
}
