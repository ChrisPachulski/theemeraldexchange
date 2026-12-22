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
#   3. Stages a clean payload from `git archive HEAD` into a temp dir and
#      rsyncs Dockerfile, docker-compose.yml, crates/ FROM THAT
#      STAGE — never the working tree — to /mnt/user/appdata/exchange-backend/
#      on the NAS.
#   4. Ships .env.production → NAS as .env (consumed by docker compose).
#   5. Tags every currently-deployed image as :rollback, pulls the five
#      CI-built images for HEAD (ghcr.io ...:sha-<commit>, pushed by the CI
#      docker-build job — so a green CI gate means they exist) and retags
#      them to the compose names, then recreates the stack with
#      `docker compose up -d --no-build`. The NAS never compiles.
#   6. Health-gates backend + recommender + media-core + iptv + transcoder; on
#      failure rolls back to the :rollback images and prints the manual
#      rollback commands for every image.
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
# What to do with the watchdog crons (see the install step below). Checked
# here so a typo stops the run before anything is touched.
EEX_WATCHDOGS="${EEX_WATCHDOGS:-on}"
case "$EEX_WATCHDOGS" in
  on|alert|off) ;;
  *) echo "ERROR: EEX_WATCHDOGS must be on, alert or off (got '${EEX_WATCHDOGS}')" >&2; exit 1 ;;
esac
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

# ── Stage the payload from the committed tree, never the working tree ──────
# `git archive HEAD` materializes exactly what is committed: no uncommitted
# edits, no untracked scratch, no node_modules/target/.venv — so the rsyncs
# below ship a reproducible payload identified by $DEPLOY_SHA.
STAGE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/eex-deploy-stage.XXXXXX")
cleanup_stage() { rm -rf "$STAGE_DIR"; }
trap cleanup_stage EXIT
echo "→ Staging payload from git archive ${DEPLOY_SHA_SHORT} (${STAGE_DIR})"
git archive HEAD | tar -x -C "$STAGE_DIR"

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

echo "→ Ensuring ${APPDATA} exists on ${NAS_HOST}"
ssh "${NAS_USER}@${NAS_HOST}" "mkdir -p ${APPDATA} ${APPDATA}/bin"

# iptv.db moved from the backend's data dir to the iptv service's volume
# (DEPLOY.md, "Moving iptv.db to the iptv service"). An iptv container started
# on an empty volume would create a fresh DB and bootstrap-sync against the
# provider while the real one sits stranded, so refuse until the move is done.
if ssh "${NAS_USER}@${NAS_HOST}" "test -f ${APPDATA}/data/iptv.db && ! test -f ${APPDATA}/iptv/iptv.db"; then
  echo "ERROR: ${APPDATA}/data/iptv.db is not yet moved to ${APPDATA}/iptv/." >&2
  echo "       Do the one-time move in DEPLOY.md, then deploy again." >&2
  exit 1
fi

# The compose file moved off shared network namespaces and Docker's DNS
# (docs/operations/self-healing.md). The first deploy of it onto a NAS that
# still runs the old topology changes the project network and the tunnel's
# origin: the public API stays down until the tunnel's dashboard origin is
# changed too. That is a planned evening, not a side effect of a routine
# deploy, so refuse until the operator says this is it.
if [ "${EEX_CUTOVER:-0}" != "1" ] \
  && grep -q '^      - tunnel-sock:/run/eex-tunnel' "${STAGE_DIR}/docker-compose.yml" \
  && ssh "${NAS_USER}@${NAS_HOST}" "grep -q 'network_mode: \"service:backend\"' ${APPDATA}/docker-compose.yml 2>/dev/null"; then
  echo "ERROR: this commit carries the self-healing topology and ${NAS_HOST} still runs the old one." >&2
  echo "       Deploying it IS the cutover. Follow docs/operations/self-healing-cutover.md," >&2
  echo "       which runs this script with EEX_CUTOVER=1 at the right step." >&2
  exit 1
fi

