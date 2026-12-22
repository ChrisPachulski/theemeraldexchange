#!/usr/bin/env bash
# nas-docker-watchdog.sh — alert when the NAS Docker daemon is down, and bring
# back the containers a daemon restart leaves stopped.
#
# WHY THIS EXISTS
#   2026-12-05: dockerd and containerd died on the NAS while every container
#   kept running under its containerd-shim. /api/health stayed 200 (cloudflared
#   shares the backend's netns), so nothing looked wrong. But Docker's embedded
#   DNS (127.0.0.11) lives inside dockerd: the gateway could no longer resolve
#   iptv, media-core, transcoder or recommender, and every Live TV, guide and
#   search request answered 504 for six hours. nas-cloudflared-watchdog.sh
#   logged "cannot inspect exchange-backend" every two minutes into a file
#   nobody reads. After "rc.docker start" Unraid started only its four
#   autostart containers; the other 24 (restart: unless-stopped) stayed Exited,
#   and the public API was down until they were started by hand.
#
# WHAT ONE PASS DOES
#   1. Daemon down ("docker info" fails or hangs) for DAEMON_THRESHOLD
#      consecutive passes -> Unraid notification, severity alert (Unraid mails
#      it to the operator). It never restarts the daemon: that stops every
#      container, Plex included, and is the operator's call.
#   2. Daemon up, but containers that should be running are not (restart policy
#      always / unless-stopped, or listed in Unraid's autostart file):
#        - the daemon started less than RECOVER_WINDOW_SECS ago: start them,
#          parents before the containers that share a parent's network
#          namespace (network_mode: container:<id>), and send one notice;
#        - still stopped for CONTAINER_THRESHOLD consecutive passes -> alert.
#      Outside that window it only alerts, so a container stopped on purpose
#      is never started behind the operator's back.
#   3. One reminder every REMIND_SECS while a condition lasts, and one
#      "recovered" notice when it clears.
#   4. Netns rebind (2026-12-05/06: qbittorrent started inside gluetun's netns
#      while gluetun was still unhealthy, bound its torrent session to no VPN
#      interface, and sat "firewalled" with 0 DHT nodes for 15 hours while
#      plain HTTP inside it worked). Each running container on
#      NETNS_REBIND_CHILDREN whose HostConfig.NetworkMode is container:<parent>
#      is judged once per child start (State.StartedAt): it needs a restart when
#      it started before the parent's current start, or while the parent was
#      not healthy. "Healthy at that moment" is proven by the watchdog having
#      seen the parent healthy (same parent start) before the child started, or
#      by a passing probe in the parent's State.Health.Log between the two
#      starts; with neither, a child that started within NETNS_SETTLE_SECS of
#      the parent is treated as having raced it. The child is restarted only
#      once the parent is healthy again (no healthcheck = healthy when running),
#      never the parent, at most once per child start; a failed restart alerts
#      once and is not retried for that start. State: STATE_DIR/
#      eex-docker-watchdog-netns-<child> ("<child start> ok|stale|failed") and
#      eex-docker-watchdog-netns-parent-<parent> ("<parent start> <first seen
#      healthy, UTC, or ->").
#
#   5. Check playback dependencies from inside exchange-backend. If configured,
#      verify a first frame as well. Alert only, never restart a viewer's stream.
#   6. Steps 2 to 5 are skipped while the Appdata Backup plugin runs: it stops
#      and restarts every container in turn (about 40 minutes), and on
#      2026-12-22 that sent false alerts. A backup older than
#      BACKUP_MAX_MINS no longer counts, so a hung one cannot hide an outage.
#
# INSTALL ON THE NAS (deploy-nas.sh does this): copy this script and
#   playback-probe.py to /mnt/user/appdata/exchange-backend/scripts/ and run
#   the watchdog from Unraid's
#   persistent dynamix cron every 2 minutes:
#
#   */2 * * * * /mnt/user/appdata/exchange-backend/scripts/nas-docker-watchdog.sh >> /var/log/exchange-docker-watchdog.log 2>&1
#
#   The log name matches /var/log/exchange-*.log, so the existing logrotate
#   rule covers it.
#
# MODES / FLAGS
#   (none)        One pass.
#   --dry-run     Decide and LOG what it would notify or start; touches neither
#                 docker state nor the state files.
#   --self-test   Run the alert-decision unit checks (no docker). Exit 0 iff
#                 every check passes.
#   --decide H F A N T R   Print the decision for healthy(1|0), prior failures,
#                 alerted-at epoch (0 = never), now epoch, threshold, remind
#                 seconds: OK / RECOVERED / WAIT / ALERT / REMIND / QUIET.
#   -h | --help   Print this header.
#
# ENV OVERRIDES (all optional)
#   DOCKER_BIN            docker executable          (default docker)
#   NOTIFY_BIN            Unraid notify script       (default /usr/local/emhttp/webGui/scripts/notify)
#   STATE_DIR             where failure state lives  (default /tmp)
#   DOCKER_ROOT           docker image mount point   (default /var/lib/docker)
#   DOCKER_PIDFILE        dockerd pid file           (default /var/run/dockerd.pid)
#   AUTOSTART_FILE        Unraid autostart list      (default DOCKER_ROOT/unraid-autostart)
#   REQUIRE_MOUNT         1 = skip when DOCKER_ROOT is not mounted, i.e. the
#                         array is stopped on purpose (default 1)
#   DAEMON_THRESHOLD      failed passes before the daemon alert     (default 2)
#   CONTAINER_THRESHOLD   failed passes before the container alert  (default 3)
#   PLAYBACK_THRESHOLD    failed passes before the playback alert   (default 2)
#   PLAYBACK_PROBE_MARKER existing file opts into the test clip (default
#                         playback-probe.enabled beside this script)
#   REMIND_SECS           seconds between reminders                 (default 3600)
#   RECOVER_WINDOW_SECS   daemon age under which stopped containers are
#                         started automatically                     (default 900)
#   PROBE_TIMEOUT_SECS    timeout on docker info / ps               (default 15)
#   NETNS_REBIND_CHILDREN space-separated containers the netns rebind rule
#                         may restart                     (default qbittorrent)
#   NETNS_SETTLE_SECS     a child that started this soon after its parent, with
#                         no proof the parent was healthy, is restarted once
#                                                                    (default 300)
#   DAEMON_AGE_SECS       override the measured daemon age (tests)
#   BACKUP_PIDFILE        the Appdata Backup plugin's pid file, there only while
#                         it runs         (default /tmp/appdata.backup/running)
#   BACKUP_MAX_MINS       age after which that file is ignored      (default 180)

