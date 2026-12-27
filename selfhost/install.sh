#!/bin/sh
# The Emerald Exchange — self-host installer (plan 006 Phase 5).
# Requires a published self-host release bundle. To run a checkout before
# the first signed bundle is available, see "Build from source" in README.md.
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
#   EMERALD_UPDATES   on: new installs update when idle during quiet hours,
#                       then at any idle hour after 3 days behind. After 7 days
#                       a quiet-hour restart can interrupt playback or recording.
#                       Existing installs opt in with `on`.
#                     off: it does not (also: EMERALD_UPDATES=off in .env)
#   EMERALD_PULL=0    do not pull (images you built or loaded yourself)
#   EMERALD_START=0   bootstrap only; start later with `docker compose up -d`
#   EMERALD_REGISTRY / EMERALD_TAG (services) or EMERALD_IMAGE (one)
#                     use other images; recorded in .env
#   EMERALD_SOURCE    a local folder holding the bundle files, instead of
#                     fetching them from GitHub
#
# POSIX sh; needs curl or wget, and docker (without a recent compose plugin it
# uses one from a container).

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

die() { echo "ERROR: $*" >&2; exit 1; }

download_failed() {
  rm -f "$1.part"
  url="$RAW/${1#.}"
  if [ "$2" = 404 ]; then
    die "could not get $url (HTTP 404). The $VERSION release bundle is missing or incomplete.
Check $REPO_URL/releases for a signed bundle, or build from source at $REPO_URL#build-from-source."
  fi
  die "could not get $1 from $url. Check the connection and free disk space, then run this again."
}

fetch() {
  # $1 file name → ./$1, whole or not at all: half a file would be taken for the
  # real one by the next run.
  # Release assets cannot start with a dot: .env.example is published as env.example.
  if [ -n "${EMERALD_SOURCE:-}" ]; then
    cp "$EMERALD_SOURCE/$1" "$1.part"
  elif command -v curl >/dev/null 2>&1; then
    http_code=$(curl -fsSL --connect-timeout 15 --max-time 60 --retry 4 --retry-max-time 30 -w '%{http_code}' "$RAW/${1#.}" -o "$1.part") || download_failed "$1" "$http_code"
  elif command -v wget >/dev/null 2>&1; then
    response=$(wget -S -O "$1.part" "$RAW/${1#.}" 2>&1) || {
      case "$response" in
        *" 404 "*) download_failed "$1" 404 ;;
        *) download_failed "$1" "" ;;
      esac
    }
  else die "need curl or wget"
  fi && [ -s "$1.part" ] && chmod 644 "$1.part" && mv "$1.part" "$1" || {
    rm -f "$1.part"
    die "could not get $1. Check the bundle files, folder permissions and free disk space, then run this again."
  }
}

# Git Bash on Windows rewrites any argument that looks like a unix path, the
# /data/claim-code inside the container included.
export MSYS_NO_PATHCONV=1

# ── Docker: where some systems keep it, and with sudo where it needs it ──
docker_name=docker
if ! command -v docker >/dev/null 2>&1; then
  for d in /usr/local/bin /opt/homebrew/bin "${HOME:-}/.docker/bin" "${HOME:-}/.orbstack/bin" \
    /Applications/Docker.app/Contents/Resources/bin /var/packages/*/target/usr/bin \
    /share/*/.qpkg/container-station/bin; do
    if [ -x "$d/docker" ]; then PATH="$PATH:$d"; export PATH; docker_name="$d/docker"; break; fi
  done
fi
command -v docker >/dev/null 2>&1 || die "docker is required. Install it (https://docs.docker.com/get-docker/), or on a NAS its container app from the package store, then run this again."
docker_bin=$(command -v docker)
as_root=""
docker() { $as_root "$docker_bin" "$@"; }
if ! why=$(docker version 2>&1); then
  case "$why" in
    *"ermission denied"*)
      if [ "$(id -u)" != 0 ] && command -v sudo >/dev/null 2>&1; then
        echo "→ Docker needs administrator rights here; using sudo (it may ask for your password)"
        as_root=sudo
      fi ;;
  esac
  why=$(docker version 2>&1) || {
    printf '%s\n' "$why" | tail -n 2 >&2
    case "$why" in
      *"ermission denied"*) die "you may not use Docker as this user. Run this again as an administrator (root)." ;;
      *) die "Docker is installed but not answering. Start it (on a Mac or PC: open Docker Desktop), then run this again." ;;
    esac
  }
