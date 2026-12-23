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
#   bytes    the first bytes of a film a browser plays as-is arrive (direct
#            play of the mp4, as an mp4/H.264 client)
#   hls      the first HLS segment of a film that must be converted arrives
#            (the mkv, through the transcoder)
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
#   EMERALD_IMAGE      a prebuilt one-container image; default builds
#                      `docker build --target emerald` from the repo Dockerfile
#   MEASURE_PORT       first port to use (default 3901)
#   CARGO_BUILD_JOBS   passed to cargo / docker build when they have to build
#
# Needs: bash, curl, ffmpeg (sample library; the program needs it too), and
# for `container`, docker with the compose plugin. The owner claim is part of
# the walk, as a household does it (code, name, password), minus the typing:
# no ADMIN_SUBS, no provider, no forged session.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
mode="${1:-both}"
runs="${MEASURE_RUNS:-3}"
port="${MEASURE_PORT:-3901}"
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
direct_title=""
hls_title=""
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
  direct_title="Night Harbor"   # mp4: plays as-is
  hls_title="Paper Lanterns"    # mkv: goes through the transcoder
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

# film_id <base> <cookie> <seconds> [title]: prints the id of the film with
# that title (the first listed film when no title is given), once it is listed.
film_id() {
  local base="$1" cookie="$2" title="${4:-}" deadline body id
  deadline=$(( $(date +%s) + $3 ))
  while :; do
    body="$(curl -fsS -m 3 -H "Cookie: $cookie" "$base/api/media/movies" 2>/dev/null || true)"
    if [[ -n "$title" ]]; then
      id="$(printf '%s' "$body" | sed -n 's/.*"id":\([0-9][0-9]*\),[^{}]*"title":"'"$title"'".*/\1/p')"
    else
      id="$(printf '%s' "$body" | sed -n 's/.*"items":\[{[^}]*"id":\([0-9][0-9]*\).*/\1/p')"
    fi
    if [[ -n "$id" ]]; then echo "$id"; return 0; fi
    (( $(date +%s) < deadline )) || return 1
    sleep 0.05
  done
}

# claim <base> <code>: become the owner of the fresh install; prints the cookie.
claim() {
  curl -fsS -m 10 -o /dev/null -D - -H 'Content-Type: application/json' -H "Origin: $1" \
    -d '{"code":"'"$2"'","username":"measure","password":"a throwaway passphrase"}' \
    "$1/api/setup/claim" | tr -d '\r' | sed -n 's/^[Ss]et-[Cc]ookie: *\([^;]*\).*/\1/p' | head -n 1
}

caps='containers=mp4,mov&video_codecs=h264'