set -euo pipefail
export LC_ALL=C

DOCKER_BIN="${DOCKER_BIN:-docker}"
NOTIFY_BIN="${NOTIFY_BIN:-/usr/local/emhttp/webGui/scripts/notify}"
STATE_DIR="${STATE_DIR:-/tmp}"
DOCKER_ROOT="${DOCKER_ROOT:-/var/lib/docker}"
DOCKER_PIDFILE="${DOCKER_PIDFILE:-/var/run/dockerd.pid}"
AUTOSTART_FILE="${AUTOSTART_FILE:-$DOCKER_ROOT/unraid-autostart}"
REQUIRE_MOUNT="${REQUIRE_MOUNT:-1}"
DAEMON_THRESHOLD="${DAEMON_THRESHOLD:-2}"
CONTAINER_THRESHOLD="${CONTAINER_THRESHOLD:-3}"
PLAYBACK_THRESHOLD="${PLAYBACK_THRESHOLD:-2}"
REMIND_SECS="${REMIND_SECS:-3600}"
RECOVER_WINDOW_SECS="${RECOVER_WINDOW_SECS:-900}"
PROBE_TIMEOUT_SECS="${PROBE_TIMEOUT_SECS:-15}"
NETNS_REBIND_CHILDREN="${NETNS_REBIND_CHILDREN:-qbittorrent}"
NETNS_SETTLE_SECS="${NETNS_SETTLE_SECS:-300}"
BACKUP_PIDFILE="${BACKUP_PIDFILE:-/tmp/appdata.backup/running}"
BACKUP_MAX_MINS="${BACKUP_MAX_MINS:-180}"
EVENT="EEX Docker watchdog"
UNKNOWN_AGE=999999999

# ---------------------------------------------------------------------------
# logging
# ---------------------------------------------------------------------------
log() {
  local ts
  ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ' 2>/dev/null || echo '?')"
  printf '%s\n' "[$ts] nas-docker-watchdog: $*"
}
say() { printf '%s\n' "$*"; }

print_help() {
  awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/,""); print}' "$0"
}

