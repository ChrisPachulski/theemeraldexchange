#!/usr/bin/env bash
# tests/outage-replay/run.sh — replay every recorded outage against the
# deployment topology and time how long the public path takes to answer
# correctly again, with no human and no watchdog script.
#
# WHAT IT DOES
#   1. Starts a second Docker daemon of its own, inside a private network
#      namespace (own bridge, own iptables, own data root, exec root, pid
#      file and socket). The host's daemon at /var/run/docker.sock is never
#      contacted. The rig's daemon is the thing the faults kill.
#   2. Derives a compose file from a real one with derive_compose.py:
#        before = baseline/docker-compose.dc01203d.yml  (the topology the
#                 outages happened on; a frozen copy of that commit's file)
#        after  = ../../docker-compose.yml               (the working tree)
#   3. For each scenario: fresh stack, check the public path answers, inject
#      the fault, then sample the public path 4 times a second. The public
#      path is edge -> tunnel sidecar -> gateway -> all four sibling services
#      and one service outside the stack, each resolved by name on every
#      request.
#   4. Prints one table. "recovered in N s" is the start of the first run of
#      correct answers that lasted RIG_STABLE seconds, counted from the fault.
#      Sampling starts 1.5 s before the fault, so the outage itself is seen.
#
# SCENARIOS (docs/operations/self-healing.md has the outage behind each)
#   s1  dockerd + containerd killed, containers run on         (2026-12-05)
#   s2  ... and the daemon is started again
#   s3  an init script's stop + start: every container stopped first
#   s4  docker restart of the backend, outside a deploy        (2026-06-28)
#   s5  the backend's process killed; the restart policy acts
#   s6  the backend recreated by compose, outside a deploy
#   s7  everything stopped, then started tunnel-first          (2026-12-22)
#   s8  a namespace child started while its parent is not yet healthy (2026-12-05/06)
#   s8b the same pair left to its restart policy across a daemon restart
#   s9  the namespace parent restarted under its child
#   s1L, s2L  (after only) s1 and s2 on a daemon with live-restore
#   r1, r2, r4, r6  the same faults with the built eex-gateway as backend
#   r10 (after only) the tunnel socket's file removed under the gateway
#
# USAGE
#   sudo tests/outage-replay/run.sh              # before + after, all scenarios
#   tests/outage-replay/run.sh --after-only      # CI gate: the working tree only
#   tests/outage-replay/run.sh --before-only
#   tests/outage-replay/run.sh --only s3,s4      # a subset
#   tests/outage-replay/run.sh --real-gateway BIN  # add the scenarios that run a
#                                  built eex-gateway (crates/gateway) as backend
#   tests/outage-replay/run.sh --keep            # leave the rig up for a look
#
# EXIT STATUS
#   0  every "after" scenario recovered on its own
#   1  an "after" scenario did not recover, or could not be set up
#   2  the rig could not start (missing tool, not root, no namespace)
#   A "before" scenario that does NOT reproduce is printed as such and does
#   not fail the run: it is a finding about the rig, not about the fix.
#
# ENV
#   RIG_TIMEOUT       seconds to wait for a recovery           (default 60)
#   RIG_STABLE        seconds of unbroken good answers         (default 8)
#   RIG_MIN_WATCH     seconds to watch even if nothing fails   (default 20)
#   RIG_HEALTH_SCALE  healthcheck timings are divided by this  (default 10)
#   RIG_RESULTS       also write the table as TSV to this file
#   TMPDIR            where the rig's daemon keeps its state
#
# NEEDS root, dockerd + docker compose, go, python3 with PyYAML, util-linux
# (unshare, nsenter). No image is pulled: every container runs a static
# stand-in binary built here (standin/main.go).
set -euo pipefail
export LC_ALL=C

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
RIG_TIMEOUT="${RIG_TIMEOUT:-60}"
RIG_STABLE="${RIG_STABLE:-8}"
RIG_MIN_WATCH="${RIG_MIN_WATCH:-20}"
RIG_HEALTH_SCALE="${RIG_HEALTH_SCALE:-10}"
EDGE_PORT=18080
PROJECT=eex
# The default bridge's address: the rig's host side as containers see it.
HOST_SIDE=172.17.0.1