fi

# A second server beside the first would start empty: point to the one there is.
if [ -z "${COMPOSE_PROJECT_NAME:-}" ]; then
  for c in emerald emerald-backend; do
    was=$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project.working_dir"}}' "$c" 2>/dev/null) || continue
    here=$(pwd)
    if [ -n "$was" ] && [ "${was##*[/\\]}" != "${here##*/}" ]; then
      die "this machine already has an Emerald server, installed from the folder $was. Nothing was changed. Go to that folder (cd \"$was\") and run this again there."
    fi
  done
fi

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

# Asking a five-container folder for one container moves it: the data and the
# sign-ins come along (see "the move" below). There is no way back the other
# way, except that the old volumes are kept.
moving=0
if [ "$installed" = services ] && [ "$bundle" = one ]; then
  moving=1
elif [ -n "$installed" ] && [ "$installed" != "$bundle" ]; then
  cat >&2 <<DONE
ERROR: this folder already holds a server installed with EMERALD_BUNDLE=$installed.
       EMERALD_BUNDLE=$bundle would start a second, empty server beside it, so
       nothing was changed. Run again without EMERALD_BUNDLE to keep the server
       you have, or use a new, empty folder for a separate one.
DONE
  exit 1
fi
# Version 0.9 checked its health with node, which today's images do not have, and
# lacks settings they need: with its compose file they never start.
if [ "$bundle" = services ] && grep -q '"node", "-e"' docker-compose.yml 2>/dev/null; then
  cat >&2 <<DONE
ERROR: this folder holds version 0.9, whose docker-compose.yml cannot run today's
       server. Nothing was changed. Run this again with EMERALD_BUNDLE=one to
       move everything (library, people, sign-ins, live TV) into one container;
       your old data stays where it is as a backup.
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
  # exec: the process to stop is then the command, not a shell waiting for it.
  run="exec"; "$@" </dev/null &
  cmd=$!; run=""
  ( sleep "$limit" & nap=$!; trap 'kill "$nap"' TERM; wait "$nap" && kill "$cmd" ) >/dev/null 2>&1 &
  dog=$!
  rc=0; wait "$cmd" || rc=$?
  kill "$dog" 2>/dev/null || true
  return "$rc"
}

