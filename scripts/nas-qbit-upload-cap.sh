#!/usr/bin/env bash
# Cap qBittorrent's upload on the NAS. An uncapped seed filled the household's
# internet upload, and a TV at home, which streams through the public tunnel,
# gave up loading (Bluey, 2026-12-29). Safe to run again; it prints the limits
# in force. CAP_KIB sets the cap in KiB/s (default 2500, about 20 Mbps).
#   NAS_HOST=10.0.0.52 scripts/nas-qbit-upload-cap.sh
set -euo pipefail

cap="${CAP_KIB:-2500}"
[[ "$cap" =~ ^[1-9][0-9]*$ ]] || { echo "CAP_KIB must be a positive whole number" >&2; exit 2; }

# The WebUI login is the one Sonarr already holds; it is never printed.
ssh "${NAS_USER:-root}@${NAS_HOST:-theemeraldexchange}" python3 - "$cap" <<'PY'
import http.cookiejar, json, socket, sqlite3, sys, urllib.parse, urllib.request

db = sqlite3.connect("file:/mnt/user/appdata/sonarr/sonarr.db?mode=ro", uri=True)
row = db.execute("select Settings from DownloadClients where Implementation='QBittorrent'").fetchone()
login = json.loads(row[0])
base = "http://%s:%s" % (socket.gethostbyname(socket.gethostname()), 8082)
web = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
web.addheaders = [("Referer", base)]


def call(path, form=None):
    data = urllib.parse.urlencode(form).encode() if form else None
    return web.open(base + "/api/v2/" + path, data, timeout=15).read()


call("auth/login", {"username": login["username"], "password": login["password"]})
limit = int(sys.argv[1]) * 1024
call("app/setPreferences", {"json": json.dumps({"up_limit": limit, "alt_up_limit": limit})})
now = json.loads(call("app/preferences"))
print("up_limit", now["up_limit"], "alt_up_limit", now["alt_up_limit"])
if now["up_limit"] != limit or now["alt_up_limit"] != limit:
    sys.exit("the cap did not take")
PY
