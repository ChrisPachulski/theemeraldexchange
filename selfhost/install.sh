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
#   EMERALD_REMOTE=1  watch away from home as well: a private https address over
#                       Tailscale, no open port and no domain. Prints the
#                       address, or the link to sign in with. Works on an
#                       install you already have, too.
#   TS_AUTHKEY        a Tailscale auth key, to skip the sign-in link (implies
#                       EMERALD_REMOTE=1; kept in .env, never printed)
#   EMERALD_REMOTE_WAIT
#                     seconds to wait for remote access (default 180)
#   EMERALD_UPDATES   on: the server updates itself at a quiet hour when nobody
#                       is watching, and goes back by itself when a new version
#                       does not work. What a new install gets; an install you
#                       already have gets it when you ask with `on`.
#                     off: it does not (also: EMERALD_UPDATES=off in .env)
#   EMERALD_PULL=0    do not pull (images you built or loaded yourself)
#   EMERALD_START=0   bootstrap only; start later with `docker compose up -d`
#   EMERALD_REGISTRY / EMERALD_TAG (services) or EMERALD_IMAGE (one)
#                     use other images; recorded in .env
#   EMERALD_SOURCE    a local folder holding the bundle files, instead of
#                     fetching them from GitHub
#
# POSIX sh; needs curl or wget, and docker with the compose plugin.

set -eu

# Taken out of the environment at once: no child process gets to see it.
ts_key="${TS_AUTHKEY:-}"
unset TS_AUTHKEY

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
[ "$bundle" = services ] && files="$files tailscale-serve.json"
for f in $files; do
  [ -f "$f" ] || fetch "$f"
done

# From here every file written holds secrets: .env.tmp, which replaces .env,
# must be born 0600 rather than at the umask default (world-readable 0644).
umask 077
[ -f .env ] || cp .env.example .env
chmod 600 .env

# Run a command for at most $1 seconds. stdin is /dev/null: piped from curl,
# our own stdin is the rest of this script.
bounded() {
  limit=$1; shift
  "$@" </dev/null &
  cmd=$!
  ( sleep "$limit" & nap=$!; trap 'kill "$nap"' TERM; wait "$nap" && kill "$cmd" ) >/dev/null 2>&1 &
  dog=$!
  rc=0; wait "$cmd" || rc=$?
  kill "$dog" 2>/dev/null || true
  return "$rc"
}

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

# ── away from home: the choice is recorded as the compose profile `remote`, so
# a later plain `docker compose up -d` keeps it ──
case "$ts_key" in
  *[!A-Za-z0-9_?=\&.-]*)
    echo "WARN: TS_AUTHKEY does not look like a Tailscale auth key; ignoring it" >&2
    ts_key="" ; EMERALD_REMOTE=1 ;;
esac
if [ -n "$ts_key" ]; then env_set TS_AUTHKEY "$ts_key"; fi
profiles=$(env_get COMPOSE_PROFILES)
remote=0
case ",$profiles," in *,remote,*) remote=1 ;; esac
if [ "$remote" = 0 ] && { [ -n "$ts_key" ] || [ "${EMERALD_REMOTE:-0}" = 1 ]; }; then
  remote=1
  env_set COMPOSE_PROFILES "${profiles:+$profiles,}remote"
fi
# The server is pulled and started without that profile: trouble with remote
# access must never fail the install. (An exported value beats .env.)
other_profiles=$(printf '%s' "$profiles" | tr ',' '\n' | grep -vx remote | paste -sd, - || true)

if [ "${EMERALD_PULL:-1}" != 0 ]; then
  echo "→ Pulling images (multi-arch, from GHCR)"
  COMPOSE_PROFILES="$other_profiles" docker compose -f "$compose_file" pull </dev/null
fi

if [ "${EMERALD_START:-1}" = 0 ]; then
  cat <<DONE

✔ Bootstrap complete. Start the server with:

    docker compose -f $compose_file up -d
DONE
  exit 0
fi

# What the updater reports, for the server to show: written there, read here.
[ -d updates ] || mkdir updates
chmod 755 updates 2>/dev/null || true

echo "→ Starting (waits until the server is healthy)"
if ! COMPOSE_PROFILES="$other_profiles" docker compose -f "$compose_file" up -d --wait </dev/null; then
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

# ── automatic updates: a second small container (docker-compose.updater.yml
# says what it may and may not do). Nothing here can fail the install. ──
upd_file=docker-compose.updater.yml
upd() { limit=$1; shift; bounded "$limit" docker compose -p "${EMERALD_UPDATER_PROJECT:-emerald-updater}" -f "$upd_file" "$@"; }
upd_later="Automatic updates could not be set up just now; the server itself is fine.
To try again, run this installer again."

