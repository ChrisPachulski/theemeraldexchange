#!/usr/bin/env bash
# Grade the pre-encode predictor on the NAS, and write only the totals.
#
#   scripts/grade-preencode.sh [--out FILE] [--holdout-weeks K] [--budget-gb N]
#
# Viewing history stays at home. This exports it read-only into a private
# temp directory (removed on exit), replays it with the `preencode-replay`
# binary of the transcoder image, and writes one small JSON file of totals:
# hit rate per disk budget, GB, waste, cap pressure, and counts. No member, no
# file or show id, no path, no time of any play. That file (default
# ./preencode-results.json) is the only thing meant to leave the NAS.
#
# Nothing is compiled here. The replay runs in a throwaway container: no
# network, read-only root, no capabilities, the history mounted read-only, at
# the lowest CPU and I/O priority and capped at $PREENCODE_GRADE_CPUS cores
# (default 2). It is not the live transcoder container, and a failure here
# cannot touch playback.
#
#   PREENCODE_GRADE_IMAGE   image to run (default: the one the running
#                           transcoder container was started from)
#   TRANSCODER_CONTAINER    that container's name (default exchange-transcoder)
#   PREENCODE_DIR_HOST      host path of the pre-encode store; its plays.jsonl
#                           (which client caps each play used) is fed in when
#                           it exists
#   MEDIA_DB SERVER_DB PLEX_DB PLEX_SYNC_DIR   as for export-watch-history.sh
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
container="${TRANSCODER_CONTAINER:-exchange-transcoder}"
store="${PREENCODE_DIR_HOST:-/mnt/user/appdata/exchange-backend/transcoder-scratch/preencode}"
cpus="${PREENCODE_GRADE_CPUS:-2}"
out=preencode-results.json
weeks=4
budget=100

usage() { echo "usage: $0 [--out FILE] [--holdout-weeks K] [--budget-gb N]" >&2; exit 2; }
while (($#)); do
  case "$1" in
    --out) out="${2:-}"; [[ -n "$out" ]] || usage; shift 2 ;;
    --holdout-weeks) weeks="${2:-}"; shift 2 ;;
    --budget-gb) budget="${2:-}"; shift 2 ;;
    *) usage ;;
  esac
done
[[ "$weeks" =~ ^[0-9]+$ && "$budget" =~ ^[0-9]+$ && "$cpus" =~ ^[0-9]+(\.[0-9]+)?$ ]] || usage

image="${PREENCODE_GRADE_IMAGE:-}"
if [[ -z "$image" ]]; then
  image=$(docker inspect --format '{{.Image}}' "$container" 2>/dev/null) || image=
fi
[[ -n "$image" ]] || { echo "no image: $container is not there; set PREENCODE_GRADE_IMAGE" >&2; exit 1; }

umask 077
tmp=$(mktemp -d)
name="eex-preencode-grade-$$"
cleanup() { docker rm -f "$name" > /dev/null 2>&1 || true; rm -rf "$tmp"; }
trap cleanup EXIT
mkdir "$tmp/in"

echo "exporting the watch history (read-only)" >&2
"$here/export-watch-history.sh" > "$tmp/in/history.jsonl"
args=(summary --history /in/history.jsonl --holdout-weeks "$weeks" --budget-gb "$budget")
if [[ -r "$store/plays.jsonl" ]]; then
  cp "$store/plays.jsonl" "$tmp/in/plays.jsonl"
  args+=(--transcode-log /in/plays.jsonl)
fi

echo "replaying it in $image (no network, $cpus CPUs, lowest priority); this can take a while" >&2
# Lowest CPU priority always; idle I/O class where the image has ionice.
# shellcheck disable=SC2016  # expanded by the container's shell
lowprio='if command -v ionice > /dev/null 2>&1; then exec ionice -c 3 nice -n 19 "$@"; fi; exec nice -n 19 "$@"'
docker run --rm --name "$name" \
  --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --user "$(id -u):$(id -g)" --cpus "$cpus" --cpu-shares 2 --memory 1g --pids-limit 64 \
  -v "$tmp/in:/in:ro" --entrypoint sh "$image" \
  -c "$lowprio" sh preencode-replay "${args[@]}" > "$tmp/results.json"

# Last line of defence, after the binary's own allow-list: a results file has
# no path and no number long enough to be an id or a time.
[[ -s "$tmp/results.json" && "$(head -c 1 "$tmp/results.json")" == "{" ]] \
  || { echo "the replay printed no results; nothing written" >&2; exit 1; }
if grep -Eq '[0-9]{9,}|/' "$tmp/results.json"; then
  echo "the results hold something that looks like an id, a time or a path; nothing written" >&2
  exit 1
fi
cp "$tmp/results.json" "$out"
chmod 644 "$out"
cat "$out"
echo "wrote $out (totals only; the history itself was not kept)" >&2
