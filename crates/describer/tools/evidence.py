#!/usr/bin/env python3
"""Prepare lines for independent fact-checking, and collect the verdicts.

`evidence.py pack FILM SCRIPT.json NAMES.json OUTDIR` writes items.json,
names.json and one strip per line: the proving frame, then the film just
before, during and just after the line. Give OUTDIR and CHECKER.md, and
nothing else, to each checker.

`evidence.py tally SCRIPT.json VERDICTS.json VERDICTS.json...` prints every
line any checker rejected. A line passes only if every checker accepts it:
on the first film, three lines that passed one check failed the next.

Needs: ffmpeg on PATH, `pip install pillow`.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor


def grab(film, ms, out):
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-threads", "1", "-ss", f"{ms / 1000:.3f}", "-i", film,
                    "-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "3", out], check=True)


def pack(film, script_path, names, outdir):
    from PIL import Image, ImageDraw

    lines = json.load(open(script_path))["lines"]
    os.makedirs(os.path.join(outdir, "strips"), exist_ok=True)
    times = {}
    for l in lines:
        a, b = l["start_ms"], l["start_ms"] + l["audio_ms"]
        times[l["id"]] = [l["frame_ms"], max(0, a - 500), (a + b) // 2, b + 1000]
    items = []
    with tempfile.TemporaryDirectory() as tmp:
        path = lambda ms: os.path.join(tmp, f"{ms}.jpg")
        with ThreadPoolExecutor(4) as pool:
            list(pool.map(lambda ms: grab(film, ms, path(ms)), sorted({t for ts in times.values() for t in ts})))
        for l in lines:
            tiles = []
            for n, ms in enumerate(times[l["id"]]):
                if not os.path.exists(path(ms)):
                    if n == 0:
                        sys.exit(f"line {l['id']}: no picture at its proving time {ms}")
                    continue
                with Image.open(path(ms)) as im:
                    tile = im.convert("RGB")
                ImageDraw.Draw(tile).text((4, 4), f"{ms} ms{' PROOF' if n == 0 else ''}", fill=(255, 255, 0))
                tiles.append(tile)
            w, h = tiles[0].size
            sheet = Image.new("RGB", (w * 2, h * 2))
            for n, tile in enumerate(tiles):
                sheet.paste(tile, ((n % 2) * w, (n // 2) * h))
            strip = f"strips/{l['id']:04d}.jpg"
            sheet.save(os.path.join(outdir, strip), quality=82)
            items.append({"item": l["id"], "strip": strip, "at_ms": l["start_ms"], "text": l["text"]})
    json.dump(items, open(os.path.join(outdir, "items.json"), "w"), indent=0)
    shutil.copy(names, os.path.join(outdir, "names.json"))
    print(f"{len(items)} lines packed", file=sys.stderr)


def tally(script_path, verdict_paths):
    lines = {l["id"]: l for l in json.load(open(script_path))["lines"]}
    rejected = {}
    for p in verdict_paths:
        verdicts = {v["item"]: v for v in json.load(open(p))}
        if set(verdicts) != set(lines):
            sys.exit(f"{p}: verdicts do not cover the script exactly")
        for n, v in verdicts.items():
            if v["verdict"] != "accept":
                rejected.setdefault(n, []).append(v.get("reason", ""))
    print(json.dumps([{"id": n, "text": lines[n]["text"], "reasons": r} for n, r in sorted(rejected.items())], indent=1))
    print(f"{len(lines) - len(rejected)} of {len(lines)} lines passed every check", file=sys.stderr)


if __name__ == "__main__":
    a = sys.argv[1:]
    if len(a) == 5 and a[0] == "pack":
        pack(*a[1:])
    elif len(a) >= 3 and a[0] == "tally":
        tally(a[1], a[2:])
    else:
        sys.exit(__doc__)
