#!/usr/bin/env bash
# security-suite.sh [git-rev]: judge a commit by today's policy and print each
# hole it has. Works on any commit since June 2026: the Node gateway
# (server/), the Rust gateway (crates/gateway) or both.
#
#   scripts/security-suite.sh               # this working tree
#   scripts/security-suite.sh HEAD~200      # an older commit, in a temporary checkout
#
# Three parts, run side by side (scripts/security/suite):
#   permissions  every route x caller x path spelling against the commit's own
#                gateway, with its services' own binaries as the last word
#                and what no single request shows, played out as stories: who
#                may join and as what, what lifts a limit, what revoking ends,
#                what is one member's alone, what a stranger is told
#   sidecars     what each service must refuse whatever it is sent
#   outbound     the address table against the commit's guard, and every place
#                it opens a connection: who can steer it, and is each hop checked
#
# Lines: FINDING | part | route or file:line | what went wrong | proof
#        NO POLICY | a route that commit has and today's policy lacks
#        STRICTER | a caller today's policy lets in was turned away: no hole
#        UNPROVEN | what the suite looked at and could not decide
#        NOT RUN | a part, or some of one, with the reason
#        NOTE    | context, not a finding
#
# A broken and a repaired copy prove each rule read from the source:
#   node --test scripts/security/suite/sites.test.mjs
#
# Exit: 0 clean, 1 findings, 2 nothing could be run there.
# Everything stays on 127.0.0.1; only npm and cargo use the network.
# SECURITY_SUITE_OUT (default: a directory under the target dir) gets
# summary.json, findings.txt, sites.json and each part's log.
# A commit's cargo output goes to its own directory, deleted afterwards;
# SECURITY_SUITE_KEEP=1 keeps it, and the node modules, for the next run.
set -euo pipefail

root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
suite=crates/gateway/tests/security_matrix
base=${CARGO_TARGET_DIR:-$root/target}
case $base in /*) ;; *) base=$PWD/$base ;; esac
out=${SECURITY_SUITE_OUT:-${SECURITY_MATRIX_OUT:-$base/security-suite}}
case $out in /*) ;; *) out=$PWD/$out ;; esac
cache=${SECURITY_SUITE_CACHE:-$base/security-suite-cache}
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
tree=$root
tmp=

cleanup() {
  if [ -n "$tmp" ]; then
    git -C "$root" worktree remove --force "$tmp/tree" 2>/dev/null || true
    rm -rf "$tmp"
    git -C "$root" worktree prune
    [ "${SECURITY_SUITE_KEEP:-}" = 1 ] || rm -rf "${CARGO_TARGET_DIR:?}" "${cache:?}"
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

label="working tree"
export CARGO_TARGET_DIR=$base
if [ $# -gt 0 ]; then
  rev=$(git -C "$root" rev-parse --verify --quiet "$1^{commit}") || {
    echo "security-suite: no such revision: $1" >&2
    exit 2
  }
  label=$(git -C "$root" log -1 --format='%h %cs' "$rev")
  # Its own target directory: cargo names a crate's artifacts alike in every
  # checkout and trusts whichever is newest, so sharing one would let this
  # revision's code answer for the working tree's next test run.
  export CARGO_TARGET_DIR=$base/security-suite-rev
  tmp=$(mktemp -d)
  tree=$tmp/tree
  git -C "$root" worktree add --quiet --detach "$tree" "$rev"
  if [ -f "$tree/crates/gateway/Cargo.toml" ]; then
    rm -rf "${tree:?}/$suite"
    mkdir -p "$tree/$suite"
    cp "$root/$suite"/* "$tree/$suite/"
    cp "$root/crates/gateway/tests/security_promises.rs" "$tree/crates/gateway/tests/"
    for c in emerald-contracts media-core transcoder iptv; do need "$c"; done
    export SUITE_OVERLAID=1
  fi
fi
mkdir -p "$CARGO_TARGET_DIR" "$cache" "$out"
rc=0
node --no-warnings "$root/scripts/security/suite/run.mjs" "$tree" "$out" "$cache" "$label" || rc=$?
exit "$rc"
