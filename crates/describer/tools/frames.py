#!/usr/bin/env python3
"""Cut the pictures the writer looks at.

Samples one frame every STEP ms inside each gap and tiles them, six to a
sheet, with each frame's film time printed on it. The writer cites one of
those times as a line's proving frame; `--proof` then stores that single
frame at reading size beside the script.

Usage: frames.py sheets FILM GAPS.json OUTDIR [--step-ms 2000]
       frames.py proof  FILM SCRIPT.json     (writes frames/<id>.jpg, updates the script)
Needs: ffmpeg on PATH, `pip install pillow`.
"""
import json
import os
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor


WORKERS = 4  # ffmpeg seeks at once


def grab(film: str, ms: int, out: str, width: int) -> None:
    subprocess.run(
        ["ffmpeg", "-v", "error", "-y", "-threads", "1", "-ss", f"{ms / 1000:.3f}", "-i", film, "-frames:v", "1",
         "-vf", f"scale={width}:-2", "-q:v", "4", out],
        check=True,
    )


def sheets(film: str, gaps_path: str, outdir: str, step: int) -> None:
    from PIL import Image, ImageDraw

    os.makedirs(outdir, exist_ok=True)
    wanted = {}
    for gap in json.load(open(gaps_path)):
        wanted[gap["id"]] = list(range(gap["start_ms"] + 300, gap["end_ms"] - 200, step)) or [
            (gap["start_ms"] + gap["end_ms"]) // 2]
    index = []
    with tempfile.TemporaryDirectory() as tmp:
        path = lambda ms: os.path.join(tmp, f"{ms}.jpg")
        with ThreadPoolExecutor(WORKERS) as pool:
            list(pool.map(lambda ms: grab(film, ms, path(ms), 512),
                          [ms for times in wanted.values() for ms in times]))
        for gap_id, times in wanted.items():
            # Sound can outlast the picture: a time with no frame gets no tile.
            times = [ms for ms in times if os.path.exists(path(ms))]
            for part, i in enumerate(range(0, len(times), 6)):
                chunk = times[i:i + 6]
                tiles = []
                for ms in chunk:
                    with Image.open(path(ms)) as im:
                        tile = im.convert("RGB")
                    draw = ImageDraw.Draw(tile)
                    draw.rectangle([0, 0, 118, 16], fill=(0, 0, 0))
                    draw.text((3, 2), f"{ms} ms", fill=(255, 255, 0))
                    tiles.append(tile)
                w, h = tiles[0].size
                sheet = Image.new("RGB", (w * 3, h * ((len(tiles) + 2) // 3)))
                for n, tile in enumerate(tiles):
                    sheet.paste(tile, ((n % 3) * w, (n // 3) * h))
                name = f"gap{gap_id:03d}_{part:02d}.jpg"
                sheet.save(os.path.join(outdir, name), quality=80)
                index.append({"gap": gap_id, "sheet": name, "frame_ms": chunk})
    json.dump(index, open(os.path.join(outdir, "index.json"), "w"), indent=1)
    print(f"{len(index)} sheets", file=sys.stderr)


def proof(film: str, script_path: str) -> None:
    script = json.load(open(script_path))
    base = os.path.dirname(os.path.abspath(script_path))
    os.makedirs(os.path.join(base, "frames"), exist_ok=True)
    lines = [l for l in script["lines"] if l.get("frame_ms") is not None]
    for line in lines:
        line["frame"] = f"frames/{line['id']:04d}.jpg"
        stale = os.path.join(base, line["frame"])
        if os.path.exists(stale):
            os.remove(stale)
    with ThreadPoolExecutor(WORKERS) as pool:
        list(pool.map(lambda l: grab(film, l["frame_ms"], os.path.join(base, l["frame"]), 640), lines))
    missing = [l["id"] for l in lines if not os.path.exists(os.path.join(base, l["frame"]))]
    if missing:
        sys.exit(f"no picture at the cited time for lines {missing}")
    json.dump(script, open(script_path, "w"), indent=1)


if __name__ == "__main__":
    a = sys.argv[1:]
    if len(a) >= 4 and a[0] == "sheets":
        step = int(a[a.index("--step-ms") + 1]) if "--step-ms" in a else 2000
        sheets(a[1], a[2], a[3], step)
    elif len(a) == 3 and a[0] == "proof":
        proof(a[1], a[2])
    else:
        sys.exit(__doc__)