# ---------------------------------------------------------------------------
# alert decision (pure; --self-test and --decide drive it)
# ---------------------------------------------------------------------------
alert_decision() {
  # $1 healthy(1|0)  $2 prior failures  $3 alerted-at epoch (0 = never)
  # $4 now epoch     $5 threshold       $6 remind seconds
  local healthy="$1" failures="$2" alerted_at="$3" now="$4" threshold="$5" remind="$6"
  if [[ "$healthy" == "1" ]]; then
    if [[ "$alerted_at" -gt 0 ]]; then say RECOVERED; else say OK; fi
    return
  fi
  failures=$((failures + 1))
  if [[ "$failures" -lt "$threshold" ]]; then say WAIT; return; fi
  if [[ "$alerted_at" -eq 0 ]]; then say ALERT; return; fi
  if [[ $((now - alerted_at)) -ge "$remind" ]]; then say REMIND; else say QUIET; fi
}

# ---------------------------------------------------------------------------
# notification
# ---------------------------------------------------------------------------
notify() {
  # $1 severity (normal|warning|alert)  $2 subject  $3 description  $4 message
  local sev="$1" subject="$2" desc="$3" msg="${4:-}"
  if [[ "$DRY_RUN" == "1" ]]; then
    log "[dry-run] would notify ($sev): $subject | $desc"
    return 0
  fi
  if command -v logger >/dev/null 2>&1; then
    logger -t eex-docker-watchdog "$sev: $subject" || true
  fi
  if [[ ! -x "$NOTIFY_BIN" ]]; then
    log "ERROR: $NOTIFY_BIN is missing, cannot notify ($sev): $subject"
    return 1
  fi
  if "$NOTIFY_BIN" -e "$EVENT" -s "$subject" -d "$desc" -m "$msg" -i "$sev" >/dev/null 2>&1; then
    log "NOTIFIED ($sev): $subject"
    return 0
  fi
  log "ERROR: notify failed ($sev): $subject"
  return 1
}

track() {
  # $1 key  $2 healthy(1|0)  $3 threshold  $4 subject  $5 description
  # $6 message  $7 recovered-subject
  local key="$1" healthy="$2" threshold="$3" subject="$4" desc="$5" msg="$6" recovered="$7"
  local file="$STATE_DIR/eex-docker-watchdog-$key" failures=0 alerted_at=0 now decision
  if [[ -f "$file" ]]; then
    read -r failures alerted_at < "$file" || true
  fi
  [[ "$failures" =~ ^[0-9]+$ ]] || failures=0
  [[ "$alerted_at" =~ ^[0-9]+$ ]] || alerted_at=0
  now="$(date +%s)"
  decision="$(alert_decision "$healthy" "$failures" "$alerted_at" "$now" "$threshold" "$REMIND_SECS")"
  if [[ "$DRY_RUN" == "1" ]]; then
    case "$decision" in
      ALERT|REMIND) notify alert "$subject" "$desc" "$msg" || true ;;
      RECOVERED)    notify normal "$recovered" "Cleared after $failures failed checks." || true ;;
      WAIT|QUIET)   log "[dry-run] $key: $decision ($subject)" ;;
      OK)           : ;;
    esac
    return 0
  fi
  case "$decision" in
    OK)
      rm -f "$file" ;;
    RECOVERED)
      notify normal "$recovered" "Cleared after $failures failed checks." || true
      rm -f "$file" ;;
    WAIT)
      failures=$((failures + 1))
      printf '%s %s\n' "$failures" 0 > "$file"
      log "WARN: $key: $subject (check $failures/$threshold, waiting for confirmation)" ;;
    ALERT|REMIND)
      failures=$((failures + 1))
      # Only a delivered notification counts as alerted, so a failed send is
      # retried on the next pass.
      if notify alert "$subject" "$desc" "$msg"; then alerted_at="$now"; fi
      printf '%s %s\n' "$failures" "$alerted_at" > "$file" ;;
    QUIET)
      failures=$((failures + 1))
      printf '%s %s\n' "$failures" "$alerted_at" > "$file"
      log "STILL: $key: $subject (check $failures, next reminder after ${REMIND_SECS}s)" ;;
  esac
}

# ---------------------------------------------------------------------------
# docker probes
# ---------------------------------------------------------------------------
with_timeout() {
  if command -v timeout >/dev/null 2>&1; then
    timeout "$PROBE_TIMEOUT_SECS" "$@"
  else
    "$@"
  fi
}

