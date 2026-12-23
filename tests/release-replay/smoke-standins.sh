#!/usr/bin/env bash
# Build local stand-in images so scripts/release/smoke.sh can be REHEARSED on
# a machine that cannot pull the real release images, and write the compose
# override that swaps them in (`smoke.sh --standins FILE`).
#
# What is real and what is not in such a rehearsal:
#   real      the bundle, its install.sh, its compose file with every security
#             setting, `up --wait`, the backend healthcheck, media-core itself
#             (the binary built from this tree: scan + stream are genuine), the
#             smoke client and the teardown
#   stand-in  the image contents (this machine's own libraries, via
#             `docker import`), and backend / transcoder / iptv / recommender,
#             which are a stub that answers health and /api/version
#
# A release smoked this way is never publishable (scripts/release.sh checks).
#
# Usage: smoke-standins.sh --media-core-bin PATH --helper PATH --version vX.Y.Z --out FILE
#        smoke-standins.sh --remove
set -euo pipefail

IMAGES=(emerald-smoke-standin/media-core emerald-smoke-standin/stub)
MC=""; HELPER=""; VERSION=""; OUT=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --media-core-bin) MC="$2"; shift 2 ;;
    --helper) HELPER="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --remove) docker rmi -f "${IMAGES[@]}" >/dev/null 2>&1 || true; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ -x "$MC" && -x "$HELPER" && -n "$VERSION" && -n "$OUT" ]] || { echo "usage: see the header of $0" >&2; exit 2; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The real program behind a name: the first ELF on PATH (skips wrapper scripts).
elf() {
  local c
  while IFS= read -r c; do
    if [[ "$(head -c 4 "$c" | tr -d '\0')" == $'\x7fELF' ]]; then printf '%s' "$c"; return 0; fi
  done < <(type -ap "$1")
  echo "no ELF binary for $1 on PATH" >&2; return 1
}
# Copy a program and every shared library it loads into rootfs $1.
add() {
  local r="$1" src="$2" name="${3:-$(basename "$2")}" l
  mkdir -p "$r/bin"
  cp -L "$src" "$r/bin/$name"
  { ldd "$src" 2>/dev/null || true; } | { grep -o '/[^ ]*' || true; } | while read -r l; do
    mkdir -p "$r$(dirname "$l")"
    [ -e "$r$l" ] || cp -L "$l" "$r$l"
  done
}
rootfs() {
  local r="$1" b
  mkdir -p "$r/tmp" "$r/data" "$r/etc" "$r/media"
  for b in sh curl; do add "$r" "$(elf "$b")" "$b"; done
  printf 'root:x:0:0::/:/bin/sh\n' > "$r/etc/passwd"
}

rootfs "$work/mc"
add "$work/mc" "$MC" media-core
for b in ffprobe ffmpeg; do add "$work/mc" "$(elf "$b")" "$b"; done
tar -C "$work/mc" -c . | docker import --change 'ENV PATH=/bin' --change 'CMD ["/bin/media-core"]' - emerald-smoke-standin/media-core >/dev/null

rootfs "$work/stub"
add "$work/stub" "$HELPER" eex-release-smoke
tar -C "$work/stub" -c . | docker import --change 'ENV PATH=/bin' - emerald-smoke-standin/stub >/dev/null

stub() { # service port
  cat <<YAML
  $1:
    image: emerald-smoke-standin/stub
    pull_policy: never
    entrypoint: ["/bin/eex-release-smoke", "stub", "--port", "$2", "--release", "$VERSION"]
    command: []
YAML
}
{
  echo "# REHEARSAL ONLY — local stand-in images (tests/release-replay/smoke-standins.sh)."
  echo "services:"
  stub backend 3001
  cat <<YAML
  media-core:
    image: emerald-smoke-standin/media-core
    pull_policy: never
YAML
  stub transcoder 8003
  stub iptv 8004
  stub recommender 8000
} > "$OUT"
echo "built ${IMAGES[*]}; override: $OUT"
