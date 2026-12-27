#!/usr/bin/env bash
# ci-gate.sh — refuse to deploy a commit GitHub Actions has not passed.
#
# The deploy scripts ship `git archive HEAD`, and nothing on that path ever
# asked whether CI was green: a red main deployed exactly like a green one.
# This gate polls the public check-runs API (no token — the repo is public and
# a 25-minute wait at one poll a minute stays under the 60 req/h anonymous
# limit) until every check on the sha has completed, then passes or refuses.
#
# Only checks started by a push of that sha count (plus a manual run of
# ci.yml, which rebuilds the images for a Dependabot merge). GitHub also
# attaches scheduled runs to whatever sha is main's head when the cron fires:
# the daily advisory audit and the outside reachability check. Read
# unfiltered, those turned an already-green sha red hours later, 7 times on
# the 100 main commits to 2026-12-22, and a "server unreachable" alert
# blocked the deploy that might fix it. The schedules still email the owner.
#
# Usage: scripts/ci-gate.sh <sha>
# Exit:  0 every check passed (or SKIP_CI_GATE=1)
#        1 a check failed or was cancelled
#        2 checks still pending, or none reported, after CI_GATE_WAIT_SECS
#
# Env:   EEX_GITHUB_REPO    owner/repo               (ChrisPachulski/theemeraldexchange)
#        GITHUB_API_URL     API base                 (https://api.github.com)
#        CI_GATE_WAIT_SECS  max seconds to wait      (1500)
#        CI_GATE_POLL_SECS  seconds between polls    (60)
#        CI_GATE_ALLOW_RED  comma list of check names that may be red, e.g.
#                           "audit" while a new advisory waits on a fix; every
#                           other check must still pass
#        CI_GATE_IGNORE_RUN_ID  an Actions run id whose own jobs are left out
#                           (default: $GITHUB_RUN_ID). A workflow asking about
#                           its own commit would otherwise wait for itself.
#        SKIP_CI_GATE=1     bypass the verdict, loudly
#
# Prefer CI_GATE_ALLOW_RED to SKIP_CI_GATE. From 2026-11-05 to 11-23 a red
# audit job (advisories against unchanged dependencies) left SKIP_CI_GATE as
# the only way to deploy, and that also waived the two runs whose tests
# failed (33e998c, 79ae179).
set -euo pipefail

sha="${1:?usage: ci-gate.sh <sha>}"
repo="${EEX_GITHUB_REPO:-ChrisPachulski/theemeraldexchange}"
api="${GITHUB_API_URL:-https://api.github.com}"
wait_secs="${CI_GATE_WAIT_SECS:-1500}"
poll_secs="${CI_GATE_POLL_SECS:-60}"
short="${sha:0:7}"
export CI_GATE_ALLOW_RED="${CI_GATE_ALLOW_RED:-}"
export CI_GATE_IGNORE_RUN_ID="${CI_GATE_IGNORE_RUN_ID:-${GITHUB_RUN_ID:-}}"

if [[ "${SKIP_CI_GATE:-0}" == "1" ]]; then
  echo "[ci-gate] WARN: SKIP_CI_GATE=1 — shipping $short without a CI verdict." >&2
  exit 0
fi

