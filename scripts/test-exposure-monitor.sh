#!/usr/bin/env bash
# Runs security/exposure-monitor.sh against stubbed ssh, dig and osascript.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
cp "$here/security/exposure-monitor.sh" "$work/exposure-monitor.sh"

cat > "$work/bin/ssh" <<'STUB'
#!/usr/bin/env bash
cmd="${*: -1}"
[ ! -f "$WORK/nas-down" ] || exit 255
case "$cmd" in
  *scripts/notify*) echo "$cmd" >> "$WORK/mail" ;;
  *ifconfig.co*) echo '{"reachable":false}' ;;
  *"docker ps"*)
    if [ ! -f "$WORK/docker-down" ]; then echo "docker=ok"; sed 's/^/ct=/' "$WORK/containers"; fi
    echo "plex=0" ;;
esac
STUB
printf '#!/bin/sh\necho 104.21.0.1\n' > "$work/bin/dig"
printf '#!/bin/sh\n' > "$work/bin/osascript"
printf '#!/bin/sh\nexit 1\n' > "$work/bin/gws"
chmod +x "$work/bin/"*

export WORK="$work" PATH="$work/bin:$PATH"
fails=0
check() {  # name, text the output must contain, mails expected in this run
  local out mails
  : > "$work/mail"
  out="$(bash "$work/exposure-monitor.sh")"
  mails="$(wc -l < "$work/mail" | tr -d ' ')"
  if [[ "$out" == *"$2"* && "$mails" == "$3" ]]; then
    echo "ok   $1"
  else
    echo "FAIL $1: output '$out', $mails mail(s): $(cat "$work/mail")"
    fails=$((fails + 1))
  fi
}
sonarr='sonarr|0.0.0.0:8989->8989/tcp, [::]:8989->8989/tcp'
bazarr='bazarr|0.0.0.0:6767->6767/tcp, [::]:6767->6767/tcp'
api='api|127.0.0.1:3001->3001/tcp'
api_open='api|0.0.0.0:3001->3001/tcp'

printf '%s\n' "$sonarr" "$bazarr" "$api" > "$work/containers"
check "first run is quiet" "] OK" 0
check "unchanged ports are quiet" "] OK" 0

touch "$work/nas-down"
check "unreachable NAS is incomplete, not OK" "INCOMPLETE" 0
rm "$work/nas-down"
check "NAS back: old ports are not new" "] OK" 0

touch "$work/docker-down"
check "Docker down is incomplete" "INCOMPLETE" 0
rm "$work/docker-down"
check "Docker back: old ports are not new" "] OK" 0

printf '%s\n' "$sonarr" "$api" > "$work/containers"
check "stopped container is quiet" "] OK" 0
printf '%s\n' "$sonarr" "$bazarr" "$api" > "$work/containers"
check "restarted container is quiet" "] OK" 0

printf '%s\n' "$sonarr" "$bazarr" "$api_open" > "$work/containers"
check "a new bind alerts" "DRIFT" 1
grep -q '3001/tcp' "$work/mail" || { echo "FAIL alert does not name 3001/tcp"; fails=$((fails + 1)); }
touch "$work/docker-down"
check "no cleared mail while Docker is unread" "INCOMPLETE" 0
rm "$work/docker-down"
check "cleared mail once every check answers" "] OK" 1

printf '%s\n' "$sonarr" "$bazarr" "$api" > "$work/containers"
check "closing a port is quiet" "] OK" 0
printf '%s\n' "$sonarr" "$bazarr" "$api_open" > "$work/containers"
check "a closed port that reopens alerts" "DRIFT" 1

[ "$fails" = 0 ] || { echo "$fails failed"; exit 1; }
echo "all passed"
