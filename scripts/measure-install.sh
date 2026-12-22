#!/usr/bin/env bash
# measure-install.sh — how long from "the download is on disk" to a film
# playing, for the two packagings of the self-hosted server:
#
#   program    the single program:   emerald --media <folder>
#   container  the container bundle: selfhost/install.sh <folder>
#              (EMERALD_BUNDLE=one: selfhost/docker-compose.one.yml)
#
# For each it starts a FRESH install (empty data folder / volume, no .env) on a
# small generated library and reports wall-clock seconds from the start
# command to:
#   health   GET /api/health answers 200
#   title    the first scanned film is listed by GET /api/media/movies
#   bytes    the first bytes of that film's stream arrive (direct play)
# and, for the container bundle, when install.sh itself returned.
#
# Downloading is NOT in these numbers (it depends on the line, and dominates
# on a clean machine), so the sizes are printed separately: the program's
# size on disk and gzipped, the image's size on disk and as a gzipped
# `docker save` (close to what a pull transfers).
#
# Usage:  scripts/measure-install.sh [program|container|both]   (default both)
#
# Env:
#   MEASURE_RUNS       fresh installs per packaging (default 3)
#   MEASURE_MEDIA      an existing library to use instead of the generated one
#   EMERALD_BIN        the emerald binary        (default: cargo build --release)
#   EMERALD_COOKIE_BIN the eex-session-cookie example binary (same default)
#   EMERALD_IMAGE      a prebuilt one-container image; default builds
#                      `docker build --target emerald` from the repo Dockerfile
#   MEASURE_PORT       first port to use (default 3901)
#   CARGO_BUILD_JOBS   passed to cargo / docker build when they have to build
#
# Needs: bash, curl, ffmpeg (sample library; the program needs it too), and
# for `container`, docker with the compose plugin. Sign-in is not part of the
# measurement: the server is started with ADMIN_SUBS naming a throwaway owner
# and the script signs a session for it with the fresh install's own
# SESSION_SECRET (crates/emerald/examples/eex-session-cookie.rs).
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
mode="${1:-both}"
runs="${MEASURE_RUNS:-3}"
port="${MEASURE_PORT:-3901}"
owner="local:01J0000000000000000000TEST"
work="$(mktemp -d "${TMPDIR:-/tmp}/emerald-measure.XXXXXX")"
# The container's unprivileged user must be able to read the sample library
# inside it; the throwaway secrets copied out below are written 0600.
chmod 755 "$work"
target="${CARGO_TARGET_DIR:-$repo/target}"
server_pid=""
compose_dir=""
project=""

