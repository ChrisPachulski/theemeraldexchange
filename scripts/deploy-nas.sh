#!/usr/bin/env bash
# Deploy the backend (the Rust gateway) + sidecars + Cloudflare Tunnel to the NAS.
#
# Architecture (V2):
#   theemeraldexchange.com         → Netlify (SPA)             [auto-deploys on git push]
#   api.theemeraldexchange.com     → Cloudflare Tunnel
#                                   → cloudflared container sharing backend netns
#                                   → 127.0.0.1:3001
#                                   → exchange-backend container (eex-gateway, Rust)
#                                   → Sonarr / Radarr / SAB on the LAN
#
# What this script does:
#   1. Refuses to run with uncommitted tracked changes (--allow-dirty to
#      override — the payload is ALWAYS `git archive HEAD`, so dirty edits
#      would silently not ship).
#   2. Validates a local .env.production exists with all required keys.
#   3. Stages git archive HEAD, checks Compose, pulls the five CI images
#      for this commit and validates the incoming configuration in private.
#   4. Snapshots the previous configuration, mounted runtime files and images
#      before promoting any candidate files or :latest tags.
#   5. Recreates with docker compose up -d --no-build. Verifies the five
#      containers, image identities, gateway, configured tunnel and release.
#   6. On failure, restores the prior stack and verifies it again. A failed
#      deploy always returns its original nonzero status, even after recovery.
#
# What this script does NOT do:
#   - Build the SPA. That's Netlify's job, triggered by `git push`.
#
# Flags:
#   --allow-dirty   Deploy even when tracked files have uncommitted changes.
#                   LOUD WARNING: those changes are NOT shipped — the payload
#                   is git archive HEAD. Commit first unless you know better.
#   --skip-ci-gate  Ship HEAD without waiting for a green GitHub Actions
#                   verdict (scripts/ci-gate.sh). Same as SKIP_CI_GATE=1.
#                   Waives EVERY check; when one check unrelated to the
#                   change is red, CI_GATE_ALLOW_RED=<check> (e.g. audit)
#                   waives only that one.
#   --build-on-nas  Legacy path: compile each service on the NAS through
#                   nas-safe-build.sh instead of pulling the CI images. Only
#                   for when GHCR is unreachable; it is slow and has wedged
#                   the box before.
#
# First-time setup: see DEPLOY.md.

set -euo pipefail

NAS_HOST="${NAS_HOST:-theemeraldexchange.local}"
NAS_USER="${NAS_USER:-root}"
APPDATA="${APPDATA:-/mnt/user/appdata/exchange-backend}"
LOCAL_ENV="${LOCAL_ENV:-.env.production}"
SCRIPT_DIR=$(cd -- "$(dirname -- "$0")" && pwd)

ALLOW_DIRTY=0
SKIP_CI_GATE="${SKIP_CI_GATE:-0}"
BUILD_ON_NAS="${BUILD_ON_NAS:-0}"
IMAGE_BASE="${IMAGE_BASE:-ghcr.io/chrispachulski/theemeraldexchange}"
for arg in "$@"; do
  case "$arg" in
    --allow-dirty) ALLOW_DIRTY=1 ;;
    --skip-ci-gate) SKIP_CI_GATE=1 ;;
    --build-on-nas) BUILD_ON_NAS=1 ;;
    -h|--help)
      # Print the header comment block (everything up to the first non-comment
      # line) as the help text, so the docs above never drift from --help.
      awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $arg (supported: --allow-dirty, --skip-ci-gate, --build-on-nas, --help)" >&2
      exit 1
      ;;
  esac
done

# ── Source-of-truth guard ────────────────────────────────────────────────────
# The payload is built from `git archive HEAD`, never the working tree, so an
# uncommitted edit would silently NOT ship. Refuse to run on a dirty tree
# (tracked files only — untracked scratch is fine) unless explicitly waived.
if ! git rev-parse --verify HEAD >/dev/null 2>&1; then
  echo "ERROR: not inside a git repository (the deploy payload is git archive HEAD)." >&2
  exit 1
fi
dirty=$(git status --porcelain --untracked-files=no)
if [[ -n "$dirty" ]]; then
  if [[ "$ALLOW_DIRTY" == "1" ]]; then
    echo "╔════════════════════════════════════════════════════════════════════╗" >&2
    echo "║ WARNING: deploying with UNCOMMITTED tracked changes (--allow-dirty) ║" >&2
    echo "║ The payload is git archive HEAD — these changes will NOT ship:      ║" >&2
    echo "╚════════════════════════════════════════════════════════════════════╝" >&2
    printf '%s\n' "$dirty" >&2
  else
    echo "ERROR: tracked files have uncommitted changes — the deploy payload is" >&2
    echo "       git archive HEAD, so these edits would silently not ship:" >&2
    printf '%s\n' "$dirty" >&2
    echo "       Commit them first, or re-run with --allow-dirty to deploy HEAD anyway." >&2
    exit 1
  fi
fi

DEPLOY_SHA=$(git rev-parse HEAD)
DEPLOY_SHA_SHORT=$(git rev-parse --short HEAD)

# Per-run rollback generation id. Both the image revert tags and the config
# snapshots below carry this timestamp so (a) a re-run can never clobber the
# only good rollback generation and (b) the rollback path restores the image
# set AND the compose/.env config from the SAME pre-deploy moment. UTC,
# zero-padded → lexical sort == chronological sort.
ROLLBACK_TS=$(date -u +%Y%m%d-%H%M%S)

# Ad-hoc branch deploys are legitimate (hotfix soaks), but flag the drift so a
# stale local main or a forgotten feature branch never ships silently.
if git rev-parse --verify origin/main >/dev/null 2>&1; then
  if [[ "$DEPLOY_SHA" != "$(git rev-parse origin/main)" ]]; then
    echo "[deploy] WARN: HEAD ($DEPLOY_SHA_SHORT) != origin/main ($(git rev-parse --short origin/main))." >&2
    echo "         Deploying HEAD anyway — make sure that's intentional." >&2
  fi
