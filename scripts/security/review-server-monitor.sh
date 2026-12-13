#!/bin/bash
# review-server-monitor.sh — alerts when the App Review server stops answering.
#
# Apple's reviewers sign in to this server on every submission, so it has to
# stay reachable for as long as the app is on the store.
#
# TWO COPIES RUN, so one machine being off does not silence the alert:
#   - on the NAS, from Unraid's dynamix cron every 10 minutes (deploy-nas.sh
#     installs it). Always on; it is the copy that normally mails.
#   - on the dev Mac, from launchd every 10 minutes. It is the only copy that
#     can speak when the NAS itself is down (the heartbeat below covers that
#     while the Mac is asleep), and the only one that sees the server from
#     outside the NAS.
#
# INSTALL ON THE MAC, same pattern as exposure-monitor.sh:
#   mkdir -p ~/.local/share/eex-security
#   cp scripts/security/review-server-monitor.sh ~/.local/share/eex-security/
#   printf '%s\n' 'https://<review-host>:8443' > ~/.local/share/eex-security/review-server.url
#   chmod 600 ~/.local/share/eex-security/review-server.url
#   launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theemeraldexchange.review-server-monitor.plist
# The address stays out of this file and out of the logs on purpose.
#
# Every run checks over the public address:
#   1. GET /api/health        -> 200 and "ok":true
#   2. GET /api/auth/methods  -> 200 and "apple":true  (the reviewer's only sign-in)
#   3. GET /api/limits        -> 200 and "mediaEnabled":true
#   4. TLS certificate        -> at least CERT_WARN_DAYS days left
# Alerts are an email and a line in review-server.log (on the Mac also a macOS
# notification): after FAILS_TO_ALERT failed runs in a row, again every
# REALERT_RUNS runs while it stays down, once on recovery, and once a day for
# an expiring certificate.
#
# Email, NAS copy (EEX_MONITOR_NAS=local): Unraid's own notifier mails it with
# the SMTP settings saved there (Settings > Notifications).
# Email, Mac copy: it waits one run longer than the NAS copy, then asks the NAS
# copy's state file over SSH. When that copy already reports the same problem
# it has mailed it, and the Mac sends nothing. Otherwise the Mac hands the
# alert to Unraid's notifier over SSH. No mail password lives on the Mac. When
# the NAS does not answer SSH (it is down, or its .local name stopped
# resolving), the alert is sent from the Mac instead with the gws CLI's saved
# Google sign-in, to the address in review-server.mailto (mode 600, one line)
# beside the installed copy. The log records which way each one went; with no
# mailto file or no gws it says "email not sent". A copy mails "recovered" only
# for an outage it mailed itself.
#
# HEARTBEAT: a dead man's switch at healthchecks.io for when the NAS dies
# while the Mac sleeps. When heartbeat.url (mode 600, one line) sits beside
# the installed copy, every run ends with a GET of that address; the service
# mails the owner when the pings stop. While this copy holds an outage whose
# email did not leave (ALERTED=1, MAILED not 1) it GETs <url>/fail instead, so
# the service mails in place of the failed notifier, on every run until the
# email leaves or the server recovers. Only the NAS has the file; without it
# nothing changes. The address stays out of this file and out of the logs.
#
# EEX_MONITOR_NO_NOTIFY=1 prints the notification (and the heartbeat) instead
# of sending it;
# EEX_MONITOR_NO_NOTIFY=desktop skips only the macOS notification.
# EEX_MONITOR_NAS=<user@host> picks the SSH target; "local" means this copy runs
# on the NAS; empty turns the email off.
# EEX_MONITOR_NAS_STATE=<path> is the NAS copy's state file, as seen on the NAS.
# EEX_MONITOR_DIR=<dir> reads the address and keeps state in another folder.
set -u

HERE="${EEX_MONITOR_DIR:-$(cd "$(dirname "$0")" && pwd)}"
URL_FILE="$HERE/review-server.url"
STATE="$HERE/.review-server-state"
LOG="$HERE/review-server.log"
NAS="${EEX_MONITOR_NAS-root@theemeraldexchange.local}"
NAS_STATE="${EEX_MONITOR_NAS_STATE:-/mnt/user/appdata/exchange-backend/review-monitor/.review-server-state}"
UNRAID_NOTIFY=/usr/local/emhttp/webGui/scripts/notify
MAILTO_FILE="$HERE/review-server.mailto"
HEARTBEAT_FILE="$HERE/heartbeat.url"
FAILS_TO_ALERT=3     # runs; the Mac copy waits one run more, so the NAS copy speaks first
[ "$NAS" = "local" ] && FAILS_TO_ALERT=2   # runs; one failed run is a blip
REALERT_RUNS=36      # runs; 6 hours at the 10-minute interval
CERT_WARN_DAYS=14    # days

