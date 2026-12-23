#!/usr/bin/env bash
# keygen.sh — create the release signing key pair (once, by the owner).
#
# Writes the PUBLIC key to selfhost/release-signing.pub (commit it) and the
# PRIVATE key to the path you give (default: ./release-signing.key, which is
# gitignored). Put the private key's text in the repository secret
# RELEASE_SIGNING_KEY and then delete or lock away the file. It never belongs
# in the repository.
#
# Rotating: installs trust the committed public key(s). To rotate, ship one
# release that still verifies under the old key and carries the new public
# key, then sign with the new one.
#
# Usage: scripts/release/keygen.sh [PRIVATE_KEY_OUT]
set -euo pipefail
REPO=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
out="${1:-$REPO/release-signing.key}"
pub="$REPO/selfhost/release-signing.pub"
[[ ! -e "$out" ]] || { echo "refusing to overwrite $out" >&2; exit 1; }
[[ ! -e "$pub" ]] || { echo "refusing to overwrite $pub (a key is already committed; see the rotation note in this script)" >&2; exit 1; }
( umask 077; openssl genpkey -algorithm ed25519 -out "$out" )
openssl pkey -in "$out" -pubout -out "$pub"
echo "private key: $out   (secret RELEASE_SIGNING_KEY — never commit)"
echo "public key:  $pub   (commit this)"
