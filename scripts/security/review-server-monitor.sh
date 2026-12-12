#!/bin/bash
# review-server-monitor.sh — alerts when the App Review server stops answering.
#
# Apple's reviewers sign in to this server on every submission, so it has to
# stay reachable for as long as the app is on the store.
#
# INSTALL (macOS), same pattern as exposure-monitor.sh:
#   mkdir -p ~/.local/share/eex-security
#   cp scripts/security/review-server-monitor.sh ~/.local/share/eex-security/
#   printf '%s\n' 'https://<review-host>:8443' > ~/.local/share/eex-security/review-server.url
#   chmod 600 ~/.local/share/eex-security/review-server.url
#   launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theemeraldexchange.review-server-monitor.plist
# The address stays out of this file and out of the logs on purpose.
#
# Every run (launchd, every 10 minutes) checks over the public address:
#   1. GET /api/health        -> 200 and "ok":true
#   2. GET /api/auth/methods  -> 200 and "apple":true  (the reviewer's only sign-in)
#   3. GET /api/limits        -> 200 and "mediaEnabled":true
#   4. TLS certificate        -> at least CERT_WARN_DAYS days left
# Alerts are an email, a macOS notification and a line in review-server.log:
# after FAILS_TO_ALERT failed runs in a row, again every REALERT_RUNS runs while
# it stays down, once on recovery, and once a day for an expiring certificate.
#
# Email: the alert is handed over SSH to Unraid's own notifier on the NAS, which
# mails it with the SMTP settings already saved there (Settings > Notifications).
# No mail password lives on this Mac. When the NAS does not answer SSH (it is
# down, or its .local name stopped resolving), the alert is sent from this Mac
# instead with the gws CLI's saved Google sign-in, to the address in
# review-server.mailto (mode 600, one line) beside the installed copy. The log
# records which way each fallback went; with no mailto file or no gws it says
# "email not sent" and the macOS notification is all there is.
#
# EEX_MONITOR_NO_NOTIFY=1 prints the notification instead of sending it;
# EEX_MONITOR_NO_NOTIFY=desktop skips only the macOS notification.
# EEX_MONITOR_NAS=<user@host> picks the SSH target; empty turns the email off.
# EEX_MONITOR_DIR=<dir> reads the address and keeps state in another folder (tests).
set -u

HERE="${EEX_MONITOR_DIR:-$(cd "$(dirname "$0")" && pwd)}"
URL_FILE="$HERE/review-server.url"
STATE="$HERE/.review-server-state"
LOG="$HERE/review-server.log"
NAS="${EEX_MONITOR_NAS-root@theemeraldexchange.local}"
UNRAID_NOTIFY=/usr/local/emhttp/webGui/scripts/notify
MAILTO_FILE="$HERE/review-server.mailto"
FAILS_TO_ALERT=2     # runs; one failed run is a blip
REALERT_RUNS=36      # runs; 6 hours at the 10-minute interval
CERT_WARN_DAYS=14    # days

if [ ! -r "$URL_FILE" ]; then echo "review-server-monitor: $URL_FILE is missing"; exit 0; fi
BASE="$(tr -d '[:space:]' < "$URL_FILE")"
BASE="${BASE%/}"
HOSTPORT="${BASE#https://}"
HOSTPORT="${HOSTPORT%%/*}"
case "$HOSTPORT" in *:*) ;; *) HOSTPORT="$HOSTPORT:443" ;; esac
HOST="${HOSTPORT%%:*}"

state_get() { grep -E "^$1=" "$STATE" 2>/dev/null | head -1 | cut -d= -f2-; }
FAILS="$(state_get FAILS)"; FAILS="${FAILS:-0}"
ALERTED="$(state_get ALERTED)"; ALERTED="${ALERTED:-0}"
CERT_DAY="$(state_get CERT_DAY)"
LAST_OK="$(state_get LAST_OK)"