if [ ! -r "$URL_FILE" ]; then echo "review-server-monitor: $URL_FILE is missing"; exit 0; fi
BASE="$(tr -d '[:space:]' < "$URL_FILE")"
BASE="${BASE%/}"
if [ -z "$BASE" ]; then echo "review-server-monitor: $URL_FILE is empty"; exit 0; fi
HOSTPORT="${BASE#https://}"
HOSTPORT="${HOSTPORT%%/*}"
case "$HOSTPORT" in *:*) ;; *) HOSTPORT="$HOSTPORT:443" ;; esac
HOST="${HOSTPORT%%:*}"

state_get() { grep -E "^$1=" "$STATE" 2>/dev/null | head -1 | cut -d= -f2-; }
FAILS="$(state_get FAILS)"; FAILS="${FAILS:-0}"
ALERTED="$(state_get ALERTED)"; ALERTED="${ALERTED:-0}"
MAILED="$(state_get MAILED)"; MAILED="${MAILED:-0}"
CERT_DAY="$(state_get CERT_DAY)"
LAST_OK="$(state_get LAST_OK)"
SENT=0   # set by notify: 1 when this copy put the email on the wire

stamp() { date -u +%Y-%m-%dT%H:%M:%SZ; }
on_nas() { ssh -o ConnectTimeout=10 -o BatchMode=yes "$NAS" "$1" </dev/null >/dev/null 2>&1; }

mail_from_mac() {  # title, message; 0 when Gmail accepted it
  local to
  [ -r "$MAILTO_FILE" ] || return 1
  command -v gws >/dev/null 2>&1 || return 1
  to="$(tr -d '[:space:]' < "$MAILTO_FILE")"
  [ -n "$to" ] || return 1
  gws gmail +send --to "$to" --subject "$1" \
    --body "$2 (Sent from the Mac: the NAS did not answer SSH.)" </dev/null >/dev/null 2>&1
}

email() {  # title, message, Unraid severity (alert, warning or normal); 0 when it left
  if [ "$NAS" = "local" ]; then
    "$UNRAID_NOTIFY" -e 'Review server monitor' -s "$1" -d "$2" -i "$3" >/dev/null 2>&1 && return 0
    echo "[$(stamp)] email not sent: Unraid's notifier failed" >> "$LOG"
    return 1
  fi
  [ -n "$NAS" ] || return 1
  on_nas "$UNRAID_NOTIFY -e 'Review server monitor' -s $(printf '%q' "$1") -d $(printf '%q' "$2") -i $3" && return 0
  if mail_from_mac "$1" "$2"; then
    echo "[$(stamp)] email sent from the Mac: no SSH answer from the NAS" >> "$LOG"
    return 0
  fi
  echo "[$(stamp)] email not sent: no SSH answer from the NAS and no send from the Mac" >> "$LOG"
  return 1
}

nas_copy_has() {  # a pattern for one line of the NAS copy's state file
  [ -n "$NAS" ] && [ "$NAS" != "local" ] || return 1
  on_nas "grep -qE $(printf '%q' "$1") $(printf '%q' "$NAS_STATE")"
}

desktop() {  # title, message
  if [ "${EEX_MONITOR_NO_NOTIFY:-0}" = "1" ]; then echo "DESKTOP ONLY: $1 | $2"; return; fi
  [ "${EEX_MONITOR_NO_NOTIFY:-0}" = "desktop" ] && return
  command -v osascript >/dev/null 2>&1 || return 0
  osascript -e "display notification \"$(echo "$2" | tr '\n' ' ' | sed 's/"/\\"/g')\" with title \"$1\" sound name \"Basso\"" 2>/dev/null || true
}

notify() {  # title, message, severity, [state line of the NAS copy that means it mails this itself]
  SENT=0
  if [ "${EEX_MONITOR_NO_NOTIFY:-0}" = "1" ]; then echo "NOTIFY: $1 | $2"; SENT=1; return; fi
  if [ -n "${4:-}" ] && nas_copy_has "$4"; then
    echo "[$(stamp)] no email from this copy: the NAS copy reports the same and mails it" >> "$LOG"
  elif email "$1" "$2" "${3:-normal}"; then
    SENT=1
  fi
  desktop "$1" "$2"
}

