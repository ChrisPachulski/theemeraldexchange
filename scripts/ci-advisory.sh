#!/usr/bin/env bash
# ci-advisory.sh — run one dependency audit and decide whether it blocks.
#
# An advisory published against a dependency nobody touched used to turn
# every later run red: 44 of the 66 failed main runs to 2026-12-22 failed on
# the audit alone, and from 2026-11-05 to 11-23 that left SKIP_CI_GATE as the
# only way to deploy, which also waived two runs whose tests had failed.
#
# Rule (owner decision, 2026-12-23):
#   - the change touches the dependency files  -> a finding BLOCKS, as before:
#     nobody adds or bumps a dependency onto a known advisory;
#   - the change does not touch them           -> a finding is a warning here
#     and is recorded in the file named by ADVISORY_OUT; the workflow opens
#     or updates one issue from it. The commit did not cause it and reverting
#     the commit would not fix it.
# The audit failing for any other reason (network, tool crash) is treated
# like a finding, so with changed dependency files it still blocks.
#
# Usage: DEPS_CHANGED=true|false ADVISORY_OUT=<file> scripts/ci-advisory.sh <label> <command...>
set -uo pipefail

label="${1:?usage: ci-advisory.sh <label> <command...>}"
shift
out="$(mktemp)"
"$@" 2>&1 | tee "$out"
rc="${PIPESTATUS[0]}"
[[ "$rc" = 0 ]] && exit 0

if [[ "${DEPS_CHANGED:-true}" != false ]]; then
  echo "::error::$label found advisories and this change touches the dependency files."
  exit "$rc"
fi
echo "::warning::$label found advisories against dependencies this change did not touch; not blocking. See the 'Dependency advisories' issue."
if [[ -n "${ADVISORY_OUT:-}" ]]; then
  {
    printf '### %s\n\n```\n' "$label"
    # Colour codes off, and capped: an issue body holds 65,536 characters.
    sed 's/\x1b\[[0-9;]*m//g' "$out" | tail -n 150
    printf '```\n\n'
  } >> "$ADVISORY_OUT"
fi
exit 0
