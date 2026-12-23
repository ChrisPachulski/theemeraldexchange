#!/usr/bin/env bash
# first-film — does a newcomer actually get to a playing film ON SCREEN?
#
# The other install tests ask the API for a film's bytes. This one runs
# install.sh with a media folder, then does the rest in a browser with nothing
# but what the installer printed: claims the server, opens Movies, clicks a
# film, and waits until its picture moves. (A default install once hid the
# Movies tab while every API test passed.)
#
#   EMERALD_IMAGE=emerald:local tests/first-film/run.sh [screenshot folder]
#
# Prints seconds from the install command to the moving picture. Typing is
# instant here and the image is already on the machine, so neither is in it.
# Env: CHROME (browser with H.264; default Google Chrome, else Playwright's).
# Needs docker + compose, ffmpeg, node with this repo's node_modules.
set -euo pipefail
repo="$(cd "$(dirname "$0")/../.." && pwd)"
image="${EMERALD_IMAGE:?set EMERALD_IMAGE to a one-container image}"
shots="${1:-}"; [ -z "$shots" ] || mkdir -p "$shots"
[ -z "$(docker ps -aq -f name='^emerald$')" ] || { echo "a container named emerald already exists here" >&2; exit 2; }
work="$(mktemp -d "${TMPDIR:-/tmp}/first-film.XXXXXX")"; chmod 755 "$work"
export COMPOSE_PROJECT_NAME="first-film-$$"
cleanup() {
  (cd "$work/install" 2>/dev/null && docker compose -f docker-compose.one.yml down -v --timeout 20 >/dev/null 2>&1) || true
  rm -rf "$work"
}
trap cleanup EXIT
film="$work/media/Movies/Night Harbor (2019)"
mkdir -p "$film" "$work/install"
ffmpeg -v error -f lavfi -i testsrc2=size=1280x720:rate=24:duration=30 \
  -f lavfi -i sine=frequency=440:duration=30 -c:v libx264 -preset veryfast \
  -pix_fmt yuv420p -g 48 -c:a aac -movflags +faststart "$film/Night Harbor (2019).mp4" </dev/null
chmod -R a+rX "$work/media"
port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("",0)); print(s.getsockname()[1])')"
start="$(date +%s%3N)"
(cd "$work/install" && EMERALD_SOURCE="$repo/selfhost" EMERALD_IMAGE="$image" EMERALD_PULL=0 \
  EMERALD_PORT="$port" sh "$repo/selfhost/install.sh" "$work/media" </dev/null) > "$work/log" 2>&1 \
  || { cat "$work/log" >&2; exit 1; }
url="$(grep -oE 'http://localhost:[0-9]+' "$work/log" | head -n1)"
code="$(grep -oE '^ +[0-9A-Z]{4}-[0-9A-Z]{4}$' "$work/log" | tr -d ' ')"
NODE_PATH="$repo/node_modules" node "$repo/tests/first-film/film.cjs" "$url" "$code" "$start" "$shots"
