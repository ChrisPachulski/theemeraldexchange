#!/usr/bin/env bash
# smoke.sh — install the bundle that was just built into a clean directory the
# way a household does, and prove it works. The release fails if this fails.
#
# For the one-container bundle (the main download), then the five-container one:
#   1. unpack the bundle tarball into an empty directory
#   2. make a tiny sample movie
#   3. run the bundle's OWN install.sh with the media folder as its only input:
#      it pulls, starts and waits until every healthcheck passes
#   4. eex-release-smoke, through the public port only: health · /api/version
#      is THIS release · the web app is served · the library is shut before the
#      claim · the claim code makes the owner · the sample title was scanned ·
#      its stream bytes are the sample file's bytes
#   5. tear everything down (containers, volumes, the directory) — always
#
# The compose files are used unmodified: only the published port and the
# project name differ from a real install. Their container names are fixed, so
# this refuses to run beside an install that already uses them.
#
# Usage: scripts/release/smoke.sh --bundle FILE.tar.gz|DIR --version vX.Y.Z
#          [--kinds one,services] [--helper PATH] [--image NAME=REF ...]
#          [--workdir DIR] [--timeout SECS] [--mark FILE] [--keep]
#   --kinds     which bundles to install (default: one,services)
#   --mark      on success write "real|partial <sha256 of the bundle>" to FILE;
#               "real" only when both bundles passed with their pinned images
#               (scripts/release.sh publishes nothing less)
#   --helper    prebuilt eex-release-smoke (default: cargo build -p release-smoke)
#   --image     REHEARSAL ONLY: run local image REF where the bundle pins
#               theemeraldexchange-NAME, on a machine that cannot pull it
# Exit: 0 passed · 1 failed · 2 usage error
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$HERE/../.." && pwd)
BUNDLE=""; VERSION=""; HELPER=""; WORKDIR=""; TIMEOUT=300; KEEP=0; MARK=""; KINDS="one,services"; IMAGES=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --bundle) BUNDLE="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --kinds) KINDS="$2"; shift 2 ;;
    --helper) HELPER="$2"; shift 2 ;;
    --image) IMAGES+=("$2"); shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --timeout) TIMEOUT="$2"; shift 2 ;;
    --keep) KEEP=1; shift ;;
    --mark) MARK="$2"; shift 2 ;;
    -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"; exit 0 ;;
    *) echo "smoke: unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ -n "$BUNDLE" && -n "$VERSION" ]] || { echo "smoke: --bundle and --version are required" >&2; exit 2; }
IFS=',' read -r -a KIND_LIST <<< "$KINDS"
for k in "${KIND_LIST[@]}"; do
  [[ "$k" == one || "$k" == services ]] || { echo "smoke: --kinds takes one and services, not '$k'" >&2; exit 2; }
done
BUNDLE=$(cd -- "$(dirname -- "$BUNDLE")" && pwd)/$(basename -- "$BUNDLE")

say() { echo "[smoke] $*"; }
die() { echo "[smoke] FAILED: $*" >&2; exit 1; }

if [[ -z "$HELPER" ]]; then
  say "building eex-release-smoke"
  ( cd "$REPO" && cargo build --quiet --release -p release-smoke ${CARGO_BUILD_JOBS:+-j "$CARGO_BUILD_JOBS"} ) || die "could not build the smoke client"
  HELPER="${CARGO_TARGET_DIR:-$REPO/target}/release/eex-release-smoke"
fi
[[ -x "$HELPER" ]] || die "smoke client not found at $HELPER"

WORK=$(mktemp -d "${WORKDIR:-${TMPDIR:-/tmp}}/emerald-smoke.XXXXXX")
# The containers' unprivileged user must be able to reach the sample movie.
chmod 755 "$WORK"
COMPOSE_PROJECT_NAME="emerald-smoke-$(basename "$WORK" | tr -dc 'A-Za-z0-9' | tail -c 7 | tr '[:upper:]' '[:lower:]')"
export COMPOSE_PROJECT_NAME
INST=""; FILE=""   # the install that is up right now, if any

