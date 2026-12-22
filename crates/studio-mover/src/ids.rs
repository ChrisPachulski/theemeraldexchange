//! Deterministic identifiers.
//!
//! The same tenant, kind and source key always give the same id, on any
//! machine and in any run, so a second pass updates instead of duplicating.

use sha2::{Digest, Sha256};

const NAMESPACE: &str = "emerald-studio/mover/v1";

/// Stable id: `<prefix>_<24 hex>` from SHA-256 of namespace, tenant, kind, key.
pub fn stable_id(prefix: &str, tenant: &str, kind: &str, key: &str) -> String {
    let mut h = Sha256::new();
    for part in [NAMESPACE, tenant, kind, key] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    let d = h.finalize();
    let mut s = String::with_capacity(prefix.len() + 25);
    s.push_str(prefix);
    s.push('_');
    for b in &d[..12] {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Result of reading a source id cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceId {
    /// A usable id in canonical form.
    Ok(String),
    /// Nothing there.
    Empty,
    /// Scientific notation: digits were lost by a spreadsheet.
    Scientific,
    /// Something else that cannot be an id.
    Invalid,
}

/// Canonical form of a numeric source id: leading zeros and a trailing `.0`
/// are dropped (`00123`, `123.0` and `123` are the same id). Scientific
/// notation is refused because digits have been rounded away.
pub fn canon_id(raw: &str) -> SourceId {
    let s = crate::dates::clean_cell(raw);
    if s.is_empty() || s.eq_ignore_ascii_case("null") || s.eq_ignore_ascii_case("nil") {
        return SourceId::Empty;
    }
    let s = s.strip_prefix('#').unwrap_or(s);
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let t = s.trim_start_matches('0');
        if s.len() > 30 {
            return SourceId::Invalid;
        }
        return SourceId::Ok(if t.is_empty() { "0".into() } else { t.into() });
    }
    if let Some((int, frac)) = s.split_once('.')
        && !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && !frac.is_empty()
        && frac.bytes().all(|b| b == b'0')
    {
        return canon_id(int);
    }
    let up = s.to_ascii_uppercase();
    if let Some((mant, exp)) = up.split_once('E')
        && !mant.is_empty()
        && mant
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b',')
        && !exp.is_empty()
        && exp
            .trim_start_matches(['+', '-'])
            .bytes()
            .all(|b| b.is_ascii_digit())
        && !exp.trim_start_matches(['+', '-']).is_empty()
    {
        return SourceId::Scientific;
    }
    SourceId::Invalid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(canon_id(" 00123 "), SourceId::Ok("123".into()));
        assert_eq!(canon_id("123.0"), SourceId::Ok("123".into()));
        assert_eq!(canon_id("=\"00123\""), SourceId::Ok("123".into()));
        assert_eq!(canon_id("1.23457E+11"), SourceId::Scientific);
        assert_eq!(canon_id("abc"), SourceId::Invalid);
        assert_eq!(canon_id(""), SourceId::Empty);
        let a = stable_id("mem", "t1", "member", "123");
        assert_eq!(a, stable_id("mem", "t1", "member", "123"));
        assert_ne!(a, stable_id("mem", "t2", "member", "123"));
        assert_eq!(a.len(), 28);
    }
}