# ── Rollback config snapshot ────────────────────────────────────────────────
# Image-only rollback is insufficient: the rsync below overwrites
# docker-compose.yml and the env ship overwrites .env, so a deploy broken BY
# the new compose file or env values would "roll back" the images and then
# `compose up` from the still-broken config. Snapshot both BEFORE the
# overwrite, tagged with this run's generation id; keep the last 2 generations
# (mirroring the image-tag retention below) and prune older ones. First-ever
# deploy: neither file exists yet — nothing to snapshot, the rollback path
# warns instead.
echo "→ Snapshotting current compose + env for rollback (generation ${ROLLBACK_TS})"
ssh "${NAS_USER}@${NAS_HOST}" "cd ${APPDATA} && \
  for f in docker-compose.yml .env; do \
    if [ -f \"\$f\" ]; then \
      cp -p \"\$f\" \"\$f.rollback-${ROLLBACK_TS}\"; \
      echo \"[deploy] snapshotted \$f → \$f.rollback-${ROLLBACK_TS}\"; \
    fi; \
    ls -1 \"\$f\".rollback-* 2>/dev/null | sort | head -n -2 | xargs -r rm -f; \
  done"

echo "→ Syncing build context (from stage, commit ${DEPLOY_SHA_SHORT})"
rsync -av \
  "${STAGE_DIR}/Dockerfile" "${STAGE_DIR}/docker-compose.yml" "${STAGE_DIR}/.dockerignore" \
  "${NAS_USER}@${NAS_HOST}:${APPDATA}/"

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

echo "→ Shipping env"
rsync -av "$LOCAL_ENV" "${NAS_USER}@${NAS_HOST}:${APPDATA}/.env"
ssh "${NAS_USER}@${NAS_HOST}" "chmod 600 ${APPDATA}/.env"

# Plan 006 Phase 4: cloudflared + glitchtip moved behind compose profiles
# (remote-cloudflare / telemetry). The owner deployment runs BOTH; if the
# shipped env predates the change, default the profiles here so a deploy
# never silently drops the public tunnel or telemetry stack. Compose reads
# COMPOSE_PROFILES from the project .env automatically.
ssh "${NAS_USER}@${NAS_HOST}" "grep -qE '^COMPOSE_PROFILES=' ${APPDATA}/.env || { echo 'COMPOSE_PROFILES=remote-cloudflare,telemetry' >> ${APPDATA}/.env; echo '[deploy] NOTE: appended COMPOSE_PROFILES=remote-cloudflare,telemetry (owner default) — set it in .env.production to silence this'; }"

ssh "${NAS_USER}@${NAS_HOST}" "test -f ${APPDATA}/.dockerignore || echo '[deploy] WARN: .dockerignore not present in build context — context will include .env, data/, recommender-db/'"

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

# Snapshot every currently-deployed image as :rollback-${ROLLBACK_TS} BEFORE
# the build overwrites :latest, so an unhealthy deploy can be reverted (see
# post-deploy healthcheck below). Timestamped per run — a single :rollback tag
# was clobbered by any re-run, so a failed deploy followed by a second failed
# deploy would have re-tagged the BROKEN images as the revert target. Keep the
# newest 2 timestamped generations and prune only older timestamped tags.
# Descriptive operator tags such as :rollback-prelive sort after numeric tags,
# so counting every `rollback*` tag can accidentally delete the rollback we
# just created. Remove only the obsolete exact :rollback tag separately.
# Best-effort: the first-ever deploy has no prior images.
echo "→ Tagging current images as :rollback-${ROLLBACK_TS} (revert targets; keeping last 2 generations)"
ssh "${NAS_USER}@${NAS_HOST}" "
  for img in theemeraldexchange-backend theemeraldexchange-recommender theemeraldexchange-media-core theemeraldexchange-iptv theemeraldexchange-transcoder; do
    if docker image inspect \"\$img:latest\" >/dev/null 2>&1; then
      docker tag \"\$img:latest\" \"\$img:rollback-${ROLLBACK_TS}\"
      echo \"[deploy] tagged \$img:rollback-${ROLLBACK_TS}\"
    else
      echo \"[deploy] no prior \$img image to tag (first deploy)\"
    fi
    docker rmi \"\$img:rollback\" >/dev/null 2>&1 && echo \"[deploy] pruned legacy rollback tag \$img:rollback\" || true
    docker image ls --format '{{.Tag}}' \"\$img\" | grep -E '^rollback-[0-9]{8}-[0-9]{6}$' | sort | head -n -2 | \
      while read -r t; do
        docker rmi \"\$img:\$t\" >/dev/null 2>&1 && echo \"[deploy] pruned stale rollback tag \$img:\$t\"
      done
  done
  exit 0"

