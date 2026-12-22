#!/bin/sh
# Playback rig entry point: build the server binaries if they are missing,
# then run the matrix. All arguments go to run.mjs (--only, --json, --list …).
#
#   rig/run.sh                       # everything
#   rig/run.sh --only 'v-hevc-*'     # a subset
#   RIG_SKIP_BUILD=1 rig/run.sh      # never invoke cargo
#
# Honours CARGO_TARGET_DIR. RIG_BUILD_JOBS caps cargo's parallelism (default 3).
set -eu
RIG_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO=$(dirname "$RIG_DIR")
TARGET=${CARGO_TARGET_DIR:-$REPO/target}

have_bins() {
  for d in "${RIG_BIN_DIR:-/nonexistent}" "$TARGET/debug" "$TARGET/release"; do
    if [ -x "$d/transcoder" ] && { [ -x "$d/media-core" ] || [ -x "$d/media_core" ]; } && { [ ! -d "$REPO/crates/gateway" ] || [ -x "$d/eex-gateway" ] || [ -x "$d/gateway" ]; }; then
      return 0
    fi
  done
  return 1
}

case " $* " in
  *" --list "*|*" --gen-only "*|*" --help "*|*" -h "*) ;;
  *)
    if [ "${RIG_SKIP_BUILD:-0}" != "1" ] && { [ "${RIG_REBUILD:-0}" = "1" ] || ! have_bins; }; then
      PKGS="-p transcoder -p media-core"
      # The Rust gateway did not exist before late 2026; older commits get the rig's shim.
      if [ -d "$REPO/crates/gateway" ]; then PKGS="$PKGS -p gateway"; fi
      echo "[rig] cargo build -j ${RIG_BUILD_JOBS:-3} $PKGS --bins  (target dir: $TARGET)" >&2
      # shellcheck disable=SC2086
      (cd "$REPO" && cargo build -j "${RIG_BUILD_JOBS:-3}" $PKGS --bins) >&2
    fi
    ;;
esac

# Playwright is resolved from the checkout, NODE_PATH, or /opt/node-tools.
if [ -d /opt/node-tools/node_modules ]; then
  NODE_PATH="${NODE_PATH:+$NODE_PATH:}/opt/node-tools/node_modules"
  export NODE_PATH
fi
exec node "$RIG_DIR/run.mjs" "$@"
