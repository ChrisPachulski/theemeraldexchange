#!/usr/bin/env bash
# Replay past deploy incidents against today's release gate.
#
# For each recorded incident this checks out the commit just BEFORE its fix
# (the tree that caused the incident) and the fix itself, into throwaway git
# worktrees, and runs the gate stage that covers that class of mistake
# (scripts/release/preflight.sh's building blocks, from THIS checkout).
#
# Expected: every parent REFUSED, every fix ACCEPTED, and the current tree
# accepted by the whole gate. Exit 0 only if all of that holds.
#
# The checks are classes ("a healthcheck's probe must exist in its image"),
# not searches for these five bugs — see scripts/release/gate_checks.py and
# deploy_sim.py. Where the faithful check is "boot it and see", the replay
# also boots a local stand-in image (tests/release-replay/standins.sh) under
# the incident's compose settings; real images are used by the release smoke.
#
# Usage: tests/release-replay/run.sh [--matrix] [--no-boot] [--keep]
#   --matrix   also print every commit against every check (shows which later
#              incidents an old "fix" commit was still exposed to)
#   --no-boot  skip the docker stand-in boots (static + simulation only)
#   --keep     leave the worktrees in place
# Env: REPLAY_ROOT  where worktrees go (default: $TMPDIR or /tmp)
set -uo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$HERE/../.." && pwd)
GATE="$REPO/scripts/release"
ROOT="${REPLAY_ROOT:-${TMPDIR:-/tmp}}"
MATRIX=0; BOOT=1; KEEP=0
for a in "$@"; do
  case "$a" in
    --matrix) MATRIX=1 ;;
    --no-boot) BOOT=0 ;;
    --keep) KEEP=1 ;;
    -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"; exit 0 ;;
    *) echo "unknown argument: $a" >&2; exit 2 ;;
  esac
done

# incident | fix commit | what broke | class of check | tool | args
INCIDENTS=(
  "1|d0e03cec|backend healthcheck ran curl, absent from its image: unhealthy forever, tunnel never started|healthcheck probe must exist in the image|static|--check healthcheck"
  "2|c5e3313a|tunnel could not reach its origin after leaving host networking|tunnel reaches its origin; no host netns; immutable image refs|static|--check ingress --check images"
  "3|1557eded|postgres/redis under cap_drop ALL without cap_add: crash-looped 970x|capabilities cover the entrypoint's privilege drop|static|--check capabilities"
  "4|157c0c0d|deploy printed the version check instead of running it: 'Deployed' on a stale build|deploy script never reports success over a broken deploy (simulated)|sim|--scenario happy --scenario stale-release"
  "5|7d58631f|deploy swallowed the failed tunnel recreate: 'Deployed' with the public tunnel down|deploy script never reports success over a broken deploy (simulated)|sim|--scenario happy --scenario compose-gone --scenario tunnel-stuck"
)
# Stand-in boots: incident -> services
declare -A BOOT_SERVICES=( [1]="backend" [3]="glitchtip-db glitchtip-redis" )
STANDINS=(--standin 'build:backend=gate-standin/node-slim' --standin '(^|/)postgres(:|@)=gate-standin/postgres' --standin '(^|/)redis(:|@)=gate-standin/redis')

cleanup() {
  if [[ "$KEEP" == 0 ]]; then
    # checkout() runs in a subshell, so the list of worktrees lives in a file.
    while IFS= read -r w; do
      [[ -n "$w" ]] || continue
      git -C "$REPO" worktree remove --force "$w" >/dev/null 2>&1 || rm -rf "$w"
    done < "$LOGS/worktrees" 2>/dev/null
    git -C "$REPO" worktree prune >/dev/null 2>&1
    [[ "$BOOT" == 1 ]] && "$HERE/standins.sh" --remove >/dev/null 2>&1
  fi
  rm -rf "$LOGS"
}
mkdir -p "$ROOT"
LOGS=$(mktemp -d "$ROOT/replay-logs.XXXXXX")
: > "$LOGS/worktrees"
trap cleanup EXIT

