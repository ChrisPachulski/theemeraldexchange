#!/usr/bin/env bash
# remote-lab — watching a film away from home, measured with real Tailscale
# clients on a SIMULATED NETWORK, with headscale in place of Tailscale's own
# servers. Nothing here talks to Tailscale or needs an account.
#
#      home (NAT, 20 Mbit/s up)      "internet"       away (NAT, 50 Mbit/s)
#   emerald + tailscale -- router -- headscale+relay -- router -- phone
#
# The server side is the shipped one-container bundle, installed by the shipped
# selfhost/install.sh. The home router forwards no port, so the phone can only
# get in through Tailscale. The run:
#   1. installs without remote access and scans for open ports,
#   2. re-runs the installer with TS_AUTHKEY to add it,
#   3. claims the server and signs in from the phone through the proxy,
#   4. times "ask for the film" -> "its first second is here": direct path and
#      relayed path (UDP blocked), phone connected and phone just switched on,
#   5. scans again,
#   6. expires the auth keys and restarts, the bundle beside a container with the
#      old setting (TS_AUTH_ONCE unset): the bundle stays connected, the old one
#      presents its dead key again and is out,
#   7. signs the bundle out and brings it back with the installer's link.
#
# headscale cannot issue certificates. So the installer ends on its "switch on
# HTTPS" message here, and the lab then plants a certificate from a throwaway
# authority where Tailscale keeps its own, and applies the shipped serve config
# by hand: the film is measured over the same https proxy a household gets.
#
#   EMERALD_IMAGE=emerald:local tests/remote-lab/run.sh
#
# Env: EMERALD_IMAGE (required: a one-container image), LAB_REPEAT (default 5
# films per case), LAB_LINK_WAIT (seconds between showing the link and tapping
# it, default 5; above 60 it outlasts the image's own sign-in limit),
# LAB_KEEP=1 (leave everything up).
# Needs docker + compose, openssl, /dev/net/tun. About two minutes.
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
image="${EMERALD_IMAGE:?set EMERALD_IMAGE to a one-container image}"
ts_image="$(sed -n 's/^ *image: \(tailscale\/tailscale.*\)$/\1/p' "$repo/selfhost/docker-compose.one.yml")"
# 0.27.0 checks an auth key every time one is presented. The versions tried on
# either side of it (0.24 to 0.26, 0.28) let a node they know back in whatever
# key it shows, which would hide step 6. Which of the two Tailscale's own servers
# do cannot be seen from here.
hs_image="headscale/headscale:0.27.0"
py_image="python:3.13-alpine"
repeat="${LAB_REPEAT:-5}"
p="remotelab-$$"
net="10.$((200 + RANDOM % 50))"
hs_ip="$net.0.10"; home_wan="$net.0.20"; away_wan="$net.0.30"
domain=emerald.tail.lab.test
site="https://$domain"
login=https://hs.lab.test
work="$(mktemp -d "${TMPDIR:-/tmp}/$p.XXXXXX")"
chmod 755 "$work"
export COMPOSE_PROJECT_NAME="$p"

