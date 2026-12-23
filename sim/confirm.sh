#!/bin/sh
# sim/confirm.sh N [times] [extra sim args, e.g. --gen 2]: replay seed N several times and report how often each
# violation reproduces. Used before a violation is written up in FINDINGS.md.
here=$(cd "$(dirname "$0")" && pwd)
seed=$1; times=${2:-3}; hit=0; i=0
[ $# -ge 2 ] && shift 2 || shift
while [ "$i" -lt "$times" ]; do
  i=$((i + 1))
  out=$(node "$here/sim.js" --seed "$seed" --no-save --keep "$@" | head -3 | cut -c1-700)
  echo "run $i: $out"
  case "$out" in *VIOLATION*) hit=$((hit + 1)) ;; esac
done
echo "seed $seed: violation reproduced $hit/$times"
