//! The release script signs with `openssl`; the updater verifies with `ring`.
//! These tests pin the two together.

use std::process::Command;

use emerald_updater::manifest::verify_and_parse;
use emerald_updater::{Error, PublicKey};

const MANIFEST: &[u8] = include_bytes!("fixtures/openssl/release-manifest.json");
const SIG: &str = include_str!("fixtures/openssl/release-manifest.json.sig");
const PUB_PEM: &str = include_str!("fixtures/openssl/release-signing.pub");

#[test]
fn accepts_a_manifest_signed_by_the_release_script() {
    let key =
        PublicKey::parse(PUB_PEM).expect("PEM public key as written by `openssl pkey -pubout`");
    let m = verify_and_parse(MANIFEST, SIG, &[key], "emerald")
        .expect("release-script signature verifies");
    assert_eq!(m.schema, 1);
    assert!(
        m.artifact("compose", None).is_some(),
        "bundle.py lists the pinned compose file"
    );
    assert!(m.artifact("bundle", None).is_some());
    assert_eq!(m.images.len(), 5);
    assert!(m.images.iter().all(|i| i.reference.contains("@sha256:")));
}

#[test]
fn rejects_the_same_manifest_with_one_byte_changed() {
    let key = PublicKey::parse(PUB_PEM).unwrap();
    let mut bytes = MANIFEST.to_vec();
    let i = bytes.len() / 2;
    bytes[i] ^= 0x20;
    assert!(matches!(
        verify_and_parse(&bytes, SIG, &[key], "emerald"),
        Err(Error::BadSignature)
    ));
}

/// Fresh key, fresh signature, straight from the `openssl` on this machine
/// (skipped where there is none).
#[test]
fn accepts_a_live_openssl_signature() {
    if Command::new("openssl").arg("version").output().is_err() {
        eprintln!("openssl not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let p = |n: &str| tmp.path().join(n);
    let run = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "openssl {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let manifest =
        br#"{"schema":1,"product":"emerald","version":"9.9.9","released_at":1,"expires_at":9999999999,"artifacts":[]}"#;
    std::fs::write(p("m.json"), manifest).unwrap();
    run(&["genpkey", "-algorithm", "ed25519", "-out", "k.pem"]);
    run(&["pkey", "-in", "k.pem", "-pubout", "-out", "pub.pem"]);
    run(&[
        "pkeyutl", "-sign", "-inkey", "k.pem", "-rawin", "-in", "m.json", "-out", "sig.bin",
    ]);
    run(&["base64", "-A", "-in", "sig.bin", "-out", "sig.b64"]);
    let key = PublicKey::parse(&std::fs::read_to_string(p("pub.pem")).unwrap()).unwrap();
    let sig = std::fs::read_to_string(p("sig.b64")).unwrap();
    let m = verify_and_parse(manifest, &sig, &[key], "emerald").unwrap();
    assert_eq!(m.version, "9.9.9");
}
