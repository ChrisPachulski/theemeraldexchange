#!/usr/bin/env bash
# Automatic updates, end to end: the real installer, the real updater
# container, real Docker. Everything a household gets, except that GitHub is a
# file server on this machine, GHCR a registry on this machine, and the release
# key a throwaway one.
#
# What it proves, in order:
#   install    install.sh sets the updater up; a server with an owner and a film
#   wait       a release that arrives while a film is streaming waits for its end
#   good       ... and then goes in; the updater replaces itself as well
#   refused    a tampered list, a forged one, an older version, an expired one,
#              and any release at all while EMERALD_UPDATES=off
#   broken     a version that renames the tables the old one needs and never
#              answers is sent back, databases included
#   kill       kill -9 of the updater and of the server in the middle of a
#              switch, and again in the middle of a go-back
# After every step the owner is still signed in, the film streams and the place
# in it is remembered. Downtime is measured from outside, every 50 ms.
#
# Usage: tests/self-update/run.sh [--server IMAGE] [--updater IMAGE] [--power-cut] [--keep]
#   --server    a one-container image that knows `emerald --busy`
#               (default emerald-current:local; docker build --target emerald .)
#   --updater   an updater image (default: built from crates/updater/Dockerfile)
#   --power-cut do it all on a second Docker inside a (privileged) container, and
#               for "kill" kill that whole machine, Docker included, and start
#               it again. Slower by the time it takes to copy the images in.
# Needs docker with compose, python3, openssl. Removes all it made. ~3 minutes.
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$HERE/../.." && pwd)
SERVER=emerald-current:local UPDATER="" KEEP=0 POWER=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --server) SERVER="$2"; shift 2 ;;
    --updater) UPDATER="$2"; shift 2 ;;
    --power-cut) POWER=1; shift ;;
    --keep) KEEP=1; shift ;;
    -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

WORK=$(mktemp -d "${TMPDIR:-/tmp}/emerald-update.XXXXXX"); chmod 755 "$WORK"
ID="eexupd$(basename "$WORK" | tr -dc 'A-Za-z0-9' | tail -c 6 | tr '[:upper:]' '[:lower:]')"
HOME_DIR="$WORK/$ID"          # the household's install folder = its project name
UPD="$ID-updater"             # the updater's project
JAR="$WORK/cookie" PROBE="$WORK/probe.log" PIDS=() TAGS=()
T0=$SECONDS
say() { printf '[self-update %3ds] %s\n' $((SECONDS - T0)) "$*"; }
die() { say "FAILED: $*"; exit 1; }
lab() { python3 -I "$HERE/lab.py" "$@"; }

