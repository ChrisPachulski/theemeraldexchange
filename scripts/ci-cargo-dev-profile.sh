#!/usr/bin/env bash
# ci-cargo-dev-profile.sh — the one dev-profile setting of CI's test builds
# that cannot be an environment variable: the crates we depend on compile
# without debug info.
#
# Our own crates keep line tables (CARGO_PROFILE_DEV_DEBUG=line-tables-only in
# the workflows), so a panic or a backtrace still names our file and line. A
# frame inside a dependency keeps its function name and loses the line.
#
# Why: every job that tests Rust starts by restoring one cache of compiled
# output (rust-lint, the five rust-test shards, e2e-integration; flake-hunt
# when it runs). On 2026-12-26 that cache was 2,358 MB packed and 10.3 GB on
# disk, 7.2 GB of it test binaries that each carry the line tables of some 400
# dependencies, and restoring it took a median of 66 s per job. Measured on
# hosted runners, same commit, packed and unpacked the way actions/cache does
# (run 51916720651):
#                                    on disk    packed   unpack   build all
#   that day's cache                 10.3 GB   2,358 MB    44 s        -
#   this setting, from nothing        5.0 GB   1,232 MB    11 s    327 s
#   no debug info at all, likewise    3.3 GB     951 MB     8 s    267 s
# Not all of the difference is this setting: that day's cache also held 32
# test binaries no build used any more (103 files against 71). A setting like
# this one gives every dependency a new file name, so the cache key starts a
# new line with it (`-nd-` in the workflows) and none of the old files come
# along.
#
# The setting is a table, `[profile.dev.package."*"]`, and cargo reads tables
# from a config file only, so this writes it to $CARGO_HOME/config.toml. The
# repository's own Cargo.toml stays as it is: a build on a developer's machine
# keeps full debug info.
#
# Every job that restores the dev cache must run this before its first cargo
# command: without it cargo wants the dependencies with line tables, finds
# none in the cache and compiles all of them. scripts/test-ci-cargo-dev-profile.sh
# checks the workflows for that.
#
# Usage: scripts/ci-cargo-dev-profile.sh
# Env:   CARGO_HOME  where config.toml lives (default: ~/.cargo)
set -euo pipefail

home="${CARGO_HOME:-$HOME/.cargo}"
cfg="$home/config.toml"
marker='# written by scripts/ci-cargo-dev-profile.sh'

mkdir -p "$home"
if [[ -f "$cfg" ]] && grep -qF -- "$marker" "$cfg"; then
  echo "[dev-profile] $cfg already has the setting."
  exit 0
fi
# A second table of the same name would be a TOML error on every cargo command.
if [[ -f "$cfg" ]] && grep -Eq '^\[profile\.dev\.package\.' "$cfg"; then
  echo "[dev-profile] ERROR: $cfg already sets [profile.dev.package...]; not adding a second one." >&2
  exit 1
fi
printf '\n%s\n[profile.dev.package."*"]\ndebug = false\n' "$marker" >> "$cfg"
echo "[dev-profile] dependencies compile without debug info ($cfg)."
