#!/usr/bin/env bash
# ci-rust-scope.sh — the scope of the record kept in CI's dev cargo cache.
#
# scripts/ci-cargo-mtimes.sh keeps, inside the cached target/, a record of the
# sources that cache was built from. The record is only valid while every run
# builds the same set of things, so it carries a scope that stands for "the
# commands that fill this cache", and a changed scope drops the record: every
# runner that restores the cache then rebuilds all of our own crates.
#
# The scope used to be a hash of all of ci.yml. That file also holds the
# browser tests, the audit, the image build and the script tests, and an edit
# to any of them rebuilt the workspace on seven runners (rust-lint, the five
# rust-test shards, e2e-integration). On the runs that followed such an edit
# `cargo test` took 237 to 339 s per shard, against 95 to 172 s on the others
# (28 runs, 2026-12-25 and 26). 18 of the 25 commits to ci.yml on main in the
# 30 days to 2026-12-26 changed nothing in the Rust jobs.
#
# This prints a hash of the two parts of ci.yml that decide what cargo builds
# into that cache:
#   - everything above `jobs:` (triggers, workflow-level env), and
#   - the Rust jobs, from `rust-lint:` up to the first job after them.
# rust-lint is the only job that saves the cache; rust-test and
# e2e-integration.yml read it and run the same cargo command.
#
# If ci.yml ever loses that shape (rust-lint renamed or moved, the commands
# that fill the cache no longer inside it), this prints the hash of the whole
# file instead: the old rule, which is never wrong, only slower.
# scripts/test-ci-rust-scope.sh fails in that case, so it is noticed.
#
# Usage: scripts/ci-rust-scope.sh [--text] [workflow-file]
#        --text  print what is hashed, not the hash
#        workflow-file defaults to .github/workflows/ci.yml
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
text=0
if [[ "${1:-}" == "--text" ]]; then text=1; shift; fi
wf="${1:-$root/.github/workflows/ci.yml}"
[[ -r "$wf" ]] || { echo "[scope] ERROR: cannot read $wf" >&2; exit 2; }

# Above `jobs:`, then from rust-lint to the first job that is not a Rust job.
part="$(awk '
  /^jobs:[ \t]*$/ { head_done = 1 }
  !head_done { print; next }
  /^  rust-lint:[ \t]*$/ { on = 1 }
  on && /^  [A-Za-z0-9_-]+:[ \t]*$/ && !/^  (rust-lint|rust-test|rust):[ \t]*$/ { exit }
  on { print }
' "$wf")"

# The part must hold the steps that fill and save the cache; otherwise fall
# back to the whole file.
whole=0
for needle in '  rust-lint:' 'cargo clippy ' 'cargo test --workspace --all-targets --no-run' 'ci-cargo-mtimes.sh save ' 'actions/cache/save@'; do
  grep -qF -- "$needle" <<<"$part" || whole=1
done
if (( whole )); then
  echo "[scope] $wf does not have the expected Rust jobs; using the whole file." >&2
  part="$(cat "$wf")"
fi

if (( text )); then
  printf '%s\n' "$part"
else
  printf '%s\n' "$part" | sha256sum | cut -d' ' -f1
fi
