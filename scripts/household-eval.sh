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
#   SNAPSHOT_DIR   $APPDATA/exchange-backend/recsys-snap; the copy goes into a
#                  new directory of its own beside it (that name plus a random
#                  suffix) and is deleted when the run ends, well or badly
#   KEEP_SNAPSHOT  1 keeps that copy and prints where it is
#   EXCHANGE_DB    the recommender's database, as in the export script
#   EEX_OWNER_SUB  whose judgments to replay; the member with the most of them
#                  when unset
#   RESULTS        ./household-eval-results.txt
#   EEX_BIN        ./eex-recommender
#   PRIOR          ./ratings.prior, a file from `eex-recommender build-prior`.
#                  When it is there it goes into the temporary copy only (the
#                  live database never sees it) and the run compares the new
#                  ranker, ranker_prior, with today's, ranker. When it is not,
#                  it compares ranker with the older fused. A prior built from
#                  MovieLens is for evaluation only; its licence bars
#                  commercial use, so never bundle one with the product.
#
# The binary is built off the NAS, on any x86_64 Linux with musl-tools:
#   rustup target add x86_64-unknown-linux-musl
#   CC_x86_64_unknown_linux_musl=musl-gcc \
#   CFLAGS_x86_64_unknown_linux_musl="-Du_int8_t=uint8_t -Du_int16_t=uint16_t -Du_int64_t=uint64_t" \
#     cargo build --release -p recommender --bin eex-recommender --target x86_64-unknown-linux-musl
#
# The export's own settings (paths, API keys) pass through; see that script.
set -euo pipefail
here="$(cd -- "$(dirname -- "$0")" && pwd)"
die() { echo "household-eval: $*" >&2; exit 1; }

: "${SEAL_AFTER:?set SEAL_AFTER=YYYY-MM-DD, the first day of the held-back final period}"
export SEAL_AFTER
bin="${EEX_BIN:-$here/eex-recommender}"
results="${RESULTS:-$here/household-eval-results.txt}"
prior="${PRIOR:-$here/ratings.prior}"
[[ -z "${PRIOR:-}" || -r "$prior" ]] || die "no readable $prior"
[[ -x "$bin" ]] || die "no executable $bin (set EEX_BIN)"

# --- what it will cost -----------------------------------------------------
appdata="${APPDATA:-/mnt/user/appdata}"
exchange="${EXCHANGE_DB:-$appdata/exchange-backend/recommender-db/exchange.db}"
[[ -r "$exchange" ]] || die "no recommender database at $exchange (set EXCHANGE_DB)"
base="${SNAPSHOT_DIR:-$appdata/exchange-backend/recsys-snap}"
parent="$(dirname -- "$base")"
mkdir -p "$parent"
db_kb="$(du -k "$exchange" | cut -f 1)"
# Two copies (the full one and the one without the sealed period), and some
# room for the lists and the plays.
need_kb=$((db_kb * 2 + 51200))
free_kb="$(df -Pk "$parent" | awk 'NR == 2 { print $4 }')"
echo "disk: about $((need_kb / 1024)) MB in $parent while it runs, $((free_kb / 1024)) MB free" >&2
((free_kb >= need_kb * 2)) ||
  die "too little free space: this wants twice what it needs ($((need_kb * 2 / 1024)) MB) free. Nothing was written"
# Measured on a cloud machine with a made-up catalog: 10 s for a 110 MB
# database and four cutoffs, and 53 s with 250 evenings of a 2,200-title
# library to score for Tonight. The allowance is for a slower, busier NAS, more
# history and the lowest priority.
echo "time: probably under $((db_kb / 51200 + 5)) minutes; longer if the box is busy, as everything else goes first" >&2

# A directory only this run made, so deleting it can touch nothing else.
snap="$(mktemp -d "$base.XXXXXX")"
log="$(mktemp)"
cleanup() {
  rm -f -- "${log:?}"
  if [[ "${KEEP_SNAPSHOT:-}" == 1 ]]; then
    echo "snapshot kept in $snap (it holds every member's history; delete it when done)" >&2
  else
    rm -rf -- "${snap:?}"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

# Lowest priority, one worker: Plex always goes first.
low=(nice -n 19)
if command -v ionice > /dev/null; then low+=(ionice -c 3); fi
export RAYON_NUM_THREADS=1 TOKIO_WORKER_THREADS=1

"${low[@]}" "$here/export-recommender-snapshot.sh" "$snap" > "$log" 2>&1 ||
  { cat "$log" >&2; die "the export failed; nothing was scored"; }
# The working copy only: the sealed period is not in it.
working="$snap/working"

if [[ -z "${EEX_OWNER_SUB:-}" ]]; then
  EEX_OWNER_SUB="$(sqlite3 -batch "file:${working// /%20}/exchange.db?immutable=1" "
    SELECT sub FROM user_feedback WHERE signal IN ('like', 'dislike', 'added', 'clicked', 'watched')
    GROUP BY sub ORDER BY count(*) DESC, sub LIMIT 1;")"
  [[ -n "$EEX_OWNER_SUB" ]] || die "no member has judged anything before $SEAL_AFTER"
fi
export EEX_OWNER_SUB

rm -f -- "$results"
compare=(--recipe ranker --versus fused)
if [[ -r "$prior" ]]; then
  "${low[@]}" "$bin" load-prior "$prior" --db "$working/exchange.db" > "$log" 2>&1 ||
    { cat "$log" >&2; die "the ratings prior did not load"; }
  compare=(--recipe ranker_prior --versus ranker)
fi
echo "scoring at low priority; this can take a while" >&2
# The detailed JSON is dropped; the totals table goes to the results file.
"${low[@]}" "$bin" rolling-eval --snap "$working" "${compare[@]}" \
  --summary "$results" "$@" > /dev/null 2> "$log" ||
  { cat "$log" >&2; die "scoring failed"; }
echo "Paste the lines below (also in $results). They hold no titles or member ids."
echo
cat "$results"
