#!/bin/bash
# Runs household-eval.sh with a stand-in export and a stand-in scorer: it must
# score only the working copy, for the member who judged the most, and show the
# results file and nothing else. Every id and member is made up.
set -euo pipefail
here="$(cd -- "$(dirname -- "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $1" >&2; exit 1; }

mkdir "$tmp/kit"
cp "$here/household-eval.sh" "$tmp/kit/"
cat > "$tmp/kit/export-recommender-snapshot.sh" <<'SH'
#!/bin/bash
set -eu
[[ -z "${EXPORT_FAILS:-}" ]] || { echo "no database" >&2; exit 1; }
mkdir -p "$1/working"
rm -f "$1/working/exchange.db"
sqlite3 "$1/working/exchange.db" "
CREATE TABLE user_feedback (sub TEXT, kind TEXT, tmdb_id INTEGER, signal TEXT, ts TEXT);
INSERT INTO user_feedback VALUES ('local:few', 'movie', 1, 'added', ''), ('local:most', 'movie', 2, 'added', ''),
  ('local:most', 'movie', 3, 'dislike', ''), ('local:few', 'tv', 4, 'shown', ''), ('local:few', 'tv', 5, 'shown', '');"
echo "exported for $SEAL_AFTER"
SH
cat > "$tmp/kit/eex-recommender" <<'SH'
#!/bin/bash
echo "$EEX_OWNER_SUB|$*" > "$CALLS"
echo '{"private":"detail"}'
echo "a warning naming local:most" >&2
while [[ $# -gt 0 ]]; do [[ "$1" == --summary ]] && echo "auc 0.5" > "$2"; shift; done
[[ -z "${SCORE_FAILS:-}" ]]
SH
chmod +x "$tmp/kit/"*
export CALLS="$tmp/calls" SNAPSHOT_DIR="$tmp/data dir/snap"
run() { "$tmp/kit/household-eval.sh" "$@" 2> "$tmp/err"; }

out="$(SEAL_AFTER=2030-01-01 run --resamples 500)" || fail "the run failed: $(cat "$tmp/err")"
[[ "$(cat "$CALLS")" == "local:most|rolling-eval --snap $SNAPSHOT_DIR/working --recipe ranker --versus fused --summary $tmp/kit/household-eval-results.txt --resamples 500" ]] ||
  fail "scored something else: $(cat "$CALLS")"
[[ "$out" == *"auc 0.5" && "$out" != *local:* && "$out" != *private* ]] || fail "printed: $out"
! grep -q 'local:\|private' "$tmp/err" || fail "a member id on stderr"
[[ "$(cat "$tmp/kit/household-eval-results.txt")" == "auc 0.5" ]] || fail "the results file"
echo "ok scores the working copy for the busiest member and shows totals only"

EEX_OWNER_SUB=local:few SEAL_AFTER=2030-01-01 run > /dev/null
[[ "$(cat "$CALLS")" == "local:few|"* ]] || fail "EEX_OWNER_SUB is ignored"
echo "ok a named member"

rm "$CALLS"
if run > /dev/null; then fail "ran without a seal"; fi
if EXPORT_FAILS=1 SEAL_AFTER=2030-01-01 run > /dev/null; then fail "a failed export passed"; fi
[[ ! -e "$CALLS" ]] || fail "scored after a failed export"
if SCORE_FAILS=1 SEAL_AFTER=2030-01-01 run > /dev/null; then fail "a failed scoring passed"; fi
echo "ok stops on a missing seal, a failed export and a failed scoring"