MODES="before after"
ONLY=""
KEEP=0
REAL_GATEWAY=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --after-only) MODES="after" ;;
    --before-only) MODES="before" ;;
    --only) ONLY=",$2,"; shift ;;
    --real-gateway) REAL_GATEWAY="$2"; shift ;;
    --keep) KEEP=1 ;;
    -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

say() { printf '%s\n' "$*" >&2; }
die() { say "outage-replay: $*"; exit 2; }

[ "$(id -u)" = "0" ] || die "must run as root (it starts a Docker daemon in a new network namespace)"
for tool in dockerd docker go python3 unshare nsenter; do
  command -v "$tool" >/dev/null 2>&1 || die "missing tool: $tool"
done
python3 -c 'import yaml' 2>/dev/null || die "python3 needs PyYAML (pip install pyyaml)"
docker compose version >/dev/null 2>&1 || die "docker compose plugin is missing"

RIG="$(mktemp -d "${TMPDIR:-/tmp}/eexrig.XXXXXX")"
SOCK="$RIG/docker.sock"
STANDIN="$RIG/standin"
RESULTS="$RIG/results.tsv"
NSPID=""
EDGEPID=""
DNSPID=""
: > "$RESULTS"
# The containerd socket lives under the exec root; unix socket paths stop at 107 bytes.
[ "${#RIG}" -le 74 ] || die "TMPDIR is too deep for a unix socket path: $RIG"

in_ns() { nsenter -t "$NSPID" -n "$@"; }
dk() { docker -H "unix://$SOCK" "$@"; }
compose() { dk compose -p "$PROJECT" --project-directory "$RIG" -f "$RIG/compose.yml" --profile remote-cloudflare "$@"; }