PROBLEMS=""
add() { PROBLEMS="${PROBLEMS}${PROBLEMS:+; }$1"; }
TMP="$(mktemp "${TMPDIR:-/tmp}/eexreview.XXXXXX")"
trap 'rm -f "$TMP"' EXIT
REACHED=0

check() {  # path, text the body must hold, label
  local code
  code="$(curl -s -m 20 -o "$TMP" -w '%{http_code}' "$BASE$1" 2>/dev/null)"
  [ "${code:-000}" != "000" ] && REACHED=1
  if [ "${code:-000}" != "200" ]; then add "$3 answered HTTP ${code:-000}"
  elif ! grep -q "$2" "$TMP"; then add "$3 answered 200 without $2"
  fi
}

check /api/health '"ok":true' "health"
check /api/auth/methods '"apple":true' "sign-in methods"
check /api/limits '"mediaEnabled":true' "limits"

CERT_DAYS=""
if [ "$REACHED" = "1" ]; then
  END="$(echo | openssl s_client -connect "$HOSTPORT" -servername "$HOST" 2>/dev/null | openssl x509 -noout -enddate 2>/dev/null | cut -d= -f2)"
  if [ -n "$END" ]; then
    # BSD date on the Mac, GNU date on the NAS.
    END_S="$(date -j -u -f '%b %d %T %Y %Z' "$END" +%s 2>/dev/null || date -u -d "$END" +%s 2>/dev/null)"
    [ -n "$END_S" ] && CERT_DAYS=$(( (END_S - $(date +%s)) / 86400 ))
  fi
fi

TS="$(stamp)"
if [ -n "$PROBLEMS" ]; then
  FAILS=$((FAILS + 1))
  echo "[$TS] FAIL $FAILS: $PROBLEMS" | tee -a "$LOG"
  if [ "$FAILS" -ge "$FAILS_TO_ALERT" ] && [ $(( (FAILS - FAILS_TO_ALERT) % REALERT_RUNS )) -eq 0 ]; then
    ALERTED=1
    notify "EEX review server DOWN" "$PROBLEMS (failed $FAILS runs in a row)" alert '^ALERTED=1'
    [ "$SENT" = "1" ] && MAILED=1
  fi
else
  if [ "$ALERTED" = "1" ]; then
    echo "[$TS] RECOVERED after $FAILS failed runs" | tee -a "$LOG"
    if [ "$MAILED" = "1" ]; then notify "EEX review server recovered" "Answering again after $FAILS failed runs."
    else desktop "EEX review server recovered" "Answering again after $FAILS failed runs."
    fi
  elif [ "$FAILS" -gt 0 ]; then
    echo "[$TS] OK again after $FAILS failed run, below the alert threshold" | tee -a "$LOG"
  fi
  FAILS=0
  ALERTED=0
  MAILED=0
  LAST_OK="$TS"
fi

if [ -n "$CERT_DAYS" ] && [ "$CERT_DAYS" -lt "$CERT_WARN_DAYS" ]; then
  TODAY="$(date -u +%Y-%m-%d)"
  if [ "$CERT_DAY" != "$TODAY" ]; then
    CERT_DAY="$TODAY"
    echo "[$TS] CERT: $CERT_DAYS days left" | tee -a "$LOG"
    notify "EEX review server certificate" "The review server's TLS certificate expires in $CERT_DAYS days." warning "^CERT_DAY=$TODAY"
  fi
fi

printf 'FAILS=%s\nALERTED=%s\nMAILED=%s\nCERT_DAY=%s\nLAST_OK=%s\nCERT_DAYS=%s\n' "$FAILS" "$ALERTED" "$MAILED" "$CERT_DAY" "$LAST_OK" "$CERT_DAYS" > "$STATE"

# Heartbeat: "fail" while this copy holds an outage whose email did not leave.
HEARTBEAT=""
[ -r "$HEARTBEAT_FILE" ] && HEARTBEAT="$(tr -d '[:space:]' < "$HEARTBEAT_FILE")"
if [ -n "$HEARTBEAT" ]; then
  HB_KIND=ok
  [ "$ALERTED" = "1" ] && [ "$MAILED" != "1" ] && HB_KIND=fail
  if [ "${EEX_MONITOR_NO_NOTIFY:-0}" = "1" ]; then
    echo "HEARTBEAT: $HB_KIND"
  else
    [ "$HB_KIND" = "fail" ] && HEARTBEAT="${HEARTBEAT%/}/fail"
    curl -fsS -m 10 --retry 2 -o /dev/null "$HEARTBEAT" >/dev/null 2>&1 \
      || echo "[$(stamp)] heartbeat not delivered" >> "$LOG"
  fi
fi
