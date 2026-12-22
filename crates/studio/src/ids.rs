//! Identifiers. Every id is server-generated, random and non-sequential, so
//! ids cannot be enumerated. A [`TenantId`] cannot be built outside the `db`
//! module: the only ways to get one are host resolution and the platform
//! operator's tenant functions.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// The id of one customer (tenant). The field is private and there is no
/// public constructor, so client input can never become a `TenantId`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantId(String);

impl TenantId {
    /// Only the `db` module (which read the value from the `tenants` table)
    /// may mint one.
    pub(in crate::db) fn from_db(raw: String) -> Self {
        TenantId(raw)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for TenantId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TenantId({})", self.0)
    }
}

impl std::fmt::Display for TenantId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `<prefix>_<22 url-safe chars>`: 128 random bits.
pub fn new_id(prefix: &str) -> String {
    format!(
        "{prefix}_{}",
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>())
    )
}

/// 256 random bits, url-safe. Used for session, CSRF and claim tokens.
pub fn new_secret_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// True for the shape [`new_id`] produces (and nothing that could be a path).
pub fn is_safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// UTC day `YYYY-MM-DD` for a unix timestamp (civil-from-days, no chrono).
pub fn utc_day(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_safe_and_distinct() {
        let a = new_id("v");
        let b = new_id("v");
        assert_ne!(a, b);
        assert!(is_safe_id(&a));
        assert!(!is_safe_id("../x"));
        assert!(!is_safe_id(""));
        assert!(!is_safe_id("a/b"));
        assert!(!is_safe_id("a\0b"));
    }

    #[test]
    fn utc_day_known_values() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(951_782_400), "2000-02-29");
        assert_eq!(utc_day(1_798_761_599), "2026-12-31");
    }
}
