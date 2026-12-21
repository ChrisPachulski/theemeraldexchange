#!/bin/bash
# exposure-monitor.sh — detects home-IP / origin exposure drift and alerts.
#
# INSTALL (macOS): launchd agents cannot read ~/Documents (TCC-protected), so
# this repo file is the SOURCE; the scheduled copy runs from a non-protected
# path. To (re)install:
#   mkdir -p ~/.local/share/eex-security
#   cp scripts/security/exposure-monitor.sh ~/.local/share/eex-security/
#   launchctl load -w ~/Library/LaunchAgents/com.theemeraldexchange.exposure-monitor.plist
# State (.exposure-baseline.json) + logs live next to the installed copy.
# Run manually any time from the repo:  bash scripts/security/exposure-monitor.sh
#
# Runs locally (launchd/cron), no LLM cost. Four checks; the port-binding one
# is compared to a baseline so it only shouts on CHANGE:
#   1. Public DNS — every known hostname must resolve to Cloudflare or Netlify
#      ranges. Anything else (a residential/ISP IP) = origin leak.
#   2. NAS container port bindings — flags NEW services bound to 0.0.0.0
#      (reachable on the LAN IP, bypassing Cloudflare). A run that cannot read
#      Docker leaves the baseline alone, and a stopped container keeps its known
#      ports, so an outage or a restart is not reported as new ports.
#   3. Plex Remote Access — PublishServerOnPlexOnlineKey must stay 0
#      (1 = Plex is publishing the home WAN IP to plex.tv again).
#   4. Internet reachability — TCP WAN_PORT (Plex, 32400) must not answer from
#      outside. An outside checker is asked from the NAS, so it tests the home
#      address even when this Mac is on a VPN or away. No answer from the
#      checker is "not checked", never an alert.
#
# Drift -> an email, a macOS notification and a line in exposure-drift.log.
# First run writes the baseline and stays quiet.
#
# Email: the alert is handed over SSH to Unraid's notifier on the NAS, which
# mails it with the SMTP settings saved there; when the NAS does not answer it
# is sent from this Mac with the gws CLI's saved Google sign-in, to the address
# in review-server.mailto (mode 600, one line, shared with
# review-server-monitor.sh) beside the installed copy. The same set of alerts
# is mailed once, then again after REMAIL_SECS while it lasts, and one
# "cleared" email follows when a mailed drift is gone and every check answered.
# The macOS notification alone went unseen for six months of Plex alerts (2026).
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
BASELINE="$HERE/.exposure-baseline.json"
LOG="$HERE/exposure-drift.log"
NAS="root@theemeraldexchange.local"
SSH="ssh -o ConnectTimeout=10 -o BatchMode=yes"
MAILED="$HERE/.exposure-mailed"       # line 1: checksum of the mailed alerts; line 2: epoch
MAILTO_FILE="$HERE/review-server.mailto"
UNRAID_NOTIFY=/usr/local/emhttp/webGui/scripts/notify
REMAIL_SECS=86400                     # seconds; one reminder a day while the same drift lasts

email() {  # title, message, Unraid severity (alert, warning or normal); 0 when it left
  local to
  # shellcheck disable=SC2029  # the quoted title and message are meant to expand here
  $SSH "$NAS" "$UNRAID_NOTIFY -e 'Exposure monitor' -s $(printf '%q' "$1") -d $(printf '%q' "$2") -i $3" </dev/null >/dev/null 2>&1 && return 0
  [ -r "$MAILTO_FILE" ] || return 1
  command -v gws >/dev/null 2>&1 || return 1
  to="$(tr -d '[:space:]' < "$MAILTO_FILE")"
  [ -n "$to" ] || return 1
  gws gmail +send --to "$to" --subject "$1" \
    --body "$2 (Sent from the Mac: the NAS did not answer SSH.)" </dev/null >/dev/null 2>&1
}

# Hostnames this project exposes. Keep in sync with the tunnel ingress.
HOSTS="theemeraldexchange.com www.theemeraldexchange.com api.theemeraldexchange.com sonarr.theemeraldexchange.com radarr.theemeraldexchange.com sab.theemeraldexchange.com"

