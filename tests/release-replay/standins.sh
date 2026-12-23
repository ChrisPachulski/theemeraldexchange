#!/usr/bin/env bash
# Build tiny local stand-in images for the boot probe, from this machine's own
# binaries (`docker import` — nothing is pulled).
#
# The replay cannot pull node/postgres/redis here, so each stand-in reproduces
# only the PROPERTY of the real image that matters at boot:
#
#   gate-standin/node-slim   has `node`, has NO `curl`            (node:*-slim)
#   gate-standin/postgres    entrypoint starts as root, chowns its data dir,
#                            then drops to uid 999 (what gosu does) (postgres:*)
#   gate-standin/redis       same step-down, ships `redis-cli`     (redis:*)
#
# Usage: standins.sh            build (idempotent)
#        standins.sh --remove   delete them
set -euo pipefail

IMAGES=(gate-standin/node-slim gate-standin/postgres gate-standin/redis)
if [[ "${1:-}" == "--remove" ]]; then
  docker rmi -f "${IMAGES[@]}" >/dev/null 2>&1 || true
  exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Root filesystem: a shell and the few tools the entrypoints use, with the
# shared libraries they need.
base() {
  local r="$1"; shift
  mkdir -p "$r/bin" "$r/data" "$r/tmp" "$r/etc"
  local b l
  for b in sh sleep chown setpriv id cat; do
    local src; src=$(command -v "$b")
    cp -L "$src" "$r/bin/$b"
    { ldd "$src" 2>/dev/null || true; } | { grep -o '/[^ ]*' || true; } | while read -r l; do
      mkdir -p "$r$(dirname "$l")"
      [ -e "$r$l" ] || cp -L "$l" "$r$l"
    done
  done
  printf 'root:x:0:0::/:/bin/sh\nsvc:x:999:999::/:/bin/sh\n' > "$r/etc/passwd"
}
stub() { printf '#!/bin/sh\nexit 0\n' > "$1"; chmod +x "$1"; }

# node:*-slim — node yes, curl no; runs as root, no step-down.
base "$work/node"
stub "$work/node/bin/node"
tar -C "$work/node" -c . | docker import \
  --change 'ENV PATH=/bin' --change 'CMD ["/bin/sleep","60"]' - gate-standin/node-slim >/dev/null

# postgres / redis — root entrypoint that fixes ownership, then steps down.
for kind in postgres redis; do
  base "$work/$kind"
  case "$kind" in
    postgres) stub "$work/$kind/bin/pg_isready" ;;
    redis) stub "$work/$kind/bin/redis-cli" ;;
  esac
  cat > "$work/$kind/bin/docker-entrypoint.sh" <<'ENTRY'
#!/bin/sh
set -e
if [ "$(id -u)" = "0" ]; then
  chown 999:999 /data
  exec setpriv --reuid 999 --regid 999 --clear-groups /bin/sleep 60
fi
exec /bin/sleep 60
ENTRY
  chmod +x "$work/$kind/bin/docker-entrypoint.sh"
  tar -C "$work/$kind" -c . | docker import \
    --change 'ENV PATH=/bin' --change 'ENTRYPOINT ["/bin/docker-entrypoint.sh"]' - "gate-standin/$kind" >/dev/null
done
echo "built: ${IMAGES[*]}"
