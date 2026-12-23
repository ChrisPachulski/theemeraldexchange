#!/usr/bin/env bash
# ci-build-binaries.sh — compile the five service binaries for CI, side by side.
#
# Each service Dockerfile compiles its own binary from an empty target/ on a
# hosted runner, one image after another: five cold release builds in a row
# (15 of the image job's 16 minutes, median over 94 runs to 2026-12-22). The
# release profile (thin LTO, one codegen unit) compiles each of our crates on
# a single core, so most of the runner sat idle through all of it.
#
# This runs the SAME five cargo commands, in the SAME pinned compiler image,
# at the same time: one container per service, each with its own target
# directory that the workflow caches between commits. With
# scripts/ci-cargo-mtimes.sh a commit recompiles only the services it
# touched, and a commit that touches no Rust compiles nothing. The binaries
# land in prebuilt/, where the Dockerfiles pick them up with
# --build-arg BIN_SOURCE=prebuilt.
#
# The commands stay separate (not one `cargo build -p a -p b ...`) on purpose:
# one invocation would unify dependency features across the five packages and
# change what ships. Separate invocations give byte-identical binaries to the
# per-image builds (measured 2026-12-22: all five sha256 equal).
#
# Never run this on the NAS: it is an uncapped compile on every core
# (CLAUDE.md, NAS Build Safety). The NAS fallback stays scripts/nas-safe-build.sh.
#
# Usage: scripts/ci-build-binaries.sh [out-dir]          (default: prebuilt)
# Out:   $GITHUB_OUTPUT compiled=<number of crates compiled> when set
# Env:   CI_CARGO_CACHE_DIR   host dir for the per-service target dirs and the
#                             crate registry        (default: .ci-cache)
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

# One compiler for all five, read from the Dockerfiles so a Dependabot bump of
# the builder image moves this script with it. Refuse to run when they
# disagree, or when a Dockerfile's cargo command drifted from the list above:
# this build would no longer be what that image builds on its own.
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

# The source is mounted read-only, so the target/ mountpoint must already exist.
mkdir -p "$out" "$cache/registry" "$cache/git" "$cache/logs" "$root/target"

# A restored target/ is only reusable for our own crates when unchanged
# sources look unchanged to cargo (see scripts/ci-cargo-mtimes.sh). One record
# covers all five: every run builds all five. Scope: this script (the cargo
# commands) and the compiler image.
scope="$( { cat "${BASH_SOURCE[0]}"; echo "$image"; } | sha256sum | cut -c1-16)"
"$root/scripts/ci-cargo-mtimes.sh" restore "$cache/src-state" "$scope"

# Fetch every crate once, before the five builds start, so they do not queue
# on the registry lock (and a download failure is one clear error).
# shellcheck disable=SC2086 # CI_DOCKER_RUN_ARGS is a deliberate word-split list
docker run --rm ${CI_DOCKER_RUN_ARGS:-} \
  -v "$root":/build:ro -v "$cache/registry":/usr/local/cargo/registry -v "$cache/git":/usr/local/cargo/git \
  -w /build "$image" cargo fetch --locked

# One container per service. /build and /build/target match the Dockerfiles'
# WORKDIR and target dir, so any path baked into a binary is the same as in a
# per-image build. The containers run as root; each hands its target dir back
# to the calling user so the runner can read and cache it.
pids=()
for spec in "${SERVICES[@]}"; do
  IFS='|' read -r name args _ _ <<<"$spec"
  mkdir -p "$cache/target-$name"
  # shellcheck disable=SC2086
  docker run --rm ${CI_DOCKER_RUN_ARGS:-} \
    -v "$root":/build:ro \
    -v "$cache/target-$name":/build/target \
    -v "$cache/registry":/usr/local/cargo/registry \
    -v "$cache/git":/usr/local/cargo/git \
    -w /build "$image" \
    sh -c "cargo build --release --locked --offline $args; rc=\$?; chown -R $(id -u):$(id -g) /build/target; exit \$rc" \
    > "$cache/logs/$name.log" 2>&1 &
  pids+=("$!")
done

failed=""
i=0
for spec in "${SERVICES[@]}"; do
  IFS='|' read -r name _ _ _ <<<"$spec"
  if ! wait "${pids[$i]}"; then failed+=" $name"; fi
  i=$((i + 1))
  echo "::group::cargo build ($name)"
  cat "$cache/logs/$name.log"
  echo "::endgroup::"
done
# The fetch container wrote the registry as root.
# shellcheck disable=SC2086
docker run --rm ${CI_DOCKER_RUN_ARGS:-} -v "$cache/registry":/r -v "$cache/git":/g "$image" \
  chown -R "$(id -u):$(id -g)" /r /g
[[ -z "$failed" ]] || { echo "ERROR: compile failed for:$failed" >&2; exit 1; }

"$root/scripts/ci-cargo-mtimes.sh" save "$cache/src-state" "$scope"

# Tell the workflow whether anything was compiled: an all-fresh run has
# nothing new worth saving to the cache.
compiled="$(cat "$cache"/logs/*.log | grep -c '^ *Compiling ' || true)"
echo "[ci-build-binaries] crates compiled this run: $compiled"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then echo "compiled=$compiled" >> "$GITHUB_OUTPUT"; fi

for spec in "${SERVICES[@]}"; do
  IFS='|' read -r name _ bin _ <<<"$spec"
  install -m 0755 "$cache/target-$name/release/$bin" "$out/$bin"
done
( cd "$out" && sha256sum eex-gateway media-core iptv transcoder eex-recommender )