daemon_up() {
  with_timeout "$DOCKER_BIN" info >/dev/null 2>&1
}

backup_running() {
  local pid
  [[ -n "$(find "$BACKUP_PIDFILE" -mmin "-$BACKUP_MAX_MINS" 2>/dev/null)" ]] || return 1
  pid="$(tr -dc '0-9' < "$BACKUP_PIDFILE" 2>/dev/null || true)"
  [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null
}

daemon_age() {
  # Seconds since dockerd started; UNKNOWN_AGE when it cannot be measured, so
  # an unmeasurable age never opens the auto-start window.
  if [[ -n "${DAEMON_AGE_SECS:-}" ]]; then
    printf '%s' "$DAEMON_AGE_SECS"
    return
  fi
  local pid age
  pid="$(cat "$DOCKER_PIDFILE" 2>/dev/null || true)"
  age="$(ps -o etimes= -p "${pid:-0}" 2>/dev/null | tr -d ' ' || true)"
  [[ "$age" =~ ^[0-9]+$ ]] || age="$UNKNOWN_AGE"
  printf '%s' "$age"
}

in_autostart() {
  [[ -f "$AUTOSTART_FILE" ]] && awk -v n="$1" '$1 == n {f = 1} END {exit !f}' "$AUTOSTART_FILE"
}

stopped_expected() {
  # One name per line: containers that are not running but should be.
  local names name policy
  names="$(with_timeout "$DOCKER_BIN" ps -a --filter status=exited --filter status=created \
    --filter status=dead --format '{{.Names}}' 2>/dev/null || true)"
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    policy="$("$DOCKER_BIN" inspect -f '{{.HostConfig.RestartPolicy.Name}}' "$name" 2>/dev/null || true)"
    if [[ "$policy" == "always" || "$policy" == "unless-stopped" ]] || in_autostart "$name"; then
      printf '%s\n' "$name"
    fi
  done <<< "$names"
}

start_group() {
  local name
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    if [[ "$DRY_RUN" == "1" ]]; then
      log "[dry-run] would start $name"
    elif "$DOCKER_BIN" start "$name" >/dev/null 2>&1; then
      log "ACTION: started $name"
      STARTED=$((STARTED + 1))
    else
      log "ERROR: could not start $name"
    fi
  done <<< "$1"
}

recover() {
  # $1 newline-separated stopped containers. A container on another
  # container's network namespace cannot start before that parent runs.
  local name mode parents="" children=""
  STARTED=0
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    mode="$("$DOCKER_BIN" inspect -f '{{.HostConfig.NetworkMode}}' "$name" 2>/dev/null || true)"
    if [[ "$mode" == container:* ]]; then
      children="${children}${name}"$'\n'
    else
      parents="${parents}${name}"$'\n'
    fi
  done <<< "$1"
  start_group "$parents"
  start_group "$children"
  if [[ "$STARTED" -gt 0 ]]; then
    notify warning "Docker watchdog started $STARTED container(s) after a daemon restart" \
      "The Docker daemon restarted and left containers stopped; the watchdog started them." \
      "Check docker ps on the NAS if anything is still missing." || true
  fi
}

# ---------------------------------------------------------------------------
# netns rebind: restart an allow-listed child that joined its parent's network
# namespace before that parent was healthy
# ---------------------------------------------------------------------------
# Line 1: name running startedAt health networkMode. Then one line per health
# probe: end (UTC, seconds) exit-code.
NETNS_TEMPLATE='{{.Name}} {{.State.Running}} {{.State.StartedAt}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.HostConfig.NetworkMode}}{{if .State.Health}}{{range .State.Health.Log}}{{"\n"}}{{.End.UTC.Format "2006-01-02T15:04:05"}} {{.ExitCode}}{{end}}{{end}}'

netns_inspect() {
  with_timeout "$DOCKER_BIN" inspect -f "$NETNS_TEMPLATE" "$1" 2>/dev/null
}

to_epoch() {
  # $1 YYYY-MM-DDTHH:MM:SS in UTC -> epoch seconds (GNU date, then BSD date);
  # prints nothing when neither can parse it.
  date -u -d "$1" +%s 2>/dev/null || date -u -j -f '%Y-%m-%dT%H:%M:%S' "$1" +%s 2>/dev/null || true
}

netns_rebind_one() {
  local child="$1" out pout first
  local _name running c_start _health c_mode
  local p_name p_running p_start p_health _rest
  out="$(netns_inspect "$child")" || return 0          # not on this host
  first="${out%%$'\n'*}"
  read -r _name running c_start _health c_mode <<< "$first"
  [[ "$c_mode" == container:* ]] || return 0           # own network, nothing to rebind
  local p_ref="${c_mode#container:}"
  if ! pout="$(netns_inspect "$p_ref")"; then
    log "WAIT: netns: $child shares the network of a missing container ($p_ref), not restarting it"
    return 0
  fi
  first="${pout%%$'\n'*}"
  read -r p_name p_running p_start p_health _rest <<< "$first"
  p_name="${p_name#/}"
  local c_t="${c_start:0:19}" p_t="${p_start:0:19}" healthy=0
  if [[ "$p_running" == "true" && ( "$p_health" == "healthy" || "$p_health" == "none" ) ]]; then
    healthy=1
  fi
  [[ "$p_running" == "true" ]] || p_health="not running"

  # The parent's first-seen-healthy time for its current start.
  local pfile="$STATE_DIR/eex-docker-watchdog-netns-parent-$p_name" seen_p="" healthy_since="-"
  if [[ -f "$pfile" ]]; then read -r seen_p healthy_since < "$pfile" || true; fi
  [[ "$seen_p" == "$p_t" && -n "$healthy_since" ]] || healthy_since="-"
  local prior_since="$healthy_since"
  if [[ "$DRY_RUN" != "1" ]]; then
    # Recorded even while the child is stopped, so a child started later can
    # prove its parent was already healthy.
    if [[ "$healthy" == "1" ]]; then
      [[ "$healthy_since" != "-" ]] || healthy_since="$(date -u '+%Y-%m-%dT%H:%M:%S')"
    else
      healthy_since="-"
    fi
    printf '%s %s\n' "$p_t" "$healthy_since" > "$pfile"
  fi
  healthy_since="$prior_since"
  [[ "$running" == "true" ]] || return 0                # stopped: step 2 owns it

  # This child start's stored verdict.
  local cfile="$STATE_DIR/eex-docker-watchdog-netns-$child" seen_c="" verdict="" why=""
  if [[ -f "$cfile" ]]; then read -r seen_c verdict < "$cfile" || true; fi
  [[ "$seen_c" == "$c_t" ]] || verdict=""
  local fresh=0
  [[ -n "$verdict" ]] || fresh=1

  # shellcheck disable=SC2071 # ISO-8601 UTC timestamps: string order is time order
  if [[ "$verdict" == "failed" ]]; then
    :
  elif [[ "$c_t" < "$p_t" ]]; then
    verdict=stale; why="started $c_t, before $p_name's current start $p_t"
  elif [[ -z "$verdict" ]]; then
    if [[ "$healthy" == "0" ]]; then
      verdict=stale; why="started $c_t while $p_name is $p_health"
    elif [[ "$healthy_since" != "-" ]] && ! [[ "$c_t" < "$healthy_since" ]]; then
      verdict=ok; why="started $c_t, after the watchdog saw $p_name healthy at $healthy_since"
    else
      local end code
      while read -r end code; do
        [[ -n "$end" && "$code" == "0" ]] || continue
        if ! [[ "$end" < "$p_t" ]] && ! [[ "$c_t" < "$end" ]]; then
          verdict=ok; why="started $c_t, after $p_name passed a health probe at $end"
          break
        fi
      done < <(printf '%s\n' "$pout" | tail -n +2)
    fi
    if [[ -z "$verdict" ]]; then
      local ce pe
      ce="$(to_epoch "$c_t")"; pe="$(to_epoch "$p_t")"
      if [[ "$ce" =~ ^[0-9]+$ && "$pe" =~ ^[0-9]+$ ]] && [[ $((ce - pe)) -lt "$NETNS_SETTLE_SECS" ]]; then
        verdict=stale; why="started $c_t, $((ce - pe))s after $p_name with no sign $p_name was healthy yet"
      else
        verdict=ok; why="started $c_t, well after $p_name started $p_t"
      fi
    fi
  fi

  case "$verdict" in
    ok)
      if [[ "$fresh" == "1" ]]; then
        log "OK: netns: $child $why, leaving it"
        [[ "$DRY_RUN" == "1" ]] || printf '%s %s\n' "$c_t" ok > "$cfile"
      fi
      ;;
    failed)
      log "STILL: netns: restarting $child (started $c_t) failed on an earlier pass, not retrying; restart it by hand"
      ;;
    stale)
      if [[ "$healthy" == "0" ]]; then
        log "WAIT: netns: $child must rebind to $p_name's network ($why); waiting for $p_name to be healthy (now $p_health)"
        [[ "$DRY_RUN" == "1" ]] || printf '%s %s\n' "$c_t" stale > "$cfile"
        return 0
      fi
      if [[ "$DRY_RUN" == "1" ]]; then
        log "[dry-run] would restart $child: $why; $p_name is healthy now"
        return 0
      fi
      if with_timeout "$DOCKER_BIN" restart "$child" >/dev/null 2>&1; then
        local new_t
        out="$(netns_inspect "$child")" || out=""
        read -r _name running new_t _rest <<< "${out%%$'\n'*}"
        new_t="${new_t:0:19}"
        log "ACTION: netns: restarted $child to rebind it to $p_name's network ($why)"
        printf '%s %s\n' "${new_t:-$c_t}" ok > "$cfile"
      else
        log "ERROR: netns: could not restart $child ($why); not retrying for this start"
        printf '%s %s\n' "$c_t" failed > "$cfile"
        notify alert "Docker watchdog could not restart $child on the NAS" \
          "$child shares $p_name's network and $why, so it may have no working VPN interface. docker restart $child failed." \
          "Fix: docker restart $child on the NAS, then check its torrents connect." || true
      fi
      ;;
  esac
}

