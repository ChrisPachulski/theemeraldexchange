#!/usr/bin/env bash
# security-suite.sh [git-rev]: run the security matrix (every route x caller x
# path spelling, crates/gateway/tests/security_matrix) and print each failing
# cell. With a revision, that commit is checked out into a temporary worktree
# and this tree's suite is laid over it, so today's policy judges old code.
#
#   scripts/security-suite.sh               # this working tree
#   scripts/security-suite.sh HEAD~20       # an older commit
#
# Lines: FAIL <surface METHOD path> | <caller> | <spelling> | expected | got
#        NO POLICY <route>    a route that revision has and the policy lacks
#        ABSENT HERE <route>  a policy row for a route it does not have
# On a revision whose sidecar crates cannot be driven by the suite, stubs
# stand in for them, only the gateway's own verdicts are measured, and the
# output says so.
#
# Exit: 0 no failing cell, 1 failing cells, 2 the suite could not run there.
# Everything runs in one process on 127.0.0.1; no live host is contacted.
# SECURITY_MATRIX_OUT (default: a directory under the target dir) gets
# summary.json, failures.json and route-table.json.
set -euo pipefail

root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
suite=crates/gateway/tests/security_matrix
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}
export SECURITY_MATRIX_REPORT=1
export SECURITY_MATRIX_OUT=${SECURITY_MATRIX_OUT:-$CARGO_TARGET_DIR/security-matrix}
case $SECURITY_MATRIX_OUT in /*) ;; *) SECURITY_MATRIX_OUT=$PWD/$SECURITY_MATRIX_OUT ;; esac
mkdir -p "$SECURITY_MATRIX_OUT"
rm -f "$SECURITY_MATRIX_OUT"/{summary,failures,route-table}.json
log=$(mktemp)
tree=$root
tmp=

cleanup() {
  rm -f "$log"
  if [ -n "$tmp" ]; then
    git -C "$root" worktree remove --force "$tmp/tree" 2>/dev/null || true
    rm -rf "$tmp"
    git -C "$root" worktree prune
    [ "${SECURITY_SUITE_KEEP:-}" = 1 ] || rm -rf "${CARGO_TARGET_DIR:?}"
  fi
}
trap cleanup EXIT

# Add a dev-dependency on a sibling crate the gateway does not name yet.
need() {
  local toml=$tree/crates/gateway/Cargo.toml
  [ -f "$tree/crates/$1/Cargo.toml" ] || return 0
  grep -qE "^$1 *= *\{ *path" "$toml" && return 0
  grep -q '^\[dev-dependencies\]' "$toml" || printf '\n[dev-dependencies]\n' >>"$toml"
  sed -i.bak "s|^\[dev-dependencies\]|&\n$1 = { path = \"../$1\" }|" "$toml"
  rm -f "$toml.bak"
}

build() { (cd "$tree" && cargo test -p gateway --test security_matrix --no-run) >"$log" 2>&1; }

if [ $# -gt 0 ]; then
  rev=$(git -C "$root" rev-parse --verify --quiet "$1^{commit}") || {
    echo "security-suite: no such revision: $1" >&2
    exit 2
  }
  # Its own target directory: cargo names a crate's artifacts alike in every
  # checkout and trusts whichever is newest, so sharing one would let this
  # revision's code answer for the working tree's next test run.
  # It is deleted afterwards; SECURITY_SUITE_KEEP=1 keeps it for the next run.
  export CARGO_TARGET_DIR=$CARGO_TARGET_DIR/security-suite-rev
  export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
  tmp=$(mktemp -d)
  tree=$tmp/tree
  git -C "$root" worktree add --quiet --detach "$tree" "$rev"
  if [ ! -f "$tree/crates/gateway/Cargo.toml" ]; then
    echo "security-suite: ${rev:0:12} has no crates/gateway to test" >&2
    exit 2
  fi
  rm -rf "${tree:?}/$suite"
  mkdir -p "$tree/$suite"
  cp "$root/$suite"/* "$tree/$suite/"
  for c in emerald-contracts media-core transcoder iptv; do need "$c"; done
  echo "security-suite: $(git -C "$root" log -1 --format='%h %s' "$rev")"
fi

if ! build; then
  if [ $# -gt 0 ]; then
    cp "$tree/$suite/sidecars_stub.rs" "$tree/$suite/sidecars.rs"
  fi
  if [ $# -eq 0 ] || ! build; then
    echo "security-suite: the suite does not build here:" >&2
    grep -E '^error' -A6 "$log" | head -40 >&2
    exit 2
  fi
fi

rc=0
(cd "$tree" && cargo test -p gateway --test security_matrix -- --nocapture) >"$log" 2>&1 || rc=$?
grep -E '^(security matrix|[0-9]+ open findings|FAIL|NO POLICY|ABSENT HERE|UNREADABLE|NOTE)' "$log" || true
if [ "$rc" -ne 0 ] || [ ! -f "$SECURITY_MATRIX_OUT/summary.json" ]; then
  echo "security-suite: the suite did not finish:" >&2
  tail -30 "$log" >&2
  exit 2
fi
echo "details: $SECURITY_MATRIX_OUT"
if grep -qE '^(FAIL|NO POLICY|UNREADABLE)' "$log"; then exit 1; fi