else
  echo "[deploy] WARN: origin/main not found locally; skipping branch-drift check." >&2
fi

# ── CI gate ──────────────────────────────────────────────────────────────────
# HEAD must be on origin and every GitHub Actions check on it must have passed.
# Before this gate a red main deployed exactly like a green one, so CI gated
# nothing. scripts/ci-gate.sh waits for in-flight checks (25 min max).
if [[ "$SKIP_CI_GATE" != "1" ]]; then
  git fetch -q origin
  if ! git branch -r --contains "$DEPLOY_SHA" | grep -q .; then
    echo "ERROR: HEAD ($DEPLOY_SHA_SHORT) is not on origin — push it first so CI can run." >&2
    echo "       (--skip-ci-gate ships an unpushed HEAD anyway.)" >&2
    exit 1
  fi
fi
SKIP_CI_GATE="$SKIP_CI_GATE" "$SCRIPT_DIR/ci-gate.sh" "$DEPLOY_SHA"

if [[ ! -f "$LOCAL_ENV" ]]; then
  echo "ERROR: $LOCAL_ENV not found at $(pwd)/$LOCAL_ENV" >&2
  echo "       Copy .env.production.example, fill it in, then re-run." >&2
  echo "       (See DEPLOY.md for what each variable means.)" >&2
  exit 1
fi