netns_rebind_pass() {
  local child
  for child in $NETNS_REBIND_CHILDREN; do
    netns_rebind_one "$child"
  done
}

playback_pass() {
  # No network calls or session starts in dry-run mode. The inner deadline
  # leaves five seconds for session cleanup before the outer docker timeout.
  [[ "$DRY_RUN" == "1" ]] && return 0
  local script result="" problem=probe expected=dependencies
  script="$(dirname "$0")/playback-probe.py"
  set --
  if [[ -f "${PLAYBACK_PROBE_MARKER:-${script%.py}.enabled}" ]]; then
    expected=frame
    set -- --frame
  fi
  if [[ -r "$script" ]] && result="$(PROBE_TIMEOUT_SECS=60 with_timeout \
      "$DOCKER_BIN" exec -i exchange-backend python3 -I - "$@" < "$script" 2>/dev/null)"; then
    if [[ "$result" == "ok: $expected" ]]; then
      log "Playback check $result"
      track playback 1 "$PLAYBACK_THRESHOLD" "" "" "" "Emerald playback check recovered"
      return 0
    fi
  fi
  # Forward only known stage names, even on a docker or interpreter failure.
  if [[ "$result" =~ ^failed:\ (gateway|limits|media-core|transcoder|iptv|recommender|config|grant|manifest|segment|decode|stop)$ ]]; then
    problem="${BASH_REMATCH[1]}"
  fi
  track playback 0 "$PLAYBACK_THRESHOLD" "Emerald playback check failed ($problem)" \
    "Check failed inside exchange-backend at $problem." \
    "See DEPLOY.md for the playback check. Check service DNS and logs before restarting anything." \
    "Emerald playback check recovered"
}