cleanup() {
  if [[ -n "$server_pid" ]] && kill -0 "$server_pid" 2>/dev/null; then
    kill -TERM "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  if [[ -n "$compose_dir" && -f "$compose_dir/docker-compose.one.yml" ]]; then
    (cd "$compose_dir" && COMPOSE_PROJECT_NAME="$project" docker compose -f docker-compose.one.yml down -v --timeout 20 >/dev/null 2>&1) || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

now_ms() {
  local t
  t="$(date +%s%N)"
  if [[ "$t" =~ ^[0-9]+$ ]]; then echo $((t / 1000000)); else python3 -c 'import time; print(int(time.time()*1000))'; fi
}
# Seconds with two decimals between two now_ms readings.
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.2f", (b - a) / 1000 }'; }
median() { sort -n | awk '{ v[NR] = $1 } END { if (!NR) printf "-"; else if (NR % 2) printf "%.2f", v[(NR + 1) / 2]; else printf "%.2f", (v[NR / 2] + v[NR / 2 + 1]) / 2 }'; }
mb() { awk -v b="$1" 'BEGIN { printf "%.1f MB", b / 1000000 }'; }

need() { command -v "$1" >/dev/null 2>&1 || { echo "measure-install: $1 is required" >&2; exit 1; }; }
need curl
need awk

# ── the sample library: three short H.264/AAC films, named like real ones ──
media="${MEASURE_MEDIA:-}"
if [[ -z "$media" ]]; then
  need ffmpeg
  media="$work/media"
  film() { # title-with-year  ext  seconds  tone
    local dir="$media/Movies/$1"
    mkdir -p "$dir"
    ffmpeg -v error -y -f lavfi -i "testsrc2=size=640x360:rate=24:duration=$3" \
      -f lavfi -i "sine=frequency=$4:duration=$3" \
      -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 48 -c:a aac -b:a 96k \
      -movflags +faststart "$dir/$1.$2" </dev/null
  }
  film "Night Harbor (2019)" mp4 20 440
  film "Paper Lanterns (2021)" mkv 20 550
  film "The Quiet Orchard (2015)" mp4 12 660
fi

# ── the walk every packaging is timed on ──────────────────────────────────
# wait_http <url> <seconds> [curl args...]: 0 once the URL answers 2xx.
wait_http() {
  local url="$1" limit="$2" deadline
  shift 2
  deadline=$(( $(date +%s) + limit ))
  until curl -fsS -m 3 -o /dev/null "$@" "$url" 2>/dev/null; do
    (( $(date +%s) < deadline )) || return 1
    sleep 0.05
  done
}

# first_film <base> <cookie> <seconds>: prints "<id>" of the first listed film.
first_film() {
  local base="$1" cookie="$2" deadline body id
  deadline=$(( $(date +%s) + $3 ))
  while :; do
    body="$(curl -fsS -m 3 -H "Cookie: $cookie" "$base/api/media/movies" 2>/dev/null || true)"
    id="$(printf '%s' "$body" | sed -n 's/.*"items":\[{[^}]*"id":\([0-9][0-9]*\).*/\1/p')"
    if [[ -n "$id" ]]; then echo "$id"; return 0; fi
    (( $(date +%s) < deadline )) || return 1
    sleep 0.05
  done
}

# first_bytes <base> <cookie> <id>: grant direct play as an mp4/H.264 browser
# would, then read the stream's first 64 KiB; fails unless they are video.
first_bytes() {
  local base="$1" cookie="$2" id="$3" grant url out="$work/first.bin"
  grant="$(curl -fsS -m 10 -X POST -H "Cookie: $cookie" -H "Origin: $base" \
    -H 'Content-Type: application/json' \
    -d '{"containers":["mp4","mov","mkv","matroska","webm"],"video_codecs":["h264"]}' \
    "$base/api/media/play/movie/$id/grant")"
  url="$(printf '%s' "$grant" | sed -n 's/.*"streamUrl":"\([^"]*\)".*/\1/p')"
  [[ -n "$url" ]] || { echo "no streamUrl in grant: $grant" >&2; return 1; }
  curl -fsS -m 20 -H "Cookie: $cookie" -r 0-65535 -o "$out" \
    "$base$url?containers=mp4,mov,mkv,matroska,webm&video_codecs=h264"
  [[ "$(wc -c < "$out")" -eq 65536 ]] || { echo "short stream read" >&2; return 1; }
  # An mp4 `ftyp` box or a Matroska EBML header: real container bytes.
  if ! { head -c 12 "$out" | grep -aq ftyp || [[ "$(head -c 4 "$out" | od -An -tx1 | tr -d ' \n')" == 1a45dfa3 ]]; }; then
    echo "stream did not start with video container bytes" >&2
    return 1
  fi
}

ensure_binaries() {
  bin="${EMERALD_BIN:-$target/release/emerald}"
  cookie_bin="${EMERALD_COOKIE_BIN:-$target/release/examples/eex-session-cookie}"
  if [[ ! -x "$bin" || ! -x "$cookie_bin" ]]; then
    echo "→ building emerald (release) — this is not part of the measurement" >&2
    [[ -f "$repo/dist/index.html" ]] || (cd "$repo" && npm ci --ignore-scripts && npx vite build) >&2
    (cd "$repo" && cargo build --release -p emerald --bin emerald --example eex-session-cookie) >&2
  fi
}

results="$work/results.tsv"
: > "$results"

measure_program() {
  ensure_binaries
  local i t0 th tt tb data base cookie id
  for ((i = 1; i <= runs; i++)); do
    data="$work/data-program-$i"
    base="http://127.0.0.1:$port"
    t0="$(now_ms)"
    env -i PATH="$PATH" HOME="$work/home" ADMIN_SUBS="$owner" \
      "$bin" --media "$media" --data "$data" --bind 127.0.0.1 --port "$port" \
      > "$work/program-$i.log" 2>&1 &
    server_pid=$!
    wait_http "$base/api/health" 120 || { cat "$work/program-$i.log" >&2; exit 1; }
    th="$(now_ms)"
    cookie="$("$cookie_bin" "$data" "$owner")"
    id="$(first_film "$base" "$cookie" 120)" || { cat "$work/program-$i.log" >&2; exit 1; }
    tt="$(now_ms)"
    first_bytes "$base" "$cookie" "$id"
    tb="$(now_ms)"
    kill -TERM "$server_pid"
    wait "$server_pid" || { echo "emerald did not stop cleanly" >&2; exit 1; }
    server_pid=""
    printf 'program\t%s\t%s\t%s\t%s\t-\n' "$i" "$(secs "$t0" "$th")" "$(secs "$t0" "$tt")" "$(secs "$t0" "$tb")" >> "$results"
    port=$((port + 1))
  done
}

measure_container() {
  need docker
  ensure_binaries # only for the cookie helper
  image="${EMERALD_IMAGE:-}"
  if [[ -z "$image" ]]; then
    image="emerald-measure:local"
    echo "→ building the one-container image (not part of the measurement)" >&2
    docker build --target emerald ${CARGO_BUILD_JOBS:+--build-arg CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS} \
      -t "$image" "$repo" >&2
  fi
  local i t0 th ti tt tb base cookie id installer
  for ((i = 1; i <= runs; i++)); do
    compose_dir="$work/install-$i"
    project="emerald-measure-$$-$i"
    mkdir -p "$compose_dir"
    base="http://127.0.0.1:$port"
    t0="$(now_ms)"
    # Exactly what a household runs, unattended: the folder is the only input.
    (cd "$compose_dir" && ADMIN_SUBS="$owner" EMERALD_BUNDLE=one EMERALD_PULL=0 \
      EMERALD_SOURCE="$repo/selfhost" EMERALD_IMAGE="$image" EMERALD_PORT="$port" \
      COMPOSE_PROJECT_NAME="$project" \
      sh "$repo/selfhost/install.sh" "$media" > "$work/container-$i.log" 2>&1; now_ms > "$work/installer-done") &
    installer=$!
    wait_http "$base/api/health" 180 || { cat "$work/container-$i.log" >&2; exit 1; }
    th="$(now_ms)"
    (umask 077 && docker exec emerald cat /data/secrets.env > "$work/secrets.env")
    cookie="$("$cookie_bin" "$work/secrets.env" "$owner")"
    id="$(first_film "$base" "$cookie" 120)" || { docker logs emerald >&2; exit 1; }
    tt="$(now_ms)"
    first_bytes "$base" "$cookie" "$id"
    tb="$(now_ms)"
    wait "$installer" || { cat "$work/container-$i.log" >&2; exit 1; }
    ti="$(cat "$work/installer-done")"
    printf 'container\t%s\t%s\t%s\t%s\t%s\n' "$i" "$(secs "$t0" "$th")" "$(secs "$t0" "$tt")" "$(secs "$t0" "$tb")" "$(secs "$t0" "$ti")" >> "$results"
    (cd "$compose_dir" && COMPOSE_PROJECT_NAME="$project" docker compose -f docker-compose.one.yml down -v --timeout 20 >/dev/null 2>&1)
    compose_dir=""
    port=$((port + 1))
  done
}

case "$mode" in
  program) measure_program ;;
  container) measure_container ;;
  both) measure_program; measure_container ;;
  *) echo "usage: measure-install.sh [program|container|both]" >&2; exit 2 ;;
