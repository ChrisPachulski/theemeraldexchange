#!/bin/bash
# Fuzz the parsers of outside bytes (crates/fuzz-harness) for as long as asked.
#
#   scripts/fuzz.sh                      every target, 60 s each
#   scripts/fuzz.sh xmltv 604800         one target for a week
#   scripts/fuzz.sh xmltv,rss 600        two, ten minutes each
#   scripts/fuzz.sh --stable all 60      without nightly or cargo-fuzz
#   scripts/fuzz.sh --list               the target names
#
# With a nightly toolchain and cargo-fuzz it runs libFuzzer (coverage-guided);
# otherwise, or with --stable, the harness's own engine. Either way an input
# fails by panicking, by running past its time limit or by holding more memory
# than its size justifies. Each failing input is kept in
# fuzz/artifacts/<target>/; once fixed, copy it to fuzz/regressions/<target>/,
# which cargo test replays on every commit.
#
# One JSON line per target is appended to fuzz/work/results.jsonl.
# FUZZ_JOBS runs that many targets at once (default 1). EEX_FUZZ_QUIET=1 prints
# only the names of failing targets: the scheduled run's logs may be public.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 2

stable=0
if [ "${1:-}" = "--stable" ]; then
  stable=1
  shift
fi
which=${1:-all}
seconds=${2:-60}
jobs=${FUZZ_JOBS:-1}
quiet=${EEX_FUZZ_QUIET:-0}
target_dir=${CARGO_TARGET_DIR:-$PWD/target}
work=$PWD/fuzz/work
mkdir -p "$work"

if [ "$stable" = 0 ] && ! { command -v cargo-fuzz && rustup run nightly rustc --version; } >/dev/null 2>&1; then
  echo "no nightly toolchain with cargo-fuzz; using the stable engine" >&2
  stable=1
fi

names() {
  sed -nE 's/^.*\bt\($//; s/^.*\bt\("([a-z0-9_]+)",.*$/\1/p; s/^ {8,}"([a-z0-9_]+)",$/\1/p' \
    crates/fuzz-harness/src/targets.rs
}
if [ "$which" = "--list" ]; then
  names
  exit 0
fi
if [ "$which" = all ]; then
  list=$(names)
else
  list=${which//,/ }
fi

if [ "$stable" = 1 ]; then
  cargo build -p emerald-fuzz --bin fuzz-stable --profile fuzz || exit 2
  bin=$target_dir/fuzz/fuzz-stable
else
  # No sanitizer: the code under test is safe Rust, and AddressSanitizer would
  # replace the allocator that measures each input's memory.
  RUSTUP_TOOLCHAIN=nightly cargo fuzz build --release --sanitizer none \
    --target-dir "$target_dir/libfuzzer" any || exit 2
  bin=$(find "$target_dir/libfuzzer" -type f -name any -path '*/release/any' | head -1)
fi

run_one() {
  local t=$1 log=$work/$1.log rc started execs
  started=$(date +%s)
  if [ "$stable" = 1 ]; then
    "$bin" "$t" "$seconds" >"$log" 2>&1
    rc=$?
    grep '^{' "$log" >>"$work/results.jsonl"
  else
    mkdir -p "$work/$t" "fuzz/artifacts/$t"
    local dict=() dirs=("$work/$t")
    [ -f "fuzz/dict/$t.dict" ] && dict=("-dict=fuzz/dict/$t.dict")
    [ -d "fuzz/corpus/$t" ] && dirs+=("fuzz/corpus/$t")
    [ -d "fuzz/regressions/$t" ] && dirs+=("fuzz/regressions/$t")
    EEX_FUZZ_TARGET=$t EEX_FUZZ_DIR=$PWD/fuzz "$bin" "${dirs[@]}" "${dict[@]}" \
      -artifact_prefix="fuzz/artifacts/$t/" -max_total_time="$seconds" -max_len=65536 \
      -timeout=30 -rss_limit_mb=4096 -print_final_stats=1 >"$log" 2>&1
    rc=$?
    execs=$(sed -nE 's/^stat::number_of_executed_units: *//p' "$log" | tail -1)
    # A crash ends the process before its statistics; the last progress line has the count.
    [ -n "$execs" ] || execs=$(grep -oE '^#[0-9]+' "$log" | tail -1 | tr -d '#')
    printf '{"target":"%s","engine":"libfuzzer","executions":%s,"seconds":%s,"failures":%s}\n' \
      "$t" "${execs:-0}" "$(($(date +%s) - started))" "$((rc != 0))" >>"$work/results.jsonl"
  fi
  if [ "$rc" != 0 ]; then
    echo "$t" >>"$work/failed"
    echo "FAILED $t"
    [ "$quiet" = 1 ] || grep -aE '^(FAIL|FUZZ FATAL)|input( saved)?|Test unit written|ERROR' "$log" | tail -8
  elif [ "$quiet" != 1 ]; then
    grep "\"target\":\"$t\"" "$work/results.jsonl" | tail -1
  fi
}

rm -f "$work/failed"
for t in $list; do
  while [ "$(jobs -rp | wc -l)" -ge "$jobs" ]; do
    wait -n
  done
  run_one "$t" &
done
wait
[ ! -s "$work/failed" ]
