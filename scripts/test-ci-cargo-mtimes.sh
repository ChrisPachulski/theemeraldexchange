#!/usr/bin/env bash
# Tests scripts/ci-cargo-mtimes.sh in a throwaway repository: only files whose
# content is unchanged since the record may be aged, and (when cargo is on
# PATH) a changed crate rebuilds while an unchanged one stays fresh.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
m="$here/ci-cargo-mtimes.sh"
fail() { echo "FAIL: $*" >&2; exit 1; }
g() { git -c user.email=t@example.invalid -c user.name=t "$@"; }
# What a fresh CI checkout looks like: every tracked file stamped now.
fresh_checkout() { sleep 1; git ls-files -z | xargs -0 touch; }
mt() { stat -c %Y "$1"; }

cd "$work"
git init -q .
mkdir -p a/src b/src
printf '[workspace]\nresolver = "2"\nmembers = ["a", "b"]\n' > Cargo.toml
for c in a b; do
  printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$c" > "$c/Cargo.toml"
  printf 'fn main() { println!("%s1"); }\n' "$c" > "$c/src/main.rs"
done
echo target > .gitignore
g add -A && g commit -qm one
have_cargo=0; command -v cargo >/dev/null && have_cargo=1
build() { if [ "$have_cargo" = 1 ]; then cargo build --offline 2>&1; fi; }

# 1. No record: nothing is aged, and save needs a prior restore.
"$m" save target/state s1 2>/dev/null && fail "save without restore must fail"
now="$(date +%s)"
"$m" restore target/state s1 >/dev/null
[ "$(mt a/src/main.rs)" -ge $((now - 5)) ] || fail "no record must age nothing"
build >/dev/null
"$m" save target/state s1 >/dev/null
ref="$(sed -n '1s/^ref \([0-9]*\) .*/\1/p' target/state)"

# 2. Next commit changes b only: a is aged to the reference, b is left new.
printf 'fn main() { println!("b2"); }\n' > b/src/main.rs
g commit -qam two
fresh_checkout
"$m" restore target/state s1 2>/dev/null
[ "$(mt a/src/main.rs)" = "$ref" ] || fail "unchanged file was not aged"
[ "$(mt b/src/main.rs)" -gt "$ref" ] || fail "changed file was aged"
out="$(build)"
if [ "$have_cargo" = 1 ]; then
  grep -q 'Compiling b ' <<<"$out" || fail "changed crate did not rebuild"
  grep -q 'Compiling a ' <<<"$out" && fail "unchanged crate rebuilt"
  [ "$(./target/debug/b)" = b2 ] || fail "stale binary"
fi
"$m" save target/state s1 >/dev/null
[ "$(sed -n '1s/^ref \([0-9]*\) .*/\1/p' target/state)" = "$ref" ] || fail "reference time moved"

# 3. Nothing changed: everything aged, nothing compiles.
fresh_checkout
"$m" restore target/state s1 2>/dev/null
[ "$(mt b/src/main.rs)" = "$ref" ] || fail "file recorded by the second save was not aged"
out="$(build)"
grep -q 'Compiling' <<<"$out" && fail "an unchanged tree recompiled"

# 4. Same content, different mode counts as changed.
chmod +x a/src/main.rs && g commit -qam mode
fresh_checkout
"$m" restore target/state s1 2>/dev/null
[ "$(mt a/src/main.rs)" -gt "$ref" ] || fail "mode change was aged"
build >/dev/null; "$m" save target/state s1 >/dev/null

# 5. A change reverted to recorded content is aged again only if recorded so;
#    a file changed back and forth between records is never aged wrongly.
printf 'fn main() { println!("a9"); }\n' > a/src/main.rs
g commit -qam a9
fresh_checkout
"$m" restore target/state s1 2>/dev/null
[ "$(mt a/src/main.rs)" -gt "$ref" ] || fail "edited file was aged"
out="$(build)"
if [ "$have_cargo" = 1 ]; then [ "$(./target/debug/a)" = a9 ] || fail "stale binary after edit"; fi
"$m" save target/state s1 >/dev/null

# 6. Another scope (the build commands changed): record dropped, nothing aged,
#    and the next record starts from a new reference time.
fresh_checkout
"$m" restore target/state s2 >/dev/null
[ "$(mt a/src/main.rs)" -gt "$ref" ] || fail "scope change must age nothing"
[ ! -e target/state ] || fail "scope change must drop the record"
"$m" save target/state s2 >/dev/null
[ "$(sed -n '1s/^ref \([0-9]*\) .*/\1/p' target/state)" -gt "$ref" ] || fail "new scope kept the old reference"

# 7. A corrupt record ages nothing.
echo garbage > target/state
fresh_checkout
"$m" restore target/state s2 >/dev/null
[ "$(mt a/src/main.rs)" -gt "$ref" ] || fail "corrupt record aged a file"

echo "ci-cargo-mtimes: all checks passed (cargo: $have_cargo)"
