#!/usr/bin/env bash
# Tests how scripts/ci-build-binaries.sh plans a run, with a stand-in for
# docker that writes fake binaries: it fans out only when the copies fit on the
# disk, starts over when the cache has grown too large, uses the builder image's
# own Rust, and stages five files; and, told to build one service, it compiles
# and stages that one alone, in a row, under a record no other service accepts.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*" >&2; cat "$work/log" >&2; exit 1; }
g() { git -c user.email=t@example.invalid -c user.name=t "$@"; }

mkdir -p "$work/bin" "$work/repo/scripts"
cat > "$work/bin/docker" <<'STUB'
#!/usr/bin/env bash
# A build that would obey rust-toolchain.toml is refused.
case "$*" in *'export RUSTUP_TOOLCHAIN="${RUST_VERSION:?'*) ;; *) echo "not the image's own Rust: $*"; exit 1 ;; esac
case "$*" in *"cargo fetch"*) exit 0 ;; esac
for a in "$@"; do case "$a" in *:/cache) c="${a%:/cache}" ;; esac; done
mkdir -p "$c/target/release"
# Only the services this command was asked to compile produce anything.
for pair in backend:eex-gateway media-core:media-core iptv:iptv transcoder:transcoder recommender:eex-recommender; do
  s="${pair%%:*}"
  case "$*" in *"> /cache/logs/$s.log"*) ;; *) continue ;; esac
  echo "${pair##*:}" > "$c/target/release/${pair##*:}"
  echo "   Compiling $s" > "$c/logs/$s.log"; echo 0 > "$c/logs/$s.rc"
done
STUB
cat > "$work/bin/df" <<'STUB'
#!/usr/bin/env bash
printf 'Filesystem 1M-blocks Used Available Capacity Mounted\nx 1 1 %s 1%% /\n' "${FAKE_FREE_MB:-90000}"
STUB
chmod +x "$work/bin/docker" "$work/bin/df"
export PATH="$work/bin:$PATH"
unset GITHUB_OUTPUT CI_BUILD_MODE CI_BUILD_SERVICE CI_CARGO_CACHE_DIR CI_CACHE_MAX_MB

# The real Dockerfiles, so a drifted cargo command or a second compiler image
# fails here in seconds, on drafts too.
cd "$work/repo"
cp "$here/ci-build-binaries.sh" "$here/ci-cargo-mtimes.sh" scripts/
cp "$here/../Dockerfile" .
for c in media-core iptv transcoder recommender; do
  mkdir -p "crates/$c" && cp "$here/../crates/$c/Dockerfile" "crates/$c/"
done
printf '/.ci-cache/\n/prebuilt/\n' > .gitignore
git init -q . && g add -A && g commit -qm one
build() { scripts/ci-build-binaries.sh > "$work/log" 2>&1 || fail "the build failed"; }
edit_source() { echo "$1" > crates/iptv/lib.rs; g add -A; g commit -qm "$1"; }

build
grep -q 'mode: row' "$work/log" || fail "a first run must build in a row"
[ "$(cat prebuilt/iptv)" = iptv ] && [ "$(find prebuilt -type f | wc -l)" -eq 5 ] || fail "five binaries expected"

edit_source two; build
grep -q 'mode: fan' "$work/log" || fail "a source change with room must fan out"

edit_source three; FAKE_FREE_MB=1000 build
grep -q 'mode: row' "$work/log" || fail "a full disk must not take four copies"

dd if=/dev/zero of=.ci-cache/target/old bs=1048576 count=3 2>/dev/null
edit_source four; CI_CACHE_MAX_MB=2 build
[ ! -e .ci-cache/target/old ] || fail "an oversized cache must be dropped"
grep -q 'nothing aged' "$work/log" || fail "a dropped cache must drop its record"

# One service alone, as each leg of ci.yml's matrix runs it: its own cache and
# its own output directory.
only() { CI_BUILD_SERVICE="$1" CI_CARGO_CACHE_DIR="$work/cache-$2" scripts/ci-build-binaries.sh "$work/out-$2" > "$work/log" 2>&1; }

only iptv a || fail "the iptv-only build failed"
grep -q 'mode: row' "$work/log" || fail "a first run of one service must build in a row"
[ "$(cat "$work/out-a/iptv")" = iptv ] && [ "$(find "$work/out-a" -type f | wc -l)" -eq 1 ] || fail "one binary expected"
[ "$(find "$work/cache-a/target/release" -type f | wc -l)" -eq 1 ] || fail "one service must run one cargo command"
grep -q 'cargo build (iptv)' "$work/log" || fail "the build log of the one service must be printed"
grep -q 'crates compiled this run: 1$' "$work/log" || fail "only the one service's log counts as compiled"

edit_source five; only iptv a || fail "the second iptv-only build failed"
grep -q 'mode: row' "$work/log" || fail "one service has nothing to fan out"
grep -q 'unchanged since the cached build' "$work/log" || fail "a service must accept its own record"

edit_source six; CI_BUILD_MODE=fan only iptv a || fail "the third iptv-only build failed"
grep -q 'mode: row' "$work/log" || fail "one service must not fan out when told to"

only transcoder a || fail "the transcoder-only build failed"
grep -q 'from other build commands' "$work/log" || fail "a record written by one service must not be accepted by another"
[ "$(cat "$work/out-a/transcoder")" = transcoder ] || fail "the transcoder binary expected"

CI_CARGO_CACHE_DIR="$work/cache-a" build
grep -q 'from other build commands' "$work/log" || fail "a record written by one service must not be accepted by a build of all five"
only backend a || fail "the backend-only build failed"
grep -q 'from other build commands' "$work/log" || fail "a record written by a build of all five must not be accepted by one service"
[ "$(cat "$work/out-a/eex-gateway")" = eex-gateway ] || fail "the backend service stages eex-gateway"

if only nope b; then fail "an unknown service must be refused"; fi
grep -q 'CI_BUILD_SERVICE=nope is not one of: backend media-core iptv transcoder recommender' "$work/log" \
  || fail "the refusal must name the services"
[ ! -e "$work/cache-b" ] && [ ! -e "$work/out-b" ] || fail "an unknown service must be refused before anything is written"

echo "ci-build-binaries: all checks passed"