# first_bytes <base> <cookie> <id>: ask for the film as an mp4/H.264 browser
# would and read the first video bytes. Prints the path taken: "direct" (the
# file itself, first 64 KiB) or "hls" (the transcoder's first segment).
first_bytes() {
  local base="$1" cookie="$2" id="$3" out="$work/first.bin" hdr="$work/first.hdr"
  local manifest dir seg deadline
  curl -fsS -m 20 -H "Cookie: $cookie" -r 0-65535 -D "$hdr" -o "$out" \
    "$base/api/media/stream/movie/$id?$caps"
  if grep -qi '^content-type: *video/' "$hdr"; then
    [[ "$(wc -c < "$out")" -eq 65536 ]] || { echo "short stream read" >&2; return 1; }
    # An mp4 `ftyp` box: the film's own bytes.
    head -c 12 "$out" | grep -aq ftyp || { echo "stream did not start with mp4 bytes" >&2; return 1; }
    echo direct
    return 0
  fi
  # Not playable as-is: the answer is a transcode session. Wait for its
  # playlist to list a segment, then read that segment.
  manifest="$(sed -n 's/.*"manifestUrl":"\([^"]*\)".*/\1/p' "$out")"
  [[ -n "$manifest" ]] || { echo "neither video nor a transcode session: $(head -c 300 "$out")" >&2; return 1; }
  dir="${manifest%/*}"
  deadline=$(( $(date +%s) + 60 ))
  while :; do
    seg="$(curl -fsS -m 5 -H "Cookie: $cookie" "$base$manifest" 2>/dev/null | grep -v '^#' | head -n 1 || true)"
    [[ -n "$seg" ]] && break
    (( $(date +%s) < deadline )) || { echo "no HLS segment within 60s" >&2; return 1; }
    sleep 0.05
  done
  curl -fsS -m 20 -H "Cookie: $cookie" -o "$out" "$base$dir/$seg"
  # MPEG-TS packets start with 0x47; fMP4 segments carry a box name.
  if ! { [[ "$(head -c 1 "$out" | od -An -tx1 | tr -d ' \n')" == 47 ]] || head -c 12 "$out" | grep -aqE 'styp|moof|ftyp'; }; then
    echo "HLS segment is not video" >&2
    return 1
  fi
  echo hls
}

ensure_binaries() {
  bin="${EMERALD_BIN:-$target/release/emerald}"
  if [[ ! -x "$bin" ]]; then
    echo "→ building emerald (release) — this is not part of the measurement" >&2
    [[ -f "$repo/dist/index.html" ]] || (cd "$repo" && npm ci --ignore-scripts && npx vite build) >&2
    (cd "$repo" && cargo build --release -p emerald --bin emerald) >&2
  fi
}

results="$work/results.tsv"
: > "$results"

# walk <base> <cookie> <t0>: sets tt (title listed), tb (first bytes), tx
# (first HLS segment, or "-") and path. With MEASURE_MEDIA there are no known
# titles: the first listed film is used and its path reported.
walk() {
  local base="$1" cookie="$2" id
  id="$(film_id "$base" "$cookie" 120 "$direct_title")" || return 1
  tt="$(now_ms)"
  path="$(first_bytes "$base" "$cookie" "$id")" || return 1
  tb="$(now_ms)"
  tx="-"
  if [[ -n "$hls_title" ]]; then
    id="$(film_id "$base" "$cookie" 120 "$hls_title")" || return 1
    [[ "$(first_bytes "$base" "$cookie" "$id")" == hls ]] || { echo "expected an HLS session for $hls_title" >&2; return 1; }
    tx="$(now_ms)"
  fi
}

# record <kind> <run> <t0> <th> <installer-secs|->: one result row.
record() {
  local hls="-"
  [[ "$tx" == "-" ]] || hls="$(secs "$3" "$tx")"
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$(secs "$3" "$4")" "$(secs "$3" "$tt")" \
    "$(secs "$3" "$tb")" "$hls" "$5" "$path" >> "$results"
}

measure_program() {
  ensure_binaries
  local i t0 th data base cookie
  for ((i = 1; i <= runs; i++)); do
    data="$work/data-program-$i"
    base="http://127.0.0.1:$port"
    t0="$(now_ms)"
    env -i PATH="$PATH" HOME="$work/home" \
      "$bin" --media "$media" --data "$data" --bind 127.0.0.1 --port "$port" \
      > "$work/program-$i.log" 2>&1 &
    server_pid=$!
    wait_http "$base/api/health" 120 || { cat "$work/program-$i.log" >&2; exit 1; }
    th="$(now_ms)"
    cookie="$(claim "$base" "$(cat "$data/claim-code")")"
    [[ -n "$cookie" ]] || { echo "the claim gave no session" >&2; exit 1; }
    walk "$base" "$cookie" || { cat "$work/program-$i.log" >&2; exit 1; }
    kill -TERM "$server_pid"
    wait "$server_pid" || { echo "emerald did not stop cleanly" >&2; exit 1; }
    server_pid=""
    record program "$i" "$t0" "$th" -
    port=$((port + 1))
  done
}

measure_container() {
  need docker
  image="${EMERALD_IMAGE:-}"
  if [[ -z "$image" ]]; then
    image="emerald-measure:local"
    echo "→ building the one-container image (not part of the measurement)" >&2
    docker build --target emerald ${CARGO_BUILD_JOBS:+--build-arg CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS} \
      -t "$image" "$repo" >&2
  fi
  local i t0 th ti base cookie installer
  for ((i = 1; i <= runs; i++)); do
    compose_dir="$work/install-$i"
    project="emerald-measure-$$-$i"
    mkdir -p "$compose_dir"
    base="http://127.0.0.1:$port"
    t0="$(now_ms)"
    # Exactly what a household runs, unattended: the folder is the only input.
    (cd "$compose_dir" && EMERALD_BUNDLE=one EMERALD_PULL=0 \
      EMERALD_SOURCE="$repo/selfhost" EMERALD_IMAGE="$image" EMERALD_PORT="$port" \
      COMPOSE_PROJECT_NAME="$project" \
      sh "$repo/selfhost/install.sh" "$media" > "$work/container-$i.log" 2>&1; now_ms > "$work/installer-done") &
    installer=$!
    wait_http "$base/api/health" 180 || { cat "$work/container-$i.log" >&2; exit 1; }
    th="$(now_ms)"
    cookie="$(claim "$base" "$(docker exec emerald cat /data/claim-code)")"
    [[ -n "$cookie" ]] || { echo "the claim gave no session" >&2; exit 1; }
    walk "$base" "$cookie" || { docker logs emerald >&2; exit 1; }
    wait "$installer" || { cat "$work/container-$i.log" >&2; exit 1; }
    ti="$(cat "$work/installer-done")"
    record container "$i" "$t0" "$th" "$(secs "$t0" "$ti")"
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
fmt='%-10s %-4s %8s %8s %8s %8s %15s  %s\n'
printf "$fmt" packaging run health title bytes hls installer-done first-film
while IFS=$'\t' read -r kind run h t b x inst via; do
  printf "$fmt" "$kind" "$run" "$h" "$t" "$b" "$x" "$inst" "$via"
done < "$results"
col() { awk -F'\t' -v k="$1" -v c="$2" '$1 == k && $c != "-" { print $c }' "$results" | median; }
for kind in program container; do
  grep -q "^$kind" "$results" || continue
  printf "$fmt" "$kind" med "$(col "$kind" 3)" "$(col "$kind" 4)" "$(col "$kind" 5)" "$(col "$kind" 6)" "$(col "$kind" 7)" ""
done
echo
echo "Download sizes (not timed above)"
if [[ -n "${bin:-}" && -x "${bin:-}" ]] && grep -q '^program' "$results"; then
  echo "  program    $(mb "$(wc -c < "$bin")") on disk, $(mb "$(gzip -c "$bin" | wc -c)") gzipped (ffmpeg/ffprobe not included)"
fi
if [[ -n "${image:-}" ]]; then
  echo "  container  $(mb "$(docker image inspect --format '{{.Size}}' "$image")") on disk, $(mb "$(docker save "$image" | gzip -c | wc -c)") as a gzipped docker save (ffmpeg/ffprobe included)"
fi