echo "→ Verifying Docker Compose before the guarded build"
ssh "${NAS_USER}@${NAS_HOST}" "cd ${APPDATA} && docker compose version >/dev/null" || {
  echo "ERROR: docker compose is required for a safe full-stack deploy." >&2
  echo "       Raw docker builds and the partial single-container fallback are intentionally disabled." >&2
  exit 1
}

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
  # The CI docker-build job pushed these for exactly this commit (EEX_RELEASE
  # baked to the same short sha). Retagging to the compose image names keeps
  # compose, the :rollback-* generations, and --build-on-nas interchangeable.
  echo "→ Pulling CI-built images for ${DEPLOY_SHA_SHORT} from ${IMAGE_BASE}"
  ssh "${NAS_USER}@${NAS_HOST}" "set -e
    for svc in backend recommender media-core iptv transcoder; do
      src=${IMAGE_BASE}-\$svc:sha-${DEPLOY_SHA}
      docker pull -q \"\$src\" >/dev/null || { echo \"ERROR: cannot pull \$src — was CI green for this commit? (--build-on-nas compiles locally)\" >&2; exit 1; }
      docker tag \"\$src\" \"theemeraldexchange-\$svc:latest\"
      echo \"[deploy] \$svc <- \$src\"
    done"
fi

echo "→ Recreating containers from guarded-build images (--no-build)"
ssh "${NAS_USER}@${NAS_HOST}" "cd ${APPDATA} && \
  EEX_RELEASE=${DEPLOY_SHA_SHORT} docker compose up -d --no-build"

# cloudflared joins the backend's network namespace (network_mode:
# service:backend), so the tunnel origin (localhost:3001) only resolves while
# the EXACT backend container it first joined is alive. `compose up --build`
# recreates the backend on any image change, staling that netns reference —
# `depends_on` orders the first start but does NOT re-gate a recreate — so the
# public site 502s until cloudflared is restarted. Always restart it after a
# deploy (cheap, idempotent). This has caused a real prod outage before.
echo "→ Force-recreating cloudflared (re-joins the recreated backend netns; else public 530/502)"
# MUST be `compose up --force-recreate`, NOT `docker restart`. cloudflared's
# network_mode: service:backend is resolved to the backend's CONTAINER ID and
# frozen in its HostConfig at create time. `compose up --build` gives the
# backend a NEW container id, so a plain restart relaunches cloudflared still
# bound to the OLD (removed) netns → "network is unreachable", tunnel down,
# public 530. Recreating re-resolves service:backend to the live backend.
# (A `docker restart` here caused a real total outage — every panel 530'd.)
# The old form swallowed the recreate failure with `|| echo WARN` and marched
# on to '✓ Deployed' even when the recreate could not run — precisely the
# direct-docker fallback case above, where compose is gone, cloudflared is
# pinned to the deleted backend netns, and the PUBLIC tunnel is down. Detect
# that and hard-fail instead of reporting success. Try both compose forms
# (plugin → standalone), and only WARN when cloudflared simply isn't deployed
# here (e.g. COMPOSE_PROFILES excludes remote-cloudflare) — a genuinely absent
# tunnel is not a failure.
set +e
cf_out="$(ssh "${NAS_USER}@${NAS_HOST}" "cd ${APPDATA} && \
  CC=''; \
  if docker compose version >/dev/null 2>&1; then CC='docker compose'; \
  elif command -v docker-compose >/dev/null 2>&1; then CC='docker-compose'; fi; \
  running=0; docker ps --format '{{.Names}}' 2>/dev/null | grep -qx exchange-cloudflared && running=1; \
  if [ -n \"\$CC\" ]; then \
    if \$CC up -d --no-deps --force-recreate cloudflared >/dev/null 2>&1; then echo CF_OK; \
    elif [ \"\$running\" = '1' ]; then echo CF_RECREATE_FAILED; \
    else echo CF_ABSENT; fi; \
  elif [ \"\$running\" = '1' ]; then echo CF_TUNNEL_DOWN; \
  else echo CF_ABSENT; fi" 2>/dev/null)"