required=(
  TUNNEL_TOKEN
  SESSION_SECRET
  STREAM_TOKEN_SECRET
  DEVICE_TOKEN_SECRET
  INTERNAL_PRINCIPAL_SECRET
  RECOMMENDER_EVENT_SECRET
  ALLOWED_ORIGINS
  SONARR_API_KEY
  RADARR_API_KEY
  SAB_API_KEY
)
# EEX_TELEMETRY_DSN is optional. Telemetry health is reported separately from
# the core release gate and can never exempt an unhealthy application stack.
env_value() {
  local key="$1"
  local line value
  line=$(grep -E "^[[:space:]]*${key}=" "$LOCAL_ENV" | tail -n 1 || true)
  if [[ -z "$line" ]]; then
    return 1
  fi
  value="${line#*=}"
  value="${value#"${value%%[![:space:]]*}"}"
  value="${value%"${value##*[![:space:]]}"}"
  if [[ "$value" == \"*\" && "$value" == *\" ]]; then
    value="${value:1:${#value}-2}"
  elif [[ "$value" == \'*\' && "$value" == *\' ]]; then
    value="${value:1:${#value}-2}"
  fi
  value="${value#"${value%%[![:space:]]*}"}"
  value="${value%"${value##*[![:space:]]}"}"
  printf '%s' "$value"
}
for key in "${required[@]}"; do
  if ! value=$(env_value "$key"); then
    echo "ERROR: ${key} missing from $LOCAL_ENV" >&2
    exit 1
  fi
  if [[ -z "$value" ]]; then
    echo "ERROR: ${key} in $LOCAL_ENV must not be empty." >&2
    exit 1
  fi
done

# SESSION_SECRET keys every session cookie (the gateway HKDFs it to the
# A256GCM key), so a short or placeholder secret is equivalent to publishing
# the AES key. Mirror the gateway's prod gate here so deploy fails fast with
# a clearer message than a container crash loop.
session_secret_value=$(env_value SESSION_SECRET)
if [ "${#session_secret_value}" -lt 32 ]; then
  echo "ERROR: SESSION_SECRET in $LOCAL_ENV must be at least 32 bytes (${#session_secret_value} found)." >&2
  echo "       Generate one with: openssl rand -base64 48" >&2
  exit 1
fi
session_secret_lower=$(printf '%s' "$session_secret_value" | tr '[:upper:]' '[:lower:]')
case "$session_secret_lower" in
  changeme|change-me|change_me|placeholder|secret|password|test|test-secret|replaceme|replace-me|replace_me|your-secret-here|session-secret)
    echo "ERROR: SESSION_SECRET in $LOCAL_ENV is a placeholder value." >&2
    echo "       Generate a real secret with: openssl rand -base64 48" >&2
    exit 1
    ;;
esac

# Opt-in: the self-healing topology (DEPLOY.md, "Cutover to the self-healing
# topology") is a second compose file, on when COMPOSE_FILE in the env file
# names it. Compose reads COMPOSE_FILE from the .env shipped below, so every
# `docker compose` on the NAS follows it. Without it nothing here changes.
SELF_HEAL_FILE=docker-compose.self-healing.yml
SELF_HEAL=0
CONFIG_FILES="docker-compose.yml .env"
case ":$(env_value COMPOSE_FILE || true):" in
  *":${SELF_HEAL_FILE}:"*)
    SELF_HEAL=1
    CONFIG_FILES="docker-compose.yml ${SELF_HEAL_FILE} .env" ;;
esac

# ── Stage the payload from the committed tree, never the working tree ──────
# `git archive HEAD` materializes exactly what is committed: no uncommitted
# edits, no untracked scratch, no node_modules/target/.venv — so the rsyncs
# below ship a reproducible payload identified by $DEPLOY_SHA.
STAGE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/eex-deploy-stage.XXXXXX")
cleanup_stage() { rm -rf "$STAGE_DIR" "$STAGE_DIR.tar"; }
trap cleanup_stage EXIT
echo "→ Staging payload from git archive ${DEPLOY_SHA_SHORT} (${STAGE_DIR})"
# Through a file, not a pipe: macOS tar quits at the end marker, and when git
# was still writing its padding the deploy stopped with 141 (SIGPIPE).
git archive -o "$STAGE_DIR.tar" HEAD
tar -xf "$STAGE_DIR.tar" -C "$STAGE_DIR"
rm -f "$STAGE_DIR.tar"

# ── Stage the prebuilt eex-ytresolve binary into the build context ──────────
# Our native YouTube resolver is built in its OWN repo's CI (never compiled on
# the NAS — it pulls boa_engine, a heavy compile that has brown-outed Plex). The
# backend Dockerfile COPYs bin/eex-ytresolve; it's .gitignored, so the git
# archive above doesn't carry it. Fetch the release asset (default) or use a
# local file via EEX_YTRESOLVE_BIN_SRC (e.g. a CI workflow_dispatch artifact
# before the first release tag exists).
YTRESOLVE_REPO="${YTRESOLVE_REPO:-ChrisPachulski/rust-yt-extractor}"
mkdir -p "${STAGE_DIR}/bin"
if [ -n "${EEX_YTRESOLVE_BIN_SRC:-}" ]; then
  echo "→ Staging eex-ytresolve from local ${EEX_YTRESOLVE_BIN_SRC}"
  cp "${EEX_YTRESOLVE_BIN_SRC}" "${STAGE_DIR}/bin/eex-ytresolve"
else
  echo "→ Fetching eex-ytresolve release asset from ${YTRESOLVE_REPO}"
  gh release download --repo "$YTRESOLVE_REPO" \
    --pattern 'eex-ytresolve-x86_64-linux' \
    --output "${STAGE_DIR}/bin/eex-ytresolve" --clobber
fi
chmod +x "${STAGE_DIR}/bin/eex-ytresolve"
test -s "${STAGE_DIR}/bin/eex-ytresolve" \
  || { echo "ERROR: eex-ytresolve binary missing/empty after staging" >&2; exit 1; }

NAS="${NAS_USER}@${NAS_HOST}"
SERVICES="backend recommender media-core iptv transcoder"
# Runtime bind mounts are part of the rollback generation too.
RUNTIME_FILES="$CONFIG_FILES bin/eex-ytresolve deploy/tailscale-serve.json deploy/tailscale-serve.self-healing.json"
REMOTE_STAGE="${APPDATA}/.deploy-${ROLLBACK_TS}"
stage_created=0
prior=fresh
phase=preflight
cutover=0

# Keep scripts literal on the way through SSH. The remote bash, too, must
# fail on a failed copy/tag, even if a later command would have succeeded.
remote_stack() {
  ssh "$NAS" "cd '$APPDATA' && stage='$REMOTE_STAGE' stamp='$ROLLBACK_TS' \
    configs='$CONFIG_FILES' files='$RUNTIME_FILES' services='$SERVICES' prior='$prior' overlay='$SELF_HEAL' \
    cutover='$cutover' sha='$DEPLOY_SHA' registry='$IMAGE_BASE' guarded='$BUILD_ON_NAS' \
    verifying='${1:-deploy}' bash -seu"
}

# A restart keeps the stale container ID in HostConfig. Only a new container
# can join the replacement gateway. A disabled profile must stay disabled.
recreate_tunnel() {
  remote_stack <<'NAS'
enabled=$(docker compose config --services)
if grep -qx cloudflared <<< "$enabled"; then
  docker compose up -d --no-deps --no-build --force-recreate cloudflared
  echo '[deploy] cloudflared force-recreated'
else
  echo '[deploy] cloudflared profile disabled'
fi
NAS
}

# Only the deploying workstation needs Python. A successful request with
# malformed JSON or no usable release is a failed verification in its own right.
verify_release() {
  local expected="$1" verifying="$2" payload release rc attempt
  for attempt in 1 2 3; do
    if payload=$(ssh -o ConnectTimeout=12 "$NAS" "curl -fsS --max-time 10 http://127.0.0.1:3001/api/version"); then
      if ! release=$(printf '%s' "$payload" | python3 -c '
import json, re, sys
try:
    data = json.load(sys.stdin)
except ValueError:
    sys.exit(1)
release = data.get("release") if isinstance(data, dict) else None
if not isinstance(release, str) or not re.fullmatch("[0-9a-f]{7,40}", release):
    sys.exit(1)
print(release)
'); then
        echo "[deploy] ERROR: Release NOT verified: invalid or missing /api/version release." >&2
        return 1
      fi
      # Git in shallow CI may abbreviate to 7 characters while the operator
      # sees 8. Match against the full shipped SHA. During recovery require
      # the exact release stamped into the saved gateway image.
      if [[ "$expected" != "$release"* || ( "$verifying" = rollback && "$expected" != "$release" ) ]]; then
        echo "[deploy] ERROR: RELEASE DRIFT: /api/version reports '$release', expected '$expected'." >&2
        return 1
      fi
      echo "[deploy] /api/version release matches $release."
      return 0
    else
      rc=$?
    fi
    echo "[deploy] /api/version transport failure (attempt $attempt/3, rc=$rc)" >&2
    if [[ "$attempt" != 3 ]]; then sleep 2; fi
  done
  echo "[deploy] ERROR: Release NOT verified: /api/version unavailable." >&2
  return "$rc"
}

health_poll_remote='
  containers="exchange-backend exchange-recommender exchange-media-core exchange-iptv exchange-transcoder"
  if [ "$verifying" = rollback ] && ! grep -q "^  iptv:" docker-compose.yml; then
    containers="exchange-backend exchange-recommender exchange-media-core exchange-transcoder"
  fi
  summary=""
  # Telemetry stack status (§15: telemetry is MANDATORY, but it is not in the
  # request path). Reported as WARN-not-fail, deliberately: hard-failing here
  # would roll back healthy app images over a telemetry-only blip. Glitchtip
  # web carries a compose healthcheck
  # (/_health/); the worker has none by design (see docker-compose.yml), so
  # for it the running-state is the signal (a crashed/restarting worker is
  # what real failure looks like).
  report_telemetry() {
    warn_summary=""
    for tc in exchange-glitchtip exchange-glitchtip-worker; do
      ts=$(docker inspect --format "{{if .State.Health}}{{.State.Health.Status}}{{else}}{{.State.Status}}{{end}}" "$tc" 2>/dev/null || echo missing)
      warn_summary="$warn_summary $tc=$ts"
    done
    case "$warn_summary" in
      *=unhealthy*|*=restarting*|*=exited*|*=dead*|*=missing*|*=created*|*=paused*)
        echo "[deploy] WARN: telemetry stack not fully healthy (crash reports may be dropping):$warn_summary" ;;
      *) echo "[deploy] telemetry stack:$warn_summary" ;;
    esac
  }
  for i in $(seq 1 50); do
    all_ok=1
    summary=""
    for c in $containers; do
      s=$(docker inspect --format "{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}" "$c" 2>/dev/null || echo missing)
      summary="$summary $c=$s"
      case "$s" in
        healthy) : ;;
        *) all_ok=0 ;;
      esac
    done
    if [ "$all_ok" = "1" ]; then
      echo "[deploy] stack healthy:$summary"
      report_telemetry
      exit 0
    fi
    sleep 3
  done
  echo "[deploy] stack never became healthy:$summary"
  report_telemetry
  exit 3
'

verify_stack() {
  local verifying="$1" expected="$DEPLOY_SHA"
  echo "→ Waiting for the $verifying stack to report healthy (up to ~150s)"
  ssh "$NAS" "cd '$APPDATA' || exit 1; verifying='$verifying'; $health_poll_remote" || return $?
  remote_stack "$verifying" <<'NAS' || return $?
for svc in $services; do
  if [ "$verifying" = rollback ]; then
    if [ "$svc" = iptv ] && ! grep -q '^  iptv:' docker-compose.yml; then continue; fi
    image="theemeraldexchange-$svc:rollback-$stamp"
  elif [ "$guarded" = 1 ]; then
    image="theemeraldexchange-$svc:latest"
  else
    image="$registry-$svc:sha-$sha"
  fi
  expected=$(docker image inspect --format '{{.Id}}' "$image")
  actual=$(docker inspect --format '{{.Image}}' "exchange-$svc")
  if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
    echo "[deploy] wrong image running for $svc, expected $image" >&2
    exit 4
  fi
done
probe() {
  local code
  for attempt in 1 2 3 4 5; do
    if code=$(curl -fsS --max-time 8 -o /dev/null -w '%{http_code}' "$1") && [ "$code" = 200 ]; then return 0; fi
    if [ "$attempt" -lt 5 ]; then sleep 3; fi
  done
  echo "[deploy] health probe failed: $1" >&2
  return 5
}
probe http://127.0.0.1:3001/api/health
enabled=$(docker compose config --services)
if grep -qx cloudflared <<< "$enabled"; then
  running=$(docker inspect --format '{{.State.Running}}' exchange-cloudflared)
  [ "$running" = true ] || { echo '[deploy] tunnel is not running' >&2; exit 6; }
  if grep -q '^COMPOSE_FILE=.*docker-compose.self-healing.yml' .env; then
    mount='{{range .Mounts}}{{if eq .Destination "/run/eex-tunnel"}}{{.Source}}{{end}}{{end}}'
    origin=$(docker inspect --format "$mount" exchange-backend)
    tunnel=$(docker inspect --format "$mount" exchange-cloudflared)
    [ -n "$origin" ] && [ "$origin" = "$tunnel" ] || {
      echo '[deploy] tunnel and gateway do not share the socket volume' >&2
      exit 6
    }
    code=$(docker exec exchange-backend curl -fsS --max-time 8 -o /dev/null -w '%{http_code}' \
      --unix-socket /run/eex-tunnel/gateway.sock http://localhost/api/health)
    [ "$code" = 200 ] || { echo '[deploy] tunnel socket health check failed' >&2; exit 6; }
    # The operator changes Cloudflare's origin AFTER the initial socket
    # cutover (DEPLOY.md §10). Until then the old public path is offline.
    if [ "$prior" != overlay ] && [ "$verifying" = deploy ]; then
      echo '[deploy] socket ready. Public health must be checked after switching the Cloudflare origin.'
      exit 0
    fi
  else
    backend=$(docker inspect --format '{{.Id}}' exchange-backend)
    mode=$(docker inspect --format '{{.HostConfig.NetworkMode}}' exchange-cloudflared)
    [ -n "$backend" ] && [ "$mode" = "container:$backend" ] || {
      echo '[deploy] tunnel did not join the running gateway' >&2
      exit 6
    }
  fi
  probe https://api.theemeraldexchange.com/api/health
fi
NAS
  if [ "$verifying" = rollback ]; then
    expected=$(ssh "$NAS" "docker image inspect --format '{{range .Config.Env}}{{println .}}{{end}}' \
      'theemeraldexchange-backend:rollback-$ROLLBACK_TS' | sed -n 's/^EEX_RELEASE=//p'") || return $?
  fi
  verify_release "$expected" "$verifying"
}

rollback() {
  echo "→ Restoring config and images from generation $ROLLBACK_TS" >&2
  if [ "$prior" = fresh ]; then
    echo "[deploy] No prior deployment to restore." >&2
    return 1
  fi
  remote_stack <<'NAS' || return $?
failed=0
# The optional fixed-subnet network cannot be used by the previous
# topology. Only tear down a failed first cutover. Never remove volumes.
if [ "$cutover" = 1 ] && [ "$overlay" = 1 ] && [ "$prior" = plain ]; then
  docker compose down || failed=1
fi
for f in $files; do
  if [ -f "$f.rollback-$stamp" ]; then
    cp -p "$f.rollback-$stamp" "$f" || failed=1
  elif grep -Fxq "$f" "$stage/absent"; then
    rm -f "$f" || failed=1
  else
    echo "[deploy] missing rollback snapshot for $f" >&2
    failed=1
  fi
done
for svc in $services; do
  if [ "$svc" = iptv ] && ! grep -q '^  iptv:' docker-compose.yml; then continue; fi
  img="theemeraldexchange-$svc"
  docker tag "$img:rollback-$stamp" "$img:latest" || failed=1
done
# Never start a mixture of old config and candidate images.
[ "$failed" = 0 ] || exit 7
if [ -f iptv/iptv.db ] && ! grep -q '^  iptv:' docker-compose.yml; then
  containers=$(docker ps -a --format '{{.Names}}')
  if grep -qx exchange-iptv <<< "$containers"; then docker stop exchange-iptv; fi
  for f in iptv.db iptv.db-wal iptv.db-shm; do
    [ ! -e "data/$f" ] || { echo "[deploy] refusing to overwrite data/$f" >&2; exit 7; }
  done
  for f in iptv.db iptv.db-wal iptv.db-shm; do
    if [ -f "iptv/$f" ]; then mv "iptv/$f" "data/$f"; fi
  done
  chown 10001:10001 data/iptv.db*
fi
docker compose up -d --no-build
NAS
  recreate_tunnel || return $?
  verify_stack rollback
}

# Arm only once every snapshot exists. EXIT covers set -e, explicit exits,
# transfer errors and signals, without running rollback recursively or losing
# the original exit status when recovery itself fails.
finish_deploy() {
  local rc=$?
  trap - EXIT
  trap '' INT TERM HUP
  set +e
  if [ "$rc" -ne 0 ]; then
    case "$phase" in
      preflight) echo "[deploy] ERROR: Safe abort (rc=$rc). Live configuration, :latest tags and containers were not changed." >&2 ;;
      updating)
        echo "[deploy] ERROR: Deploy of $DEPLOY_SHA FAILED (rc=$rc)." >&2
        if rollback; then
          echo "  Rolled back to generation $ROLLBACK_TS and re-verified HEALTHY." >&2
        else
          echo "  ROLLBACK FAILED (rc=$?). Recovery unverified. Manual intervention required." >&2
          echo "  Check docker ps -a and docker logs --tail=80 exchange-backend on $NAS." >&2
          echo "  Inspect $APPDATA/*.rollback-$ROLLBACK_TS and the matching :rollback-$ROLLBACK_TS tags." >&2
        fi ;;
    esac
  fi
  if [ "$stage_created" = 1 ]; then
    ssh "$NAS" "cd '$REMOTE_STAGE' && rm -f .env docker-compose.yml '$SELF_HEAL_FILE' absent && cd .. && rmdir '$REMOTE_STAGE'" \
      || echo "[deploy] WARN: could not clean $REMOTE_STAGE" >&2
  fi
  cleanup_stage
  exit "$rc"
}
trap finish_deploy EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# No live writes until Compose, the entire image set, candidate configuration
# and rollback generation are ready. Pull only SHA-addressed images here.
command -v python3 >/dev/null || { echo "ERROR: release verification requires local python3" >&2; exit 1; }
echo "→ Verifying Docker Compose on $NAS_HOST"
ssh "$NAS" "docker compose version >/dev/null" || {
  rc=$?
  echo "ERROR: docker compose is required for a safe full-stack deploy." >&2
  exit "$rc"
}
ssh "$NAS" "mkdir -p '$APPDATA' && mkdir -m 700 '$REMOTE_STAGE'"
stage_created=1
prior=$(remote_stack <<'NAS'
if [ -f data/iptv.db ] && [ ! -f iptv/iptv.db ]; then
  echo "ERROR: data/iptv.db is not yet moved to iptv/. Do the one-time move in DEPLOY.md." >&2
  exit 1
fi
if [ ! -e docker-compose.yml ] && [ ! -e .env ]; then
  echo fresh
elif [ ! -f docker-compose.yml ] || [ ! -f .env ]; then
  echo "ERROR: incomplete previous configuration, cannot snapshot for rollback" >&2
  exit 1
elif grep -q '^COMPOSE_FILE=.*docker-compose.self-healing.yml' .env; then
  test -f docker-compose.self-healing.yml
  echo overlay
else
  echo plain
fi
NAS
)
case "$prior" in
  overlay)
    if [ "$SELF_HEAL" = 0 ]; then
      echo "ERROR: $NAS_HOST runs the self-healing topology, but $LOCAL_ENV does not turn it on." >&2
      echo "       Copy the COMPOSE_FILE line from $APPDATA/.env, or go back first (DEPLOY.md)." >&2
      exit 1
    fi ;;
  fresh|plain) ;;
  *) echo "ERROR: unexpected prior deployment state" >&2; exit 1 ;;