do_check() {
  if [[ "$REQUIRE_MOUNT" == "1" ]] && command -v mountpoint >/dev/null 2>&1 \
    && ! mountpoint -q "$DOCKER_ROOT"; then
    log "SKIP: $DOCKER_ROOT is not mounted (array stopped?), nothing to watch"
    return 0
  fi

  if ! daemon_up; then
    log "DOWN: '$DOCKER_BIN info' failed"
    track daemon 0 "$DAEMON_THRESHOLD" \
      "Docker daemon is DOWN on the NAS" \
      "docker info fails. Containers may still run without Docker's DNS: Live TV, guide and search fail while /api/health answers 200." \
      "Fix: /etc/rc.d/rc.docker start (it stops and restarts every container, Plex included). This watchdog then starts the containers that restart leaves stopped." \
      "Docker daemon is back up on the NAS"
    return 0
  fi
  track daemon 1 "$DAEMON_THRESHOLD" "" "" "" "Docker daemon is back up on the NAS"

  if backup_running; then
    log "SKIP: Appdata Backup is running and stops containers on purpose"
    return 0
  fi

  local stopped age count list
  stopped="$(stopped_expected)"
  if [[ -n "$stopped" ]]; then
    age="$(daemon_age)"
    if [[ "$age" -lt "$RECOVER_WINDOW_SECS" ]]; then
      log "RECOVER: daemon is ${age}s old and containers are stopped, starting them"
      recover "$stopped"
      if [[ "$DRY_RUN" != "1" ]]; then stopped="$(stopped_expected)"; fi
    fi
  fi

  netns_rebind_pass
  playback_pass

  if [[ -z "$stopped" ]]; then
    track containers 1 "$CONTAINER_THRESHOLD" "" "" "" "All expected containers are running again on the NAS"
    log "OK: daemon up, every expected container running"
    return 0
  fi
  count="$(printf '%s\n' "$stopped" | grep -c . || true)"
  list="$(printf '%s\n' "$stopped" | tr '\n' ' ')"
  log "STOPPED: $list"
  track containers 0 "$CONTAINER_THRESHOLD" \
    "$count container(s) that should be running are stopped on the NAS" \
    "Stopped: $list" \
    "Fix: docker start <name>. Start a parent (gluetun, exchange-backend) before the containers that share its network." \
    "All expected containers are running again on the NAS"
}

