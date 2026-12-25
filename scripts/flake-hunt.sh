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

# Each lane runs in its own network namespace (own loopback, so fixed ports
# do not collide), which needs root: directly in a container, through sudo on
# a CI runner. The tests themselves must NOT run as root (some provoke
# EACCES), so the lane drops to an ordinary user before each test binary:
# nobody when started as root, the calling user when started through sudo.
isolate=()
drop=""
# How the lane gets root, and so how setpriv must be asked to switch users.
as_root=()
if [[ "$(id -u)" = 0 ]]; then
  if unshare -n true 2>/dev/null; then isolate=(unshare -n); fi
  if command -v setpriv >/dev/null; then
    drop="setpriv --reuid=65534 --regid=65534 --clear-groups"
    chmod 0777 "$out"
  fi
elif sudo -n unshare -n true 2>/dev/null && command -v setpriv >/dev/null; then
  isolate=(sudo -n unshare -n)
  as_root=(sudo -n)
  drop="setpriv --reuid=$(id -u) --regid=$(id -g) --init-groups"
fi
# The unprivileged user must reach the results dir and the test binaries;
# under a private parent directory it cannot, and every test would fail on
# its temp files. Then keep the current user and say so. The question is
# asked with the lane's rights: setpriv cannot switch users without root, so
# asked as the calling user it always answered no and emptied the drop while
# the lane still ran under sudo.
# shellcheck disable=SC2086 # setpriv and its flags: split on purpose
if [[ -n "$drop" ]] && ! "${as_root[@]}" $drop sh -c "test -w '$out' && test -x '$(cut -f1 "$out/binaries.tsv" | head -1)'" 2>/dev/null; then
  drop=""
  if [[ "${#as_root[@]}" -gt 0 ]]; then
    # A sudo lane without the drop would run the tests as root: do without
    # the network namespace instead.
    isolate=()
    echo "[flake-hunt] WARN: $(id -un) cannot reach $out or the test binaries from inside a lane; no network isolation, tests run as $(id -un)."
  else
    echo "[flake-hunt] WARN: the unprivileged user cannot reach $out or the test binaries; running tests as $(id -un)."
  fi
fi
if [[ "${#isolate[@]}" = 0 && "$workers" -gt 1 ]]; then
  echo "[flake-hunt] no network isolation available: using one lane (fixed test ports would collide)."
  workers=1
fi

hog_pids=()
cleanup() { for p in "${hog_pids[@]:-}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
for _ in $(seq 1 "$hogs"); do ( while :; do :; done ) & hog_pids+=("$!"); done

echo "[flake-hunt] $rounds suite runs x $n_bins test binaries, $workers lanes, $hogs CPU hogs, isolation: ${isolate[*]:-none}, tests run as: ${drop:-$(id -un)}"

# One suite run: every test binary once, in its crate directory as cargo does.
# shellcheck disable=SC2016 # expanded by the inner shell
lane='
round="$1"; out="$2"; shift 2
# A new network namespace starts with loopback down; bring it up (ip if
# present, else the same ioctl from python).
ip link set lo up 2>/dev/null || python3 -c "
import fcntl, socket, struct
fcntl.ioctl(socket.socket(), 0x8914, struct.pack(\"16sH\", b\"lo\", 0x41))" 2>/dev/null || true
export TMPDIR="$out/tmp/$round"; mkdir -p "$TMPDIR"; chmod 0777 "$out/tmp" "$TMPDIR"
while IFS="$(printf "\t")" read -r exe dir; do
  name="$(basename "$exe")"
  log="$out/logs/$round.$name.log"
  if ( cd "$dir" && EEX_PERF_ASSERT="${EEX_PERF_ASSERT:-15}" HOME="$TMPDIR" $FLAKE_DROP "$exe" $FLAKE_TEST_ARGS ) > "$log" 2>&1; then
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
# The lane's settings go in by name. A lane under sudo does not inherit them:
# the runner's sudo (sudo-rs on Ubuntu 26.04) ignores -E, which left the lane
# with no FLAKE_DROP and no FLAKE_TEST_ARGS, so every test ran as root and
# unfiltered (2026-12-25: store_goldens, which needs EACCES, failed 100 of 100
# suite runs).
lane_env=(env "FLAKE_DROP=$drop" "FLAKE_TEST_ARGS=${FLAKE_TEST_ARGS:-}" "EEX_PERF_ASSERT=${EEX_PERF_ASSERT:-15}")
seq 1 "$rounds" | xargs -P "$workers" -I{} "${isolate[@]}" "${lane_env[@]}" sh -c "$lane" lane {} "$out"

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