checkout() { # ref -> path
  local ref="$1" sha dir
  sha=$(git -C "$REPO" rev-parse --short=8 "$ref^{commit}") || { echo "cannot resolve $ref" >&2; exit 2; }
  dir="$ROOT/replay-$sha"
  if [[ ! -d "$dir" ]]; then
    git -C "$REPO" worktree add -q --detach "$dir" "$sha" || { echo "worktree add failed for $ref" >&2; exit 2; }
    printf '%s\n' "$dir" >> "$LOGS/worktrees"
  fi
  printf '%s' "$dir"
}

run_tool() { # tool tree args... -> prints verdict, returns 0 accepted / 1 refused
  local tool="$1" tree="$2"; shift 2
  local log
  log="$LOGS/$(basename "$tree")-$tool-$RANDOM.log"
  case "$tool" in
    static) python3 "$GATE/gate_checks.py" --tree "$tree" --quiet-notes "$@" >"$log" 2>&1 ;;
    # Incidents 4 and 5 predate automatic recovery. Replay the specific
    # exit-status contracts they fixed, including fault-injection checks.
    sim) python3 "$GATE/deploy_sim.py" --historical --tree "$tree" --workdir "$ROOT" "$@" >"$log" 2>&1 ;;
  esac
  local rc=$?
  LAST_LOG="$log"
  return $rc
}

verdict() { [[ "$1" == 0 ]] && printf 'accepted' || printf 'REFUSED'; }
reason() { grep -m1 -E 'FAILED:|REFUSED  ' "$1" 2>/dev/null | sed -E 's/^[[:space:]]*(FAILED: )?//; s/^\[deploy-sim\] //' | cut -c1-150; }

fail=0
echo "Replaying ${#INCIDENTS[@]} incidents with the gate from $(git -C "$REPO" rev-parse --short HEAD) ($(git -C "$REPO" rev-parse --abbrev-ref HEAD))"
[[ "$BOOT" == 1 ]] && { "$HERE/standins.sh" >/dev/null || { echo "could not build stand-in images; re-run with --no-boot" >&2; BOOT=0; }; }
echo
printf '%-3s %-9s %-9s %-9s %-10s %-10s  %s\n' "#" "fix" "parent" "fix" "boot:parent" "boot:fix" "class of check that decides"
printf '%-3s %-9s %-9s %-9s %-10s %-10s  %s\n' "--" "--------" "--------" "--------" "-----------" "--------" "---------------------------"
details=()
for row in "${INCIDENTS[@]}"; do
  IFS='|' read -r n fix what class tool args <<< "$row"
  ptree=$(checkout "$fix^"); ftree=$(checkout "$fix")
  # shellcheck disable=SC2086
  run_tool "$tool" "$ptree" $args; prc=$?; plog="$LAST_LOG"
  # shellcheck disable=SC2086
  run_tool "$tool" "$ftree" $args; frc=$?
  bp="-"; bf="-"; bootline=""
  if [[ "$BOOT" == 1 && -n "${BOOT_SERVICES[$n]:-}" ]]; then
    svc_args=(); for s in ${BOOT_SERVICES[$n]}; do svc_args+=(--service "$s"); done
    python3 "$GATE/boot_probe.py" --compose "$ptree/docker-compose.yml" "${svc_args[@]}" "${STANDINS[@]}" --wait 8 >"$LOGS/boot-$n-p.log" 2>&1; bp=$(verdict $?)
    python3 "$GATE/boot_probe.py" --compose "$ftree/docker-compose.yml" "${svc_args[@]}" "${STANDINS[@]}" --wait 8 >"$LOGS/boot-$n-f.log" 2>&1; bf=$(verdict $?)
    [[ "$bp" == REFUSED && "$bf" == accepted ]] || fail=1
    bootline="   booted as a stand-in:   $(grep -m1 REFUSED "$LOGS/boot-$n-p.log" | sed -E 's/^\[boot-probe\] +//; s/ +/ /g' | cut -c1-190)"
  fi
  printf '%-3s %-9s %-9s %-9s %-10s %-10s  %s\n' "$n" "$fix" "$(verdict $prc)" "$(verdict $frc)" "$bp" "$bf" "$class"
  details+=("#$n $fix — $what" "   parent refused because: $(reason "$plog")")
  [[ -n "$bootline" ]] && details+=("$bootline")
  [[ $prc != 0 && $frc == 0 ]] || fail=1
