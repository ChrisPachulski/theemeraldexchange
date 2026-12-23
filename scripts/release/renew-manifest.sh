#!/usr/bin/env bash
# renew-manifest.sh — sign the latest release's manifest again, valid for longer.
#
# A release manifest says until when an install may believe it (60 days), so
# that whoever controls the download host cannot hide a newer release behind an
# old one for good. With no new release in that time the same one has to be
# signed again; .github/workflows/renew-manifest.yml does it twice a month.
# Only the two dates in the manifest change.
#
# Usage: scripts/release/renew-manifest.sh [--dry-run]
#   needs gh (logged in) and RELEASE_SIGNING_KEY or RELEASE_SIGNING_KEY_FILE
set -euo pipefail
REPO=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
dry=0; [[ "${1:-}" != --dry-run ]] || dry=1
[[ -f "$REPO/selfhost/release-signing.pub" ]] || { echo "renew: no release key is committed; nothing to renew"; exit 0; }
tag=$(gh release view --json tagName --jq .tagName) || { echo "renew: no release yet; nothing to renew"; exit 0; }
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
gh release download "$tag" --dir "$work/now" --pattern 'release-manifest.json*' --pattern SHA256SUMS
# Only ever extend what this key signed: never bless a manifest someone put there.
base64 -d "$work/now/release-manifest.json.sig" > "$work/sig"
awk -v out="$work/key" '/BEGIN PUBLIC KEY/ {n++} n {print > (out "." n)}' "$REPO/selfhost/release-signing.pub"
ours=0
for k in "$work"/key.*; do
  if openssl pkeyutl -verify -pubin -inkey "$k" -rawin -in "$work/now/release-manifest.json" -sigfile "$work/sig" >/dev/null 2>&1; then ours=1; fi
done
[[ "$ours" == 1 ]] || { echo "renew: the published manifest of $tag is not signed by the release key" >&2; exit 1; }
python3 "$REPO/scripts/release/bundle.py" --renew "$work/now/release-manifest.json" --out "$work/new"
"$REPO/scripts/release.sh" "$tag" --stages sign --out "$work/new"
{ grep -v '  release-manifest.json$' "$work/now/SHA256SUMS" || true; ( cd "$work/new" && sha256sum release-manifest.json ); } > "$work/new/SHA256SUMS"
if [[ "$dry" == 1 ]]; then echo "renew: dry run, nothing uploaded"; exit 0; fi
# One file after the other: an install that looks in between sees a
# signature that does not fit, changes nothing and asks again within the hour.
gh release upload "$tag" --clobber "$work/new/release-manifest.json" "$work/new/release-manifest.json.sig" "$work/new/SHA256SUMS"