mail_from_mac() {  # title, message; 0 when Gmail accepted it
  local to
  [ -r "$MAILTO_FILE" ] || return 1
  command -v gws >/dev/null 2>&1 || return 1
  to="$(tr -d '[:space:]' < "$MAILTO_FILE")"
  [ -n "$to" ] || return 1
  gws gmail +send --to "$to" --subject "$1" \
    --body "$2 (Sent from the Mac: the NAS did not answer SSH.)" </dev/null >/dev/null 2>&1
}

notify() {  # title, message, Unraid severity (alert, warning or normal)
  local now
  if [ "${EEX_MONITOR_NO_NOTIFY:-0}" = "1" ]; then echo "NOTIFY: $1 | $2"; return; fi
  if [ -n "$NAS" ]; then
    # shellcheck disable=SC2029  # the quoted title and message are meant to expand here
    if ! ssh -o ConnectTimeout=10 -o BatchMode=yes "$NAS" \
      "$UNRAID_NOTIFY -e 'Review server monitor' -s $(printf '%q' "$1") -d $(printf '%q' "$2") -i ${3:-normal}" \
      </dev/null >/dev/null 2>&1; then
      now="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
      if mail_from_mac "$1" "$2"; then echo "[$now] email sent from the Mac: no SSH answer from the NAS" >> "$LOG"
      else echo "[$now] email not sent: no SSH answer from the NAS and no send from the Mac" >> "$LOG"
      fi
    fi
  fi
  [ "${EEX_MONITOR_NO_NOTIFY:-0}" = "desktop" ] && return
  osascript -e "display notification \"$(echo "$2" | tr '\n' ' ' | sed 's/"/\\"/g')\" with title \"$1\" sound name \"Basso\"" 2>/dev/null || true
}

PROBLEMS=""
add() { PROBLEMS="${PROBLEMS}${PROBLEMS:+; }$1"; }
TMP="$(mktemp -t eexreview)"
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
    END_S="$(date -j -u -f '%b %d %T %Y %Z' "$END" +%s 2>/dev/null)"
    [ -n "$END_S" ] && CERT_DAYS=$(( (END_S - $(date +%s)) / 86400 ))
  fi
fi

TS="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [ -n "$PROBLEMS" ]; then
  FAILS=$((FAILS + 1))
  echo "[$TS] FAIL $FAILS: $PROBLEMS" | tee -a "$LOG"
  if [ "$FAILS" -ge "$FAILS_TO_ALERT" ] && [ $(( (FAILS - FAILS_TO_ALERT) % REALERT_RUNS )) -eq 0 ]; then
    ALERTED=1
    notify "EEX review server DOWN" "$PROBLEMS (failed $FAILS runs in a row)" alert
  fi
else
  if [ "$ALERTED" = "1" ]; then
    echo "[$TS] RECOVERED after $FAILS failed runs" | tee -a "$LOG"
    notify "EEX review server recovered" "Answering again after $FAILS failed runs."
  elif [ "$FAILS" -gt 0 ]; then
    echo "[$TS] OK again after $FAILS failed run, below the alert threshold" | tee -a "$LOG"
  fi
  FAILS=0
  ALERTED=0
  LAST_OK="$TS"
fi

if [ -n "$CERT_DAYS" ] && [ "$CERT_DAYS" -lt "$CERT_WARN_DAYS" ]; then
  TODAY="$(date -u +%Y-%m-%d)"
  if [ "$CERT_DAY" != "$TODAY" ]; then
    CERT_DAY="$TODAY"
    echo "[$TS] CERT: $CERT_DAYS days left" | tee -a "$LOG"
    notify "EEX review server certificate" "The review server's TLS certificate expires in $CERT_DAYS days." warning
  fi
fi

printf 'FAILS=%s\nALERTED=%s\nCERT_DAY=%s\nLAST_OK=%s\nCERT_DAYS=%s\n' "$FAILS" "$ALERTED" "$CERT_DAY" "$LAST_OK" "$CERT_DAYS" > "$STATE"