set -e
case "$cf_out" in
  *CF_OK*)     echo "[deploy] cloudflared force-recreated — public tunnel re-joined the new backend netns" ;;
  *CF_ABSENT*) echo "[deploy] WARN: exchange-cloudflared not running — tunnel not deployed here (COMPOSE_PROFILES?); skipping recreate" ;;
  *CF_TUNNEL_DOWN*|*CF_RECREATE_FAILED*)
    echo "✗ PUBLIC TUNNEL DOWN: the backend was recreated but exchange-cloudflared could not" >&2
    echo "  be force-recreated (docker compose unavailable — the direct-docker fallback path)." >&2
    echo "  cloudflared is still pinned to the DELETED backend netns, so the public API (every" >&2
    echo "  off-LAN Apple TV / web client) is serving Cloudflare 530/1033. The watchdog cannot" >&2
    echo "  heal this either — it also needs compose. Restore docker compose on the NAS, then:" >&2
    echo "    ssh ${NAS_USER}@${NAS_HOST} 'cd ${APPDATA} && docker compose up -d --no-deps --force-recreate cloudflared'" >&2
    exit 1 ;;
  *) echo "[deploy] WARN: unexpected cloudflared recreate result: ${cf_out:-<none>}" ;;
esac

# EEX_WATCHDOGS says what to do with the two watchdog crons below. Since the
# self-healing topology nothing they repair can still break the way they
# repair it (tests/outage-replay), but they stay the default until the NAS has
# been cut over (docs/operations/self-healing-cutover.md):
#   on     (default) install both, as before.
#   alert  remove the cloudflared watchdog; keep the Docker watchdog's mails
#          (daemon down, containers stopped, playback probe) but let it start
#          and restart nothing.
#   off    remove both crons. The scripts stay on the NAS.
# (EEX_WATCHDOGS is read and validated at the top of this script.)
if [ "$EEX_WATCHDOGS" = "on" ]; then
  # Install/refresh the cloudflared stale-netns watchdog (§S0-2). The
  # force-recreate above only protects THIS deploy path — a backend recreation
  # outside deploy-nas.sh (manual docker restart, OOM + restart policy) still
  # stales cloudflared's netns and 530s the public API until a human notices
  # (a real outage). scripts/nas-cloudflared-watchdog.sh detects the drift and
  # force-recreates cloudflared automatically; run it from Unraid's persistent
  # dynamix cron every 2 minutes (survives reboot, unlike a bare crontab edit).
  echo "→ Installing cloudflared watchdog (dynamix cron, every 2 min)"
  ssh "${NAS_USER}@${NAS_HOST}" "mkdir -p ${APPDATA}/scripts"
  scp -q "$STAGE_DIR/scripts/nas-cloudflared-watchdog.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/nas-cloudflared-watchdog.sh"
  ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/nas-cloudflared-watchdog.sh \
    && printf '*/2 * * * * ${APPDATA}/scripts/nas-cloudflared-watchdog.sh >> /var/log/eex-cf-watchdog.log 2>&1\n' > /boot/config/plugins/dynamix/eex-cloudflared-watchdog.cron \
    && update_cron" || echo '[deploy] WARN: could not install cloudflared watchdog cron'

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
else
  echo "→ Watchdog crons: EEX_WATCHDOGS=${EEX_WATCHDOGS}"
  ssh "${NAS_USER}@${NAS_HOST}" "mkdir -p ${APPDATA}/scripts"
  scp -q "$STAGE_DIR/scripts/playback-probe.py" "$STAGE_DIR/scripts/nas-docker-watchdog.sh" \
    "$STAGE_DIR/scripts/nas-cloudflared-watchdog.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/"
  ssh "${NAS_USER}@${NAS_HOST}" "chmod +x ${APPDATA}/scripts/nas-docker-watchdog.sh ${APPDATA}/scripts/nas-cloudflared-watchdog.sh \
    && rm -f /boot/config/plugins/dynamix/eex-cloudflared-watchdog.cron /boot/config/plugins/dynamix/eex-docker-watchdog.cron" \
    || echo '[deploy] WARN: could not remove the watchdog crons'
  if [ "$EEX_WATCHDOGS" = "alert" ]; then
    # RECOVER_WINDOW_SECS=0: never start a stopped container, only alert.
    # NETNS_REBIND_CHILDREN=none: no container of that name, so the rebind
    # rule restarts nothing (an empty value would mean the default list).
    ssh "${NAS_USER}@${NAS_HOST}" "printf '1-59/2 * * * * RECOVER_WINDOW_SECS=0 NETNS_REBIND_CHILDREN=none ${APPDATA}/scripts/nas-docker-watchdog.sh >> /var/log/exchange-docker-watchdog.log 2>&1\n' > /boot/config/plugins/dynamix/eex-docker-watchdog.cron" \
      || echo '[deploy] WARN: could not install the alert-only Docker watchdog cron'
  fi
  ssh "${NAS_USER}@${NAS_HOST}" "update_cron" || echo '[deploy] WARN: update_cron failed'
