#!/usr/bin/env bash
# Tests how scripts/ci-build-binaries.sh plans a run, with a stand-in for
# docker that writes fake binaries: it fans out only when the copies fit on the
# disk, starts over when the cache has grown too large, uses the builder image's
# own Rust, and stages five files.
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
for b in eex-gateway media-core iptv transcoder eex-recommender; do echo "$b" > "$c/target/release/$b"; done
for s in backend media-core iptv transcoder recommender; do
  echo "   Compiling $s" > "$c/logs/$s.log"; echo 0 > "$c/logs/$s.rc"
done
STUB
cat > "$work/bin/df" <<'STUB'
#!/usr/bin/env bash
printf 'Filesystem 1M-blocks Used Available Capacity Mounted\nx 1 1 %s 1%% /\n' "${FAKE_FREE_MB:-90000}"
STUB
chmod +x "$work/bin/docker" "$work/bin/df"
export PATH="$work/bin:$PATH"
unset GITHUB_OUTPUT CI_BUILD_MODE CI_CARGO_CACHE_DIR CI_CACHE_MAX_MB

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

echo "ci-build-binaries: all checks passed"
