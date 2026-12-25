#!/usr/bin/env bash
# ci-build-binaries.sh — compile the five service binaries for CI from one
# cache, fanning out when only our own crates changed; or one of them alone.
#
# Each service Dockerfile compiles its own binary from an empty target/ on a
# hosted runner, one image after another: five cold release builds in a row
# (15 of the image job's 16 minutes, median over 94 runs to 2026-12-22).
#
# This runs the SAME five cargo commands in the SAME pinned compiler image
# against ONE target directory the workflow caches between commits, and with
# scripts/ci-cargo-mtimes.sh a commit recompiles only what it touched. Two
# ways to run the five commands, chosen per run:
#
#   in a row    One after another in the shared directory, so a dependency
#               two services share compiles once. Used when dependencies have
#               to be built: no cache, a changed Cargo.lock, a new compiler.
#               (Cold: 680 s here; five at once took 1,157 s and 9 GB.)
#   fanned out  When only our own crates changed. The release profile (thin
#               LTO, one codegen unit) compiles each crate on one core, and a
#               change to media-core rebuilds it once per service with that
#               service's features. So each service builds in its own copy of
#               the shared directory at the same time, under one shared limit
#               on compiler processes, and the results are merged back.
#               (media-core change: 290 s fanned out, 538 s in a row.)
#
# The commands stay separate (not one `cargo build -p a -p b ...`) on purpose:
# one invocation would unify dependency features across the five packages and
# change what ships. Separate invocations give byte-identical binaries to the
# per-image builds (measured 2026-12-22/23: all five sha256 equal, cold, in a
# row, fanned out, and after replaying real commits).
#
# One service alone (CI_BUILD_SERVICE=<name>) is what ci.yml runs, once per
# service, each on its own runner with its own cache. All five on one 4-core
# runner still took 517 to 701 s after a change to a crate they all share
# (media-core, emerald-contracts; main, 2026-12): every binary relinks, and
# five links had four cores between them. Alone, a service gets the whole
# runner. That run is the "in a row" build with a single entry: the same
# compiler image, the same cargo command, the same record of sources; it stages
# one binary. Nothing is merged between the five runners, so their caches
# never have to agree. The record's scope carries the service name: a record
# that a build of one service wrote says nothing about another's output.
#
# Never run this on the NAS: it is an uncapped compile on every core
# (CLAUDE.md, NAS Build Safety). The NAS fallback stays scripts/nas-safe-build.sh.
#
# Usage: scripts/ci-build-binaries.sh [out-dir]          (default: prebuilt)
# Out:   $GITHUB_OUTPUT compiled=<number of crates compiled> when set
# Env:   CI_CARGO_CACHE_DIR   host dir for target/ and the crate registry
#                             (default: .ci-cache)
#        CI_BUILD_SERVICE     build and stage only this service: a name from
#                             SERVICES below (default: all five)
#        CI_BUILD_MODE        row | fan: override the choice (tests); one
#                             service alone always builds in a row
#        CI_CACHE_MAX_MB      drop a cached target/ larger than this (10000)
#        CI_DOCKER_RUN_ARGS   extra `docker run` args (proxy/CA on odd networks)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="${1:-$root/prebuilt}"
cache="${CI_CARGO_CACHE_DIR:-$root/.ci-cache}"

# "<name>|<cargo args>|<binary>|<Dockerfile>" — the cargo args are each Dockerfile's.
SERVICES=(
  "backend|-p gateway --bin eex-gateway|eex-gateway|Dockerfile"
  "media-core|-p media-core|media-core|crates/media-core/Dockerfile"
  "iptv|-p iptv|iptv|crates/iptv/Dockerfile"
  "transcoder|-p transcoder|transcoder|crates/transcoder/Dockerfile"
  "recommender|-p recommender --bin eex-recommender|eex-recommender|crates/recommender/Dockerfile"
)

