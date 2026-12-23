#!/bin/sh
# The Emerald Exchange — self-host installer (plan 006 Phase 5).
#
#   mkdir emerald && cd emerald
#   curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh | sh -s -- /path/to/media
#
# One command, one input. It fetches the compose bundle, generates the
# secrets, records your media folder, pulls the images, STARTS the server and
# waits until it is healthy. Nothing in .env needs a hand edit.
#
# The media folder comes from, in order: the first argument, $MEDIA_PATH, a
# MEDIA_PATH already in .env, or a prompt on the terminal. With an argument or
# $MEDIA_PATH it runs unattended.
#
# Environment (all optional):
#   MEDIA_PATH        the media folder (same as the argument)
#   EMERALD_BUNDLE    one (default): the whole server as one program in one
#                       container, docker-compose.one.yml
#                     services: five containers, docker-compose.yml. Only it has
#                       trailers, Whisper subtitles, the recommender's text
#                       model and Intel hardware conversion.
#                     An install you already have keeps the one it was made with.
#   EMERALD_PULL=0    do not pull (images you built or loaded yourself)
#   EMERALD_START=0   bootstrap only; start later with `docker compose up -d`
#   EMERALD_REGISTRY / EMERALD_TAG (services) or EMERALD_IMAGE (one)
#                     use other images; recorded in .env
#   EMERALD_SOURCE    a local folder holding the bundle files, instead of
#                     fetching them from GitHub
#
# POSIX sh; needs curl or wget, and docker with the compose plugin.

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
  # $1 file name → ./$1
  # Release assets cannot start with a dot: .env.example is published as env.example.
  if [ -n "${EMERALD_SOURCE:-}" ]; then cp "$EMERALD_SOURCE/$1" "$1"
  elif command -v curl >/dev/null 2>&1; then curl -fsSL "$RAW/${1#.}" -o "$1"
  elif command -v wget >/dev/null 2>&1; then wget -qO "$1" "$RAW/${1#.}"
  else echo "ERROR: need curl or wget" >&2; exit 1
  fi
}

command -v docker >/dev/null 2>&1 || { echo "ERROR: docker is required — https://docs.docker.com/engine/install/" >&2; exit 1; }
docker compose version >/dev/null 2>&1 || { echo "ERROR: the docker compose plugin is required" >&2; exit 1; }

# What this folder already holds. An install never changes bundle by itself: the
# two keep their data in different volumes, so switching would start a second,
# empty server beside the first. The one-container install is recorded in .env as
# COMPOSE_FILE; the five-container one has its compose file, or, should that be
# missing, the secrets only it keeps in .env.
installed=""
if [ -f .env ]; then
  if grep -q '^COMPOSE_FILE=.*docker-compose\.one\.yml' .env; then installed=one
  elif [ -f docker-compose.yml ] || grep -q '^SESSION_SECRET=.' .env; then installed=services
  fi
fi
bundle="${EMERALD_BUNDLE:-${installed:-one}}"
case "$bundle" in
  services) compose_file=docker-compose.yml ;;
  one) compose_file=docker-compose.one.yml ;;
  *) echo "ERROR: EMERALD_BUNDLE must be 'services' or 'one' (got '$bundle')" >&2; exit 1 ;;
esac

if [ -n "$installed" ] && [ "$installed" != "$bundle" ]; then
  cat >&2 <<DONE
ERROR: this folder already holds a server installed with EMERALD_BUNDLE=$installed.
       EMERALD_BUNDLE=$bundle would start a second, empty server beside it, so
       nothing was changed. Run again without EMERALD_BUNDLE to keep the server
       you have, or use a new, empty folder for a separate one.
DONE
  exit 1
fi
if [ -z "${EMERALD_BUNDLE:-}" ] && [ "$installed" = services ]; then
  echo "→ This folder holds a five-container install; keeping it that way"
fi

echo "→ Fetching compose bundle"
files="$compose_file .env.example"
# The remote-access profile (Tailscale Serve) is part of the services bundle.
[ "$bundle" = services ] && files="$files tailscale-serve.json"
for f in $files; do
  [ -f "$f" ] || fetch "$f"
done

# From here every file written holds secrets: .env.tmp, which replaces .env,
# must be born 0600 rather than at the umask default (world-readable 0644).
umask 077
[ -f .env ] || cp .env.example .env
chmod 600 .env

