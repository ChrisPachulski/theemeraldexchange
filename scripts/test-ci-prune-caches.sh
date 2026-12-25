#!/usr/bin/env bash
# Tests scripts/ci-prune-caches.sh with a stand-in for gh: of main's caches
# with the prefix only the newest survives, nothing else is touched, and no
# failure of the API fails the job.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
s="$here/ci-prune-caches.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$work/bin"
# gh api <url> --jq ...        prints $LISTING (newest first), or fails with $LIST_RC
# gh api -X DELETE <url>       logs the url; fails for the id in $DELETE_FAILS
cat > "$work/bin/gh" <<'STUB'
#!/usr/bin/env bash
if [ "$2" = "-X" ]; then
  echo "$4" >> "$CALLS"
  case "$4" in */"${DELETE_FAILS:-none}") exit 1 ;; esac
  exit 0
fi
echo "$2" > "$LISTED_URL"
[ "${LIST_RC:-0}" = 0 ] || exit "$LIST_RC"
printf '%s' "$LISTING"
STUB
chmod +x "$work/bin/gh"
export PATH="$work/bin:$PATH" CALLS="$work/calls" LISTED_URL="$work/url" GITHUB_REPOSITORY=o/r
run() { : > "$CALLS"; "$s" "$@" > "$work/out" 2>&1; }

# 1. Three caches of the kind: the newest stays, the two older go.
export LISTING=$'30 Linux-cargo-dev-1.96-ccc\n20 Linux-cargo-dev-1.96-bbb\n10 Linux-cargo-dev-1.96-aaa\n'
run Linux-cargo-dev-1.96- || fail "the script must succeed"
[ "$(cat "$CALLS")" = $'repos/o/r/actions/caches/20\nrepos/o/r/actions/caches/10' ] || fail "expected ids 20 and 10 deleted, got: $(cat "$CALLS")"
grep -q 'kept Linux-cargo-dev-1.96-ccc' "$work/out" || fail "the newest must be reported as kept"
grep -q 'ref=refs/heads/main' "$LISTED_URL" || fail "only main's caches may be listed"
grep -q 'key=Linux-cargo-dev-1.96-&' "$LISTED_URL" || fail "the listing must ask for the prefix"
grep -q 'sort=created_at&direction=desc' "$LISTED_URL" || fail "the listing must be newest first"

# 2. One cache: nothing to delete.
export LISTING=$'30 Linux-cargo-dev-1.96-ccc\n'
run Linux-cargo-dev-1.96- || fail "the script must succeed"
[ ! -s "$CALLS" ] || fail "a single cache must not be deleted"

# 3. A key the API returned that does not start with the prefix is not ours.
export LISTING=$'40 other-Linux-cargo-dev-1.96-zzz\n30 Linux-cargo-dev-1.96-ccc\n20 Linux-cargo-dev-1.96-bbb\n'
run Linux-cargo-dev-1.96- || fail "the script must succeed"
[ "$(cat "$CALLS")" = "repos/o/r/actions/caches/20" ] || fail "only id 20 may be deleted, got: $(cat "$CALLS")"

# 4. None at all, and a listing that fails: nothing deleted, job not failed.
export LISTING=""
run Linux-cargo-dev-1.96- || fail "no caches must not fail the job"
[ ! -s "$CALLS" ] || fail "nothing to delete"
LIST_RC=1 run Linux-cargo-dev-1.96- || fail "a failed listing must not fail the job"
[ ! -s "$CALLS" ] || fail "a failed listing must delete nothing"
grep -q 'nothing deleted' "$work/out" || fail "a failed listing must say so"

# 5. A delete that fails (another run got there first) does not stop the rest.
export LISTING=$'30 Linux-cargo-dev-1.96-ccc\n20 Linux-cargo-dev-1.96-bbb\n10 Linux-cargo-dev-1.96-aaa\n'
DELETE_FAILS=20 run Linux-cargo-dev-1.96- || fail "a failed delete must not fail the job"
[ "$(wc -l < "$CALLS" | tr -d ' ')" = 2 ] || fail "both older caches must be tried"
grep -q 'deleted Linux-cargo-dev-1.96-aaa' "$work/out" || fail "the delete after a failed one must still happen"

# 6. No prefix is a usage error, before anything is asked of the API.
: > "$CALLS"; rm -f "$LISTED_URL"
if "$s" > "$work/out" 2>&1; then fail "a missing prefix must be refused"; fi
[ ! -e "$LISTED_URL" ] || fail "a missing prefix must not reach the API"

echo "ok: ci-prune-caches"