fi

# Install/refresh the NAS copy of the review-server monitor. Apple's reviewers
# sign in to the review server (the exchange-review compose project, public
# through Tailscale Funnel on 8443) on every submission. The dev Mac runs the
# same script from launchd, but only while it is awake; this copy is always on
# and mails through Unraid's notifier. The address is read once from the Funnel
# status and kept in a mode-600 file, never in this repo. A NAS with no Funnel
# gets an empty file, and the script then does nothing.
echo "→ Installing review-server monitor (dynamix cron, every 10 min)"
scp -q "$(dirname "$0")/security/review-server-monitor.sh" "${NAS_USER}@${NAS_HOST}:${APPDATA}/scripts/review-server-monitor.sh"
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

# Post-deploy healthcheck. The 5s log tail this replaces was shorter than the
# container's 20s health start_period, so a crash-looping or boot-failing
# backend (bad migration, config-gate crash) shipped with an
# "✓ Deployed" and the API was simply down. Poll the backend's health until it
# is actually serving; if it never does, roll back to the :rollback image.
# Gate on the WHOLE service stack, not just the backend: recommender,
# media-core, iptv and transcoder all carry docker healthchecks (compose +
# image HEALTHCHECK), so a sidecar that crash-loops (bad migration,
# missing INTERNAL_PRINCIPAL_SECRET, OOM) fails the deploy instead
# of silently degrading suggestions/playback. The recommender's first
# boot migrates and warms the ranker (start_period 60s), hence the
# generous ~150s ceiling. Every core service is required after a full-stack
# deploy; missing is a release failure.
echo "→ Waiting for backend + sidecars to report healthy (up to ~150s)"
# The poll body lives in a variable because it runs TWICE: once after the
# deploy and — if that fails — once more after the rollback, so the script
# never reports "rolled back" without re-verifying the restored stack with
# the exact same gate.
health_poll_remote='
  containers="exchange-backend exchange-recommender exchange-media-core exchange-iptv exchange-transcoder"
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
set +e
ssh "${NAS_USER}@${NAS_HOST}" "$health_poll_remote"
health_rc=$?
set -e

