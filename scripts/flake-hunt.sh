#!/usr/bin/env bash
# flake-hunt.sh — run the whole Rust test suite many times under CPU load and
# tally every test that ever fails.
#
# A test that fails once in a few hundred runs fails CI a few times a year and
# teaches everyone to press re-run. This builds the test binaries once, then
# runs all of them ROUNDS times in WORKERS parallel lanes while HOGS busy
# loops fight them for the CPU (the 2026-12-22 supervisor race, PR #375, showed
# 25 failures in 50 runs this way and none on an idle machine). Each lane gets
# its own network namespace when the kernel allows it, so tests that bind a
# fixed port do not collide with their own copies.
#
# Never run this on the NAS (CLAUDE.md, NAS Build Safety): it pins every core.
#
# Usage: scripts/flake-hunt.sh [rounds]            (default 100 suite runs)
# Env:   FLAKE_WORKERS  parallel lanes             (default: cores / 2, min 1)
#        FLAKE_HOGS     busy loops                 (default: cores * 1.5)
#        FLAKE_OUT      results directory          (default: target/flake-hunt)
#        FLAKE_FILTER   only test binaries whose name matches this regex
#        FLAKE_TEST_ARGS  extra args for each test binary (e.g. a test filter)
# Exit:  0 no test failed in any run, 1 otherwise. FLAKE_OUT/failures.tsv has
#        "<count>\t<binary>\t<test>"; FLAKE_OUT/logs/ keeps each failing run.
set -euo pipefail

rounds="${1:-100}"
cores="$(nproc)"
workers="${FLAKE_WORKERS:-$(( cores / 2 > 0 ? cores / 2 : 1 ))}"
hogs="${FLAKE_HOGS:-$(( cores * 3 / 2 ))}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="${FLAKE_OUT:-$root/target/flake-hunt}"
cd "$root"
mkdir -p "$out/logs"
: > "$out/raw.tsv"

echo "[flake-hunt] building test binaries..."
# "<executable>\t<crate dir>" per test binary, from cargo's own build report.
cargo test --workspace --all-targets --no-run --message-format=json 2>/dev/null \
  | python3 -c '
import json, sys
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m.get("profile", {}).get("test"):
        print(m["executable"] + "\t" + m["manifest_path"].rsplit("/", 1)[0])
' | sort -u > "$out/binaries.tsv"
if [[ -n "${FLAKE_FILTER:-}" ]]; then
  grep -E "$FLAKE_FILTER" "$out/binaries.tsv" > "$out/binaries.tsv.f" || true
  mv "$out/binaries.tsv.f" "$out/binaries.tsv"
fi
n_bins="$(wc -l < "$out/binaries.tsv")"
[[ "$n_bins" -gt 0 ]] || { echo "[flake-hunt] ERROR: no test binaries" >&2; exit 2; }

isolate=()
if unshare -n true 2>/dev/null; then isolate=(unshare -n); fi

hog_pids=()
cleanup() { for p in "${hog_pids[@]:-}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
for _ in $(seq 1 "$hogs"); do ( while :; do :; done ) & hog_pids+=("$!"); done

echo "[flake-hunt] $rounds suite runs x $n_bins test binaries, $workers lanes, $hogs CPU hogs, isolation: ${isolate[*]:-none}"

# One suite run: every test binary once, in its crate directory as cargo does.
# shellcheck disable=SC2016 # expanded by the inner shell
lane='
round="$1"; out="$2"; shift 2
# A new network namespace starts with loopback down; bring it up (ip if
# present, else the same ioctl from python).
ip link set lo up 2>/dev/null || python3 -c "
import fcntl, socket, struct
fcntl.ioctl(socket.socket(), 0x8914, struct.pack(\"16sH\", b\"lo\", 0x41))" 2>/dev/null || true
export TMPDIR="$out/tmp/$round"; mkdir -p "$TMPDIR"
while IFS="$(printf "\t")" read -r exe dir; do
  name="$(basename "$exe")"
  log="$out/logs/$round.$name.log"
  if ( cd "$dir" && EEX_PERF_ASSERT="${EEX_PERF_ASSERT:-15}" "$exe" $FLAKE_TEST_ARGS ) > "$log" 2>&1; then
    rm -f "$log"
  else
    # libtest names each failed test; a crash or hang without names is
    # recorded against the binary itself.
    names="$(sed -n "s/^test \(.*\) \.\.\. FAILED$/\1/p" "$log" | sort -u)"
    [ -n "$names" ] || names="(binary exited non-zero without a failed test line)"
    printf "%s\n" "$names" | while read -r t; do printf "%s\t%s\t%s\n" "$round" "$name" "$t"; done >> "$out/raw.tsv"
  fi
done < "$out/binaries.tsv"
rm -rf "$TMPDIR"
echo "$round" >> "$out/done.txt"
'
: > "$out/done.txt"
export FLAKE_TEST_ARGS="${FLAKE_TEST_ARGS:-}"
seq 1 "$rounds" | xargs -P "$workers" -I{} "${isolate[@]}" sh -c "$lane" lane {} "$out"

cleanup
# Binary names carry a build hash; strip it so tallies group across rebuilds.
awk -F'\t' '{ sub(/-[0-9a-f]{16}$/, "", $2); c[$2 "\t" $3]++ } END { for (k in c) print c[k] "\t" k }' "$out/raw.tsv" \
  | sort -rn > "$out/failures.tsv"
runs="$(wc -l < "$out/done.txt")"
bad="$(cut -f1 "$out/raw.tsv" | sort -u | wc -l)"
echo "[flake-hunt] $runs suite runs, $bad with at least one failure."
if [[ -s "$out/failures.tsv" ]]; then
  echo "[flake-hunt] failures (count, binary, test):"
  cat "$out/failures.tsv"
  exit 1
fi
echo "[flake-hunt] no test failed."