esac

if [ "$BUILD_ON_NAS" != 1 ]; then
  echo "→ Pulling all CI-built images for $DEPLOY_SHA_SHORT from $IMAGE_BASE"
  remote_stack <<'NAS'
for svc in $services; do
  src="$registry-$svc:sha-$sha"
  docker pull -q "$src" >/dev/null || {
    rc=$?
    echo "ERROR: could not pull $src. Check the CI build for this commit." >&2
    exit "$rc"
  }
done
NAS
fi

# Project-local staging ensures Compose resolves the incoming COMPOSE_FILE
# and profiles on the NAS, including overlay syntax, before replacing .env.
echo "→ Validating candidate Compose configuration"
rsync -av "$STAGE_DIR/docker-compose.yml" "$NAS:$REMOTE_STAGE/"
if [ "$SELF_HEAL" = 1 ]; then
  rsync -av "$STAGE_DIR/$SELF_HEAL_FILE" "$NAS:$REMOTE_STAGE/"
fi
rsync -av "$LOCAL_ENV" "$NAS:$REMOTE_STAGE/.env"
remote_stack <<'NAS'
cd "$stage" || exit 1
for f in $configs; do test -s "$f"; done
chmod 600 .env
if ! grep -qE '^COMPOSE_PROFILES=' .env; then
  printf '\nCOMPOSE_PROFILES=remote-cloudflare,telemetry\n' >> .env
  echo '[deploy] Using default remote-cloudflare and telemetry profiles.'
