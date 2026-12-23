#!/usr/bin/env python3
"""Score media-core's stored matches against independent labels.

    scripts/matcher_score.py matcher-export.db [--list N] [--paths out.jsonl]

Reads the file scripts/matcher-export.sh writes. For every path both servers
hold it compares what media-core stored with what Plex holds: a film by TMDB
id (IMDb id when Plex has no TMDB id), an episode by its show's TVDB or TMDB
id plus season and episode. The owner's corrections (per-path overrides and
locked titles) are reported apart: an override is the owner's own label, so a
stored id that differs from it is an error whatever Plex says, and a locked
title that disagrees with Plex is a Plex error or a judgement call to look at.

Prints counts only, plus the first N disagreements with --list. --paths
writes one {"path", "type"} line per labelled file for
`cargo run -p media-core --example matcher_eval -- --wired`, so a parser
change can be replayed against the same labels offline. Read-only.
"""
import argparse
import json
import re
import sqlite3
import sys


def ids(guid, tags):
    """{'tmdb': 603, 'tvdb': 81189, 'imdb': 'tt0133093'} from Plex's two id forms."""
    out = {}
    for m in re.finditer(r"(tmdb|tvdb|imdb)://(tt\d+|\d+)", tags or ""):
        out[m.group(1)] = m.group(2) if m.group(1) == "imdb" else int(m.group(2))
    m = re.match(r"com\.plexapp\.agents\.(themoviedb|thetvdb|imdb)://(tt\d+|\d+)", guid or "")
    if m:
        key = {"themoviedb": "tmdb", "thetvdb": "tvdb", "imdb": "imdb"}[m.group(1)]
        out.setdefault(key, m.group(2) if key == "imdb" else int(m.group(2)))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("db")
    ap.add_argument("--list", type=int, default=0)
    ap.add_argument("--paths")
    a = ap.parse_args()
    con = sqlite3.connect(f"file:{a.db}?mode=ro", uri=True)
    con.row_factory = sqlite3.Row

    plex = {r["path"]: r for r in con.execute("SELECT * FROM plex_items")}
    overrides = {r["path"]: r for r in con.execute("SELECT * FROM match_overrides")}
    movies = list(con.execute("SELECT * FROM emerald_movies"))
    episodes = list(con.execute("SELECT * FROM emerald_episodes"))
    unmatched = con.execute("SELECT count(*) FROM emerald_unmatched").fetchone()[0]

    n = {k: 0 for k in (
        "film_both", "film_agree", "film_differ", "film_no_id", "film_plex_unlabelled",
        "ep_both", "ep_agree", "ep_show_differ", "ep_slot_differ", "ep_unplaced",
        "ep_plex_unlabelled", "kind_differ", "override_kept", "override_lost",
        "locked_vs_plex")}
    differ = []

    for m in movies:
        o = overrides.get(m["path"])
        if o is not None and o["kind"] == "movie":
            n["override_kept" if o["tmdb_id"] == m["tmdb_id"] else "override_lost"] += 1
        p = plex.get(m["path"])
        if p is None:
            continue
        if p["kind"] != "movie":
            n["kind_differ"] += 1
            differ.append(("kind", m["path"], "film", "episode"))
            continue
        pid = ids(p["guid"], p["ids"])
        if "tmdb" not in pid:
            n["film_plex_unlabelled"] += 1
            continue
        n["film_both"] += 1
        if m["tmdb_id"] is None:
            n["film_no_id"] += 1
            differ.append(("film unmatched", m["path"], None, pid["tmdb"]))
        elif m["tmdb_id"] == pid["tmdb"]:
            n["film_agree"] += 1
        else:
            n["film_differ"] += 1
            n["locked_vs_plex"] += bool(m["match_locked"])
            differ.append(("film locked" if m["match_locked"] else "film", m["path"], m["tmdb_id"], pid["tmdb"]))

    for e in episodes:
        p = plex.get(e["path"])
        if p is None:
            continue
        if p["kind"] != "episode":
            n["kind_differ"] += 1
            differ.append(("kind", e["path"], "episode", "film"))
            continue
        pid = ids(p["show_guid"], p["show_ids"])
        same_show = None
        if e["show_tvdb_id"] is not None and "tvdb" in pid:
            same_show = e["show_tvdb_id"] == pid["tvdb"]
        elif e["show_tmdb_id"] is not None and "tmdb" in pid:
            same_show = e["show_tmdb_id"] == pid["tmdb"]
        if same_show is None or p["season"] is None or p["episode"] is None:
            n["ep_plex_unlabelled"] += 1
            continue
        n["ep_both"] += 1
        if not same_show:
            n["ep_show_differ"] += 1
            n["locked_vs_plex"] += bool(e["match_locked"])
            differ.append(("show locked" if e["match_locked"] else "show", e["path"],
                           e["show_tvdb_id"] or e["show_tmdb_id"], pid.get("tvdb") or pid.get("tmdb")))
        elif e["episode"] == 0:
            n["ep_unplaced"] += 1
            differ.append(("unplaced", e["path"], "S%dE0" % e["season"], "S%dE%d" % (p["season"], p["episode"])))
        elif (e["season"], e["episode"]) == (p["season"], p["episode"]):
            n["ep_agree"] += 1
        else:
            n["ep_slot_differ"] += 1
            differ.append(("slot", e["path"], "S%dE%d" % (e["season"], e["episode"]),
                           "S%dE%d" % (p["season"], p["episode"])))

    files = len(movies) + len(episodes) + unmatched

    def pct(x, of):
        return "%d of %d (%.1f%%)" % (x, of, 100.0 * x / of) if of else "0 of 0"

    print("files scanned            ", files)
    print("with no title row        ", pct(unmatched, files))
    print("films agreeing with Plex ", pct(n["film_agree"], n["film_both"]))
    print("  different film         ", n["film_differ"], "  no id stored", n["film_no_id"])
    print("episodes agreeing        ", pct(n["ep_agree"], n["ep_both"]))
    print("  different show         ", n["ep_show_differ"], "  different slot", n["ep_slot_differ"],
          "  left at episode 0", n["ep_unplaced"])
    print("film in one, episode in other", n["kind_differ"])
    print("no comparable Plex id    ", n["film_plex_unlabelled"] + n["ep_plex_unlabelled"])
    print("overrides honoured       ", pct(n["override_kept"], n["override_kept"] + n["override_lost"]))
    print("locked titles Plex disputes", n["locked_vs_plex"])
    for kind, path, ours, theirs in differ[: a.list]:
        print("%-14s %s | stored %s | Plex %s" % (kind, path, ours, theirs))

    if a.paths:
        with open(a.paths, "w", encoding="utf-8") as f:
            for path, p in plex.items():
                f.write(json.dumps({"path": path, "type": p["kind"]}, ensure_ascii=False) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