# One line: "pass <n>[ allowed red: ...]" | "fail <name (conclusion), ...>" |
# "pending <done>/<total>". A check named in CI_GATE_ALLOW_RED never fails the
# verdict and is reported; it must still have completed.
#
# A workflow run never changes what started it, so the run list is asked for
# again only when a check names a run it does not hold. Asking on every poll
# doubled the calls: 52 in one full wait, so the next deploy in the same hour
# hit the 60 req/h limit and could not get a verdict.
tmp_dir="$(mktemp -d)"
wf_cache="$tmp_dir/wf.json"
checks_file="$tmp_dir/checks.json"
: > "$wf_cache"
trap 'rm -rf -- "$tmp_dir"' EXIT
verdict() {
  local id
  curl -fsS -H 'Accept: application/vnd.github+json' \
    "$api/repos/$repo/commits/$sha/check-runs?per_page=100" > "$checks_file" || return 1
  for id in $(grep -oE '/actions/runs/[0-9]+' -- "$checks_file" | grep -oE '[0-9]+' | sort -u || true); do
    grep -Eq "\"id\": ?${id}[,}]" -- "$wf_cache" && continue
    curl -fsS -H 'Accept: application/vnd.github+json' \
      "$api/repos/$repo/actions/runs?head_sha=$sha&per_page=100" > "$wf_cache.new" || { rm -f "$wf_cache.new"; return 1; }
    mv "$wf_cache.new" "$wf_cache"
    break
  done
  python3 -c '
import json, os, re, sys
with open(sys.argv[1], encoding="utf-8") as f:
    runs = json.load(f)["check_runs"]
with open(sys.argv[2], encoding="utf-8") as f:
    wf_raw = f.read().strip()
# Workflow run id -> does a push of this sha (or a manual ci.yml run) own it?
gating = {}
for w in json.loads(wf_raw or "{}").get("workflow_runs", []):
    gating[str(w["id"])] = w.get("event") == "push" or (
        w.get("event") == "workflow_dispatch" and str(w.get("path", "")).endswith("/ci.yml"))
def counts(r):
    # A check from Actions names its workflow run in details_url. Drop it
    # only when that run is known and is not a gating one; anything we cannot
    # place (another app, an unlisted run) still counts.
    m = re.search(r"/actions/runs/(\d+)", r.get("details_url") or "")
    return gating.get(m.group(1), True) if m else True
runs = [r for r in runs if counts(r)]
own = os.environ.get("CI_GATE_IGNORE_RUN_ID", "").strip()
if own:
    runs = [r for r in runs if "/actions/runs/%s/" % own not in (r.get("details_url") or "")]
allowed = {n.strip() for n in os.environ.get("CI_GATE_ALLOW_RED", "").split(",") if n.strip()}
bad = [r for r in runs
       if r["status"] == "completed" and r["conclusion"] not in ("success", "skipped", "neutral")]
red = sorted({"%s (%s)" % (r["name"], r["conclusion"]) for r in bad if r["name"] not in allowed})
waived = sorted({r["name"] for r in bad if r["name"] in allowed})
open_ = [r for r in runs if r["status"] != "completed"]
if red:
    print("fail", ", ".join(red))
elif not runs or open_:
    print("pending %d/%d" % (len(runs) - len(open_), len(runs)))
else:
    print("pass %d" % len(runs) + (" allowed red: " + ", ".join(waived) if waived else ""))
' "$checks_file" "$wf_cache"
}

deadline=$(( $(date +%s) + wait_secs ))
while :; do
  line=$(verdict 2>/dev/null) || line="pending (API unreachable)"
  case "$line" in
    pass*allowed*)
      echo "[ci-gate] WARN: $short: shipping with ${line#*allowed } (CI_GATE_ALLOW_RED)." >&2
      exit 0 ;;
    pass*)
      echo "[ci-gate] $short: ${line#pass } checks passed."
      exit 0 ;;
    fail*)
      echo "[ci-gate] ERROR: $short has red checks: ${line#fail }" >&2
      echo "         Fix and push. If only a check unrelated to this change is red (a new" >&2
      echo "         advisory on unchanged deps), CI_GATE_ALLOW_RED=<check> ships past" >&2
      echo "         that one check; SKIP_CI_GATE=1 waives every check." >&2
      exit 1 ;;
    *)
      if (( $(date +%s) >= deadline )); then
        echo "[ci-gate] ERROR: $short still pending after ${wait_secs}s (${line#pending })." >&2
        echo "         No checks at all usually means the sha was never pushed." >&2
        exit 2
      fi
      echo "[ci-gate] $short: ${line#pending } checks done; polling again in ${poll_secs}s."
      sleep "$poll_secs" ;;
  esac
done
