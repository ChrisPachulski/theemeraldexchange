#!/usr/bin/env bash
# ci-cargo-mtimes.sh — make a restored cargo target/ usable on a fresh checkout.
#
# Cargo decides whether a workspace crate is fresh by file modification time:
# any source newer than the crate's last build means rebuild. A fresh checkout
# stamps every file "now", so a restored target/ never counts as fresh for our
# own crates and CI recompiled all of them on every run, whatever the commit
# touched.
#
# `save` (after a successful build) records, next to the cached target/, the
# git blob of every tracked file plus one reference time that predates the
# build. `restore` (before the next build) sets each file whose blob is
# UNCHANGED since that record back to the reference time, and leaves every
# changed or new file at checkout time. So:
#   unchanged file -> older than the cached build output -> crate stays fresh
#   changed file   -> newer than it                      -> crate rebuilds
# Content decides, never a clock or a commit date: a file is only ever aged
# when its bytes (and mode) are identical to what the cached build compiled.
# Anything unexpected (no record, unreadable record) ages nothing, which is
# the old behaviour: everything of ours rebuilds.
#
# The record is only valid while every run builds the SAME set of things: a
# crate that one run skipped would keep its old output yet be recorded as up
# to date. So `restore` takes a scope string (a hash of whatever defines the
# build commands, e.g. the workflow file) and throws the record away when the
# scope changed: one full rebuild of our crates, then the cache is good again.
#
# After a restore that used a record, <state-file>.changed lists the tracked
# paths that are new or changed since it (absent when no record was used).
#
# Usage: scripts/ci-cargo-mtimes.sh restore <state-file> <scope>   before the build
#        scripts/ci-cargo-mtimes.sh save    <state-file> <scope>   after it succeeded
# The state file belongs inside the cached directory so the two travel together.
set -euo pipefail

mode="${1:?usage: ci-cargo-mtimes.sh restore|save <state-file> <scope>}"
state="${2:?usage: ci-cargo-mtimes.sh restore|save <state-file> <scope>}"
scope="${3:?usage: ci-cargo-mtimes.sh restore|save <state-file> <scope>}"
[[ "$scope" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "[mtimes] ERROR: scope must be [A-Za-z0-9._-]+" >&2; exit 2; }
root="$(git rev-parse --show-toplevel)"
cd "$root"

case "$mode" in
  restore)
    mkdir -p "$(dirname "$state")"
    # A time before this run's build starts: the reference for a first record.
    echo "$(( $(date +%s) - 1 ))" > "$state.start"
    rm -f "$state.changed"
    [[ -s "$state" ]] || { echo "[mtimes] no record at $state; nothing aged (full rebuild)."; exit 0; }
    ref="$(sed -n "1s/^ref \\([0-9]*\\) scope $scope\$/\\1/p" "$state")"
    if ! [[ "$ref" =~ ^[0-9]+$ ]]; then
      rm -f "$state"
      echo "[mtimes] record is unreadable or from other build commands; dropped, nothing aged (full rebuild)."
      exit 0
    fi
    # After line 1 the record is `git ls-files -s -z` output, NUL-separated
    # "<mode> <blob> <stage>\t<path>". Age the paths whose entry is
    # byte-identical in the record and now.
    aged="$(mktemp)"
    git ls-files -s -z | python3 -c '
import sys
state, out = sys.argv[1], sys.argv[2]
with open(state, "rb") as f:
    f.readline()
    old = set(f.read().split(b"\0"))
now = [e for e in sys.stdin.buffer.read().split(b"\0") if e]
same = [e.split(b"\t", 1)[1] for e in now if e in old]
with open(out, "wb") as f:
    f.write(b"".join(p + b"\0" for p in same))
# The paths that are new or changed, for callers that plan the build by it.
keep = set(same)
with open(state + ".changed", "wb") as f:
    f.write(b"".join(e.split(b"\t", 1)[1] + b"\n" for e in now if e.split(b"\t", 1)[1] not in keep))
sys.stderr.write("[mtimes] %d of %d tracked files unchanged since the cached build.\n" % (len(same), len(now)))
' "$state" "$aged"
    # -h: a tracked symlink gets its own time set, not its target's.
    xargs -0 -r touch -h -d "@$ref" -- < "$aged"
    rm -f "$aged"
    ;;
  save)
    # Every crate in target/ is now fresh for the current file contents: the
    # ones this run rebuilt and the ones it kept. Keep the OLDEST reference
    # time, since kept crates' outputs are only newer than that one; a first
    # record uses the time `restore` noted before this run's build.
    ref=""
    [[ -s "$state" ]] && ref="$(sed -n "1s/^ref \\([0-9]*\\) scope $scope\$/\\1/p" "$state")"
    [[ "$ref" =~ ^[0-9]+$ ]] || ref="$(cat "$state.start" 2>/dev/null || true)"
    [[ "$ref" =~ ^[0-9]+$ ]] || { echo "[mtimes] ERROR: run 'restore' before the build, then 'save'." >&2; exit 1; }
    tmp="$state.tmp.$$"
    { printf 'ref %s scope %s\n' "$ref" "$scope"; git ls-files -s -z; } > "$tmp"
    mv "$tmp" "$state"
    echo "[mtimes] recorded $(git ls-files | wc -l) files at reference time $ref."
    ;;
  *) echo "usage: ci-cargo-mtimes.sh restore|save <state-file> <scope>" >&2; exit 2 ;;
esac