# Current value of a key in .env ('' when absent or blank).
env_get() { grep -E "^$1=" .env | tail -n1 | cut -d= -f2- || true; }
# Set a key in .env, replacing any earlier line for it. The new file is complete
# before it replaces the old one: a full disk must not cost you your secrets.
env_set() {
  { grep -vE "^$1=" .env || [ $? = 1 ]; } > .env.tmp && printf '%s=%s\n' "$1" "$2" >> .env.tmp && mv .env.tmp .env || {
    rm -f .env.tmp
    die "could not write .env in $(pwd). Is the disk full, or the folder read-only?"
  }
}
# A folder name as docker compose reads it from .env: spaces, $ and # need
# quotes there. (Older releases misread \" inside double quotes, all of them
# misread ' inside single quotes.)
env_quote() {
  case "$1" in
    *[!A-Za-z0-9_/.:,@%+=-]*) ;;
    *) printf '%s' "$1"; return ;;
  esac
  case "$1" in
    *"'"*) printf '"%s"' "$(printf '%s' "$1" | sed 's/[\\"$]/\\&/g')" ;;
    *) printf "'%s'" "$1" ;;
  esac
}
env_unquote() {
  case "$1" in
    "'"*"'") v=${1#?}; printf '%s' "${v%?}" ;;
    '"'*'"') v=${1#?}; printf '%s' "${v%?}" | sed 's/\\\(.\)/\1/g' ;;
    *) printf '%s' "$1" ;;
  esac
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
# Sets $media to the folder meant by "$1", as an absolute path; false when there
# is no such folder.
find_media() {
  media=$1
  # Dragged into a terminal, a folder arrives quoted or with \ before each space.
  case "$media" in
    "'"*"'"|'"'*'"') media=${media#?}; media=${media%?} ;;
    *) [ -d "$media" ] || { v=$(printf '%s' "$media" | sed 's/\\\([^A-Za-z0-9]\)/\1/g'); [ ! -d "$v" ] || media=$v; } ;;
  esac
  # shellcheck disable=SC2088
  case "$media" in
    "~"|"~/"*) media="${HOME:-}${media#?}" ;;
    # A Windows path typed into WSL.
    [A-Za-z]:[/\\]*) if command -v wslpath >/dev/null 2>&1; then media=$(wslpath -u "$media"); fi ;;
  esac
  [ -d "$media" ] || return 1
  # docker needs an absolute path; on Windows (Git Bash) one like C:/Users.
  if command -v cygpath >/dev/null 2>&1; then media=$(cygpath -am "$media")
  else case "$media" in /*) ;; *) media=$(cd "$media" && pwd) ;; esac
  fi
}
media="${1:-${MEDIA_PATH:-}}"
[ -n "$media" ] || media=$(env_unquote "$(env_get MEDIA_PATH)")
if [ -n "$media" ]; then
  # With Docker on another machine the folder is there, not here.
  find_media "$media" || case "${DOCKER_HOST:-}" in
    tcp:*|ssh:*) ;;
    *) die "there is no folder $media on this machine. Check the spelling, and that its drive is connected; then run this again with the right one." ;;
  esac
# Piped from curl, stdin is the script: ask the terminal itself. (Without one
# /dev/tty is there and looks writable, but does not open.)
elif (: < /dev/tty > /dev/tty) 2>/dev/null; then
  while :; do
    printf "→ Folder with your movies and shows (e.g. /srv/media): " > /dev/tty
    IFS= read -r media < /dev/tty || { media=""; break; }
    [ -n "$media" ] || continue
    if find_media "$media"; then break; fi
    echo "  There is no folder $media; try again." > /dev/tty
  done
fi
if [ -z "$media" ]; then
  echo "ERROR: no media folder given. Run again with it as the argument:" >&2
  echo "         sh install.sh /path/to/media" >&2
  exit 1
fi
if [ "$(env_get MEDIA_PATH)" != "$(env_quote "$media")" ]; then
  env_set MEDIA_PATH "$(env_quote "$media")"
fi

# Image overrides given in the environment are recorded, so a later plain
# `docker compose up -d` uses the same images.
for key in EMERALD_REGISTRY EMERALD_TAG EMERALD_IMAGE EMERALD_PORT; do
  eval "val=\${$key:-}"
  if [ -n "$val" ]; then env_set "$key" "$val"; fi
done
# Plain `docker compose ...` in this folder then means the chosen bundle.
if [ "$bundle" = one ] && [ "$moving" = 0 ]; then env_set COMPOSE_FILE "$compose_file"; fi
# An unpacked release holds both compose files, and the updater does not guess.
if [ "$bundle" = services ] && [ -f docker-compose.one.yml ] && [ -z "$(env_get COMPOSE_FILE)" ]; then
  env_set COMPOSE_FILE "$compose_file"
fi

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

# ── docker compose: the one here if it can run this bundle, else a current one
# in a container. Unraid has none, older NAS systems have one from before
# `up --wait` or one that cannot read the file. ──
# Its stdin is always empty: ours may be the rest of this script (curl | sh).
run="" # set by bounded, below
if docker compose up --help 2>/dev/null | grep -q -- '--wait' &&
  docker compose -f "$compose_file" config >/dev/null 2>&1; then
  dc="${as_root:+$as_root }$docker_name compose"
  # sudo keeps no variables of ours, so env sets this one.
  compose() { $run $as_root env COMPOSE_PROFILES="$other_profiles" "$docker_bin" compose -f "$compose_file" "$@" </dev/null; }
else
  echo "→ No docker compose here that can do this; using one from a container (compose.sh)"
  dc="${as_root:+$as_root }sh compose.sh"
  cat > compose.sh <<'SH'
#!/bin/sh
# docker compose for this folder, for systems without a recent one of their own.
# Written by install.sh. Use it like the real one: sh compose.sh logs --tail 50
cd "$(dirname "$0")" || exit 1
command -v docker >/dev/null 2>&1 || PATH="$PATH:@DOCKER_DIR@"
sock=/var/run/docker.sock
case "${DOCKER_HOST:-}" in unix://*) sock=${DOCKER_HOST#unix://} ;; esac
tty=-i; [ ! -t 0 ] || [ ! -t 1 ] || tty=-it
exec docker run --rm $tty ${COMPOSE_PROFILES+-e "COMPOSE_PROFILES=$COMPOSE_PROFILES"} \
  ${COMPOSE_PROJECT_NAME:+-e "COMPOSE_PROJECT_NAME=$COMPOSE_PROJECT_NAME"} \
  -v "$sock:/var/run/docker.sock" -v "$PWD:$PWD" -w "$PWD" \
  docker/compose-bin:v2.32.4 /docker-compose "$@"
SH
  v=$(sed "s|@DOCKER_DIR@|${docker_bin%/*}|" compose.sh) && printf '%s\n' "$v" > compose.sh
  compose() { $run $as_root env PATH="$PATH" COMPOSE_PROFILES="$other_profiles" sh compose.sh -f "$compose_file" "$@" </dev/null; }
  why=$(compose config 2>&1 >/dev/null) || {
    printf '%s\n' "$why" | tail -n 3 >&2
    die "docker compose cannot read this folder's $compose_file and .env (or could not be downloaded); the line above says why."
  }
fi

if [ "${EMERALD_PULL:-1}" != 0 ]; then
  echo "→ Pulling images (multi-arch, from GHCR)"
  compose pull ||
    echo "WARN: could not download the newest version; trying with what is already on this machine" >&2
fi

if [ "${EMERALD_START:-1}" = 0 ]; then
  cat <<DONE

✔ Bootstrap complete. Start the server with:

    $dc -f $compose_file up -d
DONE
  exit 0
fi

# What the updater reports, for the server to show: written there, read here.
[ -d updates ] || mkdir updates
chmod 755 updates 2>/dev/null || true

echo "→ Starting (waits until the server is healthy)"
if [ "$bundle" = one ]; then svc=emerald; code_file=/data/claim-code; media_svc=emerald
else svc=backend; code_file=/app/data/claim-code; media_svc="media-core"
fi

# ── the move: five containers' data into the one container's volume. Everything
# is copied while both are stopped, the server database last, so a move that was
# cut short is simply done again; the old volumes are never written to. ──
old_ones="emerald-tailscale emerald-iptv emerald-recommender emerald-transcoder emerald-media-core emerald-backend"
if [ "$moving" = 1 ]; then
  vol() { docker inspect -f "{{range .Mounts}}{{if eq .Destination \"$2\"}}{{.Name}}{{end}}{{end}}" "$1" 2>/dev/null || true; }
  from=$(vol emerald-backend /app/data)
  library_from=$(vol emerald-media-core /data)
  [ -n "$from" ] && [ -n "$library_from" ] ||
    die "the five containers of this folder are gone, so their data cannot be found. Start them once more (docker compose -f docker-compose.yml up -d), then run this again."
  tv_from=$(vol emerald-iptv /data); taste_from=$(vol emerald-recommender /data)
  echo "→ Moving your server into one container (the old data stays as a backup)"
  compose up --no-start "$svc" >/dev/null 2>.install.log && id=$(compose ps -aq "$svc") && [ -n "$id" ] || {
    tail -n 5 .install.log >&2; rm -f .install.log
    die "could not prepare the one container; the old server was not touched."
  }
  image=$(docker inspect -f '{{.Config.Image}}' "$id")
  docker stop $old_ones >/dev/null 2>&1 || true
  # The secrets go in on stdin: they keep everyone signed in, and must not show
  # up on a command line.
  for key in SESSION_SECRET STREAM_TOKEN_SECRET DEVICE_TOKEN_SECRET INTERNAL_PRINCIPAL_SECRET RECOMMENDER_EVENT_SECRET; do
    v=$(env_get "$key"); [ -z "$v" ] || printf '%s=%s\n' "$key" "$(env_unquote "$v")"
  done | docker run --rm -i --network none --user 0:0 --volumes-from "$id" --entrypoint sh \
    -v "$from:/old/1:ro" ${taste_from:+-v "$taste_from:/old/2:ro"} -v "$library_from:/old/3:ro" ${tv_from:+-v "$tv_from:/old/4:ro"} \
    "$image" -c 'set -e
      [ ! -e /data/server.db ] || { echo "the one container already has data of its own" >&2; exit 1; }
      find /data -mindepth 1 -delete
      mkdir /data/.move; cd /data/.move
      for d in /old/*; do
        for f in "$d"/*; do
          case "${f##*/}" in hf-cache|"*") ;; *) cp -a "$f" . ;; esac
        done
      done
      cat > secrets.env; chmod 600 secrets.env
      [ -s server.db ] || { echo "no server.db in the old data" >&2; exit 1; }
      chown -R 10001:10001 .; sync
      for f in *; do [ "$f" = server.db ] || mv "$f" ..; done
      mv server.db ..; cd ..; rmdir .move' 2>.install.log || {
    tail -n 5 .install.log >&2; rm -f .install.log
    docker start $old_ones >/dev/null 2>&1 || true
    die "the move did not work (the line above says why). Your old server is running again, unchanged."
  }
  rm -f .install.log
  env_set COMPOSE_FILE "$compose_file"
  env_set EMERALD_USER ""
  docker rm $old_ones >/dev/null 2>&1 || true
