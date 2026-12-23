#!/bin/bash
# Score the recommender on this household's own history, on the household's own
# box. Titles, plays and member ids stay in the snapshot directory here; the
# results file holds only dates, counts, scores and error bars.
#
#   SEAL_AFTER=2026-11-10 ./household-eval.sh
#
# Run it on the NAS from a directory that also holds the prebuilt, static
# `eex-recommender` and export-recommender-snapshot.sh. It compiles nothing,
# opens no network connection except to this box's own Radarr and Sonarr (for
# the library list), and runs at the lowest CPU and disk priority.
#
#   SEAL_AFTER     required: the first day of the final period, which this run
#                  neither scores nor reads (it scores the working/ copy)
#   SNAPSHOT_DIR   $APPDATA/exchange-backend/recsys-snap; about twice the size
#                  of exchange.db. Delete it whenever you like.
#   EEX_OWNER_SUB  whose judgments to replay; the member with the most of them
#                  when unset
#   RESULTS        ./household-eval-results.txt
#   EEX_BIN        ./eex-recommender
#
# The export's own settings (paths, API keys) pass through; see that script.
set -euo pipefail
here="$(cd -- "$(dirname -- "$0")" && pwd)"
die() { echo "household-eval: $*" >&2; exit 1; }

: "${SEAL_AFTER:?set SEAL_AFTER=YYYY-MM-DD, the first day of the held-back final period}"
export SEAL_AFTER
snap="${SNAPSHOT_DIR:-${APPDATA:-/mnt/user/appdata}/exchange-backend/recsys-snap}"
mkdir -p "$(dirname -- "$snap")"
bin="${EEX_BIN:-$here/eex-recommender}"
results="${RESULTS:-$here/household-eval-results.txt}"
[[ -x "$bin" ]] || die "no executable $bin (set EEX_BIN)"

# Lowest priority, one worker: Plex always goes first.
low=(nice -n 19)
if command -v ionice > /dev/null; then low+=(ionice -c 3); fi
export RAYON_NUM_THREADS=1 TOKIO_WORKER_THREADS=1

"${low[@]}" "$here/export-recommender-snapshot.sh" "$snap" > "$snap.log" 2>&1 ||
  { cat "$snap.log" >&2; die "the export failed; nothing was scored"; }
# The working copy only: the sealed period is not in it.
working="$snap/working"

if [[ -z "${EEX_OWNER_SUB:-}" ]]; then
  EEX_OWNER_SUB="$(sqlite3 -batch "file:${working// /%20}/exchange.db?immutable=1" "
    SELECT sub FROM user_feedback WHERE signal IN ('like', 'dislike', 'added', 'clicked', 'watched')
    GROUP BY sub ORDER BY count(*) DESC, sub LIMIT 1;")"
  [[ -n "$EEX_OWNER_SUB" ]] || die "no member has judged anything before $SEAL_AFTER"
fi
export EEX_OWNER_SUB

rm -f "$results"
echo "scoring at low priority; this can take a while" >&2
# The detailed JSON is dropped; the totals table goes to the results file.
"${low[@]}" "$bin" rolling-eval --snap "$working" --recipe ranker --versus fused \
  --summary "$results" "$@" > /dev/null 2> "$snap.log" ||
  { cat "$snap.log" >&2; die "scoring failed"; }
rm -f "$snap.log"
echo "Paste the lines below (also in $results). They hold no titles or member ids."
echo
cat "$results"
