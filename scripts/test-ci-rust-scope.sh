#!/usr/bin/env bash
# Tests scripts/ci-rust-scope.sh: an edit to ci.yml outside the Rust jobs keeps
# the scope (and with it CI's compiled workspace), an edit inside them or above
# `jobs:` changes it, and the workflows that use the cache ask this script.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/.." && pwd)"
s="$here/ci-rust-scope.sh"
wf="$root/.github/workflows/ci.yml"
fail() { echo "FAIL: $*" >&2; exit 1; }
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# Prints ci.yml with one comment line added after the first line matching $1.
edit_after() { awk -v re="$1" '{ print } !done && $0 ~ re { print "    # an edit"; done = 1 }' "$wf"; }

base="$("$s" 2>"$work/err")"
[[ "$base" =~ ^[0-9a-f]{64}$ ]] || fail "the scope must be a sha256, got '$base'"
[ ! -s "$work/err" ] || fail "ci.yml lost the shape the script reads: $(cat "$work/err")"
[ "$("$s" "$wf")" = "$base" ] || fail "the default file must be ci.yml"

# 1. What is hashed holds the steps that fill and save the cache, and nothing
#    of the jobs around the Rust ones.
"$s" --text > "$work/text"
for needle in 'cargo clippy ' 'cargo test --workspace --all-targets --no-run' 'actions/cache/save@' 'CARGO_PROFILE_DEV_DEBUG'; do
  grep -qF -- "$needle" "$work/text" || fail "'$needle' is not in the hashed part"
done
grep -qE '^  rust-test:$' "$work/text" || fail "rust-test is not in the hashed part"
grep -qE '^  rust:$' "$work/text" || fail "rust is not in the hashed part"
for job in test-unit test-e2e audit binaries docker-build shellcheck release-gate; do
  ! grep -qE "^  $job:\$" "$work/text" || fail "$job is in the hashed part"
done

# 2. Edits outside the Rust jobs keep the scope.
for job in test-unit test-e2e audit binaries docker-build shellcheck release-gate; do
  edit_after "^  $job:\$" > "$work/out.yml"
  ! cmp -s "$wf" "$work/out.yml" || fail "ci.yml has no $job job to edit"
  [ "$("$s" "$work/out.yml")" = "$base" ] || fail "an edit to $job changed the scope"
done

# 3. Edits inside the Rust jobs, or above `jobs:`, change it.
for at in '^  rust-lint:$' '^  rust-test:$' '^  rust:$' '^on:$'; do
  edit_after "$at" > "$work/in.yml"
  ! cmp -s "$wf" "$work/in.yml" || fail "ci.yml has no line matching $at"
  [ "$("$s" "$work/in.yml")" != "$base" ] || fail "an edit after $at kept the scope"
done

# 4. Without the expected shape the whole file is the scope: any edit changes
#    it, and the script says so.
sed 's/^  rust-lint:$/  rust-lint-renamed:/' "$wf" > "$work/odd.yml"
odd="$("$s" "$work/odd.yml" 2>"$work/err")"
grep -q 'using the whole file' "$work/err" || fail "a file without rust-lint must fall back to the whole file"
{ cat "$work/odd.yml"; echo '# an edit'; } > "$work/odd2.yml"
[ "$("$s" "$work/odd2.yml" 2>/dev/null)" != "$odd" ] || fail "the whole-file scope ignored an edit"

# 5. Every caller of the cache's record asks this script: a caller left on
#    another rule would drop the record the others keep.
for f in "$wf" "$root/.github/workflows/e2e-integration.yml"; do
  calls="$(grep -c 'ci-cargo-mtimes.sh \(restore\|save\) target/.ci-src-state' "$f" || true)"
  # shellcheck disable=SC2016 # the workflow's literal text, not an expansion
  mine="$(grep -c 'ci-cargo-mtimes.sh \(restore\|save\) target/.ci-src-state "\$(scripts/ci-rust-scope.sh)"' "$f" || true)"
  [ "$calls" -gt 0 ] || fail "$(basename "$f") no longer uses the record in target/.ci-src-state"
  [ "$calls" = "$mine" ] || fail "$(basename "$f"): $calls uses of the record, $mine with ci-rust-scope.sh"
done

echo "ok: ci-rust-scope"
