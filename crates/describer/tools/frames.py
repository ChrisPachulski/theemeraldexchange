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


def grab(film: str, ms: int, out: str, width: int) -> None:
    subprocess.run(
        ["ffmpeg", "-v", "error", "-y", "-ss", f"{ms / 1000:.3f}", "-i", film, "-frames:v", "1",
         "-vf", f"scale={width}:-2", "-q:v", "4", out],
        check=True,
    )


def sheets(film: str, gaps_path: str, outdir: str, step: int) -> None:
    from PIL import Image, ImageDraw

    os.makedirs(outdir, exist_ok=True)
    index = []
    for gap in json.load(open(gaps_path)):
        times = list(range(gap["start_ms"] + 300, gap["end_ms"] - 200, step)) or [
            (gap["start_ms"] + gap["end_ms"]) // 2]
        for part, i in enumerate(range(0, len(times), 6)):
            chunk = times[i:i + 6]
            tiles = []
            for ms in chunk:
                tmp = os.path.join(outdir, "tmp.jpg")
                grab(film, ms, tmp, 512)
                tile = Image.open(tmp).convert("RGB")
                draw = ImageDraw.Draw(tile)
                draw.rectangle([0, 0, 118, 16], fill=(0, 0, 0))
                draw.text((3, 2), f"{ms} ms", fill=(255, 255, 0))
                tiles.append(tile)
            w, h = tiles[0].size
            sheet = Image.new("RGB", (w * 3, h * ((len(tiles) + 2) // 3)))
            for n, tile in enumerate(tiles):
                sheet.paste(tile, ((n % 3) * w, (n // 3) * h))
            name = f"gap{gap['id']:03d}_{part:02d}.jpg"
            sheet.save(os.path.join(outdir, name), quality=80)
            index.append({"gap": gap["id"], "sheet": name, "frame_ms": chunk})
    if os.path.exists(os.path.join(outdir, "tmp.jpg")):
        os.remove(os.path.join(outdir, "tmp.jpg"))
    json.dump(index, open(os.path.join(outdir, "index.json"), "w"), indent=1)
    print(f"{len(index)} sheets", file=sys.stderr)


def proof(film: str, script_path: str) -> None:
    script = json.load(open(script_path))
    base = os.path.dirname(os.path.abspath(script_path))
    os.makedirs(os.path.join(base, "frames"), exist_ok=True)
    for line in script["lines"]:
        if line.get("frame_ms") is None:
            continue
        rel = f"frames/{line['id']:04d}.jpg"
        grab(film, line["frame_ms"], os.path.join(base, rel), 640)
        line["frame"] = rel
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