down() { ( cd "$INST" && docker compose -f "$FILE" down -v --remove-orphans --timeout 20 >/dev/null 2>&1 ); INST=""; }
teardown() {
  local rc=$?
  set +e
  if [[ -n "$INST" ]]; then
    if [[ $rc -ne 0 ]]; then
      echo "[smoke] ── container state at failure ──"
      ( cd "$INST" && docker compose -f "$FILE" ps -a 2>&1 | sed 's/^/[smoke]   /' )
      # The one-time claim code is dead with this install, so logs are safe to print.
      ( cd "$INST" && docker compose -f "$FILE" logs --no-color --tail 25 2>&1 | sed 's/^/[smoke]   /' | tail -n 120 )
    fi
    down
  fi
  if [[ "$KEEP" == 0 ]]; then rm -rf "$WORK"; else echo "[smoke] kept $WORK"; fi
  if [[ $rc -eq 0 ]]; then echo "[smoke] PASSED ($KINDS) — torn down"; else echo "[smoke] FAILED (exit $rc) — torn down"; fi
  exit $rc
}
trap teardown EXIT

unpack() { # kind -> a clean install directory in $WORK/<kind>
  local dir="$WORK/$1" img
  mkdir -p "$dir"
  if [[ -d "$BUNDLE" ]]; then cp -R "$BUNDLE"/. "$dir"/
  else tar -xzf "$BUNDLE" -C "$dir" --strip-components=1
  fi
  [[ -f "$dir/$FILE" && -f "$dir/install.sh" ]] || die "bundle has no $FILE / install.sh"
  [[ "$(cat "$dir/VERSION" 2>/dev/null)" == "$VERSION" ]] || die "bundle VERSION is '$(cat "$dir/VERSION" 2>/dev/null)', expected $VERSION"
  img=$(grep -E '^\s*image:' "$dir/$FILE" | grep -v '@sha256:' || true)
  [[ -z "$img" ]] || die "$FILE has an image that is not pinned by digest: $img"
}

# ── sample title ────────────────────────────────────────────────────────────
TITLE="Emerald Smoke"
MOVIE_DIR="$WORK/media/Movies/$TITLE (2020)"
SAMPLE="$MOVIE_DIR/$TITLE (2020).mp4"
mkdir -p "$MOVIE_DIR"
FF_ARGS=(-hide_banner -loglevel error -f lavfi -i "testsrc=duration=2:size=320x240:rate=10"
         -f lavfi -i "sine=frequency=440:duration=2" -c:v libx264 -pix_fmt yuv420p -c:a aac -shortest -y)
if command -v ffmpeg >/dev/null 2>&1; then
  ffmpeg "${FF_ARGS[@]}" "$SAMPLE" || die "could not generate the sample movie"
else
  # No ffmpeg on this host: use the one inside the one-container image.
  FILE=docker-compose.one.yml; unpack probe
  timg=$(awk '/^ *image:/{print $2; exit}' "$WORK/probe/$FILE")
  chmod 777 "$MOVIE_DIR"
  docker run --rm --user "$(id -u):$(id -g)" --entrypoint ffmpeg -v "$MOVIE_DIR:/out" "$timg" "${FF_ARGS[@]}" "/out/$TITLE (2020).mp4" \
    || die "could not generate the sample movie (no host ffmpeg, and the bundle's image could not run it)"
fi
chmod -R a+rX "$WORK/media"
say "sample movie: $(stat -c %s "$SAMPLE") bytes"

free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }

