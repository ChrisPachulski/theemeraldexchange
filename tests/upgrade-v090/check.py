"""Is everything still there? Used by run.sh.

    check.py web <base url> <people.json> <installer output>
        ask the running server as each of the old household's people
    check.py rows <old data> <new data>
        compare every row of the four old databases, and the JSON files
"""

import collections
import json
import sqlite3
import sys
import urllib.error
import urllib.request
from pathlib import Path

problems = []
checks = 0


def check(what, got, want=True):
    global checks
    checks += 1
    if got != want:
        problems.append(f"{what}: got {str(got)[:200]}, wanted {str(want)[:200]}")


def web(base, people_file, output):
    told = json.loads(Path(people_file).read_text())
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def call(path, person=None, device=False, method="GET", body=None, headers=None):
        headers = dict(headers or {})
        if person and device:
            headers["Authorization"] = "Bearer " + (person if isinstance(person, str) else person["device"])
        elif person:
            headers["Cookie"] = "eex.session=" + person["session"]
        if body is not None:
            headers |= {"Content-Type": "application/json", "Origin": base}
            body = json.dumps(body).encode()
        req = urllib.request.Request(base + path, data=body, headers=headers, method=method)
        try:
            with opener.open(req, timeout=30) as r:
                data = r.read()
                return r.status, json.loads(data) if "json" in r.headers["Content-Type"] else data
        except urllib.error.HTTPError as e:
            return e.code, e.read()

    people = told["people"]
    here = {k: p for k, p in people.items() if k != "gone"}
    for name, p in here.items():
        for device in (False, True):
            how = f"{name}, {'app' if device else 'browser'}"
            status, me = call("/api/me", p, device)
            check(f"{how}: still signed in", status, 200)
            if status == 200:
                me = me.get("user", me)
                check(f"{how}: same person and role", (me["sub"], me["role"]), (p["sub"], p["role"]))
        status, watch = call("/api/media/watch", p)
        check(f"{name}: watch state", status == 200 and len(json.dumps(watch)) > 1000)
        _, later = call("/api/watchlist", p)
        check(f"{name}: watchlist", json.dumps(later).count('"id"'), 40)
        _, liked = call("/api/feedback", p)
        check(f"{name}: likes", json.dumps(liked).count("Liked "), 40)
        status, _ = call("/api/iptv/favorites", p)
        check(f"{name}: live TV", status, 403 if name == "kid" else 200)
    check("removed member stays out (browser)", call("/api/me", people["gone"])[0], 401)
    check("removed member stays out (app)", call("/api/me", people["gone"], True)[0], 401)
    check("lost phone stays out", call("/api/me", told["lostDevice"], True)[0], 401)
    check("nobody else gets in", call("/api/me")[0], 401)

    owner = people["owner"]
    check("the child's limit", call("/api/policy", people["kid"])[1]["maxContentRating"], "PG")
    check("the server is not up for grabs", call("/api/setup/status")[1]["claimed"])
    for kind in ("movies", "episodes"):
        total = call(f"/api/media/{kind}?limit=1" + ("&q=part" if kind == "episodes" else ""), owner)[1]["total"]
        check(f"library: {kind}", total >= told["counts"][kind] if kind == "movies" else total > 0)
    _, films = call("/api/media/movies?q=night%20harbor", owner)
    film = next(f for f in films["items"] if f["title"] == "Night Harbor")
    status, data = call(
        f"/api/media/stream/movie/{film['id']}?containers=mp4&video_codecs=h264", owner, headers={"Range": "bytes=0-4095"}
    )
    check("a film plays", (status, data[4:8]), (206, b"ftyp"))
    status, data = call(f"/api/dvr/recordings/{told['recording']}/play", owner)
    check("a recording plays", (status, len(data)), (200, 1880))
    _, invites = call("/api/admin/invites", owner)
    check("the open invite", "Mom's iPad" in json.dumps(invites))
    status, answer = call(
        "/api/auth/local/signup", method="POST", body={"code": told["invite"], "inviteCode": told["invite"], "username": "mom", "password": "a long passphrase"}
    )
    check("the open invite works", status, 200)

    # Passkeys are gone: the two people who had one were given passwords.
    given = {}
    for line in Path(output).read_text().splitlines():
        if ": sign in as " in line:
            who, rest = line.strip().split(": sign in as ")
            given[who] = rest.split(" with password ")
    check("passwords for the passkey people", sorted(given), sorted([owner["name"], people["passkey"]["name"]]))
    for who, (name, password) in given.items():
        status, answer = call("/api/auth/local/login", method="POST", body={"username": name, "password": password})
        same = next(p for p in people.values() if p["name"] == who)
        check(f"{who}: signs in with it as the same person", status == 200 and answer["user"]["sub"] == same["sub"])


