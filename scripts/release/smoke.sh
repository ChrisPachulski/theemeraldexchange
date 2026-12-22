#!/usr/bin/env bash
# smoke.sh — install the bundle that was just built into a clean directory,
# start it, and prove it works. The release fails if this fails.
#
#   1. unpack the bundle tarball into an empty directory
#   2. make a tiny sample movie and point MEDIA_PATH at it
#   3. run the bundle's OWN install.sh (secrets, `docker compose pull`)
#   4. `docker compose up -d --wait` — every container must start and every
#      healthcheck must pass (a probe that cannot run, or a container that
#      crash-loops under its capabilities, fails here)
#   5. eex-release-smoke: /api/health · /api/version is THIS release · the web
#      app is served · the sample title was scanned · its stream bytes are the
#      sample file's bytes
#   6. tear everything down (containers, volumes, the directory) — always
#
# The bundle's compose file is used unmodified; a generated override only
# renames the project/containers, moves the published port to a free one and
# publishes media-core on loopback so step 5 can ask it directly.
#
# Usage: scripts/release/smoke.sh --bundle FILE.tar.gz|DIR --version vX.Y.Z
#          [--helper PATH] [--standins FILE] [--workdir DIR] [--timeout SECS]
#          [--mark FILE] [--keep]
#   --mark      on success write "real|standins <sha256 of the bundle>" to FILE
#               (scripts/release.sh publishes only a bundle with a "real" mark)
#   --helper    prebuilt eex-release-smoke (default: cargo build -p release-smoke)
#   --standins  REHEARSAL ONLY: an extra compose override that swaps images for
#               local stand-ins on a machine that cannot pull the real ones.
#               scripts/release.sh refuses to publish a release smoked this way.
# Exit: 0 passed · 1 failed · 2 usage error
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$HERE/../.." && pwd)
BUNDLE=""; VERSION=""; HELPER=""; STANDINS=""; WORKDIR=""; TIMEOUT=300; KEEP=0; MARK=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --bundle) BUNDLE="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --helper) HELPER="$2"; shift 2 ;;
    --standins) STANDINS="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --timeout) TIMEOUT="$2"; shift 2 ;;
    --keep) KEEP=1; shift ;;
    --mark) MARK="$2"; shift 2 ;;
    -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"; exit 0 ;;
    *) echo "smoke: unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ -n "$BUNDLE" && -n "$VERSION" ]] || { echo "smoke: --bundle and --version are required" >&2; exit 2; }
BUNDLE=$(cd -- "$(dirname -- "$BUNDLE")" && pwd)/$(basename -- "$BUNDLE")
[[ -z "$STANDINS" ]] || STANDINS=$(cd -- "$(dirname -- "$STANDINS")" && pwd)/$(basename -- "$STANDINS")

say() { echo "[smoke] $*"; }
die() { echo "[smoke] FAILED: $*" >&2; exit 1; }

if [[ -z "$HELPER" ]]; then
  say "building eex-release-smoke"
  ( cd "$REPO" && cargo build --quiet --release -p release-smoke ${CARGO_BUILD_JOBS:+-j "$CARGO_BUILD_JOBS"} ) || die "could not build the smoke client"
  HELPER="${CARGO_TARGET_DIR:-$REPO/target}/release/eex-release-smoke"
fi
[[ -x "$HELPER" ]] || die "smoke client not found at $HELPER"

WORK=$(mktemp -d "${WORKDIR:-${TMPDIR:-/tmp}}/emerald-smoke.XXXXXX")
ID="emerald-smoke-$(basename "$WORK" | tr -dc 'A-Za-z0-9' | tail -c 7 | tr '[:upper:]' '[:lower:]')"
INST="$WORK/install"
started=0

teardown() {
  local rc=$?
  set +e
  if [[ "$started" == 1 ]]; then
    if [[ $rc -ne 0 ]]; then
      echo "[smoke] ── container state at failure ──"
      ( cd "$INST" && docker compose ps -a 2>&1 | sed 's/^/[smoke]   /' )
      ( cd "$INST" && docker compose logs --no-color --tail 25 2>&1 | sed 's/^/[smoke]   /' | tail -n 120 )
    fi
    ( cd "$INST" && docker compose down -v --remove-orphans --timeout 5 >/dev/null 2>&1 )
  fi
  if [[ "$KEEP" == 0 ]]; then rm -rf "$WORK"; else echo "[smoke] kept $WORK"; fi
  if [[ $rc -eq 0 ]]; then echo "[smoke] PASSED — torn down"; else echo "[smoke] FAILED (exit $rc) — torn down"; fi
  exit $rc
}
trap teardown EXIT