done
echo
printf '%s\n' "${details[@]}"

echo
echo "Outage state of incident 2 (deployed from a working tree, never committed) as a fixture:"
for fx in tunnel-on-bridge tunnel-shares-origin; do
  run_tool static "$HERE/fixtures/$fx" --check ingress; rc=$?
  printf '  %-22s %s  %s\n' "$fx" "$(verdict $rc)" "$( [[ $rc != 0 ]] && reason "$LAST_LOG")"
  case "$fx" in
    tunnel-on-bridge) [[ $rc != 0 ]] || fail=1 ;;
    *) [[ $rc == 0 ]] || fail=1 ;;
  esac
done

echo
echo "Current tree ($(git -C "$REPO" rev-parse --short HEAD)) and origin/main through the whole gate (shell + static + deploy-sim):"
for ref in HEAD origin/main; do
  if [[ "$ref" == HEAD ]]; then tree="$REPO"; else
    git -C "$REPO" rev-parse -q --verify "$ref^{commit}" >/dev/null || { echo "  $ref: not available, skipped"; continue; }
    tree=$(checkout "$ref")
  fi
  log="$LOGS/full-$(basename "$tree").log"
  # A PR cannot fix its own immutable base. Only the separate origin/main
  # control, and only the exact pre-recovery script, gets the original six
  # probes. HEAD and every changed script must pass the full recovery suite.
  if [[ "$ref" == origin/main ]] && git -C "$REPO" show 705b67c5:scripts/deploy-nas.sh | cmp -s - "$tree/scripts/deploy-nas.sh"; then
    echo "  origin/main has the pinned pre-recovery deploy script (705b67c5). Replaying the original six probes."
    { "$GATE/preflight.sh" --tree "$tree" --stage shell --stage static &&
      python3 "$GATE/deploy_sim.py" --tree "$tree" --historical; } >"$log" 2>&1; rc=$?
  else
    "$GATE/preflight.sh" --tree "$tree" --stage shell --stage static --stage deploy-sim >"$log" 2>&1; rc=$?
  fi
  printf '  %-12s %s\n' "$ref" "$(verdict $rc)"
  [[ $rc == 0 ]] || { fail=1; sed 's/^/    /' "$LOGS/full-$(basename "$tree").log" | grep -E 'FAILED:|REFUSED' | head -10; }
done

if [[ "$MATRIX" == 1 ]]; then
  echo
  echo "Matrix — every incident commit against every check (R = refused, . = accepted):"
  cols=(healthcheck capabilities ingress images sim:stale-release sim:compose-gone sim:tunnel-stuck)
  printf '%-18s' "commit"; printf '%-19s' "${cols[@]}"; echo
  for row in "${INCIDENTS[@]}"; do
    IFS='|' read -r n fix _ <<< "$row"
    for which in parent fix; do
      ref="$fix"; [[ $which == parent ]] && ref="$fix^"
      tree=$(checkout "$ref")
      printf '%-18s' "#$n $fix $which"
      for c in "${cols[@]}"; do
        case "$c" in
          sim:*) run_tool sim "$tree" --scenario "${c#sim:}" ;;
          *) run_tool static "$tree" --check "$c" ;;
        esac
        [[ $? == 0 ]] && printf '%-19s' "." || printf '%-19s' "R"
      done
      echo
    done
  done
fi

echo
if [[ "$fail" == 0 ]]; then
  echo "RESULT: every parent refused, every fix accepted, current tree accepted."
else
  echo "RESULT: MISMATCH — see above."
fi
exit "$fail"
