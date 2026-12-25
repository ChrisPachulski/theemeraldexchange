#!/usr/bin/env bash
# Tests scripts/ci-test-shard.sh: every test binary is run by exactly one
# shard, and ci.yml starts one runner for every shard the script defines. A
# shard without a runner would run none of its tests and CI would stay green.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/.." && pwd)"
s="$here/ci-test-shard.sh"
fail() { echo "FAIL: $*" >&2; exit 1; }

names="$("$s" --shards)"
[ "$(tail -n 1 <<<"$names")" = rest ] || fail "the last shard must be rest"
[ "$(sort <<<"$names" | uniq -d)" = "" ] || fail "a shard name is listed twice"

# 1. ci.yml's rust-test matrix lists exactly the script's shards.
#    Read from the rust-test job alone: other jobs have a shard matrix too.
matrix="$(sed -n '/^  rust-test:$/,/^  [a-z][a-z0-9-]*:$/p' "$root/.github/workflows/ci.yml" | sed -n 's/^ *shard: \[\(.*\)\]$/\1/p')"
[ -n "$matrix" ] || fail "no 'shard: [...]' matrix line in ci.yml's rust-test job"
[ "$(wc -l <<<"$matrix")" -eq 1 ] || fail "more than one 'shard: [...]' line in ci.yml's rust-test job"
[ "$(tr -d ' ' <<<"$matrix" | tr ',' '\n' | sort)" = "$(sort <<<"$names")" ] \
  || fail "ci.yml runs shards [$matrix] but the script defines [$(tr '\n' ' ' <<<"$names")]"

# 2. Every pattern names a crate that exists (a renamed crate would move to
#    rest unnoticed: still run, but the balance the header records is gone).
packages="$(sed -n 's/^name = "\(.*\)"$/\1/p' "$root"/crates/*/Cargo.toml)"
patterns="$(sed -n '/^SHARDS=(/,/^)/s/^ *"[^|]*|\(.*\)"$/\1/p' "$s" | tr ' ' '\n')"
[ -n "$patterns" ] || fail "could not read the patterns out of SHARDS"
while IFS= read -r p; do
  grep -qxF -- "${p%%/*}" <<<"$packages" || fail "pattern '$p' names no crate in crates/"
done <<<"$patterns"
[ "$(sort <<<"$patterns" | uniq -d)" = "" ] || fail "a pattern is listed twice"

# 3. Ownership: a whole package, one binary of a package, and the remainder.
[ "$("$s" --owner iptv iptv)" = iptv ] || fail "iptv lib"
[ "$("$s" --owner iptv ad_eval)" = iptv ] || fail "a package pattern owns every binary of it"
[ "$("$s" --owner gateway gateway)" = gateway ] || fail "gateway lib"
[ "$("$s" --owner gateway security_matrix)" = rest ] || fail "gateway's other binaries fall to rest"
[ "$("$s" --owner a-crate-added-tomorrow anything)" = rest ] || fail "an unknown crate falls to rest"

# 4. As cargo's runner: for any binary, exactly one shard runs it, and the
#    binary it starts sees neither the shard nor the runner setting.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
printf '#!/bin/sh\necho "ran $* shard=${CI_TEST_SHARD:-unset} runner=${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER:-unset}"\nexit "${EXIT_WITH:-0}"\n' > "$work/gateway-0123456789abcdef"
chmod +x "$work/gateway-0123456789abcdef"
ln -s gateway-0123456789abcdef "$work/security_matrix-0123456789abcdef"
for pair in "gateway gateway" "gateway security_matrix" "recommender gateway" "pin-staleness gateway"; do
  read -r pkg bin <<<"$pair"
  ran=0
  while IFS= read -r shard; do
    out="$(CI_TEST_SHARD="$shard" CARGO_PKG_NAME="$pkg" CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$s" "$s" "$work/$bin-0123456789abcdef" --flag)"
    case "$out" in
      "ran --flag shard=unset runner=unset")
        ran=$((ran + 1))
        [ "$shard" = "$("$s" --owner "$pkg" "$bin")" ] || fail "$pkg/$bin ran in $shard"
        ;;
      "[shard $shard] skipped $pkg/$bin: it runs in shard "*) ;;
      *) fail "unexpected output for $pkg/$bin in $shard: $out" ;;
    esac
  done <<<"$names"
  [ "$ran" = 1 ] || fail "$pkg/$bin ran in $ran shards, expected exactly 1"
done

# 5. No shard set: everything runs, arguments and exit code pass through.
[ "$(CARGO_PKG_NAME=iptv "$s" "$work/gateway-0123456789abcdef" a b)" = "ran a b shard=unset runner=unset" ] || fail "unset shard must run the binary"
rc=0
EXIT_WITH=7 CI_TEST_SHARD=gateway CARGO_PKG_NAME=gateway "$s" "$work/gateway-0123456789abcdef" >/dev/null || rc=$?
[ "$rc" = 7 ] || fail "the test binary's exit code must pass through (got $rc)"

# 6. A shard name the script does not know fails instead of skipping.
rc=0
CI_TEST_SHARD=typo CARGO_PKG_NAME=iptv "$s" "$work/gateway-0123456789abcdef" >/dev/null 2>&1 || rc=$?
[ "$rc" = 2 ] || fail "an unknown shard must fail (got $rc)"

echo "ok: ci-test-shard"