fi
docker compose config -q
NAS

echo "→ Snapshotting the running generation $ROLLBACK_TS"
remote_stack <<'NAS'
: > "$stage/absent"
for f in $files; do
  test ! -e "$f.rollback-$stamp"
  if [ -f "$f" ]; then
    cp -p "$f" "$f.rollback-$stamp"
  elif [ ! -e "$f" ]; then
    echo "$f" >> "$stage/absent"
  else
    echo "ERROR: expected a file at $f" >&2
    exit 1
  fi
done
if [ "$prior" != fresh ]; then
  for svc in $services; do
    if [ "$svc" = iptv ] && ! grep -q '^  iptv:' docker-compose.yml; then continue; fi
    img="theemeraldexchange-$svc"
    # Save what actually served, even if an earlier pull moved :latest.
    # A planned network cutover may already have stopped the old stack.
    if ! previous=$(docker inspect --format '{{.Image}}' "exchange-$svc" 2>/dev/null); then
      previous=$(docker image inspect --format '{{.Id}}' "$img:latest")
    fi
    test -n "$previous"
    docker tag "$previous" "$img:rollback-$stamp"
  done
fi
NAS

# From this point a failed transfer, build, tag, recreate or verification
# returns through finish_deploy with its original status.
phase=updating
remote_stack <<'NAS'
mkdir -p bin
for f in $configs; do mv "$stage/$f" "$f"; done
NAS

