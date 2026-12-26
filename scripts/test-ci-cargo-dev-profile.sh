#!/usr/bin/env bash
# Tests scripts/ci-cargo-dev-profile.sh: it writes the setting once, keeps what
# the config file already held, and every workflow job that restores the dev
# cargo cache runs it. A job that restored the cache without the setting would
# compile every dependency again on each run and stay green.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/.." && pwd)"
s="$here/ci-cargo-dev-profile.sh"
fail() { echo "FAIL: $*" >&2; exit 1; }
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# 1. An empty CARGO_HOME gets the table, once however often the script runs.
CARGO_HOME="$work/a" "$s" >/dev/null
CARGO_HOME="$work/a" "$s" >/dev/null
cfg="$work/a/config.toml"
[ "$(grep -cxF '[profile.dev.package."*"]' "$cfg")" = 1 ] || fail "the table must be written exactly once"
[ "$(grep -cxF 'debug = false' "$cfg")" = 1 ] || fail "debug = false must be written exactly once"

# 2. What the file already held stays, above the table.
mkdir -p "$work/b"
printf '[net]\nretry = 5\n' > "$work/b/config.toml"
CARGO_HOME="$work/b" "$s" >/dev/null
[ "$(sed -n 1,2p "$work/b/config.toml")" = $'[net]\nretry = 5' ] || fail "the existing settings must be kept"
grep -qxF '[profile.dev.package."*"]' "$work/b/config.toml" || fail "the table must be added to an existing file"

# 3. A file that already overrides dependency profiles is left alone, loudly.
mkdir -p "$work/c"
printf '[profile.dev.package.serde]\nopt-level = 3\n' > "$work/c/config.toml"
if CARGO_HOME="$work/c" "$s" >/dev/null 2>&1; then fail "a second [profile.dev.package...] table must be refused"; fi
[ "$(wc -l < "$work/c/config.toml")" -eq 2 ] || fail "a refused file must not be changed"

# 4. cargo accepts the file (when cargo is on PATH).
if command -v cargo >/dev/null; then
  mkdir -p "$work/p/src"
  printf '[package]\nname = "p"\nversion = "0.1.0"\nedition = "2021"\n' > "$work/p/Cargo.toml"
  echo 'fn main() {}' > "$work/p/src/main.rs"
  ( cd "$work/p" && CARGO_HOME="$work/a" CARGO_TARGET_DIR="$work/p/target" cargo build --offline >/dev/null 2>&1 ) \
    || fail "cargo rejects the config file the script wrote"
fi

# 5. In the workflows: the cache line this setting belongs to is restored
#    only by jobs that run the script, and nothing is left on the old line.
found=0
for f in "$root"/.github/workflows/*.yml; do
  # shellcheck disable=SC2016 # the workflow's literal text, not an expansion
  ! grep -qF 'cargo-dev-1.96-${{ github.sha }}' "$f" || fail "$(basename "$f") still uses the cache line built with dependency debug info"
  restores="$(grep -cE '^ +\$\{\{ runner\.os \}\}-cargo-dev-1\.96-nd-$' "$f" || true)"
  runs="$(grep -cE '^ +run: scripts/ci-cargo-dev-profile\.sh$' "$f" || true)"
  [ "$restores" = "$runs" ] || fail "$(basename "$f"): $restores jobs restore the dev cache, $runs run ci-cargo-dev-profile.sh"
  found=$((found + restores))
done
[ "$found" -ge 4 ] || fail "expected rust-lint, rust-test, e2e-integration and flake-hunt to restore the dev cache; found $found"

echo "ok: ci-cargo-dev-profile"
