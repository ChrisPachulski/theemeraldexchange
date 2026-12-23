#!/bin/bash
# Make the demo's broadcasts once (test patterns; about 400 MB). An interrupted
# run is started over, not half used.
set -euo pipefail
OUT=${1:?usage: broadcasts.sh <dir>}
[ -f "$OUT/done" ] && exit 0
echo "[try-antenna] making the broadcasts (a few minutes, once)"
SCRIPTS=$(cd "$(dirname "$0")/.." && pwd)
SUBCHANNELS=1 "${MAKE_BROADCASTS:-$SCRIPTS/../crates/softtuner/scripts/make-broadcasts.sh}" "$OUT" >"$OUT.log" 2>&1 || {
  tail -20 "$OUT.log" >&2
  echo "[try-antenna] making the broadcasts failed; the whole log is $OUT.log" >&2
  exit 1
}
touch "$OUT/done"
