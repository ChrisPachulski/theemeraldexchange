#!/usr/bin/env python3
"""The picture check's arithmetic. argv[1]: JSON {row: {source, media, size,
pictures (what the browser showed, grey, base64), audio_rms, cues}}.

Comb metric: the share of pixels (percent) that differ from the pixel above AND
the pixel below by more than 12 grey levels in the same direction, while those
two neighbours differ by less than half as much from each other. That is what two fields from different moments
woven into one frame look like, and what little else does. Fine detail also
scores, so the same number is taken from the source as woven (an uncorrected
picture) and from the source deinterlaced by bwdif (a corrected one)."""
import base64
import json
import subprocess
import sys

import numpy as np


def comb(frames):
    f = frames.astype(np.int16)
    up, mid, down = f[:, :-2], f[:, 1:-1], f[:, 2:]
    a, b = mid - up, mid - down
    hit = (np.abs(a) > 12) & (np.abs(b) > 12) & ((a > 0) == (b > 0)) & (2 * np.abs(up - down) < np.minimum(np.abs(a), np.abs(b)))
    return round(float(hit.mean() * 100), 2)


def decode(path, vf, w, h, limit):
    raw = subprocess.run(
        ["ffmpeg", "-v", "error", "-nostdin", "-threads", "2", "-i", path, "-map", "0:v:0", "-fps_mode", "passthrough",
         "-vf", f"{vf}scale={w}:{h}:out_range=full,format=gray", "-frames:v", str(limit), "-f", "rawvideo", "-"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout
    n = len(raw) // (w * h)
    return np.frombuffer(raw[: n * w * h], np.uint8).reshape(n, h, w)


def streams(path):
    out = json.loads(subprocess.run(
        ["ffprobe", "-v", "error", "-show_streams", "-of", "json", path], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout or "{}")
    by = {}
    for s in out.get("streams", []):
        by.setdefault(s["codec_type"], s)
    return by


def desc(v):
    a, b = map(int, v["r_frame_rate"].split("/"))
    return f"{v['codec_name']} {v['width']}x{v['height']} {a / b:.2f} {v.get('field_order', 'unknown')}"


def main():
    r = json.load(open(sys.argv[1]))["row"]
    src = streams(r["source"])
    out = {"source_desc": desc(src["video"]) + f", {src['audio']['codec_name']} {src['audio']['channels']}ch"}
    if not r.get("error"):
        w, h = r["size"]
        shown = np.stack([np.frombuffer(base64.b64decode(p), np.uint8).reshape(h, w) for p in r["pictures"]])
        out["comb"] = {
            "shown": comb(shown),
            "woven": comb(decode(r["source"], "", w, h, 60)),
            "deinterlaced": comb(decode(r["source"], "bwdif=mode=send_frame:deint=all,", w, h, 60)),
        }
        got = streams(r["media"])
        v, a = got.get("video"), got.get("audio")
        sent = {"desc": desc(v) if v else "?", "audio": f"{a['codec_name']} {a['channels']}ch" if a else "none",
                "closed_captions": v.get("closed_captions") if v else None}
        if v:
            # Repeated pictures count once: 59.94 made of doubled 29.97 is 29.97.
            f = decode(r["media"], "", 320, 180, 480).astype(np.int16)
            a_, b_ = map(int, v["r_frame_rate"].split("/"))
            moved = float((np.abs(np.diff(f, axis=0)).mean(axis=(1, 2)) > 0.2).mean()) if len(f) > 1 else 0
            sent["different_per_s"] = round(moved * a_ / b_, 2)
        out["sent"] = sent
        out["speakers"] = sum(v > 0.001 for v in r["audio_rms"])
        out["cue_count"] = len([c for c in r["cues"] if c["text"].strip()])
    json.dump(out, sys.stdout)


if __name__ == "__main__":
    main()
