//! The signed release manifest.
//!
//! `release-manifest.json` is signed as-is (the exact bytes) with Ed25519; the
//! detached signature is base64 in `release-manifest.json.sig`. Verification
//! happens on the raw bytes BEFORE any parsing, so an unsigned byte is never
//! interpreted. `scripts/release.sh` produces both with plain `openssl`.

use std::cmp::Ordering;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// The manifest schema this updater understands.
pub const SCHEMA: u32 = 1;
/// Upper bound on a manifest download.
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// A semantic version; `v1.2.3` and `1.2.3` are the same version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version(semver::Version);

impl Version {
    pub fn parse(s: &str) -> Result<Self> {
        let t = s.trim();
        let t = t.strip_prefix('v').unwrap_or(t);
        semver::Version::parse(t)
            .map(Version)
            .map_err(|e| Error::BadManifest(format!("version {s:?}: {e}")))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        // Precedence only: build metadata never orders releases.
        self.0.cmp_precedence(&other.0)
    }
}
impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One downloadable file of a release.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifact {
    /// File name, also the default URL relative to the manifest.
    pub name: String,
    /// `binary` (one program for `target`), `compose` (the digest-pinned
    /// compose file), `bundle` (the self-host tarball), …
    pub kind: String,
    /// Rust target triple for `binary` artifacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Lowercase hex SHA-256 of the file.
    pub sha256: String,
    pub size: u64,
    /// Absolute URL, or relative to the manifest URL. Defaults to `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// One container image of a release, pinned by digest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Image {
    pub name: String,
    /// `registry/repo@sha256:…` — never a tag.
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub platforms: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub schema: u32,
    pub product: String,
    pub version: String,
    /// Unix seconds. Together with `version` this is the anti-rollback
    /// ordering: both must be monotonic across accepted manifests.
    pub released_at: u64,
    /// Unix seconds after which this manifest is no longer believed. Whoever
    /// controls the download host can keep serving an old, correctly signed
    /// manifest so that a household never hears of a fix; the expiry turns
    /// that silence into something the admin is told about. The release key
    /// signs the same release again before it runs out (docs/RELEASING.md).
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub git_sha: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    #[serde(default)]
    pub images: Vec<Image>,
}

impl Manifest {
    pub fn semver(&self) -> Result<Version> {
        Version::parse(&self.version)
    }

    /// The artifact a driver asked for.
    pub fn artifact(&self, kind: &str, target: Option<&str>) -> Option<&Artifact> {
        self.artifacts
            .iter()
            .find(|a| a.kind == kind && (target.is_none() || a.target.as_deref() == target))
    }
}

/// A trusted Ed25519 public key (32 raw bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey(pub [u8; 32]);

impl PublicKey {
    /// Accepts base64 of the raw 32 bytes, or a PEM/DER SubjectPublicKeyInfo
    /// as written by `openssl pkey -pubout` (the key is its last 32 bytes).
    pub fn parse(text: &str) -> Result<Self> {
        let body: String = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("-----") && !l.starts_with('#'))
            .collect();
        let raw = B64
            .decode(body.as_bytes())
            .map_err(|e| Error::Config(format!("public key is not base64: {e}")))?;
        // SPKI for Ed25519 is a fixed 12-byte prefix + the 32-byte key.
        const SPKI_PREFIX: [u8; 12] = [
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        let key: &[u8] = match raw.len() {
            32 => &raw,
            44 if raw[..12] == SPKI_PREFIX => &raw[12..],
            n => {
                return Err(Error::Config(format!(
                    "public key must be a 32-byte Ed25519 key, got {n} bytes"
                )));
            }
        };
        let mut k = [0u8; 32];
        k.copy_from_slice(key);
        Ok(PublicKey(k))
    }
}

/// Verifies `signature_b64` over the exact `bytes` under any of `keys`, then
/// parses. Nothing is parsed before the signature holds.
pub fn verify_and_parse(
    bytes: &[u8],
    signature_b64: &str,
    keys: &[PublicKey],
    product: &str,
) -> Result<Manifest> {
    if keys.is_empty() {
        return Err(Error::Config("no trusted public key configured".into()));
    }
    let sig = B64
        .decode(signature_b64.trim().as_bytes())
        .map_err(|_| Error::BadSignature)?;
    if sig.len() != 64 {
        return Err(Error::BadSignature);
    }
    let ok = keys.iter().any(|k| {
        UnparsedPublicKey::new(&ED25519, k.0)
            .verify(bytes, &sig)
            .is_ok()
    });
    if !ok {
        return Err(Error::BadSignature);
    }
    let m: Manifest =
        serde_json::from_slice(bytes).map_err(|e| Error::BadManifest(e.to_string()))?;
    if m.schema != SCHEMA {
        return Err(Error::BadManifest(format!(
            "schema {} is not supported by this updater (understands {SCHEMA})",
            m.schema
        )));
    }
    if m.product != product {
        return Err(Error::BadManifest(format!(
            "manifest is for product {:?}, not {product:?}",
            m.product
        )));
    }
    m.semver()?;
    if m.expires_at <= m.released_at {
        return Err(Error::BadManifest(
            "it does not say until when it is valid".into(),
        ));
    }
    for a in &m.artifacts {
        if a.sha256.len() != 64
            || !a
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(Error::BadManifest(format!(
                "artifact {} has a malformed sha256",
                a.name
            )));
        }
        if a.name.is_empty() || a.name.contains('/') || a.name.contains("..") {
            return Err(Error::BadManifest(format!(
                "artifact name {:?} is not a plain file name",
                a.name
            )));
        }
    }
    for i in &m.images {
        if !i.reference.contains("@sha256:") {
            return Err(Error::BadManifest(format!(
                "image {} is not pinned by digest",
                i.name
            )));
        }
    }
    Ok(m)
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Resolves an artifact URL against the manifest URL it came from.
pub fn resolve_url(manifest_url: &str, artifact: &Artifact) -> String {
    let rel = artifact.url.as_deref().unwrap_or(&artifact.name);
    if rel.contains("://") || rel.starts_with('/') {
        return rel.to_string();
    }
    match manifest_url.rfind('/') {
        Some(i) => format!("{}/{}", &manifest_url[..i], rel),
        None => rel.to_string(),
    }
}