# What this run builds: every row, or the one CI_BUILD_SERVICE names.
only="${CI_BUILD_SERVICE:-}"
BUILD=("${SERVICES[@]}")
if [[ -n "$only" ]]; then
  BUILD=()
  names=""
  for spec in "${SERVICES[@]}"; do
    names+=" ${spec%%|*}"
    if [[ "${spec%%|*}" = "$only" ]]; then BUILD=("$spec"); fi
  done
  if (( ${#BUILD[@]} != 1 )); then
    echo "ERROR: CI_BUILD_SERVICE=$only is not one of:$names" >&2
    exit 1
  fi
fi

# One compiler for all five, read from the Dockerfiles so a Dependabot bump of
# the builder image moves this script with it. Refuse to run when they
# disagree, or when a Dockerfile's cargo command drifted from the list above:
# this build would no longer be what that image builds on its own. All five
# are checked even when one is built: the five runners must not each pass with
# a different compiler.
image=""
for spec in "${SERVICES[@]}"; do
  IFS='|' read -r _ args _ file <<<"$spec"
  from="$(sed -n 's/^FROM \(rust:[^ ]*\) AS builder$/\1/p' "$root/$file")"
  [[ -n "$from" ]] || { echo "ERROR: no 'FROM rust:... AS builder' in $file" >&2; exit 1; }
  if [[ -n "$image" && "$from" != "$image" ]]; then
    echo "ERROR: $file builds on $from, the others on $image." >&2
    echo "       Bump every builder stage to the same rust image." >&2
    exit 1
  fi
  image="$from"
  grep -Eq "cargo build --release $args( |\\\\|\$)" "$root/$file" \
    || { echo "ERROR: $file no longer runs 'cargo build --release $args'" >&2; exit 1; }
done

mkdir -p "$out" "$cache/registry" "$cache/git" "$cache/logs"

# Cargo never deletes the output of an old dependency version, and this cache
# is carried from commit to commit. Start over before it can fill the runner's
# disk, which would leave every later commit without images.
target_mb="$(du -sm "$cache/target" 2>/dev/null | cut -f1)" || true
if (( ${target_mb:-0} > ${CI_CACHE_MAX_MB:-10000} )); then
  echo "[ci-build-binaries] cached target/ is $target_mb MB; starting over."
  rm -rf "$cache/target" "$cache/src-state"
  target_mb=0
fi

# A restored target/ is only reusable for our own crates when unchanged
# sources look unchanged to cargo (see scripts/ci-cargo-mtimes.sh). One record
# covers all five: every run builds all five. Scope: this script (the cargo
# commands) and the compiler image; and the service, when only one is built,
# since that run leaves the other four's output as it found it.
scope="$( { cat "${BASH_SOURCE[0]}"; echo "$image"; } | sha256sum | cut -c1-16)"
[[ -z "$only" ]] || scope+="-$only"
"$root/scripts/ci-cargo-mtimes.sh" restore "$cache/src-state" "$scope"

# Choose how to run. Fan out only when the cache is valid and nothing that
# decides the dependency tree changed. One service alone has nothing to fan
# out.
mode=row
changed="$cache/src-state.changed"
if [[ -z "$only" && -f "$changed" ]] && ! grep -Eq '^(Cargo\.lock|Cargo\.toml|crates/[^/]+/Cargo\.toml)$' "$changed" \
   && grep -Eq '^crates/' "$changed"; then
  mode=fan
fi
# Fanning out holds four more copies of target/. In a row is slower but fits.
free_mb="$(df -Pm "$cache" | awk 'NR == 2 { print $4 }')"
if [[ "$mode" = fan ]] && (( free_mb < 4 * ${target_mb:-0} + 4000 )); then
  echo "[ci-build-binaries] only $free_mb MB free for four copies of $target_mb MB."
  mode=row
fi
mode="${CI_BUILD_MODE:-$mode}"
[[ -z "$only" ]] || mode=row
echo "[ci-build-binaries] mode: $mode"

# The mounted repo carries rust-toolchain.toml, which is for the lint and test
# jobs; the Dockerfiles do not copy it. Obeying it here would ship a different
# compiler than the image's, and make every parallel build download it into one
# shared folder at once, where they break each other. RUST_VERSION is set by
# the official rust images.
# shellcheck disable=SC2016 # expanded in the container
own_rust='export RUSTUP_TOOLCHAIN="${RUST_VERSION:?the builder image sets no RUST_VERSION}"'

# Fetch every crate once, up front: the fanned-out builds run offline, and a
# download failure is one clear error.
# shellcheck disable=SC2086 # CI_DOCKER_RUN_ARGS is a deliberate word-split list
docker run --rm ${CI_DOCKER_RUN_ARGS:-} \
  -v "$root":/build:ro -v "$cache/registry":/usr/local/cargo/registry -v "$cache/git":/usr/local/cargo/git \
  -w /build "$image" sh -c "$own_rust; cargo fetch --locked"

run_in_image() {
  # /build is the Dockerfiles' WORKDIR, so every source path baked into a
  # binary matches a per-image build; the target dir's own path does not
  # reach the binary (measured: same sha256 from three different paths).
  # shellcheck disable=SC2086 # CI_DOCKER_RUN_ARGS is a deliberate word-split list
  docker run --rm ${CI_DOCKER_RUN_ARGS:-} \
    -v "$root":/build:ro \
    -v "$cache":/cache \
    -v "$cache/registry":/usr/local/cargo/registry \
    -v "$cache/git":/usr/local/cargo/git \
    -w /build "$image" sh -c "$own_rust; $1"
}
# The container runs as root; hand the cache back to the calling user.
own="chown -R $(id -u):$(id -g) /cache"
rm -f "$cache"/logs/*
mkdir -p "$cache/target"

if [[ "$mode" = row ]]; then
  inner="export CARGO_TARGET_DIR=/cache/target; rc=0"
  for spec in "${BUILD[@]}"; do
    IFS='|' read -r name args _ _ <<<"$spec"
    inner+="; [ \$rc != 0 ] || cargo build --release --locked $args > /cache/logs/$name.log 2>&1 || rc=\$?"
  done
  inner+="; $own; exit \$rc"
  run_in_image "$inner" || { tail -n 60 "$cache"/logs/*.log; echo "ERROR: compile failed" >&2; exit 1; }
else
  # One copy of the shared directory per service (the first builds in place).
  marker="$cache/fan-start"
  first=1
  inner="mkfifo /tmp/jobs && exec 9<>/tmp/jobs; n=\$(nproc); i=0; while [ \$i -lt \$n ]; do printf + >&9; i=\$((i+1)); done"
  # One job pool for all five (a make-style jobserver cargo and rustc both
  # honour): together they run about one compiler per core, not five times.
  inner+="; export CARGO_MAKEFLAGS=\"-j\$((n+1)) --jobserver-auth=fifo:/tmp/jobs\""
  copies=()
  for spec in "${SERVICES[@]}"; do
    IFS='|' read -r name args _ _ <<<"$spec"
    dir=target
    if [[ "$first" = 0 ]]; then
      dir="fan-$name"
      rm -rf "${cache:?}/$dir"
      cp -a "$cache/target" "$cache/$dir" &
      copies+=("$dir")
    fi
    first=0
    inner+=$'\n'"( CARGO_TARGET_DIR=/cache/$dir cargo build --release --locked --offline $args > /cache/logs/$name.log 2>&1; echo \$? > /cache/logs/$name.rc ) &"
  done
  wait
  # Everything a copy writes from here on is something it built.
  touch "$marker"
  inner+=$'\n'"wait; $own"
  run_in_image "$inner"
  failed=""
  for spec in "${SERVICES[@]}"; do
    IFS='|' read -r name _ _ _ <<<"$spec"
    [[ "$(cat "$cache/logs/$name.rc" 2>/dev/null)" = 0 ]] || failed+=" $name"
  done
  if [[ -n "$failed" ]]; then
    tail -n 60 "$cache"/logs/*.log
    rm -rf "$cache"/fan-*
    echo "ERROR: compile failed for:$failed" >&2
    exit 1
  fi
  # Merge what each copy built back into the shared directory. Two copies
  # that rebuilt the same unit produced the same bytes; keep the OLDER file
  # time, so a merged dependency never looks newer than a crate that another
  # copy built against it (cargo would rebuild that crate next run).
  python3 - "$cache" "$marker" "${copies[@]}" <<'PY'
import os, shutil, sys
cache, marker, copies = sys.argv[1], sys.argv[2], sys.argv[3:]
since = os.stat(marker).st_mtime_ns
shared = os.path.join(cache, "target")
merged = 0
for c in copies:
    top = os.path.join(cache, c)
    for d, _, files in os.walk(top):
        for f in files:
            src = os.path.join(d, f)
            st = os.lstat(src)
            if st.st_mtime_ns < since:
                continue
            dst = os.path.join(shared, os.path.relpath(src, top))
            try:
                have = os.lstat(dst)
                if have.st_mtime_ns >= since and have.st_mtime_ns <= st.st_mtime_ns:
                    continue          # already built this run, and earlier
            except FileNotFoundError:
                os.makedirs(os.path.dirname(dst), exist_ok=True)
            tmp = dst + ".merge"
            shutil.copy2(src, tmp, follow_symlinks=False)
            os.replace(tmp, dst)
            merged += 1
    shutil.rmtree(top)
print("[ci-build-binaries] merged %d files from %d copies" % (merged, len(copies)))
PY
  rm -f "$marker"
fi

for spec in "${BUILD[@]}"; do
  IFS='|' read -r name _ _ _ <<<"$spec"
  echo "::group::cargo build ($name)"
  cat "$cache/logs/$name.log"
  echo "::endgroup::"
done

"$root/scripts/ci-cargo-mtimes.sh" save "$cache/src-state" "$scope"

# Tell the workflow whether anything was compiled: an all-fresh run has
# nothing new worth saving to the cache.
compiled="$(cat "$cache"/logs/*.log | grep -c '^ *Compiling ' || true)"
echo "[ci-build-binaries] crates compiled this run: $compiled"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then echo "compiled=$compiled" >> "$GITHUB_OUTPUT"; fi

staged=()
for spec in "${BUILD[@]}"; do
  IFS='|' read -r name _ bin _ <<<"$spec"
  install -m 0755 "$cache/target/release/$bin" "$out/$bin"
  staged+=("$bin")
done
( cd "$out" && sha256sum "${staged[@]}" )
