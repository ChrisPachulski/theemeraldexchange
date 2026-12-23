"""exchange.db as v0.9.0's Python recommender leaves it: taste.py <db file> with
PYTHONPATH at that release's recommender/. Its own migrator makes the schema
(the sqlite-vec table included); then it is killed with its WAL full."""

import json
import os
import signal
import struct
import sys
from datetime import datetime, timezone
from pathlib import Path

from app import db

path = Path(sys.argv[1])
people = json.loads(Path(sys.argv[2]).read_text())["people"]
db.migrate(db_path=path)
c = db.connect(db_path=path)
c.execute("PRAGMA wal_autocheckpoint = 0")
# Recent: both servers drop shown-title log rows older than their retention.
now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
for n in range(1, 501):
    c.execute(
        "INSERT INTO titles (tmdb_id, kind, title, year, fetched_at) VALUES (?, 'movie', ?, 1999, ?)",
        (n, f"Título {n} \"x\" 映画", now),
    )
dim = c.execute("SELECT sql FROM sqlite_master WHERE name = 'title_vec'").fetchone()
dim = int(dim[0].split("float[")[1].split("]")[0]) if dim else 0
for n in range(1, 21 if dim else 1):
    c.execute(
        "INSERT INTO title_vec (rowid, kind, embedding) VALUES (?, 'movie', ?)",
        (n, struct.pack(f"{dim}f", *([n / 100] * dim))),
    )
for p in people.values():
    for n in range(1, 101):
        signal_name = ("like", "dislike", "watched", "clicked")[n % 4]
        c.execute(
            "INSERT INTO user_feedback (sub, kind, tmdb_id, signal, ts) VALUES (?, 'movie', ?, ?, ?)",
            (p["sub"], n, signal_name, now),
        )
        c.execute(
            "INSERT INTO rec_log (sub, kind, tmdb_id, rank, score, provenance, model_version, ts)"
            " VALUES (?, 'movie', ?, 1, 0.5, '{}', 'v1', ?)",
            (p["sub"], n, now),
        )
c.execute("INSERT INTO household_rejections (kind, tmdb_id, ts) VALUES ('movie', 666, ?)", (now,))
os.kill(os.getpid(), signal.SIGKILL)