daemon_pids() {
  # dockerd, then the containerd it started.
  local pid
  pid="$(cat "$RIG/dockerd.pid" 2>/dev/null || true)"
  [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || return 0
  echo "$pid"
  pgrep -P "$pid" -x containerd || true
}

daemon_start() {
  # $@: extra dockerd flags (e.g. --live-restore)
  rm -f "$RIG/dockerd.pid"
  # --dns: the upstream the embedded DNS forwards outside names to, as the
  # NAS's daemon forwards to the NAS's resolvers. Here it is the rig's own.
  nsenter -t "$NSPID" -n dockerd --data-root "$RIG/data" --exec-root "$RIG/exec" --pidfile "$RIG/dockerd.pid" \
    --host "unix://$SOCK" --dns "$HOST_SIDE" "$@" >>"$RIG/dockerd.log" 2>&1 &
  local i
  for i in $(seq 1 120); do
    dk info >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  say "the rig's dockerd did not come up; last log lines:"; tail -5 "$RIG/dockerd.log" >&2
  return 1
}

# The daemon dies the way it did on 2026-12-05: dockerd and containerd gone,
# every container still running under its shim.
daemon_kill9() {
  local pids
  pids="$(daemon_pids)"
  # shellcheck disable=SC2086
  [ -n "$pids" ] && kill -9 $pids 2>/dev/null || true
  local i
  for i in $(seq 1 20); do dk info >/dev/null 2>&1 || return 0; sleep 0.2; done
}

# An orderly stop, as an init script does it.
daemon_stop() {
  local pid
  pid="$(cat "$RIG/dockerd.pid" 2>/dev/null || true)"
  [ -n "$pid" ] || return 0
  kill -TERM "$pid" 2>/dev/null || true
  local i
  for i in $(seq 1 150); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.2; done
  kill -9 "$pid" 2>/dev/null || true
}

rig_processes() {
  # Everything this run started: found by the rig directory in its command line.
  pgrep -f "$RIG/" 2>/dev/null | grep -vx "$$" || true
}

cleanup() {
  local rc=$?
  trap - EXIT
  trap '' INT TERM
  if [ "$KEEP" = "1" ]; then
    say "kept: DOCKER_HOST=unix://$SOCK  netns pid $NSPID  dir $RIG"
    exit "$rc"
  fi
  set +e
  if dk info >/dev/null 2>&1; then
    dk ps -aq | xargs -r docker -H "unix://$SOCK" rm -f >/dev/null 2>&1
  fi
  daemon_stop
  [ -n "$EDGEPID" ] && kill "$EDGEPID" 2>/dev/null
  [ -n "$DNSPID" ] && kill "$DNSPID" 2>/dev/null
  # Shims and container processes a killed daemon left behind.
  local pids i
  for i in 1 2 3; do
    pids="$(rig_processes)"
    [ -n "$pids" ] || break
    # shellcheck disable=SC2086
    kill -9 $pids 2>/dev/null
    sleep 0.5
  done
  [ -n "$NSPID" ] && kill "$NSPID" 2>/dev/null
  # Mounts the daemon left under the rig directory, deepest first.
  awk -v r="$RIG/" 'index($2, r) == 1 {print $2}' /proc/mounts | sort -r | while read -r m; do
    umount -l "$m" 2>/dev/null
  done
  rm -rf "$RIG" 2>/dev/null
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---------------------------------------------------------------------------
# bring the rig up
# ---------------------------------------------------------------------------
say "outage-replay: rig directory $RIG"
( cd "$HERE/standin" && CGO_ENABLED=0 go build -o "$STANDIN" . ) || die "could not build the stand-in"

unshare -n sleep 86400 &
NSPID=$!
sleep 0.3
kill -0 "$NSPID" 2>/dev/null || die "cannot create a network namespace (unshare -n): a nested daemon would share the host's bridge and iptables chains, so the rig refuses to run"
in_ns "$STANDIN" loup || die "cannot bring lo up in the rig's network namespace"

daemon_start || die "cannot start a Docker daemon in the namespace"

# The stand-in image: one static binary, plus the host's sh and sleep (with
# their libraries) for deploy/netns-child-guard.sh.
build_images() {
  local root="$RIG/rootfs" n f lib
  rm -rf "$root"
  mkdir -p "$root/usr/local/bin" "$root/usr/bin" "$root/bin" "$root/tmp" "$root/etc" "$root/run/eex-tunnel" "$root/app/data"
  chmod 1777 "$root/tmp"
  cp "$STANDIN" "$root/usr/local/bin/standin"
  for n in curl gateway eex-gateway sibling tunnel vpn vpnchild ffmpeg ffprobe; do
    ln -s /usr/local/bin/standin "$root/usr/bin/$n"
  done
  HAVE_SH=1
  for f in /bin/sh "$(command -v sleep)"; do
    f="$(readlink -f "$f")"
    cp "$f" "$root/bin/$(basename "$f")" || HAVE_SH=0
    for lib in $(ldd "$f" 2>/dev/null | grep -oE '/[^ ]+' || true); do
      mkdir -p "$root$(dirname "$lib")"
      cp -L "$lib" "$root$lib" 2>/dev/null || HAVE_SH=0
    done
  done
  [ -e "$root/bin/sh" ] || ln -s "$(basename "$(readlink -f /bin/sh)")" "$root/bin/sh"
  cp "$REPO/deploy/netns-child-guard.sh" "$root/usr/local/bin/netns-child-guard.sh"
  # As in the gateway's Dockerfile: the volume mounted here takes this owner.
  chown 10001:10001 "$root/run/eex-tunnel"
  tar -C "$root" -c . | dk import - eex-standin:rig >/dev/null
  if [ -n "$REAL_GATEWAY" ]; then
    # The built gateway on the same root, as uid 10001 like the real image.
    [ -x "$REAL_GATEWAY" ] || die "--real-gateway: $REAL_GATEWAY is not an executable"
    rm "$root/usr/bin/eex-gateway"
    cp "$REAL_GATEWAY" "$root/usr/bin/eex-gateway"
    for lib in $(ldd "$REAL_GATEWAY" | grep -oE '/[^ ]+'); do
      mkdir -p "$root$(dirname "$lib")"
      cp -L "$lib" "$root$lib"
    done
    # getaddrinfo's files-then-dns order, as in the Debian runtime image.
    printf 'hosts: files dns\n' > "$root/etc/nsswitch.conf"
    for lib in /lib/x86_64-linux-gnu/libnss_files.so.2 /lib/x86_64-linux-gnu/libnss_dns.so.2 /lib/x86_64-linux-gnu/libresolv.so.2; do
      [ -e "$lib" ] && { mkdir -p "$root$(dirname "$lib")"; cp -L "$lib" "$root$lib"; }
    done
    chown -R 10001:10001 "$root/run/eex-tunnel" "$root/app"
    tar -C "$root" -c . | dk import -c 'USER 10001:10001' -c 'WORKDIR /app' - eex-gateway-real:rig >/dev/null
  fi
}
build_images

nsenter -t "$NSPID" -n "$STANDIN" edge -listen "0.0.0.0:$EDGE_PORT" >"$RIG/edge.log" 2>&1 &
EDGEPID=$!
# Containers reach the edge the way cloudflared reaches Cloudflare: out
# through their default route. The default bridge's address is on that path.
EDGE_URL="http://$HOST_SIDE:$EDGE_PORT"
# The host's resolver for names outside the stack, and the resolv.conf a
# host with that resolver has (docker-compose.yml mounts it into containers).
nsenter -t "$NSPID" -n "$STANDIN" dns -listen "$HOST_SIDE:53" -answer "$HOST_SIDE" >"$RIG/dns.log" 2>&1 &
DNSPID=$!
printf 'nameserver %s\n' "$HOST_SIDE" > "$RIG/resolv.conf"
export EEX_RESOLV_CONF="$RIG/resolv.conf"
PROBE="http://127.0.0.1:$EDGE_PORT/probe?path="

# ---------------------------------------------------------------------------
# measuring
# ---------------------------------------------------------------------------
probe_ok() {
  # $1 path  $2 wanted substring
  in_ns "$STANDIN" curl -fsS "$PROBE$1" 2>/dev/null | grep -q "$2"
}

wait_public() {
  # The stack is up when the public path answers correctly 3 times running.
  local path="$1" want="$2" i good=0
  for i in $(seq 1 240); do
    if probe_ok "$path" "$want"; then good=$((good + 1)); else good=0; fi
    [ "$good" -ge 3 ] && return 0
    sleep 0.25
  done
  return 1
}

LEAD=1.5

measure_begin() {
  # $1 path-or-urlfile  $2 wanted substring. Samples in the background from
  # LEAD seconds before the fault; measure_end prints one JSON line.
  local target=(-url "$PROBE$1")
  case "$1" in file:*) target=(-urlfile "${1#file:}") ;; esac
  nsenter -t "$NSPID" -n "$STANDIN" measure "${target[@]}" -want "$2" -lead "$LEAD" \
    -timeout "$RIG_TIMEOUT" -stable "$RIG_STABLE" -min "$RIG_MIN_WATCH" >"$RIG/measure.json" &
  MEASURE_PID=$!
  sleep "$LEAD"
}

# Not in $(...): a subshell cannot wait for this shell's child.
measure_end() { wait "$MEASURE_PID" || true; MEASURED="$(cat "$RIG/measure.json")"; }
measure_abort() { kill "$MEASURE_PID" 2>/dev/null || true; wait "$MEASURE_PID" 2>/dev/null || true; }

json_get() { python3 -c 'import json,sys; d=json.loads(sys.argv[1]); print(d.get(sys.argv[2], ""))' "$1" "$2"; }

record() {
  # $1 mode  $2 id  $3 title  $4 measure JSON or "SETUP: reason"
  local verdict detail
  case "$4" in
    SETUP:*|SKIP:*) verdict="${4%%:*}"; detail="${4#*: }" ;;
    *)
      if [ "$(json_get "$4" bad_before_fault)" != "0" ]; then
        verdict="SETUP"; detail="the public path was already failing before the fault"
      elif [ "$(json_get "$4" recovered)" = "True" ]; then
        if [ "$(json_get "$4" outage_observed)" = "True" ]; then
          verdict="recovered in $(json_get "$4" recovery_s) s"
          detail="down from $(json_get "$4" first_fail_s) s to $(json_get "$4" last_fail_s) s, $(json_get "$4" fails) bad answers"
        else
          verdict="no outage"
          detail="0 bad answers in $(json_get "$4" samples) over $(json_get "$4" watched_s) s"
        fi
      else
        verdict="NOT RECOVERED in ${RIG_TIMEOUT} s"
        detail="last answer: $(json_get "$4" last | cut -c1-70)"
      fi ;;
  esac
  printf '%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$verdict" "$detail" >> "$RESULTS"
  say "  [$1] $2 $3: $verdict ($detail)"
}