# Safe destinations: Cloudflare proxy + Netlify edge prefixes. A resolved A
# record outside these is treated as a potential origin leak.
is_safe_ip() {
  case "$1" in
    104.16.*|104.17.*|104.18.*|104.19.*|104.20.*|104.21.*|104.22.*|104.23.*|104.24.*|104.25.*|104.26.*|104.27.*|104.28.*) return 0 ;; # Cloudflare
    172.64.*|172.65.*|172.66.*|172.67.*|172.68.*|172.69.*|172.70.*|172.71.*) return 0 ;;                                            # Cloudflare
    52.52.192.191|13.52.188.95|75.2.60.5|99.83.190.102|13.215.*|18.165.*) return 0 ;;                                              # Netlify edge
    *) return 1 ;;
  esac
}

ALERTS=""
add_alert() { ALERTS="${ALERTS}- $1\n"; }

# --- 1. DNS ----------------------------------------------------------------
DNS_STATE=""
UNCHECKED=""                          # checks that got no answer this run
for h in $HOSTS; do
  ips="$(dig +short A "$h" 2>/dev/null | grep -E '^[0-9.]+$' | sort | tr '\n' ',')"
  DNS_STATE="${DNS_STATE}${h}=${ips};"
  [ -n "$ips" ] || UNCHECKED="${UNCHECKED} DNS:$h"
  for ip in $(echo "$ips" | tr ',' ' '); do
    [ -z "$ip" ] && continue
    if ! is_safe_ip "$ip"; then
      add_alert "DNS LEAK: $h resolves to $ip (not Cloudflare/Netlify — possible origin/home IP)"
    fi
  done
done

# --- 2 & 3. NAS (ports + Plex) --------------------------------------------
# "docker=ok" is printed only when docker ps worked, so "no answer" and "no
# published ports" stay different. Only running containers are listed: one that
# is restarting shows no ports.
NAS_OUT="$($SSH "$NAS" '
  if CTS="$(timeout 30 docker ps --filter status=running --format "{{.Names}}|{{.Ports}}" 2>/dev/null)"; then
    echo "docker=ok"; printf "%s\n" "$CTS" | sed "s/^/ct=/";
  fi;
  PREF="/mnt/user/appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Preferences.xml";
  grep -oE "PublishServerOnPlexOnlineKey=\"[^\"]*\"" "$PREF" 2>/dev/null | grep -oE "[0-9]+\"" | tr -d "\"" | sed "s/^/plex=/" ;
' 2>/dev/null)"

NAS_READ=0
case "$NAS_OUT" in *docker=ok*) NAS_READ=1 ;; *) UNCHECKED="$UNCHECKED NAS-ports" ;; esac
CONTAINERS="$(echo "$NAS_OUT" | sed -n 's/^ct=//p')"
RUNNING=" $(echo "$CONTAINERS" | cut -d'|' -f1 | tr '\n' ' ') "
# One container=port/proto entry per port published on 0.0.0.0.
BINDS="$(echo "$CONTAINERS" | awk -F'|' '{
  n = split($2, a, ", ")
  for (i = 1; i <= n; i++) if (a[i] ~ /^0\.0\.0\.0:[0-9-]+->/) {
    port = a[i]; sub(/^0\.0\.0\.0:/, "", port); sub(/->.*/, "", port)
    proto = a[i]; sub(/.*\//, "", proto)
    print $1 "=" port "/" proto
  }
}' | sort -u | paste -sd, -)"
PLEX_PUBLISH="$(echo "$NAS_OUT" | sed -n 's/^plex=//p')"
[ -n "$PLEX_PUBLISH" ] || UNCHECKED="$UNCHECKED Plex-setting"

if [ -n "$PLEX_PUBLISH" ] && [ "$PLEX_PUBLISH" != "0" ]; then
  add_alert "PLEX REMOTE ACCESS RE-ENABLED: PublishServerOnPlexOnlineKey=$PLEX_PUBLISH (publishing home WAN IP to plex.tv). Re-disable in Plex → Settings → Remote Access."
fi