if [ "$health_rc" -ne 0 ]; then
  echo "✗ Stack unhealthy after deploy (rc=$health_rc) — rolling back images AND config" >&2
  # Restore the compose file + .env snapshotted at the top of THIS run (the
  # last-healthy generation) before `compose up`, so a deploy broken by the
  # new config — not just a new image — actually reverts. Then bring the
  # stack up from the RESTORED config.
  ssh "${NAS_USER}@${NAS_HOST}" "cd ${APPDATA} && \
    restored_cfg=0; \
    for f in docker-compose.yml .env; do \
      if [ -f \"\$f.rollback-${ROLLBACK_TS}\" ]; then \
        cp -p \"\$f.rollback-${ROLLBACK_TS}\" \"\$f\"; \
        echo \"[deploy] restored \$f from \$f.rollback-${ROLLBACK_TS}\"; \
        restored_cfg=1; \
      else \
        echo \"[deploy] WARN: no \$f.rollback-${ROLLBACK_TS} snapshot to restore (first deploy?)\" >&2; \
      fi; \
    done; \
    if [ -f iptv/iptv.db ] && ! grep -q '^  iptv:' docker-compose.yml; then \
      docker stop exchange-iptv >/dev/null 2>&1 || true; \
      for f in iptv.db iptv.db-wal iptv.db-shm; do [ -f \"iptv/\$f\" ] && mv \"iptv/\$f\" \"data/\$f\"; done; \
      chown 10001:10001 data/iptv.db*; \
      echo '[deploy] restored config predates the iptv service: moved iptv.db back to data/'; \
    fi; \
    rolled=0; \
    for img in theemeraldexchange-backend theemeraldexchange-recommender theemeraldexchange-media-core theemeraldexchange-iptv theemeraldexchange-transcoder; do \
      if docker image inspect \"\$img:rollback-${ROLLBACK_TS}\" >/dev/null 2>&1; then \
        docker tag \"\$img:rollback-${ROLLBACK_TS}\" \"\$img:latest\"; \
        echo \"[deploy] restored \$img:latest from :rollback-${ROLLBACK_TS}\"; \
        rolled=1; \
      else \
        echo \"[deploy] WARN: no \$img:rollback-${ROLLBACK_TS} image to restore\" >&2; \
      fi; \
    done; \
    if [ \"\$rolled\" = \"1\" ] || [ \"\$restored_cfg\" = \"1\" ]; then \
      ( docker compose up -d --no-build 2>/dev/null || docker-compose up -d --no-build 2>/dev/null || true ) && \
      ( docker compose up -d --no-deps --force-recreate cloudflared >/dev/null 2>&1 || docker restart exchange-cloudflared >/dev/null 2>&1 ) || true; \
      echo '[deploy] rollback applied (images + config) — re-verifying health'; \
    else \
      echo '[deploy] FATAL: nothing to roll back to (no snapshot images or config) — stack is down, manual intervention required' >&2; \
    fi"
  # Re-verify with the SAME gate the deploy uses. A rollback that does not
  # come back healthy must be reported as an outage, not as a recovery.
  echo "→ Re-verifying stack health after rollback (same gate, up to ~150s)"
  set +e
  ssh "${NAS_USER}@${NAS_HOST}" "$health_poll_remote"
  rollback_health_rc=$?
  set -e
  if [ "$rollback_health_rc" -eq 0 ]; then
    echo "✗ Deploy of ${DEPLOY_SHA} FAILED; rolled back to generation ${ROLLBACK_TS} and the restored stack re-verified HEALTHY." >&2
  else
    echo "✗ Deploy of ${DEPLOY_SHA} FAILED and the ROLLBACK IS ALSO UNHEALTHY (rc=${rollback_health_rc})." >&2
    echo "  THE STACK IS DOWN — manual intervention required NOW." >&2
  fi
  echo "  Investigate before retrying:" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'docker ps -a --format \"table {{.Names}}\\t{{.Status}}\"'" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'docker logs --tail=80 exchange-backend'" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'docker logs --tail=80 exchange-recommender'" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'docker logs --tail=80 exchange-media-core'" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'docker logs --tail=80 exchange-iptv'" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'docker logs --tail=80 exchange-transcoder'" >&2
  echo "  Manual rollback (already attempted automatically), per image:" >&2
  for img in theemeraldexchange-backend theemeraldexchange-recommender theemeraldexchange-media-core theemeraldexchange-iptv theemeraldexchange-transcoder; do
    echo "    ssh ${NAS_USER}@${NAS_HOST} 'docker tag ${img}:rollback-${ROLLBACK_TS} ${img}:latest'" >&2
  done
  echo "  Manual config restore:" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'cd ${APPDATA} && cp -p docker-compose.yml.rollback-${ROLLBACK_TS} docker-compose.yml && cp -p .env.rollback-${ROLLBACK_TS} .env'" >&2
  echo "    ssh ${NAS_USER}@${NAS_HOST} 'cd ${APPDATA} && docker compose up -d --no-build && docker compose up -d --no-deps --force-recreate cloudflared'" >&2
  exit 1