# ---------------------------------------------------------------------------
# the stack
# ---------------------------------------------------------------------------
DAEMON_FLAGS=()

stack_reset() {
  # Back to a daemon with the wanted flags and nothing running.
  if dk info >/dev/null 2>&1; then
    dk ps -aq | xargs -r docker -H "unix://$SOCK" rm -f >/dev/null 2>&1 || true
    daemon_stop
  else
    daemon_kill9
  fi
  local pids
  pids="$(rig_processes | grep -vx -e "$NSPID" -e "$EDGEPID" -e "$DNSPID" || true)"
  # shellcheck disable=SC2086
  [ -n "$pids" ] && kill -9 $pids 2>/dev/null || true
  daemon_start "${DAEMON_FLAGS[@]}"
  dk ps -aq | xargs -r docker -H "unix://$SOCK" rm -f >/dev/null 2>&1 || true
  dk network prune -f >/dev/null 2>&1 || true
  dk volume ls -q | xargs -r docker -H "unix://$SOCK" volume rm -f >/dev/null 2>&1 || true
}

stack_up() {
  # $1 mode  [$2 real-gateway image]
  local src="$HERE/baseline/docker-compose.dc01203d.yml"
  [ "$1" = "after" ] && src="$REPO/docker-compose.yml"
  python3 "$HERE/derive_compose.py" "$src" "$RIG/compose.yml" --edge-url "$EDGE_URL" \
    --health-scale "$RIG_HEALTH_SCALE" ${2:+--real-gateway "$2"}
  compose up -d --wait --wait-timeout 90 >"$RIG/up.log" 2>&1
}