fi

port=$(env_get EMERALD_PORT)
# A new server moves aside when another program has port 3001. One that has run
# before stays where your devices know it.
[ -n "$port" ] || [ -n "$(compose ps -aq "$svc" 2>/dev/null)" ] || port=auto
start() {
  while ! compose up -d --wait 2>.install.log; do
    if grep -qE 'port is already allocated|address already in use|ports are not available|Only one usage of each socket' .install.log; then
      if [ "$port" = auto ]; then try=3002; else try=$((${try:-9999} + 1)); fi
      [ "$try" -gt 3020 ] || {
        port=$try
        echo "  Port $((try - 1)) is used by another program here; trying $try"
        env_set EMERALD_PORT "$try"
        continue
      }
      why="port $(env_get EMERALD_PORT | grep . || echo 3001) is used by another program here. Stop that one, or pick another: EMERALD_PORT=3002 sh install.sh"
    elif grep -qi 'no space left on device' .install.log; then
      why="the disk Docker uses is full. Free some space (\`docker system df\` shows what Docker holds), then run this again."
    elif grep -qiE 'mounts denied|not shared from the host|file sharing' .install.log; then
      why="Docker may not use $media. In Docker Desktop open Settings, Resources, File sharing, add it, then run this again."
    elif grep -q 'is already in use by container' .install.log; then
      why="another container on this machine already has a name this server needs (the line above says which). Remove or rename it, then run this again."
    else
      why="the server did not become healthy. Look at:
         $dc -f $compose_file ps
         $dc -f $compose_file logs --tail 50"
    fi
    tail -n 5 .install.log >&2; rm -f .install.log
    die "$why"
  done
  rm -f .install.log
}

