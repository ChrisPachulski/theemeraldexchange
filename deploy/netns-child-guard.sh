#!/bin/sh
# netns-child-guard.sh — start a program only once the network interface it
# must bind to exists, and stop it when that interface goes away.
#
# For a container that lives in ANOTHER container's network namespace
# (docker run --network container:<parent>, compose network_mode) and picks
# its interface once, at start. Recorded 2026-12-05 and 2026-12-06: a torrent
# client started inside its VPN container's namespace before the VPN was up,
# bound to no VPN interface, and sat "firewalled" for 15 hours while plain
# HTTP inside it worked. Docker starts such a child as soon as the parent
# RUNS; it does not wait for the parent to be healthy, and a restart policy
# knows nothing about depends_on.
#
# The guard removes both halves of that:
#   - it waits for the interface before it starts the program, so the program
#     cannot start unbound, whatever order Docker picks;
#   - when the interface disappears (the parent restarted: this container is
#     left in a dead namespace) it stops the program and exits non-zero, so
#     the container's own restart policy starts it again, in the parent's new
#     namespace. The parent must be referenced by NAME (container:<name>); a
#     reference frozen to a container id does not survive a recreated parent.
#
# usage: netns-child-guard.sh <interface> [--] <program> [args...]
#   as the container's entrypoint, with the image's own entrypoint as <program>.
# env:   GUARD_POLL_SECS  seconds between looks at /proc/net/dev (default 2)
#
# Needs only a POSIX sh and sleep. Exit status: the program's own, or 70 when
# the interface went away.
set -u

iface="${1:?usage: netns-child-guard.sh <interface> [--] <program> [args...]}"
shift
[ "${1:-}" = "--" ] && shift
[ "$#" -gt 0 ] || { echo "netns-child-guard: no program given" >&2; exit 64; }
poll="${GUARD_POLL_SECS:-2}"

has_iface() {
  while read -r name _; do
    case "$name" in "$iface":*) return 0 ;; esac
  done < /proc/net/dev
  return 1
}

child=""
stop() {
  [ -n "$child" ] && kill -TERM "$child" 2>/dev/null
}
trap 'stop; [ -n "$child" ] && wait "$child"; exit 143' TERM INT

until has_iface; do
  sleep "$poll" &
  wait $!
done
echo "netns-child-guard: $iface is present, starting $1" >&2

"$@" &
child=$!
while kill -0 "$child" 2>/dev/null; do
  if ! has_iface; then
    echo "netns-child-guard: $iface is gone; exiting so the restart policy rejoins the parent's namespace" >&2
    stop
    wait "$child"
    exit 70
  fi
  sleep "$poll" &
  wait $!
done
wait "$child"