host_docker() { env -u DOCKER_HOST docker "$@"; }
cleanup() {
  local rc=$?; set +e
  if [[ $rc -ne 0 ]]; then
    echo "── updater ──"; docker logs --tail 40 "$UPD-updater-1" 2>&1
    echo "── server ──"; docker logs --tail 15 "$ID" 2>&1 | grep -v 'claim code'
    echo "── journal ──"; cat "$HOME_DIR/.updater/state.json" 2>/dev/null
  fi
  [[ ${#PIDS[@]} -eq 0 ]] || kill "${PIDS[@]}" 2>/dev/null
  if [[ "$KEEP" == 1 ]]; then echo "kept: $WORK ($ID)"; exit $rc; fi
  # Only what carries this run's name; the updater first, or it would heal the rest.
  docker ps -aq --filter "name=^$UPD" | xargs -r docker rm -f >/dev/null 2>&1
  docker ps -aq --filter "name=^$ID" | xargs -r docker rm -fv >/dev/null 2>&1
  docker volume ls -q --filter "name=^${ID}_" | xargs -r docker volume rm >/dev/null 2>&1
  docker network ls -q --filter "name=^${ID}" | xargs -r docker network rm >/dev/null 2>&1
  [[ ${#TAGS[@]} -eq 0 ]] || docker image rm "${TAGS[@]}" >/dev/null 2>&1
  [[ -z "${REG:-}" ]] || docker images --digests --format '{{.Repository}}@{{.Digest}}' | grep "^$REG/" | xargs -r docker image rm >/dev/null 2>&1
  [[ "$POWER" == 0 ]] || host_docker rm -fv "$ID-machine" >/dev/null 2>&1
  [[ "$POWER" == 0 || ${#TAGS[@]} -eq 0 ]] || host_docker image rm "$ID-updater:base" >/dev/null 2>&1
  rm -rf "$WORK"
  [[ $rc -eq 0 ]] && echo "[self-update] PASSED in $((SECONDS - T0))s, cleaned up" || echo "[self-update] FAILED (exit $rc), cleaned up"
  exit $rc
}
trap cleanup EXIT

# ── this machine as GitHub and GHCR ─────────────────────────────────────────
docker run --rm --entrypoint emerald "$SERVER" --help | grep -q -- --busy \
  || die "$SERVER is older than --busy; build one: docker build --target emerald -t emerald-current:local ."
if [[ -z "$UPDATER" ]]; then
  say "building the updater image"
  UPDATER="$ID-updater:base"; TAGS+=("$UPDATER")
  docker build -q -f "$REPO/crates/updater/Dockerfile" -t "$UPDATER" "$REPO" >/dev/null
fi
# The address containers on Docker's default network reach this machine at.
HOST_IP=$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}')
NODE=127.0.0.1
power_on() { for _ in $(seq 300); do docker version >/dev/null 2>&1 && return; sleep 0.1; done; die "the second Docker did not start"; }
if [[ "$POWER" == 1 ]]; then
  say "starting a machine of its own"
  docker pull -q registry:2 >/dev/null; docker pull -q python:3.13-slim-bookworm >/dev/null
  mkdir "$WORK/run"
  # /tmp mounted already: its start script would put an empty one over $WORK.
  docker run -d --privileged --name "$ID-machine" --tmpfs /tmp -v "$WORK:$WORK" -e DOCKER_TLS_CERTDIR= docker:29-dind \
    dockerd --host="unix://$WORK/run/docker.sock" --bip=10.213.0.1/24 --default-address-pool=base=10.214.0.0/16,size=24 >/dev/null
  NODE=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$ID-machine")
  docker save "$SERVER" "$UPDATER" registry:2 python:3.13-slim-bookworm -o "$WORK/images.tar"
  export DOCKER_HOST="unix://$WORK/run/docker.sock"
  power_on; docker load -q -i "$WORK/images.tar" >/dev/null; rm "$WORK/images.tar"
fi
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("",0)); print(s.getsockname()[1])'; }
REG="localhost:$(free_port)"
docker run -d --name "$ID-registry" --restart unless-stopped -p "127.0.0.1:${REG#*:}:5000" registry:2 >/dev/null
mkdir -p "$WORK/www"
lab serve "$WORK/www" "$HOST_IP" > "$WORK/port" & PIDS+=($!)
for _ in $(seq 50); do [[ -s "$WORK/port" ]] && break; sleep 0.1; done
URL="http://$HOST_IP:$(cat "$WORK/port")/latest/release-manifest.json"

key() { openssl genpkey -algorithm ed25519 -out "$1.key" 2>/dev/null; openssl pkey -in "$1.key" -pubout -out "$1.pub"; }
key "$WORK/release"; key "$WORK/forger"

# The template the releases are made from: this tree's, with names of its own
# and an updater that is in a hurry.
mkdir -p "$WORK/tree"; cp -R "$REPO/selfhost" "$WORK/tree/selfhost"
cp "$WORK/release.pub" "$WORK/tree/selfhost/release-signing.pub"
sed -i "s/container_name: emerald\$/container_name: $ID/" "$WORK/tree/selfhost/docker-compose.one.yml"
sed -i "s#^    environment:#&\n      EMERALD_UPDATE_URL: \"$URL\"\n      EMERALD_UPDATER_POLL_SECS: \"1\"\n      EMERALD_UPDATER_CHECK_SECS: \"2\"\n      EMERALD_UPDATER_IDLE_SECS: \"17\"\n      EMERALD_UPDATER_DEADLINE_SECS: \"15\"\n      EMERALD_UPDATER_SETTLE_SECS: \"2\"#" \
  "$WORK/tree/selfhost/docker-compose.updater.yml"

push() { # NAME TAG  (Dockerfile on stdin) -> digest reference
  local ref="$REG/theemeraldexchange-$1:$2"
  TAGS+=("$ref")
  docker build -q -t "$ref" -f - "$WORK/ctx" >/dev/null
  docker push -q "$ref" >/dev/null
  docker image inspect "$ref" -f '{{range .RepoDigests}}{{println .}}{{end}}' | grep "^$REG/" | head -n1
}
mkdir -p "$WORK/ctx"; cp "$WORK/release.pub" "$HERE/lab.py" "$WORK/ctx/"
good() { printf 'FROM %s\nENV EEX_RELEASE=v%s\n' "$SERVER" "$1" | push emerald "$1"; }
# Migrates the way that hurts most, then never answers.
broken() {
  push emerald "$1" <<DOCKER
FROM python:3.13-slim-bookworm AS py
FROM $SERVER
COPY --from=py /usr/local /py
COPY --from=py /usr/lib/x86_64-linux-gnu/libsqlite3.so.0 /py/lib/
COPY lab.py /lab.py
ENV EEX_RELEASE=v$1
CMD ["sh", "-c", "LD_LIBRARY_PATH=/py/lib /py/bin/python3 /lab.py migrate /data && exec sleep 3600"]
DOCKER
}
updater_image() { printf 'FROM %s\nCOPY release.pub /etc/emerald/release-signing.pub\nLABEL build=%s\n' "$UPDATER" "$1" | push updater "$1"; }

release() { # VERSION SERVER_REF UPDATER_REF -> $WORK/www/VERSION, signed
  local n
  { echo '{'; for n in backend media-core transcoder iptv recommender emerald; do echo "\"$n\": \"$2\","; done; echo "\"updater\": \"$3\" }"; } > "$WORK/images.json"
  python3 -I "$REPO/scripts/release/bundle.py" --version "v$1" --images "$WORK/images.json" --tree "$WORK/tree" --out "$WORK/www/$1" "${@:4}" >/dev/null
  sign "$1" release
}
sign() { openssl pkeyutl -sign -inkey "$WORK/$2.key" -rawin -in "$WORK/www/$1/release-manifest.json" | base64 -w0 > "$WORK/www/$1/release-manifest.json.sig"; }
publish() { ln -sfn "$1" "$WORK/www/next" && mv -T "$WORK/www/next" "$WORK/www/latest"; }

# ── looking at the household ────────────────────────────────────────────────
journal() { python3 -I -c "import json,sys
try: s=json.load(open('$HOME_DIR/.updater/state.json'))
except Exception: s={}
print($1)" 2>/dev/null || true; }
status() { python3 -I -c "import json; s=json.load(open('$HOME_DIR/updates/status.json')); print($1)" 2>/dev/null || true; }
wait_for() { # SECS WHAT COMMAND...   (bounded: a go-back that never ends fails here)
  local end=$((SECONDS + $1)) what=$2; shift 2
  until "$@"; do [[ $SECONDS -lt $end ]] || die "gave up waiting: $what"; sleep 0.1; done
}
runs() { [[ "$(docker inspect -f '{{.State.Running}} {{range .Config.Env}}{{println .}}{{end}}' "$ID" 2>/dev/null)" == true*EEX_RELEASE=v"$1"* ]]; }
settled() { [[ "$(journal "s['pending'] is None and s['last']['version']+' '+s['last']['result']")" == "$1 $2" ]]; }
phase() { [[ "$(journal "s['pending']['phase']")" == "$1" ]]; }

intact() { # VERSION: the server is that version, and nothing of the household is lost
  runs "$1" || die "the server is not $1"
  wait_for 20 "the server to answer" curl -fsS -o /dev/null "$BASE/api/health"
  [[ "$(lab get "$BASE" /api/admin/updates "$JAR" | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])')" == "v$1" ]] \
    || die "the owner is no longer signed in, or the app shows another version"
  [[ "$(lab get "$BASE" /api/media/watch "$JAR")" == *'"position_secs":42'* ]] || die "the place in the film is lost"
  lab get "$BASE" "$STREAM" "$JAR" | cmp - "$SAMPLE" \
    || die "the film does not stream"
}
ROWS=()
measured() { # NAME SINCE
  # The prober may sit in a request the dying server never answered (2 s).
  probe_agrees() { d=$(lab downtime "$PROBE" "$1" 2>/dev/null); }
  local d; wait_for 5 "the prober to see the server up" probe_agrees "$2"
  ROWS+=("$(printf '| %-50s | %5s | %5s |' "$1" ${d% *} ${d#* })"); say "$1: ok, down ${d% *}s"
}

# ── install ─────────────────────────────────────────────────────────────────
U1=$(updater_image 1); U2=$(updater_image 2)
V1=$(good 1.0.0); V2=$(good 1.1.0); V4=$(good 1.3.0); V3=$(broken 1.2.0); V5=$(broken 1.4.0)
release 1.0.0 "$V1" "$U1"; release 1.1.0 "$V2" "$U2"; release 1.2.0 "$V3" "$U2"
release 1.3.0 "$V4" "$U2"; release 1.4.0 "$V5" "$U2"
publish 1.0.0
SAMPLE="$WORK/media/Movies/Quiet Night (2020)/Quiet Night (2020).mp4"
mkdir -p "$(dirname "$SAMPLE")"; chmod -R 777 "$WORK/media"
docker run --rm --entrypoint ffmpeg -v "$(dirname "$SAMPLE"):/out" "$SERVER" -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=duration=4:size=1280x720:rate=24" -c:v libx264 -preset ultrafast -crf 1 -pix_fmt yuv420p -movflags +faststart -y "/out/$(basename "$SAMPLE")"
PORT=$(free_port)
BASE="http://$NODE:$PORT"
mkdir "$HOME_DIR"
say "installing 1.0.0 with its own installer"
( cd "$HOME_DIR" && env EMERALD_SOURCE="$WORK/www/1.0.0/emerald-selfhost-v1.0.0" EMERALD_PORT="$PORT" EMERALD_UPDATER_PROJECT="$UPD" \
    timeout 120 sh "$WORK/www/1.0.0/install.sh" "$WORK/media" </dev/null ) > "$WORK/install.log" 2>&1 || { cat "$WORK/install.log"; die "install.sh failed"; }
sed 's/^/    /' "$WORK/install.log" | grep -v '^    *$' | sed -E 's/[A-Z0-9]{4}-[A-Z0-9]{4}[-A-Z0-9]*/XXXX-XXXX/'
grep -q 'Automatic updates are on' "$WORK/install.log" || die "the installer did not set updates up"
echo 'EMERALD_UPDATE_HOURS=0-24' >> "$HOME_DIR/.env"
lab claim "$BASE" "$(docker exec "$ID" cat /data/claim-code)" "$JAR"
film() { FILM=$(lab get "$BASE" /api/media/movies "$JAR" | python3 -c 'import json,sys; print(json.load(sys.stdin)["items"][0]["id"])' 2>/dev/null); }
wait_for 30 "the film to be found" film
STREAM="/api/media/stream/movie/$FILM?containers=mp4,mov&video_codecs=h264"
lab progress "$BASE" "$FILM" "$JAR" 42
lab probe "$BASE/api/health" "$PROBE" & PIDS+=($!)
intact 1.0.0
# The container that holds the socket has no way in and no way out.
[[ "$(docker inspect -f '{{.HostConfig.NetworkMode}} {{len .HostConfig.PortBindings}} {{.HostConfig.ReadonlyRootfs}} {{.HostConfig.CapDrop}} {{.HostConfig.Privileged}}' "$UPD-updater-1")" == "none 0 true [ALL] false" ]] \
  || die "the updater is not as closed as it should be"
! docker inspect -f '{{json .Mounts}}' "$ID" | grep -q docker.sock || die "the server can reach the Docker socket"

# ── a release while a film is streaming ─────────────────────────────────────
at=$(date +%s.%N)
lab watch "$BASE" "$STREAM" "$JAR" 12 > "$WORK/watched" & WATCH=$!
sleep 1; publish 1.1.0
waiting() { [[ "$(status "s['waiting']['version']+': '+s['waiting']['reason']")" == "1.1.0: someone is watching" ]]; }
wait_for 10 "the app to say that 1.1.0 waits" waiting
wait "$WATCH" || die "the film was interrupted: $(cat "$WORK/watched")"
runs 1.0.0 || die "switched during the film"
say "1.1.0 waited: someone was watching ($(cat "$WORK/watched") bytes in 12s)"
wait_for 60 "1.1.0 to go in after the film" settled 1.1.0 applied
intact 1.1.0; measured "good update, after waiting for a film to end" "$at"
new_updater() { [[ "$(docker inspect -f '{{.State.Running}} {{.Config.Image}}' "$UPD-updater-1" 2>/dev/null)" == "true $U2" ]] && ! docker inspect "$UPD-handoff" >/dev/null 2>&1; }
wait_for 40 "the updater to be replaced by its new version" new_updater
say "the updater replaced itself"

# ── what must be refused ────────────────────────────────────────────────────
refuse() { # NAME DIR MESSAGE
  local at; at=$(date +%s.%N)
  publish "$2"
  told() { [[ "$(status "s['problem']")" == *"$1"* ]]; }
  wait_for 15 "$1 to be refused" told "$3"
  intact 1.1.0; measured "refused: $1" "$at"
  publish 1.1.0; calm() { [[ "$(status "s['problem']")" == None ]]; }; wait_for 15 "the genuine list to be believed again" calm
}
quiet_now() { docker exec "$ID" rm -f /data/last-played; }
cp -R "$WORK/www/1.3.0" "$WORK/www/tampered"; sed -i 's/"version": "1.3.0"/"version": "1.3.1"/' "$WORK/www/tampered/release-manifest.json"
cp -R "$WORK/www/1.3.0" "$WORK/www/forged"; sign forged forger
release 1.0.5 "$V1" "$U1" --released-at $(( $(date +%s) + 60 ))
cp -R "$WORK/www/1.3.0" "$WORK/www/expired"   # dated after what was seen, and over since
python3 -I - "$WORK/www" <<'PY'
import json, sys
seen = json.load(open(f"{sys.argv[1]}/1.1.0/release-manifest.json"))["released_at"]
path = f"{sys.argv[1]}/expired/release-manifest.json"
m = json.load(open(path)) | {"released_at": seen + 1, "expires_at": seen + 2}
json.dump(m, open(path, "w"))
PY
sign expired release
refuse "a list changed after signing" tampered "not a genuine release"
refuse "a list signed with another key" forged "not a genuine release"
refuse "an older version, genuinely signed" 1.0.5 "older release"
refuse "an expired list, genuinely signed" expired "out of date"
echo 'EMERALD_UPDATES=off' >> "$HOME_DIR/.env"; quiet_now; publish 1.3.0
off() { [[ "$(status "s['automatic']")" == off ]]; }
wait_for 10 "the switch to count" off; sleep 6; intact 1.1.0
say "EMERALD_UPDATES=off: 1.3.0 was there for 6s and nothing happened"
publish 1.1.0; sed -i '$d' "$HOME_DIR/.env"

# ── a version that does not work ────────────────────────────────────────────
ledger() { docker run -q --rm --user 10001 -v "${ID}_emerald-data:/data" --entrypoint sh "$V3" -c "LD_LIBRARY_PATH=/py/lib /py/bin/python3 -c \"
import sqlite3; print(max(sqlite3.connect('/data/'+d).execute('select max(version) from schema_migrations').fetchone()[0] for d in ('server.db','media.db')))\""; }
quiet_now; at=$(date +%s.%N); publish 1.2.0
wait_for 30 "1.2.0 to be tried" phase verifying
migrated() { [[ "$(ledger)" == 999 ]]; }; wait_for 10 "its migration" migrated
wait_for 60 "1.2.0 to be sent back" settled 1.2.0 sent_back
intact 1.1.0; measured "a broken version that migrated, sent back" "$at"
[[ "$(ledger)" -lt 999 ]] || die "the old server was left on the new version's databases"
seen() { [[ "$(status "s['last']['version']")" == 1.2.0 ]]; }; wait_for 20 "the app to show it" seen
say "what the owner's app is told:"
lab get "$BASE" /api/admin/updates "$JAR" | python3 -m json.tool | sed 's/^/    /'

CUT="kill -9 of updater and server"
# ── power cuts ──────────────────────────────────────────────────────────────
cut() { # kill -9 the updater and, if it runs, the server: no goodbyes
  if [[ "$POWER" == 1 ]]; then
    host_docker kill -s KILL "$ID-machine" >/dev/null; sleep 1; host_docker start "$ID-machine" >/dev/null; power_on
    CUT="power cut (Docker and all)"; return
  fi
  local pids; pids=$(docker inspect -f '{{.State.Pid}}' "$UPD-updater-1" "$ID" 2>/dev/null | grep -vx 0 || true)
  # shellcheck disable=SC2086
  kill -9 $pids 2>/dev/null || true
}
quiet_now; at=$(date +%s.%N); publish 1.3.0
wait_for 30 "the switch to 1.3.0" phase switching
cut; say "$CUT while switching"
wait_for 90 "1.3.0 to go in all the same" settled 1.3.0 applied
intact 1.3.0; measured "$CUT while switching, went in" "$at"

quiet_now; at=$(date +%s.%N); publish 1.4.0
wait_for 30 "1.4.0 to be tried" phase verifying
wait_for 60 "the go-back from 1.4.0" phase rolling_back
cut; say "$CUT while going back"
wait_for 60 "the go-back to be finished" settled 1.4.0 sent_back
intact 1.3.0; measured "$CUT while going back" "$at"
[[ "$(ledger)" -lt 999 ]] || die "the old server was left on the new version's databases"

echo; echo "| case                                               | down s | longest s |"; echo "|---|---|---|"; printf '%s\n' "${ROWS[@]}"; echo
docker logs "$UPD-updater-1" 2>&1 | tail -n 8 | sed 's/^/    /'