set_up_updates() { # prints what to tell the household; the last line only
  for key in EMERALD_IMAGE EMERALD_REGISTRY EMERALD_TAG; do
    if [ -n "$(env_get $key)" ]; then
      echo "Automatic updates are off: .env names images of your own ($key)."
      return
    fi
  done
  # A release that is not signed cannot be told from a forged one.
  if ! { [ -s release-signing.pub ] || bounded 60 fetch release-signing.pub; } 2>/dev/null || [ ! -s release-signing.pub ]; then
    rm -f release-signing.pub
    echo "Automatic updates are off: this release is not signed yet."
    return
  fi
  if ! { [ -s "$upd_file" ] || bounded 60 fetch "$upd_file"; } 2>/dev/null; then
    rm -f "$upd_file"; echo "$upd_later"; return
  fi
  # Where Docker listens. Docker Desktop offers the usual path to containers.
  sock="${DOCKER_HOST:-$(docker context inspect --format '{{.Endpoints.docker.Host}}' </dev/null 2>/dev/null || true)}"
  [ "$(uname -s)" != Darwin ] || sock=""
  case "$sock" in
    ''|unix:///var/run/docker.sock|unix:///run/docker.sock) ;;
    unix://*) env_set EMERALD_DOCKER_SOCK "${sock#unix://}" ;;
    *) echo "Automatic updates are off: Docker runs on another machine."; return ;;
  esac
  env_set EMERALD_DIR "$(pwd)"
  # For "a quiet hour": the container does not know the local time.
  env_set EMERALD_UTC_OFFSET "$(date +%z)"
  # The updater must find the server under the name it was started with.
  if [ -n "${COMPOSE_PROJECT_NAME:-}" ]; then env_set COMPOSE_PROJECT_NAME "$COMPOSE_PROJECT_NAME"; fi
  if [ "${EMERALD_PULL:-1}" != 0 ]; then
    upd 900 pull -q >/dev/null 2>&1 || { echo "$upd_later"; return; }
  fi
  rc=0; upd 90 run --rm -T updater selftest >/dev/null 2>&1 || rc=$?
  if [ "$rc" = 4 ]; then echo "Automatic updates are off: this release is not signed yet."; return; fi
  if [ "$rc" != 0 ] || ! upd 120 up -d >/dev/null 2>&1; then echo "$upd_later"; return; fi
  echo "Automatic updates are on. New versions go in at night, when nobody is watching
or recording, and are sent back by themselves if they do not work.
To switch that off: EMERALD_UPDATES=off in .env"
}

updates="${EMERALD_UPDATES:-$(env_get EMERALD_UPDATES)}"
case "$updates" in
  off|OFF|0|no|false) updates=off ;;
  '') if [ -z "$installed" ]; then updates=on; fi ;;
  *) updates=on ;;
esac
if [ -n "$updates" ]; then env_set EMERALD_UPDATES "$updates"; fi
case "$updates" in
  on)
    echo "→ Setting up automatic updates"
    updates_help=$(set_up_updates) || updates_help=$upd_later ;;
  off)
    if [ -f "$upd_file" ] && [ -n "$(env_get EMERALD_DIR)" ]; then upd 120 down >/dev/null 2>&1 || true; fi
    updates_help="Automatic updates are off. To switch them on: EMERALD_UPDATES=on sh install.sh" ;;
  *) updates_help="This server can keep itself up to date. To switch that on, run this
installer again with EMERALD_UPDATES=on." ;;
esac

version=$(docker compose -f "$compose_file" exec -T "$svc" printenv EEX_RELEASE </dev/null 2>/dev/null || true)
# How the last automatic update ended, from the updater's own report.
if [ -s updates/status.json ]; then
  last() { sed -n "/^  \"last\": {/,/^  }/s/^    \"$1\": \"\(.*\)\",\{0,1\}\$/\1/p" updates/status.json; }
  case "$(last result)" in
    applied) updates_help="$updates_help
Last update: $(last version) went in." ;;
    sent_back) updates_help="$updates_help
Last update: $(last version) did not work and was sent back." ;;
  esac
fi

port=$(env_get EMERALD_PORT)
cat <<DONE

