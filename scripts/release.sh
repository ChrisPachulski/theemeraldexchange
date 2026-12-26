#!/usr/bin/env bash
# release.sh — one command from a version number to a TESTED, signed,
# digest-pinned self-host bundle.
#
#   scripts/release.sh v1.2.3              cut the release
#   scripts/release.sh v1.2.3 --dry-run    everything except pushing/publishing
#
# Stages, in order (--stages a,b,c runs a subset; CI runs them across jobs —
# see .github/workflows/publish-images.yml and docs/RELEASING.md):
#
#   preflight  scripts/release/preflight.sh — refuses a bad tree
#   build      every image the bundle references, linux/amd64 + linux/arm64,
#              pushed and resolved to a digest
#   binaries   per-target archives of the single `emerald` program, when
#              crates/emerald exists (skipped otherwise)
#   bundle     the self-host bundle pinned to this version's image DIGESTS
#              (never `latest`), SHA256SUMS, release-manifest.json
#   sign       Ed25519 signature over release-manifest.json
#   smoke      install the bundles and native archive, check the claim screen
#              in Chromium, scan a sample, read its stream bytes back, tear down
#   verify     every image the bundle names is pullable WITHOUT credentials
#              for both architectures
#   notes      release notes from CHANGELOG.md + commits since the last tag
#   publish    move `latest`/vX.Y/vX to the verified digests, push the tag,
#              create the GitHub release with every artifact
#
# Nothing a user can install from moves until smoke and verify have passed:
# images are pushed under the version tag only, and `latest` + the GitHub
# release (what install.sh resolves) are written last.
#
# Options:
#   --dry-run            push nothing, publish nothing; version/CHANGELOG
#                        disagreements become warnings; keeps going after a
#                        failed stage so every stage reports
#   --rehearsal          CI rehearsal: images go under a throwaway
#                        rehearsal-<sha> tag; no `latest`, no version tag, no
#                        GitHub release
#   --stages LIST        comma-separated subset of the stages above
#   --out DIR            working/output directory (default .release/<version>)
#   --images-from FILE   use already-built images: {"backend": "repo@sha256:…", …}
#   --digests-dir DIR    per-arch digests from CI (DIR/digests-<svc>-<arch>/<hex>);
#                        the multi-arch index is created from them
#   --pin-from-tag TAG   dry-run only: pin the bundle to the digests an
#                        existing registry tag points at, without building
#   --emerald-bin T=PATH prebuilt `emerald` for target triple T (repeatable)
#   --smoke-helper PATH  prebuilt eex-release-smoke
#   --smoke-image N=REF  dry-run only: local image for theemeraldexchange-N (repeatable)
#   --smoke-kinds LIST   dry-run only: install only these bundles (one,services)
#   --skip-ci            do not wait for the GitHub Actions verdict
#   --allow-dirty        tolerate uncommitted tracked changes (dry-run only)
#   --keep-going         report every stage even after one fails
#
# Environment:
#   RELEASE_SIGNING_KEY       Ed25519 private key, PEM text (CI secret) — or
#   RELEASE_SIGNING_KEY_FILE  path to it. Never committed. Its public half
#                             must equal selfhost/release-signing.pub.
#   IMAGE_BASE                default ghcr.io/chrispachulski/theemeraldexchange
#   RELEASE_PLATFORMS         default linux/amd64,linux/arm64
#
# Exit: 0 released (or dry-run clean) · 1 a stage failed · 2 usage error
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$HERE/.." && pwd)
REL="$HERE/release"
ALL_STAGES=(preflight build binaries bundle sign smoke verify notes publish)