# ── can the server read the films? It runs as its own user, and a NAS folder is
# often closed to strangers: the library would just stay empty. Look with the
# server's own eyes before it starts, and if it cannot, find the user that can. ──
# Prints "<readable> <not readable> <uid:gid of the first one not readable>".
look='cd /media 2>/dev/null || { echo "0 1 $(stat -c %u:%g /media)"; exit; }
skip="-name .?* -o -name @* -o -name #* -o -name \$* -o -name lost+found -o -name System*Volume*"
set -f
{ timeout 5 find . -maxdepth 2 \( $skip \) -prune -o -type d ! \( -readable -executable \) -print 2>/dev/null
  timeout 5 find . -maxdepth 4 \( $skip \) -prune -o -type f -size +100k -print 2>/dev/null | head -n 200
} | { ok=0; bad=0; who=
  while IFS= read -r f; do
    if [ -r "$f" ]; then ok=$((ok + 1)); else bad=$((bad + 1)); [ -n "$who" ] || who=$(stat -c %u:%g "$f"); fi
  done; echo "$ok $bad $who"; }'
look_as() { # user, then the shell command
  docker run --rm --network none --cap-drop ALL $filter --user "$1" --volumes-from "$id" --entrypoint sh "$image" -c "$2" </dev/null 2>/dev/null || true
}
seen=""; unread=0; filter=""; user=$(env_get EMERALD_USER); user=${user:-10001:10001}
if compose up --no-start "$media_svc" >/dev/null 2>&1 && id=$(compose ps -aq "$media_svc" 2>/dev/null) && [ -n "$id" ]; then
  image=$(docker inspect -f '{{.Config.Image}}' "$id")
  [ "$bundle" = one ] || user=$(docker inspect -f '{{.Config.User}}' "$id" | grep . || docker image inspect -f '{{.Config.User}}' "$image")
  # Docker before 20.10.10 (Synology DSM 7.0 and 7.1 have 20.10.3) filters system
  # calls it is too old to know, and no program in a current image can start a
  # thread. The filter has to go there. Any command that starts one tells.
  if grep -q EMERALD_SECURITY_OPT "$compose_file"; then
    old=$(env_get EMERALD_SECURITY_OPT); new=""
    case "$(docker version --format '{{.Server.Version}}')" in
      1[0-9].*|20.*) case "$(look_as "$user" 'emerald --reset-password 2>&1')" in *"spawn worker thread"*) new=seccomp=unconfined ;; esac ;;
    esac
    [ -z "$new" ] || { filter="--security-opt $new"; echo "→ This Docker is from before October 2021; switching its system call filter off for this server"; }
    [ "$old" = "$new" ] || env_set EMERALD_SECURITY_OPT "$new"
  fi
  seen=$(look_as "$user" "$look")
