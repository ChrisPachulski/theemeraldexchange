//! The tenant id type lives inside `db` so that only `db` can construct one.

/// The id of one customer (tenant). The field is private and there is no
/// public constructor, so client input can never become a `TenantId`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantId(String);

impl TenantId {
    /// Only the `db` module (which read the value from the `tenants` table)
    /// may mint one.
    pub(super) fn from_db(raw: String) -> Self {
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

