"""The household's browser, as a script: claim the new server with the code the
installer printed, then ask for a film until its first bytes arrive.

    client.py <base url> <code | -> <cookie file> <seconds> [--look-again]

With "-" for the code the cookie file of an earlier run is used (a second run of
the installer must leave people signed in). Prints the time (epoch seconds) at
which the film's first 64 KiB were here. Exit 1 with the reason otherwise.
"""

import json
import sys
import time
import urllib.request

base, code, jar, limit = sys.argv[1], sys.argv[2], sys.argv[3], float(sys.argv[4])
# This talks to a container on this machine: never through a proxy.
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
deadline = time.time() + limit


def call(path, data=None, headers=()):
    req = urllib.request.Request(base + path, data=data, headers=dict(headers))
    return opener.open(req, timeout=20)


def main():
    scan = "--look-again" in sys.argv
    if code == "-":
        cookie = open(jar).read()
    else:
        body = {"code": code, "username": "kim", "password": "a throwaway passphrase"}
        answer = call(
            "/api/setup/claim",
            json.dumps(body).encode(),
            {"Content-Type": "application/json", "Origin": base},
        )
        cookie = answer.headers["Set-Cookie"].split(";")[0]
        with open(jar, "w") as f:
            f.write(cookie)
    auth = {"Cookie": cookie}
    while True:
        films = json.load(call("/api/media/movies", headers=auth))["items"]
        if films:
            break
        if scan:  # the app's "Look again", for a folder that was empty
            call("/api/media/scan", b"", {**auth, "Origin": base})
            scan = False
        if time.time() > deadline:
            sys.exit("no film in the library")
        time.sleep(0.05)
    answer = call(
        f"/api/media/stream/movie/{films[0]['id']}?containers=mp4,mov&video_codecs=h264",
        headers={**auth, "Range": "bytes=0-65535"},
    )
    data = answer.read()
    if len(data) != 65536 or data[4:8] != b"ftyp":
        sys.exit(f"not the film: {len(data)} bytes, {data[:60]!r}")
    print(f"{time.time():.3f}")


try:
    main()
except Exception as e:  # one line for the results table
    sys.exit(f"{type(e).__name__}: {e}")
