#!/bin/sh
# Playback rig entry point: build the server binaries if they are missing,
# then run the matrix. All arguments go to run.mjs (--only, --json, --list …).
#
#   rig/run.sh                       # everything
#   rig/run.sh --only 'v-hevc-*'     # a subset
#   RIG_SKIP_BUILD=1 rig/run.sh      # never invoke cargo (binaries must exist)
#   RIG_BIN_DIR=/path rig/run.sh     # use prebuilt binaries from there
#
# Honours CARGO_TARGET_DIR. RIG_BUILD_JOBS caps cargo's parallelism (default 3).
set -eu
RIG_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO=$(dirname "$RIG_DIR")
TARGET=${CARGO_TARGET_DIR:-$REPO/target}

case " $* " in
  *" --list "*|*" --gen-only "*|*" --help "*|*" -h "*) ;;
  *)
    # Always let cargo decide. It is a no-op (about a second) when the binaries
    # are current, and it is the only reliable guard against a target dir that
    # still holds ANOTHER checkout's binaries under the same names.
    if [ "${RIG_SKIP_BUILD:-0}" != "1" ] && [ -z "${RIG_BIN_DIR:-}" ]; then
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
