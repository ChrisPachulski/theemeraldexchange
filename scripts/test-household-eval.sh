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
if [[ "$1" == load-prior ]]; then
  echo "$*" > "$CALLS.prior"
  [[ -z "${PRIOR_FAILS:-}" ]]
  exit
fi
echo "$EEX_OWNER_SUB|$*" > "$CALLS"
echo '{"private":"detail"}'
echo "a warning naming local:most" >&2
while [[ $# -gt 0 ]]; do [[ "$1" == --summary ]] && echo "auc 0.5" > "$2"; shift; done
[[ -z "${SCORE_FAILS:-}" ]]
SH
chmod +x "$tmp/kit/"*
export CALLS="$tmp/calls" SNAPSHOT_DIR="$tmp/data dir/snap" EXCHANGE_DB="$tmp/live.db"
echo "the live database" > "$EXCHANGE_DB"
# Things next to the run's own directory that it must leave alone.
mkdir -p "$tmp/data dir/snap" "$tmp/data dir/snap.older"
touch "$tmp/data dir/snap/mine" "$tmp/data dir/snap.older/mine"
beside() { (cd "$tmp/data dir" && find . | sort | tr '\n' ' '); }
before="$(beside)"
left_clean() { [[ "$(beside)" == "$before" ]] || fail "$1 left: $(beside)"; }
run() { "$tmp/kit/household-eval.sh" "$@" 2> "$tmp/err"; }

out="$(SEAL_AFTER=2030-01-01 run --resamples 500)" || fail "the run failed: $(cat "$tmp/err")"
[[ "$(sed 's/snap\.[A-Za-z0-9]*/snap.X/' "$CALLS")" == "local:most|rolling-eval --snap $SNAPSHOT_DIR.X/working --recipe ranker --versus fused --summary $tmp/kit/household-eval-results.txt --resamples 500" ]] ||
  fail "scored something else: $(cat "$CALLS")"
[[ "$out" == *"auc 0.5" && "$out" != *local:* && "$out" != *private* ]] || fail "printed: $out"
! grep -q 'local:\|private' "$tmp/err" || fail "a member id on stderr"
[[ "$(cat "$tmp/kit/household-eval-results.txt")" == "auc 0.5" ]] || fail "the results file"
echo "ok scores the working copy for the busiest member and shows totals only"
left_clean "a good run"
[[ "$(cat "$EXCHANGE_DB")" == "the live database" ]] || fail "the live database changed"
grep -q '^disk: about' "$tmp/err" || fail "no disk estimate: $(cat "$tmp/err")"
grep -q '^time: ' "$tmp/err" || fail "no time estimate: $(cat "$tmp/err")"
echo "ok estimates first, deletes its own copy and nothing else"

KEEP_SNAPSHOT=1 SEAL_AFTER=2030-01-01 run > /dev/null
kept="$(sed -n 's/^snapshot kept in \(.*\) (it holds.*/\1/p' "$tmp/err")"
[[ -n "$kept" && -f "$kept/working/exchange.db" ]] || fail "KEEP_SNAPSHOT=1 kept nothing"
rm -r "$kept"
left_clean "KEEP_SNAPSHOT=1"
echo "ok KEEP_SNAPSHOT=1"

mkdir "$tmp/bin"
printf '#!/bin/bash\necho Filesystem\necho "x 9999999 1 102000 1%% /"\n' > "$tmp/bin/df"
chmod +x "$tmp/bin/df"
rm "$CALLS"
if PATH="$tmp/bin:$PATH" SEAL_AFTER=2030-01-01 run > /dev/null; then fail "ran without room"; fi
grep -q 'too little free space' "$tmp/err" || fail "stopped for another reason: $(cat "$tmp/err")"
[[ ! -e "$CALLS" ]] || fail "scored without room"
left_clean "a full disk"
echo "ok stops when free space is under twice the need"

EEX_OWNER_SUB=local:few SEAL_AFTER=2030-01-01 run > /dev/null
[[ "$(cat "$CALLS")" == "local:few|"* ]] || fail "EEX_OWNER_SUB is ignored"
echo "ok a named member"

[[ ! -e "$CALLS.prior" ]] || fail "loaded a prior nobody gave"
touch "$tmp/kit/ratings.prior"
SEAL_AFTER=2030-01-01 run > /dev/null
[[ "$(sed 's/snap\.[A-Za-z0-9]*/snap.X/' "$CALLS.prior")" == "load-prior $tmp/kit/ratings.prior --db $SNAPSHOT_DIR.X/working/exchange.db" ]] ||
  fail "the prior went elsewhere: $(cat "$CALLS.prior")"
[[ "$(cat "$CALLS")" == *"--recipe ranker_prior --versus ranker "* ]] || fail "compared: $(cat "$CALLS")"
[[ "$(cat "$EXCHANGE_DB")" == "the live database" ]] || fail "the live database changed"
rm "$CALLS"
if PRIOR_FAILS=1 SEAL_AFTER=2030-01-01 run > /dev/null; then fail "a prior that did not load passed"; fi
if PRIOR="$tmp/none" SEAL_AFTER=2030-01-01 run > /dev/null; then fail "a missing PRIOR passed"; fi
[[ ! -e "$CALLS" ]] || fail "scored without the prior it was given"
rm "$tmp/kit/ratings.prior"
echo "ok a prior goes into the copy only, and is compared with today's ranker"

if run > /dev/null; then fail "ran without a seal"; fi
if EXPORT_FAILS=1 SEAL_AFTER=2030-01-01 run > /dev/null; then fail "a failed export passed"; fi
[[ ! -e "$CALLS" ]] || fail "scored after a failed export"
if SCORE_FAILS=1 SEAL_AFTER=2030-01-01 run > /dev/null; then fail "a failed scoring passed"; fi
left_clean "a failed run"
echo "ok stops on a missing seal, a failed export and a failed scoring"