# Current value of a key in .env ('' when absent or blank).
env_get() { grep -E "^$1=" .env | tail -n1 | cut -d= -f2- || true; }
# Set a key in .env, replacing any earlier line for it.
env_set() {
  grep -vE "^$1=" .env > .env.tmp || true
  mv .env.tmp .env
  printf '%s=%s\n' "$1" "$2" >> .env
}

# ── generate the secrets (idempotent; never overwrites yours) ──
# The multi-container bundle shares them between containers, so they are
# generated here, host-side. The one-container bundle needs none in .env: the
# program generates its own into its data volume on the first start.
gen_secret() { head -c 48 /dev/urandom | base64 | tr -d '\n'; }
ensure_key() {
  if [ -z "$(env_get "$1")" ]; then
    env_set "$1" "$(gen_secret)"
    echo "  generated $1"
  fi
}
if [ "$bundle" = services ]; then
  echo "→ Generating secrets"
  ensure_key SESSION_SECRET
  ensure_key STREAM_TOKEN_SECRET
  ensure_key DEVICE_TOKEN_SECRET
  ensure_key INTERNAL_PRINCIPAL_SECRET
  ensure_key RECOMMENDER_EVENT_SECRET
fi

# ── media folder: argument, $MEDIA_PATH, .env, then a prompt ──
media="${1:-${MEDIA_PATH:-}}"
[ -n "$media" ] || media=$(env_get MEDIA_PATH)
if [ -z "$media" ]; then
  # Piped from curl, stdin is the script: ask the terminal itself.
  if [ -r /dev/tty ] && [ -w /dev/tty ]; then
    printf "→ Absolute path to your media folder (e.g. /srv/media): " > /dev/tty
    read -r media < /dev/tty || media=""
  fi
  if [ -z "$media" ]; then
    echo "ERROR: no media folder given. Run again with it as the argument:" >&2
    echo "         sh install.sh /path/to/media" >&2
    exit 1
  fi
fi
# docker needs an absolute host path for a bind mount.
case "$media" in
  /*) ;;
  *) media="$(pwd)/$media" ;;
esac
if [ "$(env_get MEDIA_PATH)" != "$media" ]; then env_set MEDIA_PATH "$media"; fi
[ -d "$media" ] || echo "WARN: $media does not exist yet — docker will create it empty; put your media there"

# Image overrides given in the environment are recorded, so a later plain
# `docker compose up -d` uses the same images.
for key in EMERALD_REGISTRY EMERALD_TAG EMERALD_IMAGE EMERALD_PORT; do
  eval "val=\${$key:-}"
  if [ -n "$val" ]; then env_set "$key" "$val"; fi
done
# Plain `docker compose ...` in this folder then means the chosen bundle.
if [ "$bundle" = one ]; then env_set COMPOSE_FILE "$compose_file"; fi

if [ "${EMERALD_PULL:-1}" != 0 ]; then
  echo "→ Pulling images (multi-arch, from GHCR)"
  docker compose -f "$compose_file" pull
fi

if [ "${EMERALD_START:-1}" = 0 ]; then
  cat <<DONE

✔ Bootstrap complete. Start the server with:

    docker compose -f $compose_file up -d
DONE
  exit 0
fi

echo "→ Starting (waits until the server is healthy)"
if ! docker compose -f "$compose_file" up -d --wait; then
  echo "ERROR: the server did not become healthy. Look at:" >&2
  echo "         docker compose -f $compose_file ps" >&2
  echo "         docker compose -f $compose_file logs --tail 50" >&2
  exit 1
fi

# The claim code, straight from the server's data volume. None when the server
# already has an owner (a re-run, or ADMIN_SUBS).
if [ "$bundle" = one ]; then svc=emerald; code_file=/data/claim-code
else svc=backend; code_file=/app/data/claim-code
fi
code=$(docker compose -f "$compose_file" exec -T "$svc" cat "$code_file" </dev/null 2>/dev/null || true)
if [ -n "$code" ]; then
  owner_help="Make yourself the owner: enter this one-time code there and choose a name
and password.

    $code

It changes every hour, after 5 wrong guesses and on restart. To see the
current one: docker compose -f $compose_file exec $svc cat $code_file"
else
  owner_help="This server already has an owner. Sign in to invite your household."
fi

port=$(env_get EMERALD_PORT)
cat <<DONE

✔ The Emerald Exchange is running. Open:

    http://localhost:${port:-3001}

  (from another device: http://<this machine's address>:${port:-3001})

Your library at $media is being scanned now; titles appear as they are found.

$owner_help

Optional extras live in .env (remote access, TMDB, requests, live TV).
DONE
