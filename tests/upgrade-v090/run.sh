#!/usr/bin/env bash
# upgrade-v090 — a household on v0.9.0 (five containers, the Node backend)
# comes to today's one container with the installer.
#
#   EMERALD_IMAGE=emerald:local tests/upgrade-v090/run.sh
#
# THE DATA IS MADE UP. No real v0.9.0 volume was available, so generate.ts and
# taste.py write one with v0.9.0's own code and schema: seven people (passkey,
# Plex, Apple, Google, a child, one removed), devices, invites, a library of
# 6400 files, watch state, playlists, live TV favourites, a recording, taste,
# odd characters, and WALs left by a kill. That finds bugs. It is not a score:
# it holds only the oddities somebody thought of.
#
# In a Docker-in-Docker machine it then
#   1. starts v0.9.0's own compose file (same volumes, containers and mounts;
#      its images cannot be had here, so a placeholder sleeps in them),
#   2. runs the installer the way a household would: it must refuse, change
#      nothing and name the one command,
#   3. runs that command, first with a disk too full for the copy: the old
#      server must be running again,
#   4. runs it again for real and checks the result (check.py): every old row of
#      every table and file is there, and everybody who was signed in still is.
#
# Env: EMERALD_IMAGE (required), UPG_LOG (keep the installer's output there),
# UPG_CACHE (keep the v0.9.0 checkout and its packages between runs).
# Needs docker (privileged), git with the tag v0.9.0, node + npm, cargo (for
# v0.9.0's token addon), python3 with venv, and npm + PyPI. About 90 seconds,
# plus two minutes the first time.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
image="${EMERALD_IMAGE:?set EMERALD_IMAGE to a one-container image}"
p="upg-$$"
work="$(mktemp -d "${TMPDIR:-/tmp}/$p.XXXXXX")"
chmod 755 "$work"
old="${UPG_CACHE:-$work/cache}"
log="${UPG_LOG:-$work/log}"
: > "$log"
say() { echo "== $* [${SECONDS}s]"; }
die() { echo "FAIL: $*" >&2; tail -n 30 "$log" >&2; exit 1; }
cleanup() {
  docker rm -f -v "$p" "$p-cli" >/dev/null 2>&1 || true
  docker volume rm "$p-fs" >/dev/null 2>&1 || true
  rm -rf "${work:?}"
}
trap cleanup EXIT

