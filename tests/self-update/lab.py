#!/usr/bin/env python3
"""What tests/self-update/run.sh needs beyond a shell. Stdlib only.

  lab.py serve DIR HOST            a file server; prints its port, serves until killed
  lab.py probe URL FILE            polls URL every 50 ms, appends "<time> up|down" on change
  lab.py downtime FILE FROM        seconds URL was down since FROM (unix time), and the longest gap
  lab.py claim BASE CODE JAR       makes the owner; saves the session cookie
  lab.py get BASE PATH JAR         prints the body; exit 1 unless 200
  lab.py watch BASE PATH JAR SECS  plays a stream slowly for SECS; prints what it got
  lab.py progress BASE ID JAR SECS reports a film as watched up to SECS
  lab.py migrate DATADIR           what a newer version's migration would do (runs in its image)
"""
import functools
import glob
import http.server
import json
import sqlite3
import sys
import time
import urllib.error
import urllib.request


def request(base, path, jar=None, body=None, timeout=10):
    headers = {"Origin": base}
    if jar:
        headers["Cookie"] = open(jar).read().strip()
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, headers=headers)
    return urllib.request.urlopen(req, timeout=timeout)


def serve(root, host):
    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *a):
            pass

    srv = http.server.ThreadingHTTPServer((host, 0), functools.partial(Quiet, directory=root))
    print(srv.server_address[1], flush=True)
    srv.serve_forever()


def probe(url, out):
    state = None
    with open(out, "a", buffering=1) as f:
        while True:
            try:
                ok = urllib.request.urlopen(url, timeout=2).status == 200
            except OSError:
                ok = False
            if ok != state:
                state = ok
                f.write(f"{time.time():.3f} {'up' if ok else 'down'}\n")
            time.sleep(0.05)


def downtime(path, since):
    total = longest = 0.0
    down = None
    for line in open(path):
        t, what = line.split()
        t = float(t)
        if t < float(since):
            continue
        if what == "down":
            down = t
        elif down is not None:
            total, longest, down = total + t - down, max(longest, t - down), None
    if down is not None:
        sys.exit("still down")
    print(f"{total:.1f} {longest:.1f}")


def claim(base, code, jar):
    body = {"code": code, "username": "owner", "password": "correct horse battery staple"}
    with request(base, "/api/setup/claim", body=body) as r:
        cookies = [c.split(";")[0] for c in r.headers.get_all("Set-Cookie") or []]
    open(jar, "w").write("; ".join(cookies))


def watch(base, path, jar, secs):
    got, end = 0, time.time() + float(secs)
    with request(base, path, jar) as r:
        while time.time() < end:
            chunk = r.read(64 * 1024)
            if not chunk:
                sys.exit(f"the film ended or broke off after {got} bytes")
            got += len(chunk)
            time.sleep(0.2)
    print(got)


def migrate(data):
    for db in glob.glob(f"{data}/server.db") + glob.glob(f"{data}/media.db"):
        c = sqlite3.connect(db)
        c.execute("INSERT OR IGNORE INTO schema_migrations (version, applied_at, checksum) VALUES (999, '', 'x')")
        have = {r[0] for r in c.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        for old in ("members", "media_watch_state"):
            if old in have:
                c.execute(f"ALTER TABLE {old} RENAME TO {old}_v2")
        c.commit()
        c.close()


def main():
    cmd, *a = sys.argv[1:]
    if cmd == "get":
        try:
            sys.stdout.buffer.write(request(*a).read())
        except urllib.error.HTTPError as e:
            sys.exit(f"{a[1]}: HTTP {e.code} {e.read()[:200]!r}")
    elif cmd == "progress":
        body = {"media_kind": "movie", "media_id": int(a[1]), "position_secs": int(a[3]), "duration_secs": 100, "completed": False}
        request(a[0], "/api/media/watch", a[2], body).read()
    else:
        {"serve": serve, "probe": probe, "downtime": downtime, "claim": claim, "watch": watch, "migrate": migrate}[cmd](*a)


if __name__ == "__main__":
    main()