VERSION=""; DRY_RUN=0; REHEARSAL=0; STAGES_ARG=""; OUT=""; IMAGES_FROM=""; DIGESTS_DIR=""
PIN_FROM_TAG=""; EMERALD_BINS=(); SMOKE_HELPER=""; SMOKE_ARGS=(); SKIP_CI=0; ALLOW_DIRTY=0; KEEP_GOING=0
IMAGE_BASE="${IMAGE_BASE:-ghcr.io/chrispachulski/theemeraldexchange}"
PLATFORMS="${RELEASE_PLATFORMS:-linux/amd64,linux/arm64}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1; KEEP_GOING=1; shift ;;
    --rehearsal) REHEARSAL=1; shift ;;
    --stages) STAGES_ARG="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --images-from) IMAGES_FROM="$2"; shift 2 ;;
    --digests-dir) DIGESTS_DIR="$2"; shift 2 ;;
    --pin-from-tag) PIN_FROM_TAG="$2"; shift 2 ;;
    --emerald-bin) EMERALD_BINS+=("$2"); shift 2 ;;
    --smoke-helper) SMOKE_HELPER="$2"; shift 2 ;;
    --smoke-image) SMOKE_ARGS+=(--image "$2"); shift 2 ;;
    --smoke-kinds) SMOKE_ARGS+=(--kinds "$2"); shift 2 ;;
    --skip-ci) SKIP_CI=1; shift ;;
    --allow-dirty) ALLOW_DIRTY=1; shift ;;
    --keep-going) KEEP_GOING=1; shift ;;
    -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"; exit 0 ;;
    v[0-9]*) VERSION="$1"; shift ;;
    *) echo "release: unknown argument: $1 (see --help)" >&2; exit 2 ;;
  esac
