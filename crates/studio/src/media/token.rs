//! Signed playback tokens.
//!
//! `base64url(payload) "." base64url(HMAC-SHA256(tenant_key, payload))` with
//! `payload = v1|<tenant>|<video>|<member>|<expiry>`. The signing key is
//! derived per tenant from the server secret, so a token minted for tenant A
//! does not even verify on tenant B, before the tenant field is compared.

use crate::ids::TenantId;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackClaims {
    pub video_id: String,
    /// The member's user id, or `anon` for a free title watched signed out.
    pub member: String,
    pub expires_at: i64,
}

fn tenant_key(secret: &[u8; 32], tenant: &TenantId) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac key");
    mac.update(b"studio-playback-v1|");
    mac.update(tenant.as_str().as_bytes());
    mac.finalize().into_bytes().into()
}

pub fn sign(secret: &[u8; 32], tenant: &TenantId, claims: &PlaybackClaims) -> String {
    let payload = format!(
        "v1|{}|{}|{}|{}",
        tenant.as_str(),
        claims.video_id,
        claims.member,
        claims.expires_at
    );
    let mut mac = HmacSha256::new_from_slice(&tenant_key(secret, tenant)).expect("hmac key");
    mac.update(payload.as_bytes());
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(payload.as_bytes()),
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

/// `Some` only for a token signed for THIS tenant that has not expired.
pub fn verify(
    secret: &[u8; 32],
    tenant: &TenantId,
    token: &str,
    now: i64,
) -> Option<PlaybackClaims> {
    if token.len() > 512 {
        return None;
    }
    let (p, s) = token.split_once('.')?;
    let payload = URL_SAFE_NO_PAD.decode(p).ok()?;
    let sig = URL_SAFE_NO_PAD.decode(s).ok()?;
    let mut mac = HmacSha256::new_from_slice(&tenant_key(secret, tenant)).ok()?;
    mac.update(&payload);
    mac.verify_slice(&sig).ok()?; // constant-time
    let text = String::from_utf8(payload).ok()?;
    let mut parts = text.split('|');
    if parts.next()? != "v1" || parts.next()? != tenant.as_str() {
        return None;
    }
    let video_id = parts.next()?.to_string();
    let member = parts.next()?.to_string();
    let expires_at: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || expires_at <= now {
        return None;
    }
    Some(PlaybackClaims {
        video_id,
        member,
        expires_at,
    })
}

/// SHA-256 hex of a secret token, for storage (sessions, claim links). The
/// tenant id is mixed in so the same token can never match in two tenants.
pub fn hash_token(tenant: &TenantId, token: &str) -> String {
    use sha2::Digest;
    let mut h = Sha256::new();
    h.update(tenant.as_str().as_bytes());
    h.update(b"|");
    h.update(token.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}