container_pid() { dk inspect -f '{{.State.Pid}}' "$1"; }

# ---------------------------------------------------------------------------
# faults. Each runs with the stack up and the public path answering.
# ---------------------------------------------------------------------------
fault_daemon_dies() { daemon_kill9; }

fault_daemon_dies_and_returns() {
  daemon_kill9
  sleep 2
  daemon_start "${DAEMON_FLAGS[@]}"
}

# What an init script's "stop" then "start" does (Unraid's rc.docker stops
# every running container before it stops the daemon).
fault_daemon_orderly_restart() {
  dk ps -q | xargs -r docker -H "unix://$SOCK" stop -t 2 >/dev/null
  daemon_stop
  daemon_start "${DAEMON_FLAGS[@]}"
}

fault_backend_restart() { dk restart -t 2 exchange-backend >/dev/null; }

# The process dies under Docker (OOM kill, crash); the restart policy acts.
fault_backend_crash() { kill -9 "$(container_pid exchange-backend)"; }

fault_backend_recreate() { compose up -d --no-deps --force-recreate backend >/dev/null 2>&1; }

# Everything stopped, then started one by one in an order nobody chose
# (a backup tool, a UI's "start all"): the tunnel first.
fault_stop_start_any_order() {
  local names n
  names="$(dk ps --format '{{.Names}}' | sort -r)"
  # shellcheck disable=SC2086
  dk stop -t 2 $names >/dev/null
  for n in exchange-cloudflared $(printf '%s\n' $names | grep -v cloudflared); do
    dk start "$n" >/dev/null 2>&1 || true
  done
}

# The socket file disappears under a running gateway.
fault_tunnel_socket_removed() {
  dk exec exchange-backend standin rm-socket 2>/dev/null || return 1
}

run_compose_scenario() {
  # $1 mode  $2 id  $3 title  $4 fault function  [$5 path] [$6 want] [$7 gateway image]
  local mode="$1" id="$2" title="$3" fault="$4" path="${5:-/api/all}" want="${6:-all-ok}" image="${7:-}"
  [ -z "$ONLY" ] || case "$ONLY" in *",$id,"*) ;; *) return 0 ;; esac
  say "→ [$mode] $id $title"
  stack_reset
  if ! stack_up "$mode" "$image"; then
    record "$mode" "$id" "$title" "SETUP: compose up failed: $(tail -1 "$RIG/up.log" | cut -c1-80)"; return 0
  fi
  if ! wait_public "$path" "$want"; then
    record "$mode" "$id" "$title" "SETUP: the public path never answered before the fault"; return 0
  fi
  measure_begin "$path" "$want"
  "$fault" || { measure_abort; record "$mode" "$id" "$title" "SKIP: the fault does not apply to this topology"; return 0; }
  measure_end
  record "$mode" "$id" "$title" "$MEASURED"
}

