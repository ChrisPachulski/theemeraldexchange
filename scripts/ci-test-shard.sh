#!/usr/bin/env bash
# ci-test-shard.sh — one CI runner runs only its share of the Rust test binaries.
#
# `cargo test --workspace --all-targets` starts some 80 test binaries one
# after another. On one runner that was 9.5 of the rust job's 12.5 minutes
# (2026-12-25). ci.yml's rust-test job therefore runs on several runners, each
# running a share of the binaries.
#
# The split cannot be `cargo test -p <crate>`: cargo then picks dependency
# features for that crate alone. They differ from the features the whole
# workspace needs, so the shared cache would not match and every runner would
# recompile most of the dependency tree.
#
# Instead every runner runs the SAME cargo command, and cargo is told to start
# each test binary through this script (CARGO_TARGET_<TRIPLE>_RUNNER). The
# script runs the binary when this runner's shard owns it and skips it
# otherwise. The build, the working directory and the environment of a test
# binary are exactly what cargo gives it without the script.
#
# A test binary is named <package>/<binary>: gateway/gateway is the gateway's
# lib tests, gateway/security_matrix is crates/gateway/tests/security_matrix.
# SHARDS gives each named shard its patterns: <package> for every binary of
# that package, or <package>/<binary> for one. The first shard with a matching
# pattern owns the binary. The shard "rest" owns every binary no pattern
# names, so a new crate or a new tests/*.rs file runs without an edit here.
#
# Balance (seconds of test time per shard, measured on run 51840105631, where
# emerald-contracts and softtuner, about 17 s, still ran in rest):
#   gateway      gateway lib, auth, emerald-fetch                       129
#   iptv         iptv, transcoder                                       119
#   media-core   media-core, emerald-updater                             94
#   recommender  recommender, room-correction                           136
#   rest         gateway's tests/, emerald-fuzz, emerald, the others    144
# Moving a pattern only changes the balance; no test can be lost that way.
# Adding or renaming a shard needs the same edit in ci.yml's rust-test matrix
# (scripts/test-ci-test-shard.sh fails until both agree).
#
# Usage: ci-test-shard.sh <test-binary> [args...]     as cargo's runner
#        ci-test-shard.sh --shards                    the shard names
#        ci-test-shard.sh --owner <package> <binary>  the shard that owns it
# Env:   CI_TEST_SHARD  this runner's shard; unset or empty runs everything
set -euo pipefail

SHARDS=(
  "gateway|gateway/gateway auth emerald-fetch"
  "iptv|iptv transcoder"
  "media-core|media-core emerald-updater emerald-contracts softtuner"
  "recommender|recommender room-correction"
)

owner() {
  local spec pattern
  for spec in "${SHARDS[@]}"; do
    for pattern in ${spec#*|}; do
      if [[ "$pattern" == "$1" || "$pattern" == "$1/$2" ]]; then
        echo "${spec%%|*}"
        return
      fi
    done
  done
  echo rest
}

shards() {
  local spec
  for spec in "${SHARDS[@]}"; do echo "${spec%%|*}"; done
  echo rest
}

case "${1:-}" in
  --shards) shards; exit 0 ;;
  --owner) owner "${2:?usage: ci-test-shard.sh --owner <package> <binary>}" "${3:?usage: ci-test-shard.sh --owner <package> <binary>}"; exit 0 ;;
  "") echo "usage: ci-test-shard.sh <test-binary> [args...]" >&2; exit 2 ;;
esac

shard="${CI_TEST_SHARD:-}"
if [[ -n "$shard" ]]; then
  shards | grep -qxF -- "$shard" || { echo "[shard] ERROR: unknown shard '$shard' (known: $(shards | tr '\n' ' '))" >&2; exit 2; }
  package="${CARGO_PKG_NAME:?cargo sets CARGO_PKG_NAME for every test binary}"
  binary="$(basename "$1")"
  binary="${binary%-*}" # cargo names the file <binary>-<hash>
  mine="$(owner "$package" "$binary")"
  if [[ "$mine" != "$shard" ]]; then
    echo "[shard $shard] skipped $package/$binary: it runs in shard $mine"
    exit 0
  fi
fi

# A test that starts cargo itself (cargo run, cargo test) must get every
# binary it asks for, so nothing below this point is sharded.
unset CI_TEST_SHARD
while IFS= read -r name; do unset "$name"; done < <(compgen -e | grep -E '^CARGO_TARGET_[A-Z0-9_]+_RUNNER$' || true)
exec "$@"
