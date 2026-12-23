#!/bin/bash
# Try antenna TV on this computer, with no antenna and no tuner box: made-up
# channels from a software tuner, through the real service and the real web app.
# What it does and what it cannot show: scripts/try-antenna.md
#
#   scripts/try-antenna.sh              build, start, open the printed address
#   scripts/try-antenna.sh --port 9000  another port (default 8780)
#   scripts/try-antenna.sh --native     without Docker: Rust, Node, ffmpeg, python3
#   scripts/try-antenna.sh --clean      remove everything it made
#
# Works with the bash 3.2 that macOS has.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
NAME=emerald-try-antenna
HOME_DIR=${TRY_ANTENNA_HOME:-${XDG_CACHE_HOME:-$HOME/.cache}/$NAME}
MARK=$HOME_DIR/.made-by-try-antenna
PORT=8780
MODE=""
CLEAN=0

say() { echo "[try-antenna] $*"; }
die() { echo "[try-antenna] $*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

while [ $# -gt 0 ]; do
  case $1 in
    --port) [ $# -ge 2 ] || die "--port needs a number"; PORT=$2; shift ;;
    --docker) MODE=docker ;;
    --native) MODE=native ;;
    --clean) CLEAN=1 ;;
    -h|--help) sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown option $1 (see --help)" ;;
  esac
  shift
done
case $PORT in ''|*[!0-9]*) die "--port needs a number, not '$PORT'" ;; esac
[ "$PORT" -ge 1024 ] && [ "$PORT" -le 65535 ] || die "--port must be between 1024 and 65535"

docker_up() { have docker && docker info >/dev/null 2>&1; }

if [ "$CLEAN" = 1 ]; then
  if docker_up; then
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    docker volume rm "$NAME" >/dev/null 2>&1 && say "removed its Docker volume" || true
    docker image rm "$NAME" >/dev/null 2>&1 && say "removed its Docker image" || true
  elif have docker; then
    say "Docker is not running, so its Docker volume and image (if any) are still there"
  fi
  # Only a folder this script made: TRY_ANTENNA_HOME could name anything.
  if [ -f "$MARK" ]; then
    if [ -f "$HOME_DIR/data/running.pid" ] && kill -0 "$(cat "$HOME_DIR/data/running.pid")" 2>/dev/null; then
      die "it is still running; stop it with Ctrl-C first"
    fi
    rm -rf "$HOME_DIR"
    say "removed $HOME_DIR"
  fi
  say "clean"
  exit 0
fi

if [ -z "$MODE" ]; then
  if docker_up; then
    MODE=docker
  elif have cargo && have node; then
    say "Docker is not running; using Rust, Node and ffmpeg from this computer"
    MODE=native
  else
    die "start Docker first (or install Rust, Node, ffmpeg and python3, and use --native)"
  fi
fi

if [ "$MODE" = docker ]; then
  docker_up || die "Docker is not running"
  say "building (the first time takes a while: it compiles the real services)"
  DOCKER_BUILDKIT=1 docker build -f "$ROOT/scripts/try-antenna/Dockerfile" -t "$NAME" \
    --build-arg CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-}" "$ROOT"
  # Published on this computer only. Ctrl-C reaches the container; --init and
  # the stop time let it close its recordings.
  exec docker run --rm --init --name "$NAME" --stop-timeout 45 \
    -p "127.0.0.1:$PORT:$PORT" -v "$NAME:/data" "$NAME" --port "$PORT"
fi

for tool in cargo node npm ffmpeg ffprobe python3; do
  have "$tool" || die "--native needs $tool"
done
NODE_MAJOR=$(node -p 'process.versions.node.split(".")[0]')
[ "$NODE_MAJOR" -ge 22 ] || die "--native needs Node 22 or newer"
# No pipe into grep -q: it closes early and pipefail calls that a failure.
FILTERS=$(ffmpeg -hide_banner -filters 2>/dev/null)
case $FILTERS in
  *" drawtext "*) ;;
  *) die "this ffmpeg cannot draw text (no drawtext filter); use Docker, or an ffmpeg built with freetype" ;;
esac

if [ -d "$HOME_DIR" ] && [ ! -f "$MARK" ] && [ -n "$(ls -A "$HOME_DIR")" ]; then
  die "$HOME_DIR exists and is not this demo's; set TRY_ANTENNA_HOME to another folder"
fi
mkdir -p "$HOME_DIR/web" "$HOME_DIR/data"
touch "$MARK"
cd "$ROOT"

say "building the services (the first time takes a while)"
PROFILE=${TRY_ANTENNA_PROFILE:-release}
cargo build --profile "$PROFILE" -p softtuner -p iptv -p gateway --bin softtuner --bin iptv --bin eex-gateway
OUT_DIR=$PROFILE
[ "$PROFILE" = dev ] && OUT_DIR=debug
BIN=$(cargo metadata --format-version 1 --no-deps | node -e '
  let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => console.log(JSON.parse(s).target_directory))')/$OUT_DIR

say "building the web app"
[ -d node_modules ] || npm ci --ignore-scripts --no-audit --no-fund
VITE_API_BASE_URL='' npx vite build --logLevel warn --outDir "$HOME_DIR/web/dist" --emptyOutDir

"$ROOT/scripts/try-antenna/broadcasts.sh" "$HOME_DIR/streams"

exec node scripts/try-antenna/demo.mjs --data "$HOME_DIR/data" --bin "$BIN" --web "$HOME_DIR/web" \
  --streams "$HOME_DIR/streams" --port "$PORT"
