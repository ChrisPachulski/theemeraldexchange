Produced exactly the way `scripts/release.sh` signs a release (bundle.py's
manifest, `openssl pkeyutl -sign -rawin` with an Ed25519 key, base64). The
private key was generated for this fixture and discarded. `tests/openssl_compat.rs`
checks that the updater accepts it — i.e. that the release tooling and the
updater agree on the format.
