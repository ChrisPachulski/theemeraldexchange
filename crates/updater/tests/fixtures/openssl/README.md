# Release signature fixture

[The release script](../../../../../scripts/release.sh) signs the
[bundle manifest](../../../../../scripts/release/bundle.py) with an Ed25519
key using `openssl pkeyutl -sign -rawin` and encodes the signature in base64.
This fixture uses the same format. Its private key was generated for the
test and discarded. The public key here belongs only to this fixture.

Run the [compatibility tests](../../openssl_compat.rs) from the repository root.
They accept the original manifest and reject a one-byte change. With OpenSSL
on `PATH` they also check a fresh signature.

```sh
cargo test --locked -p emerald-updater --test openssl_compat
```
