//! JWE compact serialization (alg:dir, enc:A256GCM) — shared by
//! `device_token` and `internal_principal`.
//!
//! Per contract §4 Hybrid D: hand-rolled with `aes-gcm` (RustCrypto).
//! `josekit` is PROHIBITED; `jsonwebtoken` does not support JWE.
//!
//! Compact form: `b64u(header).b64u("").b64u(iv).b64u(ciphertext).b64u(tag)`
//! where `b64u("")` is the empty string for alg:dir (no encrypted key).
//!
//! AAD = the ASCII bytes of the encoded protected header (segment 1).
//! Tag and ciphertext are split from `aes-gcm`'s combined output.

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, Generate, KeyInit, Nonce, Payload};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JweError {
    Malformed,
    BadBase64,
    BadHeader,
    UnknownKid,
    DecryptFailed,
    BadPayload,
}

#[derive(Debug, Serialize, Deserialize)]
struct ProtectedHeader<'a> {
    alg: &'a str,
    enc: &'a str,
    kid: &'a str,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProtectedHeaderOwned {
    pub alg: String,
    pub enc: String,
    pub kid: String,
}

/// Encrypt `plaintext` (typically a JSON claim set as bytes) into a JWE
/// compact string. Random 12-byte nonce per call via `OsRng` (nonce
/// reuse with the same key is catastrophic; counter-based nonces are
/// PROHIBITED).
pub fn encrypt(key: &[u8; 32], kid: &str, plaintext: &[u8]) -> String {
    let header = ProtectedHeader {
        alg: "dir",
        enc: "A256GCM",
        kid,
    };
    let header_json = serde_json::to_vec(&header).expect("static header serializes");
    let header_b64 = URL_SAFE_NO_PAD.encode(&header_json);

    let cipher = Aes256Gcm::new(key.into());
    let nonce = Nonce::<Aes256Gcm>::generate();

    // AAD = the encoded protected header (ASCII bytes).
    let aad = header_b64.as_bytes();
    let combined = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .expect("aes-gcm encrypt with random nonce should not fail");

    // aes-gcm returns ciphertext || tag (tag is the last 16 bytes).
    debug_assert!(combined.len() >= 16);
    let split = combined.len() - 16;
    let ciphertext = &combined[..split];
    let tag = &combined[split..];

    let mut out = String::with_capacity(header_b64.len() + 64);
    out.push_str(&header_b64);
    out.push('.');
    // Empty encrypted-key segment for alg:dir.
    out.push('.');
    URL_SAFE_NO_PAD.encode_string(nonce.as_slice(), &mut out);
    out.push('.');
    URL_SAFE_NO_PAD.encode_string(ciphertext, &mut out);
    out.push('.');
    URL_SAFE_NO_PAD.encode_string(tag, &mut out);
    out
}

/// Decode the protected header without decrypting — used for kid
/// dispatch. Returns `(header, header_b64_bytes)`. The bytes are needed
/// because they serve as AAD in the decrypt call.
pub fn decode_protected_header(token: &str) -> Result<(ProtectedHeaderOwned, Vec<u8>), JweError> {
    let header_b64 = token.split('.').next().ok_or(JweError::Malformed)?;
    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| JweError::BadBase64)?;
    let hdr: ProtectedHeaderOwned =
        serde_json::from_slice(&header_bytes).map_err(|_| JweError::BadHeader)?;
    if hdr.alg != "dir" || hdr.enc != "A256GCM" {
        return Err(JweError::BadHeader);
    }
    Ok((hdr, header_b64.as_bytes().to_vec()))
}