say() { printf "\n== %s  [%ss]\n" "$*" "$SECONDS"; }
die() { echo "FAIL: $*" >&2; exit 1; }
cleanup() {
  rc=$?
  if [[ "${LAB_KEEP:-0}" == 1 ]]; then echo "kept: $p, $work"; return; fi
  if [[ $rc != 0 ]]; then 
    docker logs --tail 30 "$p-tailscale" 2>&1 | sed 's/^/  server| /' || true
    docker logs --tail 60 "$p-emerald" 2>&1 | sed 's/^/  emerald| /' || true
    docker logs --tail 30 "$p-phone" 2>&1 | sed 's/^/  phone| /' || true
    docker exec "$p-phone" tailscale status 2>&1 | sed 's/^/  phone| /' || true
    docker exec "$p-phone" tailscale ping -c 2 "${server_ts:-100.64.0.2}" 2>&1 | sed 's/^/  phone| /' || true
  fi
  for c in old emerald-lan phone-app phone emerald tailscale home-router away-router hs; do
    docker rm -f -v "$p-$c" >/dev/null 2>&1 || true
  done
  docker volume rm "${p}_emerald-data" "${p}_tailscale-state" >/dev/null 2>&1 || true
  for n in home away wan; do docker network rm "$p-$n" >/dev/null 2>&1 || true; done
  rm -rf "${work:?}"
}
trap cleanup EXIT
# Run "$@" until it succeeds, at most $1 seconds.
until_ok() {
  local end=$((SECONDS + $1)); shift
  until "$@"; do ((SECONDS < end)) || return 1; sleep 0.3; done
}
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.2f", (b - a) / 1000 }'; }
ms() { echo $(($(date +%s%N) / 1000000)); }

# ── the film: 1080p H.264 at 8 Mbit/s, 10 seconds ──
say "Making the film"
mkdir -p "$work/media/Movies/Night Harbor (2019)" "$work/hs" "$work/server"
chmod 777 "$work/media/Movies/Night Harbor (2019)"
film="/m/Night Harbor (2019).mp4"
ff() { docker run --rm --network none --name "$p-ff" -v "$work/media/Movies/Night Harbor (2019):/m" --entrypoint "$1" "$image" "${@:2}"; }
ff ffmpeg -v error -f lavfi -i "testsrc2=size=1920x1080:rate=24:duration=10,noise=alls=12:allf=t" \
  -f lavfi -i "sine=frequency=440:duration=10" -c:v libx264 -preset ultrafast -pix_fmt yuv420p \
  -g 48 -b:v 8M -minrate 8M -maxrate 8M -bufsize 8M -c:a aac -b:a 160k -movflags +faststart "$film"
# Everything up to the last byte of the last frame shown before 1.0 s.
LAB_FIRST_SECOND="$(ff ffprobe -v error -show_entries packet=pts_time,size,pos -of csv=p=0 "$film" |
  awk -F, '$1 < 1.0 && $3 + $2 > m { m = $3 + $2 } END { print m }')"
rate="$(ff ffprobe -v error -show_entries format=bit_rate -of csv=p=0 "$film")"
echo "  $((rate / 1000)) kbit/s; its first second is the first $LAB_FIRST_SECOND bytes"

# ── a throwaway certificate authority ──
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj "/CN=remote-lab" \
  -addext keyUsage=critical,keyCertSign,cRLSign \
  -keyout "$work/ca.key" -out "$work/ca.crt" 2>/dev/null
