//! The pre-flight check for an untrusted URL this process does NOT fetch
//! itself, such as one handed to ffmpeg.
//!
//! Anything Rust fetches goes through `emerald_fetch::PublicFetcher`, which
//! needs no separate guard: the address it checks is the address it connects
//! to, on every redirect hop. The check here uses the same address table, but
//! whoever opens the URL afterwards resolves the name again, so it is only a
//! first refusal; the connection itself must still go through a pinned dialer
//! (iptv's egress proxy, `emerald_fetch::tcp::connect_public`).

use emerald_fetch::{Url, check_public_url, resolve};

/// Refuse anything that is not an http(s) URL of a public address: the
/// scheme, an IP literal in any spelling, a bare or LAN name, or a name with
/// ANY private record.
pub async fn guard_url(url: &Url) -> Result<(), String> {
    check_public_url(url).map_err(|e| e.to_string())?;
    match url.domain() {
        Some(name) => resolve::checked(&resolve::System, name)
            .await
            .map(drop)
            .map_err(|e| e.to_string()),
        // An IP literal: the URL check decided it.
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every case here is decided from the URL alone — no DNS, no socket — so
    /// the whole test is instant even though `guard_url` can resolve.
    #[tokio::test]
    async fn guard_url_rejects_without_touching_the_network() {
        for bad in [
            "file:///etc/passwd",
            "gopher://example.com/x",
            "http://127.0.0.1:1/x",
            "http://2130706433/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:8080/x",
            "http://[::ffff:10.0.0.5]/x",
            "http://localhost/feed.xml",
            "http://recommender:8080/feed.xml",
            "http://nas.local/feed.xml",
            "http://10.0.0.7/feed.xml",
        ] {
            let url = Url::parse(bad).unwrap();
            assert!(
                guard_url(&url).await.is_err(),
                "{bad} should have been blocked"
            );
        }
        assert_eq!(
            guard_url(&Url::parse("http://8.8.8.8/x").unwrap()).await,
            Ok(())
        );
    }
}