if [[ ! -f "$old/ready" ]]; then
  say "Getting v0.9.0 and what it needs"
  mkdir -p "$old/v090"
  git -C "$repo" archive v0.9.0 | tar -x -C "$old/v090"
  (cd "$old/v090" && npm ci --ignore-scripts --no-audit --no-fund && npm rebuild better-sqlite3) >> "$log" 2>&1 || die "npm"
  napi="$old/v090/crates/emerald-contracts-napi"
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$old/target}" cargo build -j 2 --manifest-path "$napi/Cargo.toml" \
    --message-format=json 2>> "$log" > "$old/build.json" || die "cargo"
  so="$(sed -n 's/.*"filenames":\["\([^"]*libemerald_contracts_napi\.so\)".*/\1/p' "$old/build.json" | tail -n1)"
  cp "$so" "$napi/emerald-contracts-napi.linux-$(node -p process.arch)-gnu.node"
  python3 -m venv "$old/venv"
  "$old/venv/bin/pip" -q install numpy sqlite-vec >> "$log" 2>&1 || die "pip"
  touch "$old/ready"
fi

say "Making up a v0.9.0 household"
data="$work/data"
mkdir -p "$data"/{backend,media,taste}
secret() { head -c 48 /dev/urandom | base64 | tr -d '\n'; }
for k in SESSION_SECRET STREAM_TOKEN_SECRET DEVICE_TOKEN_SECRET INTERNAL_PRINCIPAL_SECRET RECOMMENDER_EVENT_SECRET; do
  echo "$k=$(secret)"
done > "$work/secrets"
mkdir -p "$work/films/Movies/Night Harbor (2019)"
chmod 777 "$work/films/Movies/Night Harbor (2019)"
docker run --rm --network none -v "$work/films/Movies/Night Harbor (2019):/m" --entrypoint ffmpeg "$image" -v error \
  -f lavfi -i "testsrc2=size=640x360:rate=24:duration=12" -f lavfi -i "sine=duration=12" \
  -c:v libx264 -preset veryfast -pix_fmt yuv420p -c:a aac -movflags +faststart "/m/Night Harbor (2019).mp4"
cp "$here/generate.ts" "$old/v090/"
(
  set -a; . "$work/secrets"; set +a
  cd "$old/v090"
  b="$data/backend"
  OUT="$data" MEDIA="$work/films" NODE_ENV=production SERVE_SPA=1 SERVER_DB_PATH="$b/server.db" IPTV_DB_PATH="$b/iptv.db" \
    REJECTIONS_PATH="$b/rejections.json" USER_FEEDBACK_PATH="$b/user-feedback.json" USER_WATCHLIST_PATH="$b/user-watchlist.json" \
    USER_POLICIES_PATH="$b/user-policies.json" USAGE_LOG_PATH="$b/usage.jsonl" GRAB_LOG_PATH="$b/grabs.jsonl" \
    node_modules/.bin/tsx generate.ts
) >> "$log" 2>&1 || true # it ends by killing itself
[[ -s "$data/people.json" ]] || die "generate.ts"
(cd "$work" && PYTHONPATH="$old/v090/recommender" "$old/venv/bin/python" "$here/taste.py" "$data/taste/exchange.db" "$data/people.json" || true) >> "$log" 2>&1
for w in backend/server.db backend/iptv.db media/media.db taste/exchange.db; do
  [[ -s "$data/$w-wal" ]] || die "no WAL was left in $w"
done

say "Starting its five containers"
docker volume create "$p-fs" >/dev/null
docker run -d --privileged --name "$p" -v "$p-fs:/srv" --entrypoint sh docker:27.5.1-dind -c \
  'rm -f /var/run/docker.pid; exec dockerd-entrypoint.sh dockerd -H unix:///var/run/docker.sock' >/dev/null
m() { docker exec -i -w /srv/emerald "$p" "$@"; }
for _ in $(seq 100); do docker exec "$p" docker version >/dev/null 2>&1 && break; sleep 0.3; done
docker save "$image" busybox:1.36 | docker exec -i "$p" docker load >> "$log"
docker exec "$p" mkdir -p /srv/emerald /srv/media /bundle
docker cp -q "$work/films/." "$p:/srv/media/"
docker cp -q "$repo/selfhost/." "$p:/bundle/"
git -C "$repo" show v0.9.0:selfhost/docker-compose.yml | m sh -c 'cat > docker-compose.yml'
{ git -C "$repo" show v0.9.0:selfhost/.env.example | grep -vE '^(MEDIA_PATH|[A-Z_]*_SECRET)='; cat "$work/secrets"; echo MEDIA_PATH=/srv/media
  # A provider that never answers: what was synced must outlive it.
  printf '%s\n' XTREAM_HOST=http://192.0.2.1 XTREAM_USERNAME=u XTREAM_PASSWORD=p DVR_ENABLED=1; } | m sh -c 'cat > .env'
{
  echo "services:"
  for s in backend media-core transcoder recommender; do
    printf '  %s: { image: "busybox:1.36", entrypoint: [], user: "0", command: ["sleep", "infinity"], healthcheck: { disable: true } }\n' "$s"
  done
} | m sh -c 'cat > /stand-in.yml'
m docker compose -f docker-compose.yml -f /stand-in.yml up -d >> "$log" 2>&1 || die "v0.9.0 compose"
# Each volume with the owner its service had.
tar -C "$data/backend" --owner=10001 --group=10001 -c . | m docker cp - emerald-backend:/app/data
tar -C "$data/media" --owner=10002 --group=10002 -c . | m docker cp - emerald-media-core:/data
tar -C "$data/taste" --owner=10001 --group=10001 -c . | m docker cp - emerald-recommender:/data

install() { # [VAR=value ...]: the command a household pastes
  rc=0
  m env EMERALD_SOURCE=/bundle EMERALD_PULL=0 EMERALD_IMAGE="$image" "$@" sh -s < "$repo/selfhost/install.sh" > "$work/out" 2>&1 || rc=$?
  cat "$work/out" >> "$log"
}
state() { m sh -c 'cat .env docker-compose.yml; ls -a; docker ps --format "{{.Names}} {{.State}}" | sort; docker volume ls -q | sort'; }

say "The installer as it is usually run: must refuse and change nothing"
before="$(state)"
install
[[ $rc == 1 ]] && grep -q 'EMERALD_BUNDLE=one' "$work/out" || die "it did not refuse (exit $rc)"
[[ "$(state)" == "$before" ]] || die "it changed something: $(diff <(echo "$before") <(state))"

say "The move with no room for the copy: the old server must run again"
m docker volume create -d local -o type=tmpfs -o device=tmpfs -o o=size=2m emerald_emerald-data >/dev/null
install EMERALD_BUNDLE=one
[[ $rc == 1 ]] && grep -q 'running again, unchanged' "$work/out" || die "expected a clean failure (exit $rc)"
[[ "$(m docker ps -q --filter name=emerald- | wc -l)" == 4 ]] || die "the old containers are not running"
m docker rm -v emerald >/dev/null; m docker volume rm emerald_emerald-data >/dev/null

say "The move"
t0=$SECONDS
install EMERALD_BUNDLE=one
[[ $rc == 0 ]] || die "the move failed"
echo "   took $((SECONDS - t0)) s"
sed 's/^/   | /' "$work/out" | sed -E 's/(password )[A-Z0-9-]+/\1.../'
m docker ps -a --format '{{.Names}}' | grep -q emerald-backend && die "the old containers are still there"
for v in backend-data media-core-db recommender-db; do m docker volume inspect "emerald_$v" >/dev/null || die "the backup volume $v is gone"; done

say "Checking"
ip="$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$p")"
"$old/venv/bin/python" "$here/check.py" web "http://$ip:3001" "$data/people.json" "$work/out"
m docker compose stop >> "$log" 2>&1
m docker run --rm --volumes-from emerald --user 0 --entrypoint tar "$image" -C /data -c . > "$work/new.tar"
mkdir "$work/new" && tar -xf "$work/new.tar" -C "$work/new"
"$old/venv/bin/python" "$here/check.py" rows "$data" "$work/new"

say "The installer once more: an ordinary run"
install
[[ $rc == 0 ]] && grep -q 'already has an owner' "$work/out" && ! grep -q 'password' "$work/out" || die "second run"
say "all good"