cert() { # file name
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$2" -keyout "$work/$1.key" -out "$work/$1.csr" 2>/dev/null
  openssl x509 -req -in "$work/$1.csr" -CA "$work/ca.crt" -CAkey "$work/ca.key" -CAcreateserial -days 2 \
    -extfile <(printf 'subjectAltName=DNS:%s\nauthorityKeyIdentifier=keyid\n' "$2") -out "$work/$1.crt" 2>/dev/null
}
cert hs/tls hs.lab.test
cert emerald "$domain"
chmod 644 "$work"/hs/* "$work"/*.crt

# ── the network ──
say "Building the simulated network"
docker network create --internal --subnet "$net.0.0/24" "$p-wan" >/dev/null
for side in home away; do
  # The bridge holds no address, so the lab's router can be the gateway (.1).
  docker network create --subnet "$net.$([[ $side == home ]] && echo 1 || echo 2).0/24" \
    -o com.docker.network.bridge.inhibit_ipv4=true "$p-$side" >/dev/null
done
cat > "$work/hs/config.yaml" <<YAML
server_url: $login
listen_addr: 0.0.0.0:443
tls_cert_path: /etc/headscale/tls.crt
tls_key_path: /etc/headscale/tls.key
noise: { private_key_path: /var/lib/headscale/noise.key }
prefixes: { v4: 100.64.0.0/10, v6: "fd7a:115c:a1e0::/48", allocation: sequential }
derp:
  server:
    enabled: true
    region_id: 999
    region_code: lab
    region_name: lab
    stun_listen_addr: 0.0.0.0:3478
    private_key_path: /var/lib/headscale/derp.key
    automatically_add_embedded_derp_region: true
  urls: []
  auto_update_enabled: false
disable_check_updates: true
database: { type: sqlite, sqlite: { path: /var/lib/headscale/db.sqlite } }
dns: { magic_dns: true, base_domain: tail.lab.test, override_local_dns: false, nameservers: { global: [] } }
unix_socket: /var/run/headscale/headscale.sock
YAML
docker run -d --name "$p-hs" --network "$p-wan" --ip "$hs_ip" -v "$work/hs:/etc/headscale:ro" \
  --tmpfs /var/lib/headscale --tmpfs /var/run/headscale "$hs_image" serve >/dev/null
# router <side> <wan address> <lan .1 address> <Mbit/s> <shaped: wan|lan>
router() {
  docker run -d --name "$p-$1-router" --network "$p-wan" --ip "$2" --cap-add NET_ADMIN \
    --sysctl net.ipv4.ip_forward=1 --entrypoint sleep "$ts_image" infinity >/dev/null
  docker network connect "$p-$1" "$p-$1-router"
  docker exec "$p-$1-router" sh -ec '
    wan=$(ip -o addr | awk -v a="$1/" "index(\$4, a) == 1 { print \$2 }")
    lan=$(ip -o -4 addr | awk "{ print \$2 }" | grep -v -e "^lo$" -e "^$wan$")
    ip route del default 2>/dev/null || true
    ip addr add "$2/24" dev "$lan"
    iptables -P FORWARD DROP
    iptables -A FORWARD -i "$lan" -o "$wan" -j ACCEPT
    iptables -A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
    iptables -t nat -A POSTROUTING -o "$wan" -j MASQUERADE
    # Drop unasked-for UDP as a home router does. Accepted, it would claim the
    # port in the NAT table and no two clients could ever connect directly.
    iptables -A INPUT -i "$wan" -p udp -j DROP
    if [ "$4" = wan ]; then dev=$wan; else dev=$lan; fi
    # 25 ms each way where the kernel can delay packets; else only the speed.
    if tc qdisc add dev "$dev" root netem delay 25ms rate "$3mbit" 2>/dev/null; then echo delay; else
      tc qdisc add dev "$dev" root tbf rate "$3mbit" burst 64k latency 100ms; echo nodelay; fi
  ' sh "$2" "$3" "$4" "$5"
}
delay="$(router home "$home_wan" "$net.1.1" 20 wan)"
router away "$away_wan" "$net.2.1" 50 lan >/dev/null
hs() { docker exec "$p-hs" headscale "$@"; }
until_ok 20 hs users create lab >/dev/null 2>&1 || die "headscale did not start"
newkey() { hs preauthkeys create --user 1 --reusable --expiration 1h 2>/dev/null | grep -oE '(hskey-auth-[A-Za-z0-9_-]+|[0-9a-f]{48})' | tail -n 1; }

# ── the household installs, without remote access ──
# The shipped installer and files, untouched. A `docker` in front of the real
# one adds this override, which joins the bundle to the lab's home network and
# tells Tailscale where headscale is.
cat > "$work/lab.yml" <<YAML
services:
  emerald: { container_name: $p-emerald, ports: !reset [] }
  tailscale:
    container_name: $p-tailscale
    extra_hosts: ["hs.lab.test:$hs_ip"]
    environment: { TS_EXTRA_ARGS: "--login-server=$login", SSL_CERT_FILE: /lab/ca.crt, TS_NO_LOGS_NO_SUPPORT: "true" }
    volumes: ["$work/ca.crt:/lab/ca.crt:ro"]
networks:
  default: { external: true, name: $p-home }
YAML
mkdir "$work/bin"
cat > "$work/bin/docker" <<SH
#!/bin/sh
if [ "\$1 \$2" = "compose -f" ]; then
  file=\$3; shift 3
  exec "$(command -v docker)" compose -f "\$file" -f "$work/lab.yml" "\$@"
fi
exec "$(command -v docker)" "\$@"
SH
chmod 755 "$work/bin/docker"
# As a household does it: the script arrives on stdin.
install() { (cd "$work/server" && env EMERALD_PULL=0 EMERALD_IMAGE="$image" EMERALD_SOURCE="$repo/selfhost" PATH="$work/bin:$PATH" "$@" sh -s -- "$work/media" < "$repo/selfhost/install.sh" 2>&1); }

say "Installing (EMERALD_BUNDLE=one)"
install EMERALD_BUNDLE=one > "$work/install1.log" || { cat "$work/install1.log"; die "install"; }
grep -m1 'is running' "$work/install1.log"
# The phone runs plain tailscaled: the image's start program exits when Tailscale
# is switched off, which is exactly what a phone does.
docker run -d --name "$p-phone" --network "$p-away" --add-host "hs.lab.test:$hs_ip" --cap-add NET_ADMIN \
  --device /dev/net/tun -v "$work/ca.crt:/lab/ca.crt:ro" -e SSL_CERT_FILE=/lab/ca.crt -e TS_NO_LOGS_NO_SUPPORT=true \
  --entrypoint tailscaled "$ts_image" --statedir=/var/lib/tailscale >/dev/null
phone() { docker exec "$p-phone" tailscale "$@"; }
phone_up() { phone up --login-server="$login" --accept-dns=false --hostname=phone "$@"; }
until_ok 20 phone_up --auth-key="$(newkey)" --timeout=5s >/dev/null 2>&1 || die "the phone could not connect"
app() { # name, container whose network it shares or network, extra docker args
  docker run -d --name "$p-$1" --network "$2" -v "$repo/tests/remote-lab/client.py:/client.py:ro" \
    -v "$work/ca.crt:/ca.crt:ro" "$py_image" sleep infinity >/dev/null
}
app phone-app "container:$p-phone"
app emerald-lan "$p-home"
ip_of() { docker inspect -f "{{(index .NetworkSettings.Networks \"$p-home\").IPAddress}}" "$p-$1"; }
wan_scan() { docker exec "$p-phone-app" python /client.py scan "$home_wan"; }
lan_scan() { docker exec "$p-emerald-lan" python /client.py scan "$(ip_of "$1")"; }
wan_scan > "$work/wan0"

say "Adding remote access: TS_AUTHKEY=... sh install.sh"
key="$(newkey)"; [[ -n "$key" ]] || die "no auth key"
install TS_AUTHKEY="$key" > "$work/install2.log" || { cat "$work/install2.log"; die "install"; }
sed -n '/Setting up away/,$p' "$work/install2.log" | sed 's/^/  | /'
if grep -qF "$key" "$work/install1.log" "$work/install2.log"; then die "the auth key was printed"; fi
[[ "$(stat -c %a "$work/server/.env")" == 600 ]] || die ".env is not 0600"
grep -q "One setting left" "$work/install2.log" || die "the installer did not notice that HTTPS is off"
echo "  the key is in .env (0600) and in no output"

# ── what the household's tailnet would do by itself: a certificate ──
ts() { docker exec "$p-tailscale" tailscale "$@"; }
serve_https() {
  docker exec "$p-tailscale" mkdir -p /var/lib/tailscale/certs
  docker exec -i "$p-tailscale" sh -c "cat > /var/lib/tailscale/certs/$domain.crt" < "$work/emerald.crt"
  docker exec -i "$p-tailscale" sh -c "cat > /var/lib/tailscale/certs/$domain.key" < "$work/emerald.key"
  docker exec "$p-tailscale" cat /tmp/serve/serve.json | sed "s/\${TS_CERT_DOMAIN}/$domain/g" |
    docker exec -i "$p-tailscale" tailscale serve set-raw
}
serve_https
server_ts="$(ts ip -4)"
client() { docker exec -e LAB_CONNECT="$server_ts" -e LAB_CA=/ca.crt -e LAB_FIRST_SECOND="$LAB_FIRST_SECOND" "$p-phone-app" python /client.py "$@"; }

say "Signing in from the phone, $site"
if docker exec "$p-phone-app" python -c "import socket; socket.create_connection(('$(ip_of emerald)', 3001), 3)" 2>/dev/null; then
  die "the phone reaches the server without Tailscale: the lab proves nothing"
fi
until_ok 20 phone ping -c 1 --until-direct=false "$server_ts" >/dev/null 2>&1 || die "the phone does not see the server"
cookie="$(client claim "$site" "$(docker exec "$p-emerald" cat /data/claim-code)")"

# ── the measurements ──
via() { phone ping -c 1 --until-direct=false --timeout 2s "$server_ts" 2>/dev/null | grep -q "$1"; }
row() { sort -n | awk -v n="$1" '{ v[NR] = $1 } END { printf "%-44s %6.2f %6.2f %6.2f  (%d)\n", n, v[1], v[int((NR + 1) / 2)], v[NR], NR }' >> "$work/table"; }
woken() { # the phone's Tailscale is off; switch it on and press play
  local _ t0
  for _ in 1 2 3; do
    phone down; sleep 1
    t0="$(ms)"
    phone_up
    client film "$site" "$cookie" 1 >/dev/null
    secs "$t0" "$(ms)"; echo
  done
}
say "Measuring"
docker exec -e LAB_FIRST_SECOND="$LAB_FIRST_SECOND" "$p-emerald-lan" python /client.py film "http://$(ip_of emerald):3001" "$cookie" "$repeat" | row "at home, no Tailscale (for comparison)"
until_ok 30 via "via $home_wan:" || die "no direct path"
client film "$site" "$cookie" "$repeat" | row "away, direct, phone connected"
woken | row "away, direct, phone's Tailscale switched on"
docker exec "$p-away-router" iptables -I FORWARD -p udp -j DROP
until_ok 40 via "via DERP" || die "no relayed path"
client film "$site" "$cookie" "$repeat" | row "away, relayed, phone connected"
woken | row "away, relayed, phone's Tailscale switched on"
via "via DERP" || die "the relayed case did not stay relayed"
docker exec "$p-away-router" iptables -D FORWARD -p udp -j DROP

wan_scan > "$work/wan1" & lan_scan tailscale > "$work/lants" & wait
docker port "$p-tailscale" > "$work/published"

# ── an expired key and a restart ──
say "Expired key, then a restart"
connected() { [[ "$(docker exec "$1" tailscale status --json 2>/dev/null | sed -n 's/^  "BackendState": "\(.*\)",$/\1/p')" == Running ]]; }
old_key="$(newkey)"
docker run -d --name "$p-old" --restart unless-stopped --network "$p-home" --add-host "hs.lab.test:$hs_ip" --cap-drop ALL \
  -v "$work/ca.crt:/lab/ca.crt:ro" -e SSL_CERT_FILE=/lab/ca.crt -e TS_STATE_DIR=/var/lib/tailscale -e TS_NO_LOGS_NO_SUPPORT=true \
  -e TS_HOSTNAME=old -e "TS_EXTRA_ARGS=--login-server=$login" -e TS_AUTHKEY="$old_key" "$ts_image" >/dev/null
until_ok 20 connected "$p-old" || die "the old-setting node never connected"
until_ok 10 docker exec "$p-old" sh -c 'test -s /var/lib/tailscale/tailscaled.state'
for k in "$key" "$old_key"; do hs preauthkeys expire --user 1 "$k" >/dev/null 2>&1 || die "could not expire a key"; done
since="$(date +%s)"
docker restart -t 5 "$p-tailscale" "$p-old" >/dev/null
sleep 5
until_ok 20 connected "$p-tailscale" || die "the bundle did not come back after its key expired"
until_ok 20 phone ping -c 1 --until-direct=false "$server_ts" >/dev/null || die "the phone lost the server"
serve_https
client film "$site" "$cookie" 1 >/dev/null
again() { docker logs --since "$since" "$1" 2>&1 | grep -c "Running 'tailscale up'" || true; }
[[ "$(again "$p-tailscale")" == 0 ]] || die "the bundle signed in again after a restart"
echo "  ok    this bundle: connected, the film plays, the dead key was not presented again"
[[ "$(again "$p-old")" -ge 1 ]] || die "the old setting did not present its key: this check proves nothing"
if connected "$p-old"; then die "the old setting survived an expired key: this check proves nothing"; fi
echo "  ok    old setting: presented it, and is not connected $(($(date +%s) - since)) s after the restart. Its log:"
docker logs --since "$since" "$p-old" 2>&1 | grep -iE 'http 40|expired|invalid|failed to auth' | grep -vF "$old_key" | tail -n 1 | cut -c1-200 | sed 's/^/          /' || true

# ── signed out: the installer brings the link ──
say "Signed out, then EMERALD_REMOTE=1 sh install.sh; the link is tapped after ${LAB_LINK_WAIT:-5} s"
hs nodes delete --identifier 2 --force >/dev/null 2>&1 || die "could not remove the server from the network"
docker restart -t 5 "$p-tailscale" >/dev/null
until_ok 60 docker exec "$p-tailscale" 2>/dev/null sh -c 'tailscale status --json 2>/dev/null | grep -q AuthURL.*register' || die "no link"
install EMERALD_REMOTE=1 EMERALD_REMOTE_WAIT=$((${LAB_LINK_WAIT:-5} + 40)) > "$work/install3.log" &
installer=$!
until_ok 30 grep -q "$login/register/" "$work/install3.log" || { cat "$work/install3.log"; die "the installer showed no link"; }
sleep "${LAB_LINK_WAIT:-5}"
hs nodes register --user lab --key "$(sed -n "s|.*$login/register/||p" "$work/install3.log" | head -n 1)" >/dev/null 2>&1 || die "register"
wait "$installer" || die "install"
sed -n '/Setting up away/,$p' "$work/install3.log" | sed 's/^/  | /'
grep -q "Signed in" "$work/install3.log" || die "the tapped link did not sign the server in"
echo "  ok    back, with one tap; the dead key in .env was refused and named"
grep -q "did not accept the auth key" "$work/install3.log" || die "the refused key was not named"

say "Result: simulated network, headscale in place of Tailscale's own servers"
echo "Seconds from asking for the film to holding its first second (8 Mbit/s 1080p H.264,"
echo "home upload 20 Mbit/s, phone download 50 Mbit/s, $([[ $delay == delay ]] && echo '50 ms added round trip' || echo 'NO added delay: this kernel has no netem'))"
printf '%-44s %6s %6s %6s\n' "" best median worst
cat "$work/table"
echo
echo "Open TCP ports, all 65535 tried          before   with remote access"
printf '%-40s %-8s %s\n' "home router, seen from outside" "$(cat "$work/wan0")" "$(cat "$work/wan1")"
printf '%-40s %-8s %s\n' "tailscale container, seen from home" "-" "$(cat "$work/lants")"
printf '%-40s %-8s %s\n' "ports docker publishes for tailscale" "-" "$(cat "$work/published" | grep . || echo none)"
[[ "$(cat "$work/wan1")" == none && ! -s "$work/published" ]] || die "remote access opened a port"
echo
echo "PASS in ${SECONDS}s"