# --- 4. Internet reachability ------------------------------------------------
# One request per run: the checker asks for at most one a minute.
WAN_PORT=32400
WAN_OUT="$($SSH "$NAS" "curl -s -m 20 https://ifconfig.co/port/$WAN_PORT" 2>/dev/null | tr -d ' \n')"
case "$WAN_OUT" in
  *'"reachable":true'*)
    WAN_STATE="open"
    add_alert "PORT $WAN_PORT ANSWERS FROM THE INTERNET: a router forward or UPnP mapping exposes Plex on the home address. Remove the forward in the router, and check Plex → Settings → Remote Access is off." ;;
  *'"reachable":false'*) WAN_STATE="closed" ;;
  *) WAN_STATE="not checked (the outside checker gave no answer)"; UNCHECKED="$UNCHECKED port-$WAN_PORT" ;;
esac

# --- baseline diff for NEW 0.0.0.0 binds -----------------------------------
# A known bind leaves the baseline only when its container runs without it, so
# a port that was closed and later reopened still alerts. A baseline from
# before "binds" existed counts as a first run.
KNOWN="$BINDS"
if [ "$NAS_READ" = 1 ] && grep -q '"binds":"' "$BASELINE" 2>/dev/null; then
  OLD_BINDS="$(sed -n 's/.*"binds":"\([^"]*\)".*/\1/p' "$BASELINE")"
  for b in $(echo "$BINDS" | tr ',' ' '); do
    case ",$OLD_BINDS," in *",$b,"*) : ;; *) add_alert "NEW PUBLIC BIND: ${b%%=*} now publishes ${b#*=} on 0.0.0.0 (LAN-reachable, bypasses Cloudflare). Rebind to 127.0.0.1 if it should only be reached via the tunnel." ;; esac
  done
  for b in $(echo "$OLD_BINDS" | tr ',' ' '); do
    case "$RUNNING" in *" ${b%%=*} "*) : ;; *) KNOWN="${KNOWN:+$KNOWN,}$b" ;; esac
  done
fi

TS="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [ -n "$ALERTS" ]; then
  printf "[%s] DRIFT:\n%b\n" "$TS" "$ALERTS" >> "$LOG"
  MSG="$(printf '%b' "$ALERTS" | head -4)"
  osascript -e "display notification \"$(echo "$MSG" | tr '\n' ' ' | sed 's/"/\\"/g')\" with title \"⚠️ EEX exposure drift\" sound name \"Basso\"" 2>/dev/null || true
  SUM="$(printf '%b' "$ALERTS" | cksum | tr -d ' ')"
  OLD_SUM="$(sed -n '1p' "$MAILED" 2>/dev/null)"
  OLD_AT="$(sed -n '2p' "$MAILED" 2>/dev/null)"
  case "$OLD_AT" in ''|*[!0-9]*) OLD_AT=0 ;; esac
  if [ "$SUM" != "$OLD_SUM" ] || [ $(( $(date +%s) - OLD_AT )) -ge "$REMAIL_SECS" ]; then
    if email "EEX exposure drift" "$(printf '%b' "$ALERTS" | tr '\n' ' ')" alert; then
      printf '%s\n%s\n' "$SUM" "$(date +%s)" > "$MAILED"
    else
      printf "[%s] email not sent: no SSH answer from the NAS and no send from the Mac\n" "$TS" >> "$LOG"
    fi
  fi
  echo "DRIFT DETECTED — see $LOG"
else
  if [ -f "$MAILED" ] && [ -z "$UNCHECKED" ]; then
    email "EEX exposure drift cleared" "The latest run found nothing new: DNS, Plex Remote Access and port $WAN_PORT are fine, and no port binding was added since the run before." normal && rm -f "$MAILED"
  fi
  if [ -n "$UNCHECKED" ]; then
    echo "[$TS] INCOMPLETE — no drift in what answered; not checked:$UNCHECKED."
  else
    echo "[$TS] OK — DNS/ports/Plex all within baseline; port $WAN_PORT from the internet: $WAN_STATE."
  fi
fi

# Refresh the baseline after every run that read Docker, drift or not, so a
# single new bind doesn't re-alert forever.
if [ "$NAS_READ" = 1 ]; then
  echo "{\"dns\":\"$DNS_STATE\",\"binds\":\"$KNOWN\",\"plex_publish\":\"$PLEX_PUBLISH\"}" > "$BASELINE"
fi