fi
case "$seen" in *" 0 "|"") ;; *) unread=1 ;; esac
if [ "$unread" = 1 ] && [ "$bundle" = one ] && grep -q EMERALD_USER "$compose_file"; then
  owner=${seen##* }
  for user in "10001:${owner#*:}" "$owner" "${SUDO_UID:-$(id -u)}:${SUDO_GID:-$(id -g)}" 0:0; do
    now=$(look_as "$user" "$look")
    case "$now" in *" 0 ") ;; *) continue ;; esac
    # root only for a folder nobody else can read, not for one locked corner.
    [ "$user" != 0:0 ] || [ "${seen%% *}" = 0 ] || continue
    echo "→ Your media folder is closed to other users; running the server as user $user, which can read it"
    compose stop "$svc" >/dev/null 2>&1
    # Not empty any more, or Docker hands the volume back to the image's user.
    docker run --rm --network none --user 0:0 --volumes-from "$id" --entrypoint sh "$image" \
      -c "touch /data/.user && chown -R $user /data" </dev/null
    env_set EMERALD_USER "$user"
    unread=0; seen=$now
    break
  done
fi

start

# The claim code, straight from the server's data volume. None when the server
# already has an owner (a re-run, or ADMIN_SUBS).
code=$(compose exec -T "$svc" cat "$code_file" 2>/dev/null || true)
if [ -n "$code" ]; then
  owner_help="Make yourself the owner: enter this one-time code there and choose a name
and password.

    $code

It changes every hour, after 5 wrong guesses and on restart. To see the
current one: $dc -f $compose_file exec $svc cat $code_file"
else
  owner_help="This server already has an owner. Sign in to invite your household."
fi
if [ "$moving" = 1 ]; then
  owner_help="Everything moved: open the same address as before; browsers and apps that were