/// Decrypt a JWE compact token with the given 32-byte key. Caller
/// resolved the key via `decode_protected_header` + a kid lookup.
pub fn decrypt_with_key(key: &[u8; 32], token: &str) -> Result<Vec<u8>, JweError> {
    let mut parts = token.split('.');
    let header_b64 = parts.next().ok_or(JweError::Malformed)?;
    let enc_key = parts.next().ok_or(JweError::Malformed)?;
    let iv_b64 = parts.next().ok_or(JweError::Malformed)?;
    let ct_b64 = parts.next().ok_or(JweError::Malformed)?;
    let tag_b64 = parts.next().ok_or(JweError::Malformed)?;
    // alg:dir has no encrypted key (RFC 7516 §5.2 step 10).
    if parts.next().is_some() || !enc_key.is_empty() {
        return Err(JweError::Malformed);
    }

    let iv = URL_SAFE_NO_PAD
        .decode(iv_b64)
        .map_err(|_| JweError::BadBase64)?;
    let ct = URL_SAFE_NO_PAD
        .decode(ct_b64)
        .map_err(|_| JweError::BadBase64)?;
    let tag = URL_SAFE_NO_PAD
        .decode(tag_b64)
        .map_err(|_| JweError::BadBase64)?;
    if iv.len() != 12 || tag.len() != 16 {
        return Err(JweError::Malformed);
    }

    let mut combined = ct;
    combined.extend_from_slice(&tag);

    let cipher = Aes256Gcm::new(key.into());
    let aad = header_b64.as_bytes();
    // Length was already checked above; `try_from` keeps it total.
    let nonce = Nonce::<Aes256Gcm>::try_from(&iv[..]).map_err(|_| JweError::Malformed)?;
    cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &combined,
                aad,
            },
        )
        .map_err(|_| JweError::DecryptFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_basic() {
        let key = [42u8; 32];
        let plain = b"hello world";
        let token = encrypt(&key, "test-v1", plain);
        let got = decrypt_with_key(&key, &token).unwrap();
        assert_eq!(got, plain);
    }

    #[test]
    fn wrong_key_fails() {
        let key = [42u8; 32];
        let wrong = [43u8; 32];
        let token = encrypt(&key, "test-v1", b"secret");
        assert_eq!(
            decrypt_with_key(&wrong, &token).unwrap_err(),
            JweError::DecryptFailed
        );
    }

    #[test]
    fn nonce_uniqueness() {
        let key = [42u8; 32];
        let plain = b"same plaintext";
        let t1 = encrypt(&key, "test-v1", plain);
        let t2 = encrypt(&key, "test-v1", plain);
        // Two encrypts of the same plaintext MUST differ — random nonce.
        // If equal, nonce was deterministic = catastrophic AES-GCM failure.
        assert_ne!(t1, t2);
    }

    #[test]
    fn header_decode() {
        let key = [42u8; 32];
        let token = encrypt(&key, "device-v1", b"x");
        let (hdr, b64) = decode_protected_header(&token).unwrap();
        assert_eq!(hdr.alg, "dir");
        assert_eq!(hdr.enc, "A256GCM");
        assert_eq!(hdr.kid, "device-v1");
        assert!(!b64.is_empty());
    }

    /// Wire-format regression guard.
    ///
    /// This token was produced by this crate's `encrypt` under `aes-gcm`
    /// 0.10.3. It is checked in verbatim so that any future change to the
    /// AEAD dependency, its default type parameters (nonce size, tag size),
    /// the ciphertext/tag split, the AAD definition, or the compact
    /// serialization is caught as a hard test failure instead of silently
    /// making every already-issued `device_token` / `internal_principal`
    /// undecryptable in production.
    ///
    /// If this test fails, the change is a DATA MIGRATION, not a refactor.
    #[test]
    fn decrypts_legacy_token_from_aes_gcm_0_10_3() {
        const LEGACY_TOKEN: &str = concat!(
            "eyJhbGciOiJkaXIiLCJlbmMiOiJBMjU2R0NNIiwia2lkIjoia2F0LXYxIn0.",
            ".ecpSP2xZUfXspvlm",
            ".lxC7Qe6PkAOA40cyL3GlvbigYrrU",
            ".I5NgAKF8nH5sPmDtcmZlHA"
        );
        let key = [7u8; 32];

        let (hdr, _aad) = decode_protected_header(LEGACY_TOKEN).unwrap();
        assert_eq!(hdr.alg, "dir");
        assert_eq!(hdr.enc, "A256GCM");
        assert_eq!(hdr.kid, "kat-v1");

        let plaintext = decrypt_with_key(&key, LEGACY_TOKEN)
            .expect("legacy 0.10.3 ciphertext must still decrypt");
        assert_eq!(plaintext, b"legacy-payload-0.10.3");

        // Pin the framing too: 12-byte IV, 16-byte tag, empty enc-key segment.
        let parts: Vec<&str> = LEGACY_TOKEN.split('.').collect();
        assert_eq!(parts.len(), 5);
        assert!(parts[1].is_empty(), "alg:dir has an empty encrypted key");
        assert_eq!(URL_SAFE_NO_PAD.decode(parts[2]).unwrap().len(), 12);
        assert_eq!(URL_SAFE_NO_PAD.decode(parts[4]).unwrap().len(), 16);
    }

    /// The encrypted key is outside the AAD, so nothing but this check stops
    /// one token from being accepted under many spellings.
    #[test]
    fn rejects_an_encrypted_key() {
        let key = [42u8; 32];
        let token = encrypt(&key, "x", b"y");
        assert_eq!(decrypt_with_key(&key, &token).unwrap(), b"y");
        let (header, rest) = token.split_once("..").unwrap();
        for enc_key in ["A", "AAAA", "not base64!", " "] {
            assert_eq!(
                decrypt_with_key(&key, &format!("{header}.{enc_key}.{rest}")),
                Err(JweError::Malformed),
                "{enc_key:?}"
            );
        }
    }

    #[test]
    fn rejects_wrong_alg() {
        // Tamper with header before decrypting — should fail header parse.
        let key = [42u8; 32];
        let token = encrypt(&key, "x", b"y");
        let bad_header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RSA-OAEP","enc":"A256GCM","kid":"x"}"#);
        let rest: String = token.split('.').skip(1).collect::<Vec<_>>().join(".");
        let mut tampered = bad_header;
        tampered.push('.');
        tampered.push_str(&rest);
        assert_eq!(
            decode_protected_header(&tampered).unwrap_err(),
            JweError::BadHeader
        );
    }
}