# ---------------------------------------------------------------------------
# self-test
# ---------------------------------------------------------------------------
run_self_test() {
  local fails=0 n=0
  _st() { # $1 desc  $2..$7 alert_decision args  $8 expected
    n=$((n + 1))
    local got
    got="$(alert_decision "$2" "$3" "$4" "$5" "$6" "$7")"
    if [[ "$got" == "$8" ]]; then
      say "  PASS [$n] $1"
    else
      say "  FAIL [$n] $1 — expected $8 got $got"
      fails=$((fails + 1))
    fi
  }
  say "self-test: docker watchdog alert decision"
  _st "healthy and never alerted -> ok"                1 0 0    1000 2 3600 OK
  _st "healthy after an alert -> recovered"            1 5 900  1000 2 3600 RECOVERED
  _st "healthy after unconfirmed failures -> ok"       1 1 0    1000 2 3600 OK
  _st "first failure waits for confirmation"           0 0 0    1000 2 3600 WAIT
  _st "second failure alerts"                          0 1 0    1000 2 3600 ALERT
  _st "threshold 3: second failure still waits"        0 1 0    1000 3 3600 WAIT
  _st "threshold 3: third failure alerts"              0 2 0    1000 3 3600 ALERT
  _st "alerted, inside the reminder gap -> quiet"      0 2 900  1000 2 3600 QUIET
  _st "alerted, reminder gap elapsed -> remind"        0 9 900  4500 2 3600 REMIND
  _st "alerted, one second short of the gap -> quiet"  0 9 900  4499 2 3600 QUIET
  _st "a failed send (alerted-at 0) alerts again"      0 7 0    9000 2 3600 ALERT
  if [[ "$fails" -eq 0 ]]; then
    say "self-test: ALL $n CHECKS PASSED"
    return 0
  fi
  say "self-test: $fails/$n CHECKS FAILED"
  return 1
}

# ---------------------------------------------------------------------------
# arg parse + dispatch
# ---------------------------------------------------------------------------
DRY_RUN=0
MODE=check
STARTED=0
DECIDE_ARGS=()
for arg in "$@"; do
  case "$arg" in
    --dry-run)   DRY_RUN=1 ;;
    --self-test) MODE=selftest ;;
    --decide)    MODE=decide ;;
    -h|--help)   print_help; exit 0 ;;
    *)
      if [[ "$MODE" == "decide" ]]; then
        DECIDE_ARGS+=("$arg")
      else
        echo "ERROR: unknown argument: $arg (see --help)" >&2
        exit 64
      fi
      ;;
  esac
done

case "$MODE" in
  selftest)
    run_self_test
    exit $?
    ;;
  decide)
    if [[ "${#DECIDE_ARGS[@]}" -ne 6 ]]; then
      echo "usage: nas-docker-watchdog.sh --decide <healthy> <failures> <alertedAt> <now> <threshold> <remindSecs>" >&2
      exit 64
    fi
    alert_decision "${DECIDE_ARGS[@]}"
    exit 0
    ;;
  check)
    do_check
    exit $?
    ;;
esac