smoke_kind() {
  local kind="$1" dir="$WORK/$1" port svc code_file pull=1 pair taken
  say "── $kind ──"
  if [[ "$kind" == one ]]; then FILE=docker-compose.one.yml; svc=emerald; code_file=/data/claim-code
  else FILE=docker-compose.yml; svc=backend; code_file=/app/data/claim-code
  fi
  unpack "$kind"
  taken=$(comm -12 <(awk '/^ *container_name:/{print $2}' "$dir/$FILE" | tr -d '"' | sort) <(docker ps -a --format '{{.Names}}' | sort))
  [[ -z "$taken" ]] || die "containers named $(echo $taken) already exist here; run the smoke test on a machine without an install"
  for pair in ${IMAGES[@]+"${IMAGES[@]}"}; do
    sed -i -E "s#^( *image: ).*/theemeraldexchange-${pair%%=*}@sha256:.*#\1${pair#*=}#" "$dir/$FILE"
    pull=0
  done
  [[ "$pull" == 1 ]] || say "REHEARSAL: local images instead of the pinned ones (${IMAGES[*]})"
  port=$(free_port)
  INST="$dir"
  say "sh install.sh <media folder>"
  # One container is what install.sh does by itself, so that run names nothing.
  local choice=(); [[ "$kind" == one ]] || choice=("EMERALD_BUNDLE=$kind")
  # Updates off: this release is not the published one yet, and the updater
  # would rightly look for that.
  ( cd "$dir" && env -u EMERALD_BUNDLE ${choice[@]+"${choice[@]}"} EMERALD_UPDATES=off EMERALD_PORT="$port" EMERALD_PULL="$pull" \
      timeout "$TIMEOUT" sh ./install.sh "$WORK/media" </dev/null > "$WORK/$kind.log" 2>&1 ) \
    || { sed 's/^/[smoke]   install: /' "$WORK/$kind.log"; die "install.sh failed (an image that is missing or private, or a container that never gets healthy, fails here)"; }
  local code; code=$(cd "$dir" && docker compose -f "$FILE" exec -T "$svc" cat "$code_file") || die "a fresh install has no claim code"
  # What the household is told must be the code that works.
  grep -qF "$code" "$WORK/$kind.log" || die "install.sh did not print the owner's claim code"
  "$HELPER" check --gateway "http://127.0.0.1:$port" --claim-code "$code" \
    --sample "$SAMPLE" --title "$TITLE" --expect-release "$VERSION" --timeout "$TIMEOUT" \
    || die "the installed $kind bundle does not work"
  updater_works "$dir"
  down
}

# The updater's own image, on this architecture: it starts, reaches Docker and
# finds the install. (That it updates and goes back: tests/self-update/run.sh.)
updater_works() {
  local dir="$1" pair rc=0
  for pair in ${IMAGES[@]+"${IMAGES[@]}"}; do
    sed -i -E "s#^( *image: ).*/theemeraldexchange-${pair%%=*}@sha256:.*#\1${pair#*=}#" "$dir/docker-compose.updater.yml"
  done
  if [[ ${#IMAGES[@]} -gt 0 ]] && grep -q 'theemeraldexchange-updater@' "$dir/docker-compose.updater.yml"; then
    say "REHEARSAL: no local updater image given; not tested"; return 0
  fi
  ( cd "$dir" && EMERALD_DIR="$dir" docker compose -p "$COMPOSE_PROJECT_NAME-updater" -f docker-compose.updater.yml \
      run --rm -T updater selftest ) || rc=$?
  case "$rc" in
    0) say "the updater works here" ;;
    4) say "the updater works here; updates stay off, no release key is committed" ;;
    *) die "the updater image does not work here (exit $rc)" ;;
  esac
}
for k in "${KIND_LIST[@]}"; do smoke_kind "$k"; done

if [[ -n "$MARK" ]]; then
  proof=real
  [[ ${#IMAGES[@]} -eq 0 && ",$KINDS," == *,one,* && ",$KINDS," == *,services,* ]] || proof=partial
  if [[ -f "$BUNDLE" ]]; then sum=$(sha256sum "$BUNDLE" | cut -d' ' -f1); else sum=directory; fi
  echo "$proof $sum" > "$MARK"
fi
