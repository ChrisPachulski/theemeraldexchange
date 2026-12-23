#!/usr/bin/env bash
# preflight.sh — the release gate. Refuses a tree that would produce a bad
# release, before anything is built.
#
# Runs against any checkout (--tree), using the checks next to THIS script —
# which is how tests/release-replay/run.sh points today's gate at the commits
# just before past incidents.
#
# Stages (default: all, in this order):
#   tree        the tree is clean, the version is a new, well-formed vX.Y.Z,
#               the version claims in the repo agree, CHANGELOG has notes
#   shell       deploy / release / self-host scripts parse (bash -n, sh -n)
#               and have no error-level shellcheck finding when it is
#               installed (warning-level lint stays with the CI lint job)
#   static      gate_checks.py — compose validity per profile, healthcheck
#               probes exist in their images, capabilities vs entrypoints,
#               tunnel/ingress reachability, immutable image refs, required
#               env is supplied, every bundle image is in the publish matrix
#   deploy-sim  deploy_sim.py — the deploy script, run against a simulated
#               server with one fault injected per scenario, must never
#               report success over a broken deployment
#   ci          scripts/ci-gate.sh — every GitHub Actions check on the commit
#               passed
#
# Usage: scripts/release/preflight.sh [--tree DIR] [--version vX.Y.Z]
#          [--stage NAME]... [--dry-run] [--skip-ci] [--allow-dirty]
# Exit:  0 releasable · 1 refused (each reason printed) · 2 usage error
#
# --dry-run: version/CHANGELOG disagreements and an unpushed commit are
#            reported as warnings instead of refusals; everything else is
#            enforced exactly as in a real release.
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TREE=""
VERSION=""
STAGES=()
DRY_RUN=0
SKIP_CI=0
ALLOW_DIRTY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --tree) TREE="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --stage) STAGES+=("$2"); shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    --skip-ci) SKIP_CI=1; shift ;;
    --allow-dirty) ALLOW_DIRTY=1; shift ;;
    -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"; exit 0 ;;
    *) echo "preflight: unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ -n "$TREE" ]] || TREE=$(cd -- "$HERE/../.." && pwd)
