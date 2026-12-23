#!/bin/sh
# The Emerald Exchange — self-host installer (plan 006 Phase 5).
#
#   mkdir emerald && cd emerald
#   curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh | sh
#   docker compose up -d
#
# Honest two-step (the Supabase nuance): this script BOOTSTRAPS (fetches the
# compose bundle, generates secrets, prompts for your media folder, pulls
# images); `docker compose up -d` STARTS. POSIX sh; needs curl or wget, and
# docker with the compose plugin.

set -eu

# The bundle comes from a RELEASE, never from main: a release's compose file
# names every image by digest, while the template on main names images that
# only the next release publishes. EMERALD_VERSION=vX.Y.Z installs that
# release; the copy of this script inside a release defaults to its own.
VERSION="${EMERALD_VERSION:-latest}"
REPO_URL="https://github.com/ChrisPachulski/theemeraldexchange"
if [ "$VERSION" = "latest" ]; then RAW="$REPO_URL/releases/latest/download"
else RAW="$REPO_URL/releases/download/$VERSION"
fi

fetch() {
  # $1 url → $2 dest
  if command -v curl >/dev/null 2>&1; then curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then wget -qO "$2" "$1"
  else echo "ERROR: need curl or wget" >&2; exit 1
  fi
}

command -v docker >/dev/null 2>&1 || { echo "ERROR: docker is required — https://docs.docker.com/engine/install/" >&2; exit 1; }
docker compose version >/dev/null 2>&1 || { echo "ERROR: the docker compose plugin is required" >&2; exit 1; }

echo "→ Fetching compose bundle"
for f in docker-compose.yml tailscale-serve.json .env.example; do
  # Release assets cannot start with a dot: .env.example is published as env.example.
  [ -f "$f" ] || fetch "$RAW/${f#.}" "$f"
done

# From here every file written holds secrets: .env.tmp, which replaces .env,
# must be born 0600 rather than at the umask default (world-readable 0644).
umask 077
[ -f .env ] || cp .env.example .env
chmod 600 .env

# ── generate the four secrets (idempotent; never overwrites yours) ──
gen_secret() { head -c 48 /dev/urandom | base64 | tr -d '\n'; }
ensure_key() {
  key="$1"
  val=$(grep -E "^${key}=" .env | tail -n1 | cut -d= -f2- || true)
  if [ -z "$val" ]; then
    grep -vE "^${key}=$" .env > .env.tmp && mv .env.tmp .env
    printf '%s=%s\n' "$key" "$(gen_secret)" >> .env
    echo "  generated $key"
  fi
}
echo "→ Generating secrets"
ensure_key SESSION_SECRET
ensure_key STREAM_TOKEN_SECRET
ensure_key DEVICE_TOKEN_SECRET
ensure_key INTERNAL_PRINCIPAL_SECRET
ensure_key RECOMMENDER_EVENT_SECRET

# ── media folder ──
media=$(grep -E '^MEDIA_PATH=' .env | tail -n1 | cut -d= -f2- || true)
if [ -z "$media" ]; then
  printf "→ Absolute path to your media folder (e.g. /srv/media): "
  read -r media </dev/tty || media=""
  if [ -z "$media" ]; then
    echo "ERROR: MEDIA_PATH is required — set it in .env and re-run" >&2
    exit 1
  fi
  grep -vE '^MEDIA_PATH=$' .env > .env.tmp && mv .env.tmp .env
  printf 'MEDIA_PATH=%s\n' "$media" >> .env
fi
[ -d "$media" ] || echo "WARN: $media does not exist yet — create it before starting"

echo "→ Pulling images (multi-arch, from GHCR)"
docker compose pull

cat <<'DONE'

✔ Bootstrap complete. Start the server with:

    docker compose up -d

Make yourself the owner: the server prints a one-time claim code when it
starts with no owner. Read it with either of

    docker compose logs backend | grep -A6 'no owner yet'
    docker compose exec backend cat /app/data/claim-code

then open http://<this-machine>:3001, enter the code and choose a name and
password. Invite the household from the avatar menu. The code is replaced
every hour, after 5 wrong guesses and on restart; the file always holds the
current one. (Listing your provider sub in ADMIN_SUBS in .env still works
and skips the claim.)

Optional extras live in .env (remote access, TMDB, requests, live TV).
DONE