✔ The Emerald Exchange${version:+ $version} is running. Open:

    http://localhost:${port:-3001}

  (from another device: http://<this machine's address>:${port:-3001})

Your library at $media is being scanned now; titles appear as they are found.

$owner_help

$updates_help

Optional extras live in .env (TMDB, requests, live TV).
DONE

if [ "$remote" = 0 ]; then
  echo "To watch away from home too, run this installer again with EMERALD_REMOTE=1."
  exit 0
fi

# ── away from home (Tailscale) ──────────────────────────────────────────────
# From here on nothing fails the install: the server is already running.
dc="docker compose -f $compose_file"
echo
echo "→ Setting up away-from-home access (Tailscale)"
if ! grep -q TS_AUTH_ONCE "$compose_file"; then
  echo "  Your $compose_file is from an older release without this step. Move it"
  echo "  aside (keep .env) and run the installer again with EMERALD_REMOTE=1."
  exit 0
fi
if ! bounded 300 docker compose -f "$compose_file" up -d tailscale; then
  echo "  Could not start it yet; the server itself is running. To try again:"
  echo "    $dc up -d"
  exit 0
fi

# Top-level "$1" in the (indented) status JSON.
field() { printf '%s\n' "$status" | sed -n "s/^  \"$1\": \"\(.*\)\",\{0,1\}\$/\1/p"; }

wait_s="${EMERALD_REMOTE_WAIT:-180}"
case "$wait_s" in *[!0-9]*|'') wait_s=180 ;; esac
deadline=$(( $(date +%s) + wait_s ))
shown=""; no_https=0; state=""; status=""
while :; do
  status=$(bounded 10 docker compose -f "$compose_file" exec -T tailscale tailscale status --json 2>/dev/null || true)
  state=$(field BackendState)
  link=$(field AuthURL)
  if [ "$state" = Running ]; then
    name=$(printf '%s\n' "$status" | sed -n 's/^    "DNSName": "\(.*\)\.",$/\1/p' | head -n1)
    cert=$(printf '%s\n' "$status" | sed -n '/^  "CertDomains": \[/{n;s/^ *"\(.*\)".*/\1/p;}')
    if [ -n "$cert" ]; then
      cat <<DONE

✔ Away from home, open:

    https://$cert

On the phone, install the Tailscale app and sign in with the same Tailscale
account first. Only your own devices can reach this address; no port is open.
The very first visit can take a little longer (the certificate is made then).
Tailscale signs a device out after 180 days: to keep this server signed in,
choose "Disable key expiry" for it at https://login.tailscale.com/admin/machines
DONE
      exit 0
    fi
    # The certificate name arrives with the network map; ask a few times.
    no_https=$((no_https + 1))
    if [ "$no_https" -ge 3 ]; then
      [ -n "$name" ] || name="<the name that page shows for this server>"
      cat <<DONE

→ Signed in. One setting left to switch on. Open

    https://login.tailscale.com/admin/dns

  and press "Enable HTTPS" under "HTTPS Certificates" (with "MagicDNS" on, on
  the same page). Then, on a phone with the Tailscale app signed in, open:

    https://$name

  Nothing to run again here; the server picks the setting up by itself.
DONE
      exit 0
    fi
  elif [ "$state" = NeedsMachineAuth ]; then
    if [ "$shown" != approve ]; then
      shown=approve
      echo
      echo "→ Your Tailscale network approves new devices by hand. Approve this server at"
      echo "    https://login.tailscale.com/admin/machines"
    fi
  elif [ -n "$link" ] && [ "$link" != "$shown" ]; then
    shown=$link
    echo
    if [ -n "$(env_get TS_AUTHKEY)" ]; then
      echo "  Tailscale did not accept the auth key in .env (used, expired or mistyped)."
    fi
    cat <<DONE
→ One tap to finish. Open this link on your phone or computer and sign in to
  Tailscale (a free account is enough):

    $link
DONE
    # No terminal, no one to wait for: the link stays good without us.
    if [ ! -t 1 ] && [ -z "${EMERALD_REMOTE_WAIT:-}" ]; then break; fi
    echo
    echo "  Waiting up to $wait_s seconds. Ctrl-C is safe: the link keeps working."
    deadline=$(( $(date +%s) + wait_s ))
  fi
  [ "$(date +%s)" -lt "$deadline" ] || break
  sleep 1
done

echo
if [ -n "$shown" ]; then
  echo "  Afterwards your address is shown by running the installer again, or by:"
  echo "    $dc exec tailscale tailscale serve status"
else
  echo "  Remote access is not ready yet; the server itself is running. It keeps trying."
  echo "  To see where it is, or the link to sign in with:"
  echo "    $dc exec tailscale tailscale status"
fi
exit 0