fi

# ── Release drift check (executed, not printed) ────────────────────────────
# /api/version exists precisely so a deploy can prove the serving container
# was built from the commit it shipped (EEX_RELEASE build arg → env.ts →
# `release` field). Query it via the NAS loopback publish (curl exists on the
# NAS; deliberately NOT the public URL, so this verifies the container we just
# deployed independent of Cloudflare edge state — the tunnel path is covered
# by the cloudflared restart above). Only meaningful when the health gate
echo "→ Verifying deployed release via /api/version (drift check)"
deployed_release=$(ssh "${NAS_USER}@${NAS_HOST}" \
  "curl -fsS --max-time 10 http://127.0.0.1:3001/api/version" 2>/dev/null \
  | sed -n 's/.*"release":"\([^"]*\)".*/\1/p')
if [ -z "$deployed_release" ]; then
  # The health gate just proved /api/health serves, so an unreadable
  # /api/version is transport noise (ssh blip), not drift evidence — warn,
  # don't fail a verified-healthy deploy on it.
  echo "[deploy] WARN: could not read /api/version for the drift check — verify manually:" >&2
  echo "         ssh ${NAS_USER}@${NAS_HOST} 'curl -s http://127.0.0.1:3001/api/version'" >&2
elif [ "${#deployed_release}" -lt 7 ] || [ "${DEPLOY_SHA#"$deployed_release"}" = "$DEPLOY_SHA" ]; then
  # The release must be a prefix of the shipped commit, not equal to the local
  # short sha: git picks the short length from the object count, so CI's
  # shallow checkout bakes 7 characters where a full clone prints 8. Comparing
  # the two strings failed a healthy 60241aa deploy on 2026-12-11.
  echo "✗ RELEASE DRIFT: /api/version reports release '${deployed_release}' but this run shipped ${DEPLOY_SHA_SHORT}." >&2
  echo "  The stack is healthy but serving the WRONG build — the guarded image did not" >&2
  echo "  actually take. Re-run nas-safe-build.sh for backend, then recreate with" >&2
  echo "  docker compose up -d --no-build --force-recreate backend." >&2
  exit 1
else
  echo "[deploy] /api/version release matches ${DEPLOY_SHA_SHORT} — no drift."
fi

echo "→ Reclaiming BuildKit cache + dangling images (the docker vdisk creeps ~1GB/deploy otherwise)"
# --keep-storage retains up to 10GB of build cache so the cargo registry/git/target
# cache mounts survive: without it, every deploy nuked them and the NEXT crate-
# touching deploy was a cold, full-throttle Rust compile — the Plex brown-out
# vector this reclaim was never meant to reintroduce. On a buildx too old for the
# flag the prune is simply SKIPPED (|| true), erring toward preserving the cache
# rather than falling back to the unbounded prune that caused the regression.
# `docker image prune` still runs and reclaims most of the per-deploy vdisk creep.
ssh "${NAS_USER}@${NAS_HOST}" "docker builder prune -f --keep-storage 10GB >/dev/null 2>&1 || true; docker image prune -f >/dev/null 2>&1 || true"

echo
echo "✓ Deployed commit ${DEPLOY_SHA} (release tag: ${DEPLOY_SHA_SHORT}) — health-gated and release-verified."
echo "  Public health endpoint:"
echo "    curl -s https://api.theemeraldexchange.com/api/health"