TREE=$(cd -- "$TREE" && pwd)
[[ ${#STAGES[@]} -gt 0 ]] || STAGES=(tree shell static deploy-sim ci)

refused=0
refuse() { echo "  FAILED: $*"; refused=1; }
warn() { echo "  ! $*"; }
soft() { if [[ "$DRY_RUN" == 1 ]]; then warn "$* (dry-run: not enforced)"; else refuse "$*"; fi; }

stage_tree() {
  echo "[preflight] tree"
  if ! git -C "$TREE" rev-parse --verify HEAD >/dev/null 2>&1; then
    refuse "not a git checkout"; return
  fi
  local dirty
  dirty=$(git -C "$TREE" status --porcelain --untracked-files=no)
  if [[ -n "$dirty" ]]; then
    if [[ "$ALLOW_DIRTY" == 1 ]]; then warn "tracked files have uncommitted changes (--allow-dirty)"
    else refuse "tracked files have uncommitted changes — a release is built from a commit"; fi
  fi
  [[ -n "$VERSION" ]] || { warn "no --version given: version checks skipped"; return; }
  if [[ ! "$VERSION" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]; then
    refuse "version '$VERSION' is not vMAJOR.MINOR.PATCH[-pre]"; return
  fi
  local head tagged
  head=$(git -C "$TREE" rev-parse HEAD)
  if tagged=$(git -C "$TREE" rev-parse -q --verify "refs/tags/$VERSION^{commit}" 2>/dev/null); then
    [[ "$tagged" == "$head" ]] || refuse "tag $VERSION already exists on a different commit (${tagged:0:7})"
  fi
  # Strictly newer than every existing release tag (a version never goes back).
  local newest
  newest=$(git -C "$TREE" tag --list 'v[0-9]*' | grep -vx "$VERSION" | sort -V | tail -n1 || true)
  if [[ -n "$newest" ]]; then
    if [[ "$(printf '%s\n%s\n' "${newest%%-*}" "${VERSION%%-*}" | sort -V | tail -n1)" != "${VERSION%%-*}" ]] \
       || [[ "${newest%%-*}" == "${VERSION%%-*}" && "$newest" != *-* ]]; then
      refuse "version $VERSION is not newer than the latest release $newest"
    fi
  fi
  # Version claims inside the tree must agree with the tag.
  local plain="${VERSION#v}" pkg
  if [[ -f "$TREE/package.json" ]]; then
    pkg=$(sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' "$TREE/package.json" | head -n1)
    [[ "$pkg" == "$plain" ]] || soft "package.json says version $pkg, releasing $plain"
  fi
  if [[ -f "$TREE/CHANGELOG.md" ]]; then
    if ! grep -qE "^## \[(${plain//./\\.}|Unreleased)\]" "$TREE/CHANGELOG.md"; then
      soft "CHANGELOG.md has neither a [$plain] nor an [Unreleased] section to take release notes from"
    fi
  fi
}

stage_shell() {
  echo "[preflight] shell"
  local f first files=()
  while IFS= read -r f; do files+=("$f"); done < <(
    cd "$TREE" && ls scripts/*.sh scripts/release/*.sh selfhost/*.sh tests/release-replay/*.sh 2>/dev/null || true
  )
  for f in "${files[@]}"; do
    first=$(head -n1 "$TREE/$f")
    case "$first" in
      *bash*) bash -n "$TREE/$f" 2>/dev/null || refuse "$f does not parse (bash -n)" ;;
      *) sh -n "$TREE/$f" 2>/dev/null || refuse "$f does not parse (sh -n)" ;;
    esac
  done
  for f in "$TREE"/scripts/release/*.py; do
    [[ -e "$f" ]] || continue
    python3 -c 'import ast,sys; ast.parse(open(sys.argv[1]).read(), sys.argv[1])' "$f" 2>/dev/null \
      || refuse "${f#"$TREE"/} does not parse (python)"
  done
  if command -v shellcheck >/dev/null 2>&1; then
    local out
    if ! out=$(cd "$TREE" && shellcheck --severity=error --format=gcc "${files[@]}" 2>&1); then
      while IFS= read -r line; do [[ -n "$line" ]] && refuse "$line"; done <<< "$(printf '%s\n' "$out" | head -n 20)"
    fi
  else
    warn "shellcheck not installed: syntax-checked only"
  fi
}

stage_static() {
  echo "[preflight] static"
  python3 "$HERE/gate_checks.py" --tree "$TREE" --quiet-notes | sed 's/^/  /' || refused=1
}

stage_deploy_sim() {
  echo "[preflight] deploy-sim"
  python3 "$HERE/deploy_sim.py" --tree "$TREE" | sed 's/^/  /' || refused=1
}

stage_ci() {
  echo "[preflight] ci"
  if [[ "$SKIP_CI" == 1 ]]; then warn "CI verdict skipped (--skip-ci)"; return; fi
  local sha
  sha=$(git -C "$TREE" rev-parse HEAD)
  if [[ "$DRY_RUN" == 1 && -z "$(git -C "$TREE" branch -r --contains "$sha" 2>/dev/null)" ]]; then
    warn "commit ${sha:0:7} is not on the remote, so CI has no verdict for it (dry-run: not enforced)"
    return
  fi
  local gate="$TREE/scripts/ci-gate.sh"
  [[ -x "$gate" ]] || gate="$HERE/../ci-gate.sh"
  "$gate" "$sha" 2>&1 | sed 's/^/  /' || refused=1
}

for s in "${STAGES[@]}"; do
  case "$s" in
    tree) stage_tree ;;
    shell) stage_shell ;;
    static) stage_static ;;
    deploy-sim) stage_deploy_sim ;;
    ci) stage_ci ;;
    *) echo "preflight: unknown stage: $s" >&2; exit 2 ;;
  esac
done

if [[ "$refused" == 1 ]]; then
  echo "[preflight] REFUSED — this tree must not be released."
  exit 1
fi
echo "[preflight] ok"