# 1 ── clean install directory ───────────────────────────────────────────────
mkdir -p "$INST"
if [[ -d "$BUNDLE" ]]; then cp -R "$BUNDLE"/. "$INST"/
else tar -xzf "$BUNDLE" -C "$INST" --strip-components=1
fi
[[ -f "$INST/docker-compose.yml" && -f "$INST/install.sh" ]] || die "bundle has no docker-compose.yml / install.sh"
[[ "$(cat "$INST/VERSION" 2>/dev/null)" == "$VERSION" ]] || die "bundle VERSION is '$(cat "$INST/VERSION" 2>/dev/null)', expected $VERSION"
unpinned=$(grep -E '^\s*image:' "$INST/docker-compose.yml" | grep -v '@sha256:' || true)
[[ -z "$unpinned" ]] || die "bundle compose file has an image that is not pinned by digest: $unpinned"
say "installed bundle $VERSION into a clean directory"

# 2 ── sample title ──────────────────────────────────────────────────────────
TITLE="Emerald Smoke"
MOVIE_DIR="$WORK/media/Movies/$TITLE (2020)"
SAMPLE="$MOVIE_DIR/$TITLE (2020).mp4"
mkdir -p "$MOVIE_DIR"
FF_ARGS=(-hide_banner -loglevel error -f lavfi -i "testsrc=duration=2:size=320x240:rate=10"
         -f lavfi -i "sine=frequency=440:duration=2" -c:v libx264 -pix_fmt yuv420p -c:a aac -shortest -y)
if command -v ffmpeg >/dev/null 2>&1; then
  ffmpeg "${FF_ARGS[@]}" "$SAMPLE" || die "could not generate the sample movie"
else
  # No ffmpeg on this host: use the one inside the bundle's transcoder image.
  timg=$(awk '/^  transcoder:/{f=1} f && /image:/{print $2; exit}' "$INST/docker-compose.yml")
  chmod 777 "$MOVIE_DIR"
  docker run --rm --entrypoint ffmpeg -v "$MOVIE_DIR:/out" "$timg" "${FF_ARGS[@]}" "/out/$TITLE (2020).mp4" \
    || die "could not generate the sample movie (no host ffmpeg, and the transcoder image could not run it)"
fi
chmod -R a+rX "$WORK/media"
say "sample movie: $(stat -c %s "$SAMPLE") bytes"

# 3 ── the bundle's own installer ────────────────────────────────────────────
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
GW_PORT=$(free_port); MC_PORT=$(free_port)
{
  echo "name: $ID"
  echo "services:"
  for svc in $(awk '/^services:/{f=1; next} /^[a-z]/{f=0} f && /^  [a-z0-9-]+:$/{sub(":",""); print $1}' "$INST/docker-compose.yml"); do
    echo "  $svc:"
    echo "    container_name: $ID-$svc"
    case "$svc" in
      backend) printf '    ports: !override\n      - "127.0.0.1:%s:3001"\n' "$GW_PORT" ;;
      media-core) printf '    ports:\n      - "127.0.0.1:%s:8002"\n' "$MC_PORT" ;;
    esac
  done
} > "$INST/smoke.override.yml"
export COMPOSE_FILE="docker-compose.yml:smoke.override.yml"
if [[ -n "$STANDINS" ]]; then
  cp "$STANDINS" "$INST/smoke.standins.yml"
  COMPOSE_FILE="$COMPOSE_FILE:smoke.standins.yml"
  say "REHEARSAL: images replaced by local stand-ins ($STANDINS)"
fi
cp "$INST/.env.example" "$INST/.env"
sed -i "s|^MEDIA_PATH=.*|MEDIA_PATH=$WORK/media|" "$INST/.env"
grep -q '^MEDIA_PATH=' "$INST/.env" || echo "MEDIA_PATH=$WORK/media" >> "$INST/.env"
started=1
say "running the bundle's install.sh"
( cd "$INST" && sh ./install.sh </dev/null 2>&1 | sed 's/^/[smoke]   install: /' ) \
  || die "install.sh failed (it pulls every image: one that is missing or private fails here)"
for key in SESSION_SECRET STREAM_TOKEN_SECRET DEVICE_TOKEN_SECRET INTERNAL_PRINCIPAL_SECRET RECOMMENDER_EVENT_SECRET; do
  grep -qE "^${key}=.{32,}" "$INST/.env" || die "install.sh did not generate $key"
done

# 4 ── boot ──────────────────────────────────────────────────────────────────
say "docker compose up -d --wait (timeout ${TIMEOUT}s)"
( cd "$INST" && docker compose up -d --wait --wait-timeout "$TIMEOUT" 2>&1 | tail -n 15 | sed 's/^/[smoke]   up: /' ) \
  || die "the stack did not come up healthy"

# 5 ── it actually works ─────────────────────────────────────────────────────
"$HELPER" check \
  --gateway "http://127.0.0.1:$GW_PORT" --media-core "http://127.0.0.1:$MC_PORT" \
  --env-file "$INST/.env" --sample "$SAMPLE" --title "$TITLE" \
  --expect-release "$VERSION" --timeout "$TIMEOUT" \
  || die "the installed bundle does not work"

if [[ -n "$MARK" ]]; then
  kind=real; [[ -z "$STANDINS" ]] || kind=standins
  if [[ -f "$BUNDLE" ]]; then sum=$(sha256sum "$BUNDLE" | cut -d' ' -f1); else sum=directory; fi
  echo "$kind $sum" > "$MARK"
fi
