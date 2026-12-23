#!/usr/bin/env bash
# Refresh the pre-encode queue: what should the transcoder encode tonight?
#
#   scripts/preencode-refresh.sh              on the NAS, from cron, nightly
#   scripts/preencode-refresh.sh --dry-run    print the queue, change nothing
#
# Exports the watch history read-only (export-watch-history.sh --grant-rows)
# and hands it on stdin to `preencode-plan` inside the transcoder container,
# which reads its own play log and store and replaces queue.json in
# TRANSCODER_PREENCODE_DIR atomically. Extra arguments go to preencode-plan.
#
# Does nothing, quietly, while the container is down or pre-encoding is off.
# If the export fails the queue is left as it is: an old queue is harmless (the
# worker skips a title whose file is gone and never serves a changed one).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
container="${TRANSCODER_CONTAINER:-exchange-transcoder}"

# shellcheck disable=SC2016  # expanded by the container's shell, not this one
docker exec "$container" sh -c '[ -n "${TRANSCODER_PREENCODE_DIR:-}" ]' 2>/dev/null || exit 0

umask 077
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# To a file first: a failed export must not reach the planner as a short one.
"$here/export-watch-history.sh" --grant-rows > "$tmp/history.jsonl"
docker exec -i "$container" preencode-plan "$@" < "$tmp/history.jsonl"