done
[[ -n "$VERSION" ]] || { echo "usage: scripts/release.sh vX.Y.Z [--dry-run] (see --help)" >&2; exit 2; }
if [[ "$DRY_RUN" == 0 ]]; then
  [[ -z "$PIN_FROM_TAG" && ${#SMOKE_ARGS[@]} -eq 0 && "$ALLOW_DIRTY" == 0 ]] || {
    echo "release: --pin-from-tag, --smoke-image, --smoke-kinds and --allow-dirty are rehearsal aids; they need --dry-run" >&2; exit 2; }
fi
[[ -n "$OUT" ]] || OUT="$REPO/.release/$VERSION"
mkdir -p "$OUT"
OUT=$(cd -- "$OUT" && pwd)
if [[ -n "$STAGES_ARG" ]]; then IFS=',' read -r -a STAGES <<< "$STAGES_ARG"; else STAGES=("${ALL_STAGES[@]}"); fi
for s in "${STAGES[@]}"; do
  [[ " ${ALL_STAGES[*]} " == *" $s "* ]] || { echo "release: unknown stage: $s" >&2; exit 2; }
done

BUNDLE_NAME="emerald-selfhost-$VERSION"
SHA=$(git -C "$REPO" rev-parse HEAD)
SHORT=$(git -C "$REPO" rev-parse --short HEAD)
PUBKEY="$REPO/selfhost/release-signing.pub"
log() { echo "[release] $*"; }
err() { echo "[release] FAILED: $*" >&2; }

# ── stages ───────────────────────────────────────────────────────────────────

stage_preflight() {
  local args=(--tree "$REPO" --version "$VERSION")
  [[ "$DRY_RUN" == 1 || "$REHEARSAL" == 1 ]] && args+=(--dry-run)
  [[ "$SKIP_CI" == 1 ]] && args+=(--skip-ci)
  [[ "$ALLOW_DIRTY" == 1 ]] && args+=(--allow-dirty)
  "$REL/preflight.sh" "${args[@]}"
}

image_tag() { if [[ "$REHEARSAL" == 1 ]]; then echo "rehearsal-$SHORT"; else echo "$VERSION"; fi; }

stage_build() {
  local list; list=$(python3 "$REL/gate_checks.py" --tree "$REPO" --print-bundle-images) || {
    err "a bundle image has no Dockerfile in the publish matrix"; return 1; }
  local names; names=$(python3 -c 'import json,sys; print(" ".join(json.load(sys.stdin)))' <<< "$list")
  log "images the bundle references: $names"
  if [[ -n "$IMAGES_FROM" ]]; then
    cp "$IMAGES_FROM" "$OUT/images.json"
    log "using prebuilt images from $IMAGES_FROM"
  elif [[ -n "$PIN_FROM_TAG" ]]; then
    log "dry-run: NOT building; pinning to the digests of :$PIN_FROM_TAG in the registry"
    local refs=() n
    for n in $names; do refs+=("$IMAGE_BASE-$n:$PIN_FROM_TAG"); done
    python3 "$REL/images.py" resolve "${refs[@]}" > "$OUT/resolved.json" || { err "could not resolve :$PIN_FROM_TAG for every image"; return 1; }
    python3 - "$OUT/resolved.json" "$IMAGE_BASE" > "$OUT/images.json" <<'PY'
import json, sys
res, base = json.load(open(sys.argv[1])), sys.argv[2]
print(json.dumps({ref[len(base) + 1:].rsplit(":", 1)[0]: {"ref": v["pinned"], "platforms": v["platforms"]} for ref, v in res.items()}, indent=2))
PY
  elif [[ -n "$DIGESTS_DIR" ]]; then
    # CI: each architecture was built natively and pushed by digest; join them
    # into one multi-arch index under the version tag (not `latest`).
    local tag n; tag=$(image_tag)
    echo "{" > "$OUT/images.json.tmp"
    local first=1
    for n in $names; do
      local image="$IMAGE_BASE-$n" srcs=() f
      for f in "$DIGESTS_DIR"/digests-"$n"-*/*; do [[ -e "$f" ]] && srcs+=("$image@sha256:$(basename "$f")"); done
      [[ ${#srcs[@]} -ge 2 ]] || { err "$n: expected a digest per architecture in $DIGESTS_DIR, found ${#srcs[@]}"; return 1; }
      if [[ "$DRY_RUN" == 1 ]]; then
        err "dry-run cannot create the multi-arch index for $n (that is a push); use --rehearsal in CI"; return 1
      fi
      docker buildx imagetools create -t "$image:$tag" "${srcs[@]}" >/dev/null || { err "$n: could not create the index"; return 1; }
      local digest; digest=$(docker buildx imagetools inspect "$image:$tag" --format '{{json .Manifest}}' | python3 -c 'import json,sys; print(json.load(sys.stdin)["digest"])')
      [[ "$first" == 1 ]] || echo "," >> "$OUT/images.json.tmp"; first=0
      printf '  "%s": "%s@%s"' "$n" "$image" "$digest" >> "$OUT/images.json.tmp"
      log "$n -> $image@$digest"
    done
    printf '\n}\n' >> "$OUT/images.json.tmp"
    mv "$OUT/images.json.tmp" "$OUT/images.json"
  else
    # Local: one multi-platform buildx build per image. (Rust under qemu is
    # slow; CI builds each architecture on a native runner instead.)
    local tag n; tag=$(image_tag)
    mkdir -p "$REPO/bin"
    [[ -s "$REPO/bin/eex-ytresolve" ]] || { printf '#!/bin/sh\nexit 1\n' > "$REPO/bin/eex-ytresolve"; chmod +x "$REPO/bin/eex-ytresolve"; }
    echo "{" > "$OUT/images.json.tmp"
    local first=1
    for n in $names; do
      local df image="$IMAGE_BASE-$n" bargs=()
      df=$(python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$n" <<< "$list")
      [[ "$n" == backend ]] && bargs=(--build-arg BUNDLE_SPA=on --build-arg "EEX_RELEASE=$VERSION")
      [[ "$n" == emerald ]] && bargs=(--target emerald --build-arg "EEX_RELEASE=$VERSION")
      if [[ "$DRY_RUN" == 1 ]]; then
        log "dry-run: building $n for $PLATFORMS without pushing"
        docker buildx build --platform "$PLATFORMS" -f "$REPO/$df" "${bargs[@]}" --output type=cacheonly "$REPO" \
          || { err "$n does not build (pass --pin-from-tag TAG to rehearse the later stages without building)"; return 1; }
        continue
      fi
      log "building + pushing $image:$tag for $PLATFORMS"
      docker buildx build --platform "$PLATFORMS" -f "$REPO/$df" "${bargs[@]}" -t "$image:$tag" --push "$REPO" || { err "$n: build failed"; return 1; }
      local digest; digest=$(docker buildx imagetools inspect "$image:$tag" --format '{{json .Manifest}}' | python3 -c 'import json,sys; print(json.load(sys.stdin)["digest"])')
      [[ "$first" == 1 ]] || echo "," >> "$OUT/images.json.tmp"; first=0
      printf '  "%s": "%s@%s"' "$n" "$image" "$digest" >> "$OUT/images.json.tmp"
    done
    if [[ "$DRY_RUN" == 1 ]]; then
      rm -f "$OUT/images.json.tmp"
      err "dry-run built every image but pushed nothing, so there are no digests to pin; pass --pin-from-tag TAG to rehearse the later stages"
      return 1
    fi
    printf '\n}\n' >> "$OUT/images.json.tmp"
    mv "$OUT/images.json.tmp" "$OUT/images.json"
  fi
  python3 - "$OUT/images.json" <<'PY'
import json, sys
for k, v in sorted(json.load(open(sys.argv[1])).items()):
    print(f"[release]   {k:<12} {v['ref'] if isinstance(v, dict) else v}")
PY
}

stage_binaries() {
  : > "$OUT/binaries.list"
  if [[ ! -f "$REPO/crates/emerald/Cargo.toml" ]]; then
    log "crates/emerald is not in this tree: no single-binary archives in this release"
    return 0
  fi
  local spec
  if [[ ${#EMERALD_BINS[@]} -eq 0 ]]; then
    local host; host=$(rustc -vV | sed -n 's/^host: //p')
    log "building emerald for $host (CI builds every target natively and passes them with --emerald-bin)"
    (
      cd "$REPO" || exit 1
      export EMERALD_BUILD_RELEASE="$VERSION" EMERALD_REQUIRE_WEB=1 EMERALD_DIST_DIR="$REPO/dist"
      npm ci --ignore-scripts && npm run build &&
        cargo build --locked --release -p emerald ${CARGO_BUILD_JOBS:+-j "$CARGO_BUILD_JOBS"}
    ) || { err "the web app or emerald does not build"; return 1; }
    EMERALD_BINS=("$host=${CARGO_TARGET_DIR:-$REPO/target}/release/emerald")
  fi
  for spec in "${EMERALD_BINS[@]}"; do
    [[ -x "${spec#*=}" ]] || { err "emerald binary for ${spec%%=*} not found at ${spec#*=}"; return 1; }
    echo "$spec" >> "$OUT/binaries.list"
    log "emerald ${spec%%=*}: ${spec#*=}"
  done
}

stage_bundle() {
  [[ -f "$OUT/images.json" ]] || { err "no images.json — the build stage has not produced image digests"; return 1; }
  local args=(--version "$VERSION" --tree "$REPO" --images "$OUT/images.json" --out "$OUT") spec
  if [[ -s "$OUT/binaries.list" ]]; then
    while IFS= read -r spec; do args+=(--binary "$spec"); done < "$OUT/binaries.list"
  fi
  python3 "$REL/bundle.py" "${args[@]}" || return 1
  # The pinned compose file must still be a valid one.
  ( cd "$OUT/$BUNDLE_NAME" && MEDIA_PATH=/tmp SESSION_SECRET=x STREAM_TOKEN_SECRET=x DEVICE_TOKEN_SECRET=x \
      INTERNAL_PRINCIPAL_SECRET=x RECOMMENDER_EVENT_SECRET=x docker compose -f docker-compose.yml --profile '*' config -q ) \
    || { err "the pinned compose file does not validate"; return 1; }
  ( cd "$OUT" && sha256sum -c --quiet SHA256SUMS ) || { err "SHA256SUMS does not match what was written"; return 1; }
}

stage_sign() {
  local manifest="$OUT/release-manifest.json"
  [[ -f "$manifest" ]] || { err "no release-manifest.json — run the bundle stage first"; return 1; }
  local keydir key pub
  keydir=$(mktemp -d); chmod 700 "$keydir"
  # Each stage runs in its own subshell: this EXIT trap removes the key
  # material however the stage ends (a RETURN trap would be skipped by set -e).
  # shellcheck disable=SC2064
  trap "rm -rf '$keydir'" EXIT
  key="$keydir/key.pem"; pub="$keydir/pub.pem"
  rm -f "$OUT/DRY-RUN-SIGNATURE"
  if [[ -n "${RELEASE_SIGNING_KEY:-}" ]]; then
    ( umask 077; printf '%s\n' "$RELEASE_SIGNING_KEY" > "$key" )
  elif [[ -n "${RELEASE_SIGNING_KEY_FILE:-}" ]]; then
    ( umask 077; cp "$RELEASE_SIGNING_KEY_FILE" "$key" )
  elif [[ "$DRY_RUN" == 1 ]]; then
    log "dry-run: no RELEASE_SIGNING_KEY — signing with a throwaway key (NOT a release signature)"
    openssl genpkey -algorithm ed25519 -out "$key" 2>/dev/null
    echo "signed with a throwaway key by --dry-run; not verifiable against selfhost/release-signing.pub" > "$OUT/DRY-RUN-SIGNATURE"
  else
    err "RELEASE_SIGNING_KEY (or RELEASE_SIGNING_KEY_FILE) is not set — a release must be signed"; return 1
  fi
  openssl pkey -in "$key" -pubout -out "$pub" 2>/dev/null || { err "the signing key is not a readable private key"; return 1; }
  local keytext; keytext=$(openssl pkey -in "$key" -noout -text 2>/dev/null || true)
  [[ "${keytext,,}" == *ed25519* ]] || { err "the signing key is not Ed25519"; return 1; }
  if [[ ! -f "$OUT/DRY-RUN-SIGNATURE" ]]; then
    [[ -f "$PUBKEY" ]] || { err "selfhost/release-signing.pub is not committed — run scripts/release/keygen.sh once (docs/RELEASING.md)"; return 1; }
    # One of the committed keys: there are two while the key is being changed.
    if ! grep -qxF "$(grep -v '^-----' "$pub" | tr -d '\n')" "$PUBKEY"; then
      err "the signing key does not match the committed selfhost/release-signing.pub — installs would reject this release"; return 1
    fi
  fi
  openssl pkeyutl -sign -inkey "$key" -rawin -in "$manifest" -out "$keydir/sig.bin" || { err "signing failed"; return 1; }
  python3 -c 'import base64, pathlib, sys; pathlib.Path(sys.argv[2]).write_text(base64.b64encode(pathlib.Path(sys.argv[1]).read_bytes()).decode("ascii") + "\n", encoding="ascii")' \
    "$keydir/sig.bin" "$manifest.sig" || { err "signature encoding failed"; return 1; }
  # Prove the signature verifies with the PUBLIC key before anything ships.
  openssl pkeyutl -verify -pubin -inkey "$pub" -rawin -in "$manifest" -sigfile "$keydir/sig.bin" >/dev/null \
    || { err "the signature does not verify"; return 1; }
  cp "$pub" "$OUT/signed-with.pub"
  log "release-manifest.json signed (Ed25519) and verified$([[ -f "$OUT/DRY-RUN-SIGNATURE" ]] && echo ' — THROWAWAY dry-run key')"
}

stage_smoke() {
  local tarball="$OUT/$BUNDLE_NAME.tar.gz"
  [[ -f "$tarball" ]] || { err "no bundle to smoke-test — run the bundle stage first"; return 1; }
  # Publish accepts .smoke-* marks. Keep partial results outside that glob.
  local mark pending; mark="$OUT/.smoke-$(uname -m)"; pending="$OUT/.pending-smoke-$(uname -m)"
  local args=(--bundle "$tarball" --version "$VERSION" --mark "$pending")
  [[ -n "$SMOKE_HELPER" ]] && args+=(--helper "$SMOKE_HELPER")
  args+=(${SMOKE_ARGS[@]+"${SMOKE_ARGS[@]}"})
  rm -f "$mark" "$pending"
  "$REL/smoke.sh" "${args[@]}" || return 1
  if [[ -f "$REPO/crates/emerald/Cargo.toml" ]]; then
    local host archive
    host=$(rustc -vV | sed -n 's/^host: //p')
    archive="$OUT/emerald-$VERSION-$host.tar.gz"
    [[ -s "$archive" ]] || { err "no standalone archive for $host"; return 1; }
    "$REPO/crates/release-smoke/archive.sh" "$archive" "$VERSION" \
      "${SMOKE_HELPER:-${CARGO_TARGET_DIR:-$REPO/target}/release/eex-release-smoke}" || return 1
  fi
  mv "$pending" "$mark"
}

stage_verify() {
  local compose="$OUT/$BUNDLE_NAME/docker-compose.yml"
  [[ -f "$compose" ]] || { err "no bundle to verify — run the bundle stage first"; return 1; }
  rm -f "$OUT/.verified"
  local pargs=() p
  IFS=',' read -r -a plist <<< "$PLATFORMS"
  for p in "${plist[@]}"; do pargs+=(--platform "$p"); done
  for compose in "$OUT/$BUNDLE_NAME"/docker-compose*.yml; do
    python3 "$REL/images.py" verify --compose "$compose" --require-digest "${pargs[@]}" || return 1
  done
  echo "$SHA" > "$OUT/.verified"
}

stage_notes() {
  python3 "$REL/notes.py" --version "$VERSION" --tree "$REPO" --out "$OUT/RELEASE_NOTES.md" --manifest "$OUT/release-manifest.json"
}

stage_publish() {
  local check_args=(
    --out "$OUT" --version "$VERSION" --commit "$SHA" --pubkey "$PUBKEY"
    --tree "$REPO" --images "$OUT/images.json" --print-assets
  )
  [[ "$DRY_RUN" == 1 && "$REHEARSAL" == 0 ]] && check_args+=(--allow-dry-run-signature)
  local upload_list
  if ! upload_list=$(python3 "$REL/publish_check.py" "${check_args[@]}"); then
    err "release bundle in $OUT is incomplete or failed pre-publication verification"
    return 1
  fi
  local assets=() f
  while IFS= read -r f; do
    [[ -n "$f" ]] || continue
    assets+=("$OUT/$f")
  done <<< "$upload_list"
  [[ ${#assets[@]} -gt 0 ]] || { err "pre-publication verification produced an empty upload list"; return 1; }

  if [[ "$DRY_RUN" == 1 || "$REHEARSAL" == 1 ]]; then
    log "$([[ "$DRY_RUN" == 1 ]] && echo dry-run || echo rehearsal): not publishing. Would have:"
    log "  moved latest / ${VERSION%.*} / ${VERSION%%.*} to the digests in $OUT/images.json"
    log "  pushed tag $VERSION and created the GitHub release (notes: RELEASE_NOTES.md) with:"
    for f in "${assets[@]}"; do
      echo "[release]     ${f##*/}"
    done
    return 0
  fi
  # A release that was not proven is not published. No override.
  # Smoke marks are written by smoke.sh (one per architecture it ran on) and
  # name the exact bundle they tested.
  local bundle_sum m proven=0
  bundle_sum=$(sha256sum "$OUT/$BUNDLE_NAME.tar.gz" | cut -d' ' -f1)
  for m in "$OUT"/.smoke-*; do
    [[ -e "$m" ]] || continue
    if [[ "$(cat "$m")" == "real $bundle_sum" ]]; then proven=$((proven + 1))
    else err "smoke mark $(basename "$m") is not a pass of both bundles with their pinned images: $(cat "$m")"; return 1; fi
  done
  [[ "$proven" -ge 1 ]] || { err "the bundle was not smoke-tested against its real images"; return 1; }
  [[ "$(cat "$OUT/.verified" 2>/dev/null)" == "$SHA" ]] || { err "the bundle's images were not verified publicly pullable for this commit"; return 1; }
  [[ -f "$OUT/release-manifest.json.sig" && ! -f "$OUT/DRY-RUN-SIGNATURE" ]] || { err "release-manifest.json is not signed with the release key"; return 1; }

  local n ref minor="${VERSION%.*}" major="${VERSION%%.*}" tags
  while IFS=$'\t' read -r n ref; do
    tags=(-t "${ref%@*}:$VERSION")
    # Pre-releases never become `latest`.
    [[ "$VERSION" == *-* ]] || tags+=(-t "${ref%@*}:latest" -t "${ref%@*}:$minor" -t "${ref%@*}:$major")
    docker buildx imagetools create "${tags[@]}" "$ref" >/dev/null || { err "$n: could not move tags to $ref"; return 1; }
    log "$n: $VERSION$([[ "$VERSION" == *-* ]] || echo ", latest, $minor, $major") -> ${ref#*@}"
  done < <(python3 -c 'import json,sys
for k,v in sorted(json.load(open(sys.argv[1])).items()): print(k, v["ref"] if isinstance(v, dict) else v, sep="\t")' "$OUT/images.json")

  if ! git -C "$REPO" rev-parse -q --verify "refs/tags/$VERSION" >/dev/null; then
    git -C "$REPO" tag -a "$VERSION" -m "$VERSION" "$SHA"
  fi
  if [[ -z "$(git -C "$REPO" ls-remote --tags origin "refs/tags/$VERSION" 2>/dev/null)" ]]; then
    git -C "$REPO" push origin "refs/tags/$VERSION"
  fi
  local flags=(--title "$VERSION" --notes-file "$OUT/RELEASE_NOTES.md" --verify-tag)
  [[ "$VERSION" == *-* ]] && flags+=(--prerelease)
  gh release create "$VERSION" "${flags[@]}" "${assets[@]}" || { err "could not create the GitHub release"; return 1; }
  log "released $VERSION"
}

# ── run ──────────────────────────────────────────────────────────────────────

log "$VERSION @ $SHORT$([[ "$DRY_RUN" == 1 ]] && echo '  (DRY RUN: nothing will be pushed or published)')$([[ "$REHEARSAL" == 1 ]] && echo '  (REHEARSAL)')"
log "output: $OUT"
declare -A RESULT
failed=0
for s in "${STAGES[@]}"; do
  if [[ "$failed" == 1 && "$KEEP_GOING" == 0 ]]; then RESULT[$s]="not run"; continue; fi
  if [[ "$s" == publish && "$failed" == 1 ]]; then RESULT[$s]="not run (an earlier stage failed)"; continue; fi
  echo
  log "── $s ──"
  set +e
  ( set -e; "stage_$s" )
  rc=$?
  set -e
  if [[ $rc -eq 0 ]]; then RESULT[$s]="ok"; else RESULT[$s]="FAILED"; failed=1; fi
done
echo
log "summary for $VERSION:"
for s in "${STAGES[@]}"; do printf '[release]   %-10s %s\n' "$s" "${RESULT[$s]}"; done
if [[ "$failed" == 1 ]]; then
  log "NOT released."
  exit 1
fi
if [[ "$DRY_RUN" == 1 ]]; then log "dry run clean."; fi