# ---------------------------------------------------------------------------
# the namespace start-order race, as recorded: two plain containers, the
# child in the parent's network namespace, both with a restart policy.
# ---------------------------------------------------------------------------
vpn_status_url() {
  echo "http://$(dk inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' vpn 2>/dev/null):8080/status"
}

# The race as recorded: both are down, then started back to back, parent
# first, the way an autostart list or an operator does it. The parent RUNS at
# once and is healthy only seconds later.
fault_vpn_started_back_to_back() {
  dk stop -t 2 torrent vpn >/dev/null
  dk start vpn >/dev/null
  dk start torrent >/dev/null
}
# Nobody starts anything: the daemon dies and comes back, the pair has only
# its restart policy.
fault_vpn_daemon_restart() { daemon_kill9; sleep 2; daemon_start "${DAEMON_FLAGS[@]}"; }
fault_vpn_parent_restart() { dk restart -t 2 vpn >/dev/null; }

run_vpn_scenario() {
  # $1 mode  $2 id  $3 title  $4 fault
  local mode="$1" id="$2" title="$3" fault="$4" i ok=0 out
  [ -z "$ONLY" ] || case "$ONLY" in *",$id,"*) ;; *) return 0 ;; esac
  say "→ [$mode] $id $title"
  if [ "$mode" = "after" ] && [ "$HAVE_SH" != "1" ]; then
    record "$mode" "$id" "$title" "SKIP: could not package the host's sh for the guard script"; return 0
  fi
  stack_reset
  # Before: what the record describes (restart unless-stopped, the child's
  # own entrypoint). After: rule 3 (restart always) and the guard script as
  # the child's entrypoint. First start done right, by hand, in both: parent
  # healthy, then the child.
  local policy=unless-stopped
  [ "$mode" = "after" ] && policy=always
  dk run -d --name vpn --restart "$policy" --cap-add NET_ADMIN --device /dev/net/tun \
    -e VPN_UP_DELAY=6s --health-cmd 'curl -fsS http://127.0.0.1:9999/health' --health-interval 2s \
    eex-standin:rig vpn >/dev/null
  for i in $(seq 1 60); do
    [ "$(dk inspect -f '{{.State.Health.Status}}' vpn)" = "healthy" ] && break; sleep 0.5
  done
  if [ "$mode" = "before" ]; then
    dk run -d --name torrent --restart "$policy" --network container:vpn eex-standin:rig vpnchild >/dev/null
  else
    dk run -d --name torrent --restart "$policy" --network container:vpn -e GUARD_POLL_SECS=1 \
      --entrypoint /usr/local/bin/netns-child-guard.sh eex-standin:rig tun0 -- vpnchild >/dev/null
  fi
  for i in $(seq 1 40); do
    in_ns "$STANDIN" curl -fsS "$(vpn_status_url)" 2>/dev/null | grep -q bound && { ok=1; break; }; sleep 0.25
  done
  [ "$ok" = "1" ] || { record "$mode" "$id" "$title" "SETUP: the child never bound before the fault"; return 0; }
  # The parent's address can change across a restart: look it up for every sample.
  vpn_status_url > "$RIG/vpn-url"
  ( while :; do vpn_status_url > "$RIG/vpn-url.tmp" 2>/dev/null && mv "$RIG/vpn-url.tmp" "$RIG/vpn-url"; sleep 0.5; done ) &
  local refresher=$!
  measure_begin "file:$RIG/vpn-url" bound
  "$fault"
  measure_end
  out="$MEASURED"
  kill "$refresher" 2>/dev/null || true
  record "$mode" "$id" "$title" "$out"
}

