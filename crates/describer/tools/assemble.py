#!/usr/bin/env python3
"""Join writers' parts into one script and settle each line's start time.

`assemble.py join OUT.json FILM_NAME PART.json...` numbers the lines.
`assemble.py settle SCRIPT.json GAPS.json` runs after voicing: a voiced clip
that would run past its gap is moved earlier inside the gap when there is
room (never before the previous line plus a pause); a clip longer than its
gap is dropped from the script and listed, for a rewrite. It never moves a
line out of the gap its writer chose.
"""
import json
import sys

PAUSE_MS = 600
TAIL_MS = 100


def join(out, film, parts):
    lines = []
    for p in parts:
        lines += json.load(open(p))["lines"]
    lines.sort(key=lambda l: l["start_ms"])
    for n, l in enumerate(lines, 1):
        l["id"] = n
    json.dump({"film": film, "lines": lines}, open(out, "w"), indent=1)
    print(f"{len(lines)} lines", file=sys.stderr)


def settle(script_path, gaps_path):
    script = json.load(open(script_path))
    gaps = {g["id"]: g for g in json.load(open(gaps_path))}
    kept, dropped, moved = [], [], 0
    prev_end = 0
    for l in sorted(script["lines"], key=lambda l: l["start_ms"]):
        g = gaps.get(l.get("gap"))
        if g is None:
            g = next((x for x in gaps.values() if x["start_ms"] <= l["start_ms"] < x["end_ms"]), None)
        if g is None:
            dropped.append({"id": l["id"], "why": "not in a gap", "text": l["text"]})
            continue
        earliest = max(g["start_ms"] + 50, prev_end + PAUSE_MS)
        latest = g["end_ms"] - TAIL_MS - l["audio_ms"]
        if latest < earliest:
            dropped.append({"id": l["id"], "why": f"{l['audio_ms']} ms clip, {max(0, g['end_ms'] - TAIL_MS - earliest)} ms of room", "text": l["text"]})
            continue
        start = min(max(l["start_ms"], earliest), latest)
        if start != l["start_ms"]:
            moved += 1
            l["start_ms"] = start
        prev_end = start + l["audio_ms"]
        kept.append(l)
    script["lines"] = kept
    json.dump(script, open(script_path, "w"), indent=1)
    json.dump(dropped, open(script_path + ".dropped.json", "w"), indent=1)
    print(f"{len(kept)} kept, {moved} moved, {len(dropped)} dropped", file=sys.stderr)


if __name__ == "__main__":
    a = sys.argv[1:]
    if len(a) >= 4 and a[0] == "join":
        join(a[1], a[2], a[3:])
    elif len(a) == 3 and a[0] == "settle":
        settle(a[1], a[2])
    else:
        sys.exit(__doc__)