echo "→ Syncing build context (from stage, commit ${DEPLOY_SHA_SHORT})"
rsync -av "${STAGE_DIR}/Dockerfile" "${STAGE_DIR}/.dockerignore" "$NAS:$APPDATA/"

# crates/ is the Cargo workspace every Rust image builds from (the backend
# gateway, media-core, iptv, transcoder, recommender).
# Only the --build-on-nas fallback compiles it on the box; the workspace
# needs every member present, so the whole tree ships.
echo "→ Syncing crates/"
rsync -av --delete \
  --exclude 'target' \
  --exclude '**/target' \
  --exclude 'node_modules' \
  "${STAGE_DIR}/crates/" "${NAS_USER}@${NAS_HOST}:${APPDATA}/crates/"

# Cargo.toml + Cargo.lock + LICENSE live at the repo root and are
# required for `cargo build` inside the builder stages. The earlier
# rsync block ships Dockerfile/compose but not these.
echo "→ Syncing Cargo workspace manifest"
rsync -av "${STAGE_DIR}/Cargo.toml" "${STAGE_DIR}/Cargo.lock" "${STAGE_DIR}/LICENSE" \
  "${NAS_USER}@${NAS_HOST}:${APPDATA}/"

# deploy/tailscale-serve.json is the bind source for the compose `remote`
# profile (TS_SERVE_CONFIG=/config/serve.json). It was never in the rsync
# payload, so enabling `remote` on the NAS made docker create an empty
# DIRECTORY at the missing source and Tailscale Serve came up with no config.
# Ship it here — same 'runtime dependency must be in the payload' class as the
# bin/eex-ytresolve fix below.
echo "→ Syncing deploy/ (tailscale-serve.json for the remote profile)"
rsync -av "${STAGE_DIR}/deploy/" "${NAS_USER}@${NAS_HOST}:${APPDATA}/deploy/"

echo "→ Syncing eex-ytresolve binary"
rsync -av "${STAGE_DIR}/bin/eex-ytresolve" "${NAS_USER}@${NAS_HOST}:${APPDATA}/bin/"

# Pre-create + chown the sidecar DB bind-mount dirs to their in-container
# service uids BEFORE `compose up`. Docker creates a missing bind-mount source
# as root:root, which MASKS the image-time chown — on a fresh volume the
# media-core (uid 10002) and recommender (uid 10001) services then cannot write
# their sqlite DBs under cap_drop: ALL + read_only and crash-loop. Pre-chowning
# the host dirs makes the first boot writable without granting the containers
# any extra capability. The backend runs as uid 10001 too (Dockerfile USER
# emerald), so its data dir gets the same treatment, non-recursively: only the
# dir itself must be writable, and operator backups inside it keep their owner.
# The iptv service (uid 10004) owns iptv.db, recordings and snapshots.
# The transcoder (uid 10003) creates per-session subdirs in its scratch dir,
# which takes the scratch convention (1777, world-writable + sticky).
scratch_dir=$(env_value TRANSCODER_SCRATCH_HOST_PATH || printf '%s' "${APPDATA}/transcoder-scratch")
echo "→ Pre-creating + chowning sidecar DB volumes (fresh-volume crash-loop guard)"
ssh "${NAS_USER}@${NAS_HOST}" "\
  mkdir -p ${APPDATA}/data ${APPDATA}/recommender-db ${APPDATA}/media-core-db ${APPDATA}/iptv '${scratch_dir}' && \
  chown 10001:10001 ${APPDATA}/data && \
  chown -R 10001:10001 ${APPDATA}/recommender-db && \
  chown -R 10002:10002 ${APPDATA}/media-core-db && \
  chown -R 10004:10004 ${APPDATA}/iptv && \
  chmod 1777 '${scratch_dir}'"