esac

# ── report ────────────────────────────────────────────────────────────────
echo
echo "Fresh install to first film, wall-clock seconds (download excluded)"
echo "machine: $(uname -sm), $(getconf _NPROCESSORS_ONLN 2>/dev/null || echo '?') CPUs; library: $(find "$media" -type f | wc -l | tr -d ' ') files"
echo
printf '%-10s %-4s %8s %8s %8s %14s\n' packaging run health title bytes installer-done
while IFS=$'\t' read -r kind run h t b inst; do
  printf '%-10s %-4s %8s %8s %8s %14s\n' "$kind" "$run" "$h" "$t" "$b" "$inst"
done < "$results"
for kind in program container; do
  grep -q "^$kind" "$results" || continue
  printf '%-10s %-4s %8s %8s %8s %14s\n' "$kind" med \
    "$(awk -F'\t' -v k="$kind" '$1 == k { print $3 }' "$results" | median)" \
    "$(awk -F'\t' -v k="$kind" '$1 == k { print $4 }' "$results" | median)" \
    "$(awk -F'\t' -v k="$kind" '$1 == k { print $5 }' "$results" | median)" \
    "$(awk -F'\t' -v k="$kind" '$1 == k && $6 != "-" { print $6 }' "$results" | median)"
done
echo
echo "Download sizes (not timed above)"
if [[ -n "${bin:-}" && -x "${bin:-}" ]] && grep -q '^program' "$results"; then
  echo "  program    $(mb "$(wc -c < "$bin")") on disk, $(mb "$(gzip -c "$bin" | wc -c)") gzipped (ffmpeg/ffprobe not included)"
fi
if [[ -n "${image:-}" ]]; then
  echo "  container  $(mb "$(docker image inspect --format '{{.Size}}' "$image")") on disk, $(mb "$(docker save "$image" | gzip -c | wc -c)") as a gzipped docker save (ffmpeg/ffprobe included)"
fi