# Rows a running server is meant to change, and why.
MOVING = {
    "scan_state": "the last scan's report",
    "schema_migrations": "gains rows",
    "server_state": "the last backup's time",
    "sqlite_sequence": "counters",
    "sqlite_stat1": "query statistics",
}
CHANGES = {
    "device_tokens": {"last_seen_at", "last_seen_version"},
    "invites": {"used_count"},  # this test used one
    "collections": {"name"},    # compared below
    # The key a scan matches files with, worked out again from their names on
    # every scan (scanner.rs, "Re-key every show"). Nobody sees it; the title is
    # its own column.
    "shows": {"norm_title"},
}


def rows(old_dir, new_dir):
    import sqlite_vec

    old_dir, new_dir = Path(old_dir), Path(new_dir)
    for file, folder in (("server.db", "backend"), ("iptv.db", "backend"), ("media.db", "media"), ("exchange.db", "taste")):
        dbs = []
        for path in (old_dir / folder / file, new_dir / file):
            c = sqlite3.connect(path)
            c.enable_load_extension(True)
            sqlite_vec.load(c)
            check(f"{path}: sound", c.execute("PRAGMA integrity_check").fetchone()[0], "ok")
            dbs.append(c)
        old, new = dbs
        tables = [
            t
            for (t, sql) in old.execute("SELECT name, sql FROM sqlite_master WHERE type = 'table'")
            if "_fts" not in t and not t.startswith("title_vec_") and t not in MOVING
        ]
        compared = 0
        for t in tables:
            columns = [r[1] for r in old.execute(f"PRAGMA table_info({t})")]
            now = {r[1] for r in new.execute(f"PRAGMA table_info({t})")}
            check(f"{file} {t}: table and columns", set(columns) <= now)
            if not set(columns) <= now:
                continue
            columns = [c for c in columns if c not in CHANGES.get(t, ())]
            query = f"SELECT {', '.join(columns)} FROM {t}"
            before = collections.Counter(old.execute(query))
            lost = before - collections.Counter(new.execute(query))
            compared += sum(before.values())
            for row in list(lost)[:3] if "id" in columns else []:
                at = row[columns.index("id")]
                found = new.execute(f"{query} WHERE id = ?", (at,)).fetchone()
                diff = found and {c: (a, b) for c, a, b in zip(columns, row, found) if a != b}
                print(f"   {file} {t} {at}: {diff or 'gone'}")
            check(f"{file} {t}: {sum(lost.values())} of {sum(before.values())} rows gone or changed, such as {next(iter(lost), None)}", not lost)
            if t == "collections":  # 0026: one name per household, later ones get " (<id>)"
                names = dict(new.execute("SELECT id, name FROM collections"))
                was = old.execute("SELECT id, name FROM collections").fetchall()
                check("collection names", [i for i, n in was if names.get(i) not in (n, f"{n} ({i})")], [])
        print(f"   {file}: {len(tables)} tables, {compared} rows compared")
    for path in sorted((old_dir / "backend").glob("*.json*")):
        was, now = path.read_text(), (new_dir / path.name).read_text()
        if path.suffix == ".jsonl":
            check(f"{path.name}: kept", now.startswith(was))
        else:
            was, now = json.loads(was), json.loads(now)
            check(f"{path.name}: kept", all(now.get(k) == v for k, v in was.items()))


{"web": web, "rows": rows}[sys.argv[1]](*sys.argv[2:])
print(f"   {checks - len(problems)} of {checks} checks passed")
for p in problems:
    print("   FAIL", p)
sys.exit(1 if problems else 0)