# Every build goes through the detached two-layer watchdog. A plain compose
# build has twice overwhelmed this NAS and starved Plex/SSH; a fixed jobs cap
# alone does not protect memory or I/O. Build sequentially, then recreate from
# the completed images without allowing Compose to start another build.
if [[ "$BUILD_ON_NAS" == "1" ]]; then
  for service in backend recommender media-core iptv transcoder; do
    echo "→ Guarded NAS build: ${service}"
    EEX_RELEASE="${DEPLOY_SHA_SHORT}" \
      NAS_HOST="${NAS_HOST}" \
      NAS_USER="${NAS_USER}" \
      APPDATA="${APPDATA}" \
      "${SCRIPT_DIR}/nas-safe-build.sh" "${service}"
  done
else
  echo "→ Promoting the complete CI image set"
  remote_stack <<'NAS'
for svc in $services; do
  docker tag "$registry-$svc:sha-$sha" "theemeraldexchange-$svc:latest"
done
NAS
fi

# Docker deletes a container's log with the container, so every deploy used to
# erase the live TV log and a bad night could not be traced afterwards. Keep it
# first, readable by root only. Losing it never fails a deploy.
echo "→ Keeping the live TV log"
remote_stack <<'NAS' || echo '[deploy] WARN: could not keep the live TV log' >&2
set -o pipefail
umask 077
containers=$(docker ps -a --format '{{.Names}}')
if grep -qx exchange-iptv <<< "$containers"; then
  mkdir -p logs/iptv
  docker logs exchange-iptv 2>&1 | gzip > "logs/iptv/$stamp.log.gz"
  printf '%s\n' logs/iptv/*.log.gz | sort -r | sed '1,60d' | while read -r old; do rm -f "$old"; done
fi
NAS

echo "→ Recreating containers from guarded-build images (--no-build)"
cutover=1
ssh "$NAS" "cd '$APPDATA' && EEX_RELEASE=$DEPLOY_SHA_SHORT docker compose up -d --no-build"
recreate_tunnel
verify_stack deploy

# No watchdog or cron changes until the candidate has passed every gate.
# In particular, a failed socket cutover leaves the old watchdog in place.
ssh "$NAS" "mkdir -p '$APPDATA/scripts'"
# Install/refresh the Docker daemon watchdog. On 2026-12-05 dockerd died while
# the containers ran on without Docker's DNS: /api/health stayed 200, Live TV
# and search answered 504 for six hours, and nothing told the operator.
# scripts/nas-docker-watchdog.sh alerts through Unraid's notifier and starts
# the containers a daemon restart leaves stopped. Odd minutes, so it does not
# run on the same tick as the cloudflared watchdog.
echo "→ Installing Docker daemon watchdog (dynamix cron, every 2 min)"
scp -q "$STAGE_DIR/scripts/playback-probe.py" "$STAGE_DIR/scripts/nas-docker-watchdog.sh" \
  "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/"
ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/nas-docker-watchdog.sh \
  && printf '1-59/2 * * * * ${APPDATA}/scripts/nas-docker-watchdog.sh >> /var/log/exchange-docker-watchdog.log 2>&1\n' > /boot/config/plugins/dynamix/eex-docker-watchdog.cron \
  && update_cron" || echo '[deploy] WARN: could not install Docker watchdog cron'

# Install/refresh the NAS copy of the review-server monitor. Apple's reviewers
# sign in to the review server (the exchange-review compose project, public
# through Tailscale Funnel on 8443) on every submission. The dev Mac runs the
# same script from launchd, but only while it is awake; this copy is always on
# and mails through Unraid's notifier. The address is read once from the Funnel
# status and kept in a mode-600 file, never in this repo. A NAS with no Funnel
# gets an empty file, and the script then does nothing.
echo "→ Installing review-server monitor (dynamix cron, every 10 min)"
scp -q "$STAGE_DIR/scripts/security/review-server-monitor.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/review-server-monitor.sh"
ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/review-server-monitor.sh \
  && mkdir -p ${APPDATA}/review-monitor \
  && { test -s ${APPDATA}/review-monitor/review-server.url || tailscale funnel status 2>/dev/null | grep -m1 -oE 'https://[^ ]+:8443' > ${APPDATA}/review-monitor/review-server.url; true; } \
  && chmod 600 ${APPDATA}/review-monitor/review-server.url \
  && printf '3-59/10 * * * * EEX_MONITOR_NAS=local EEX_MONITOR_DIR=${APPDATA}/review-monitor ${APPDATA}/scripts/review-server-monitor.sh >> /var/log/exchange-review-monitor.log 2>&1\n' > /boot/config/plugins/dynamix/eex-review-monitor.cron \
  && update_cron" || echo '[deploy] WARN: could not install review-server monitor cron'

# Install/refresh the Plex watch sync: a member who also plays in Plex gets
# those plays in Emerald, and the Plex server's owner the other way too. Who
# that is lives in plex-sync/members on the NAS, never in this repo; without
# that file the script does nothing.
echo "→ Installing Plex watch sync (dynamix cron, every 5 min)"
scp -q "$STAGE_DIR/scripts/import-plex-watch.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/import-plex-watch.sh"
ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/import-plex-watch.sh \
  && mkdir -p ${APPDATA}/plex-sync \
  && printf '4-59/5 * * * * ${APPDATA}/scripts/import-plex-watch.sh --sync >> /var/log/exchange-plex-watch.log 2>&1\n' > /boot/config/plugins/dynamix/eex-plex-watch.cron \
  && update_cron" || echo '[deploy] WARN: could not install Plex watch sync cron'

# Nightly copy of show theme tunes from Plex; a missing Plex only fails the job.
echo "→ Installing Plex theme sync (dynamix cron, nightly)"
scp -q "$STAGE_DIR/scripts/sync-plex-themes.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/sync-plex-themes.sh"
ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/sync-plex-themes.sh \
  && printf '41 4 * * * ${APPDATA}/scripts/sync-plex-themes.sh >> /var/log/exchange-plex-themes.log 2>&1\n' > /boot/config/plugins/dynamix/eex-plex-themes.cron \
  && update_cron" || echo '[deploy] WARN: could not install Plex theme sync cron'

# Hourly copy of Plex's intro and credits markers (Skip Intro, Skip Credits).
echo "→ Installing Plex marker sync (dynamix cron, hourly)"
scp -q "$STAGE_DIR/scripts/sync-plex-markers.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/sync-plex-markers.sh"
ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/sync-plex-markers.sh \
  && printf '37 * * * * ${APPDATA}/scripts/sync-plex-markers.sh >> /var/log/exchange-plex-markers.log 2>&1\n' > /boot/config/plugins/dynamix/eex-plex-markers.cron \
  && update_cron" || echo '[deploy] WARN: could not install Plex marker sync cron'

# Hourly: a new file whose untagged audio the language gate heard as foreign on
# an English title is moved to the quarantine, its release blocklisted and
# searched again (scripts/reject-foreign-dubs.sh says exactly which files).
echo "→ Installing foreign dub reject (dynamix cron, hourly)"
scp -q "$STAGE_DIR/scripts/reject-foreign-dubs.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/reject-foreign-dubs.sh"
ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/reject-foreign-dubs.sh \
  && printf '23 * * * * ${APPDATA}/scripts/reject-foreign-dubs.sh >> /var/log/exchange-reject-dubs.log 2>&1\n' > /boot/config/plugins/dynamix/eex-reject-dubs.cron \
  && update_cron" || echo '[deploy] WARN: could not install foreign dub reject cron'

# Nightly, before the overnight encode window: tell the transcoder which titles
# to pre-encode (scripts/preencode-predictor.md). Reads the databases
# read-only. Scheduled only while TRANSCODER_PREENCODE_DIR is set.
echo "→ Pre-encode queue refresh (dynamix cron, nightly, only when switched on)"
# grade-preencode.sh goes along for the owner to run by hand; it is not scheduled.
scp -q "$STAGE_DIR/scripts/export-watch-history.sh" "$STAGE_DIR/scripts/preencode-refresh.sh" \
  "$STAGE_DIR/scripts/grade-preencode.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/"
ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/export-watch-history.sh ${APPDATA}/scripts/preencode-refresh.sh ${APPDATA}/scripts/grade-preencode.sh \
  && if grep -qE '^TRANSCODER_PREENCODE_DIR=[\"]?/' ${APPDATA}/.env; then \
       printf '40 0 * * * ${APPDATA}/scripts/preencode-refresh.sh >> /var/log/exchange-preencode.log 2>&1\n' > /boot/config/plugins/dynamix/eex-preencode.cron; \
     else rm -f /boot/config/plugins/dynamix/eex-preencode.cron; fi \
  && update_cron" || echo '[deploy] WARN: could not install pre-encode queue refresh cron'

if [ "$SELF_HEAL" = "1" ]; then
  echo "→ Removing the cloudflared watchdog (no shared netns to repair)"
  ssh "${NAS_USER}@${NAS_HOST}" "rm -f /boot/config/plugins/dynamix/eex-cloudflared-watchdog.cron && update_cron" \
    || echo '[deploy] WARN: could not remove the cloudflared watchdog cron'
elif ssh "$NAS" "cd '$APPDATA' && docker compose config --services | grep -qx cloudflared"; then
  echo "→ Installing cloudflared watchdog (dynamix cron, every 2 min)"
  scp -q "$STAGE_DIR/scripts/nas-cloudflared-watchdog.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/nas-cloudflared-watchdog.sh"
  ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/nas-cloudflared-watchdog.sh \
    && printf '*/2 * * * * ${APPDATA}/scripts/nas-cloudflared-watchdog.sh >> /var/log/eex-cf-watchdog.log 2>&1\n' > /boot/config/plugins/dynamix/eex-cloudflared-watchdog.cron \
    && update_cron" || echo '[deploy] WARN: could not install cloudflared watchdog cron'