# ---------------------------------------------------------------------------
# run
# ---------------------------------------------------------------------------
for mode in $MODES; do
  DAEMON_FLAGS=()
  run_compose_scenario "$mode" s1 "daemon dies, nobody restarts it (2026-12-05)" fault_daemon_dies
  run_compose_scenario "$mode" s2 "daemon dies, then is started again" fault_daemon_dies_and_returns
  run_compose_scenario "$mode" s3 "daemon stopped and started by an init script" fault_daemon_orderly_restart
  run_compose_scenario "$mode" s4 "backend restarted outside a deploy (2026-06-28)" fault_backend_restart
  run_compose_scenario "$mode" s5 "backend process killed, restart policy acts" fault_backend_crash
  run_compose_scenario "$mode" s6 "backend recreated outside a deploy" fault_backend_recreate
  run_compose_scenario "$mode" s7 "all stopped, started in arbitrary order" fault_stop_start_any_order
  run_vpn_scenario "$mode" s8 "netns child started before its parent is healthy (2026-12-05/06)" fault_vpn_started_back_to_back
  run_vpn_scenario "$mode" s8b "netns pair after the daemon dies and is started again" fault_vpn_daemon_restart
  run_vpn_scenario "$mode" s9 "netns parent restarted under its child" fault_vpn_parent_restart
  if [ "$mode" = "after" ]; then
    DAEMON_FLAGS=(--live-restore)
    run_compose_scenario "$mode" s1L "s1 with live-restore on the daemon" fault_daemon_dies
    run_compose_scenario "$mode" s2L "s2 with live-restore on the daemon" fault_daemon_dies_and_returns
    DAEMON_FLAGS=()
  fi
  if [ -n "$REAL_GATEWAY" ]; then
    # The built gateway, asked for a live-TV stream URL with a valid stream
    # token: it must resolve and reach the iptv sibling (its own resolver,
    # its own connection pool), and the answer comes back through the tunnel.
    real_path="/api/iptv/stream/live/1%3Ft%3D$(python3 "$HERE/derive_compose.py" --stream-token)"
    real_want='"service":"iptv"'
    run_compose_scenario "$mode" r1 "real eex-gateway: daemon dies, nobody restarts it" fault_daemon_dies "$real_path" "$real_want" eex-gateway-real:rig
    run_compose_scenario "$mode" r2 "real eex-gateway: daemon dies, then is started again" fault_daemon_dies_and_returns "$real_path" "$real_want" eex-gateway-real:rig
    run_compose_scenario "$mode" r4 "real eex-gateway: backend restarted outside a deploy" fault_backend_restart "$real_path" "$real_want" eex-gateway-real:rig
    run_compose_scenario "$mode" r6 "real eex-gateway: backend recreated outside a deploy" fault_backend_recreate "$real_path" "$real_want" eex-gateway-real:rig
    # Only the real gateway watches its socket; the old topology has none.
    [ "$mode" = "after" ] && run_compose_scenario "$mode" r10 "real eex-gateway: tunnel socket file removed under it" fault_tunnel_socket_removed "$real_path" "$real_want" eex-gateway-real:rig
  fi
done

# ---------------------------------------------------------------------------
# report
# ---------------------------------------------------------------------------
[ -n "${RIG_RESULTS:-}" ] && cp "$RESULTS" "$RIG_RESULTS"
echo
echo "Outage replay: seconds from the fault until the public path answered correctly"
echo "again and kept doing so for ${RIG_STABLE} s. No watchdog, no human. Timeout ${RIG_TIMEOUT} s;"
echo "healthcheck timings of the real compose file divided by ${RIG_HEALTH_SCALE}."
echo
python3 - "$RESULTS" <<'PY'
import sys
rows = [l.rstrip("\n").split("\t") for l in open(sys.argv[1])]
ids, titles, cell = [], {}, {}
for mode, sid, title, verdict, detail in rows:
    if sid not in titles:
        ids.append(sid)
    titles[sid] = title
    cell[(mode, sid)] = verdict
w = max(len(titles[i]) for i in ids) if ids else 10
print(f"{'id':<4} {'outage':<{w}}  {'before (dc01203d)':<26} after (working tree)")
print("-" * (w + 60))
for i in ids:
    print(f"{i:<4} {titles[i]:<{w}}  {cell.get(('before', i), '-'):<26} {cell.get(('after', i), '-')}")
PY
echo
bad="$(awk -F'\t' '$1 == "after" && ($4 ~ /^NOT RECOVERED/ || $4 == "SETUP")' "$RESULTS" | wc -l)"
norepro="$(awk -F'\t' '$1 == "before" && $4 !~ /^NOT RECOVERED/' "$RESULTS" | cut -f2 | paste -sd, -)"
[ -z "$norepro" ] || echo "before: did NOT reproduce as a lasting outage here: $norepro"
if [ "$bad" -gt 0 ]; then
  echo "FAIL: $bad scenario(s) did not heal on the working tree's topology"
  exit 1
fi
case " $MODES " in *" after "*) echo "PASS: every scenario healed on the working tree's topology" ;; esac