signed in still are. The old data is kept in the volumes
$from, $library_from${taste_from:+, $taste_from}${tv_from:+, $tv_from}.
Once you are happy with the new server, \`docker volume rm\` frees their space."
  people=$(compose exec -T "$svc" emerald --passkey-passwords 2>/dev/null || true)
  if [ -n "$people" ]; then
    owner_help="$owner_help

Passkeys are no longer used. These people signed in with one, so hand each their
name and password (shown only this once):

$people"
  fi
fi

library="Your library at $media is being scanned now; titles appear as they are found."
if [ "$unread" = 1 ]; then
  library="WARNING: the server may not read everything in $media, so titles will be missing.
Give all users read access to that folder (on a NAS: its shared folder
permissions; elsewhere: chmod -R a+rX), then run this again."
elif [ "${seen%% *}" = 0 ]; then
  if [ -n "$(ls "$media" 2>/dev/null | head -n 1)" ] &&
    [ -z "$(look_as "$user" 'ls /media')" ]; then
    library="WARNING: Docker shows the server an empty folder instead of $media.
Share that folder with Docker (Docker Desktop: Settings, Resources, File
sharing), then run this again."
  else
    library="WARNING: there are no films in $media yet. Put some there, then press
\"Look again\" under Movies in the app. If they are somewhere else, run this
again with that folder."
  fi
fi

# ── automatic updates: a second small container (docker-compose.updater.yml
# says what it may and may not do). Nothing here can fail the install. ──
upd_file=docker-compose.updater.yml
# The updater's own project, through whichever compose this machine uses.
upd() (
  limit=$1; shift; compose_file=$upd_file
  bounded "$limit" compose -p "${EMERALD_UPDATER_PROJECT:-emerald-updater}" "$@"
)
upd_later="Automatic updates could not be set up just now; the server itself is fine.
To try again, run this installer again."

check_updater_state_dir() {
  if [ -L .updater ]; then
    echo "Automatic updates were not started because .updater is a symbolic link. The server itself is fine.
Move or remove .updater, then run this installer again."
    return 1
  fi
  if [ -e .updater ] && [ ! -d .updater ]; then
    echo "Automatic updates were not started because .updater exists and is not a folder. The server itself is fine.
Move or remove .updater, then run this installer again."
    return 1
  fi
}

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
  # Only a local Unix socket can be mounted. Docker Desktop translates the
  # Mac's socket path for containers, but a Mac can also target a remote daemon.
  sock="${DOCKER_HOST:-$(docker context inspect --format '{{.Endpoints.docker.Host}}' </dev/null 2>/dev/null || true)}"
  case "$sock" in
    ''|unix:///var/run/docker.sock|unix:///run/docker.sock) ;;
    unix://*) [ "$(uname -s)" = Darwin ] || env_set EMERALD_DOCKER_SOCK "${sock#unix://}" ;;
    *) echo "Automatic updates are off: Docker runs on another machine."; return ;;
  esac
  check_updater_state_dir || return 0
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
  if [ "$rc" != 0 ]; then echo "$upd_later"; return; fi
  # Pre-create .updater as the invoking user (umask 077 -> 0700) before the
  # root updater starts, so the user owns the state folder and can maintain it.
  check_updater_state_dir || return 0
  created_updater_dir=0
  if [ ! -d .updater ]; then
    if ! mkdir .updater 2>/dev/null; then
      echo "Automatic updates were not started because the .updater folder could not be created. The server itself is fine.
Check folder permissions and free disk space, then run this installer again."
      return
    fi
    created_updater_dir=1
  fi
  if ! upd 120 up -d >/dev/null 2>&1; then
    if [ "$created_updater_dir" = 1 ]; then rmdir .updater 2>/dev/null || true; fi
    echo "$upd_later"; return
  fi
  echo "Automatic updates are on. Updates normally wait for quiet hours with nobody
watching or recording. After 3 days behind, any idle hour works.
After 7 days behind, an update during quiet hours can interrupt playback or recording.
If the new version fails to start, the previous version is restored.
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

version=$(compose exec -T "$svc" printenv EEX_RELEASE 2>/dev/null || true)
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

The Emerald Exchange${version:+ $version} is running. Open:

    http://localhost:${port:-3001}

  (from another device: http://<this machine's address>:${port:-3001})

$library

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
dc="$dc -f $compose_file"
echo
echo "→ Setting up away-from-home access (Tailscale)"
other_profiles=$(env_get COMPOSE_PROFILES)
if ! grep -q TS_AUTH_ONCE "$compose_file"; then
  echo "  Your $compose_file is from an older release without this step. Move it"
  echo "  aside (keep .env) and run the installer again with EMERALD_REMOTE=1."
  exit 0
fi
if ! bounded 300 compose up -d tailscale; then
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
  status=$(bounded 10 compose exec -T tailscale tailscale status --json 2>/dev/null || true)
  state=$(field BackendState)
  link=$(field AuthURL)
  if [ "$state" = Running ]; then
    name=$(printf '%s\n' "$status" | sed -n 's/^    "DNSName": "\(.*\)\.",$/\1/p' | head -n1)
    cert=$(printf '%s\n' "$status" | sed -n '/^  "CertDomains": \[/{n;s/^ *"\(.*\)".*/\1/p;}')
    if [ -n "$cert" ]; then
      cat <<DONE

Away from home, open:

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