fi

phase=complete

# Pruning is maintenance, never part of recovery. Keep two numbered
# generations, exclude descriptive operator tags, and preserve BuildKit cache.
remote_stack <<'NAS' || echo '[deploy] WARN: could not prune old rollback generations' >&2
for f in $files; do
  printf '%s\n' "$f".rollback-* | grep -E '\.rollback-[0-9]{8}-[0-9]{6}$' | sort -r | sed '1,2d' |
    while read -r old; do rm -f "$old"; done
done
for svc in $services; do
  img="theemeraldexchange-$svc"
  docker rmi "$img:rollback" >/dev/null 2>&1 || true
  docker image ls --format '{{.Tag}}' "$img" | grep -E '^rollback-[0-9]{8}-[0-9]{6}$' | sort -r | sed '1,2d' |
    while read -r tag; do docker rmi "$img:$tag" >/dev/null; done
done
NAS

echo "→ Reclaiming BuildKit cache + dangling images (the docker vdisk creeps ~1GB/deploy otherwise)"
# --keep-storage retains up to 10GB of build cache so the cargo registry/git/target
# cache mounts survive: without it, every deploy nuked them and the NEXT crate-
# touching deploy was a cold, full-throttle Rust compile — the Plex brown-out
# vector this reclaim was never meant to reintroduce. On a buildx too old for the
# flag the prune is simply SKIPPED (|| true), erring toward preserving the cache
# rather than falling back to the unbounded prune that caused the regression.
# `docker image prune` still runs and reclaims most of the per-deploy vdisk creep.
ssh "${NAS_USER}@${NAS_HOST}" "docker builder prune -f --keep-storage 10GB >/dev/null 2>&1 || true; docker image prune -f >/dev/null 2>&1 || true" \
  || echo '[deploy] WARN: could not reclaim Docker cache' >&2

echo
echo "✓ Deployed commit ${DEPLOY_SHA} (release tag: ${DEPLOY_SHA_SHORT}) — health-gated and release-verified."
echo "  Public health endpoint:"
echo "    curl -s https://api.theemeraldexchange.com/api/health"
