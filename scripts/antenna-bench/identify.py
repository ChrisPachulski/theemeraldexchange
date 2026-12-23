#!/usr/bin/env python3
"""Whose picture is it? Matches each screenshot the page took (320x180 grey,
as presented) against every frame of every stream on the air. argv[1]: JSON
{cache, streams: [path], shots: [{sample, k, file, gray}]}; `file` is the
stream the tuned channel carries. Prints [{sample, k, verdict, best, error,
margin, frame, behind_live_s}]: verdict right | wrong | unsure (two streams fit about
as well) | unknown (nothing fits: a blank or torn picture)."""
import base64
import json
import os
import subprocess
import sys

import numpy as np

import judge as tuner

W, H = 320, 180
# Mean absolute difference, grey levels: nothing on the air looks like this.
UNKNOWN_OVER = 14.0
# Two streams can carry nearly the same picture (test patterns that differ in a
# label). They are told apart only where their two best frames differ, and the
# better one must fit there by this factor.
DIFFERS, FEWEST_PIXELS, SURE_BY = 24, 40, 1.4


def index(cache, path):
    st = os.stat(path)
    name = f"{os.path.basename(path)}-{st.st_size}-{st.st_mtime_ns}.gray.npy"
    out = os.path.join(cache, name)
    if not os.path.exists(out):
        raw = subprocess.run(
            ["ffmpeg", "-v", "error", "-nostdin", "-threads", "2", "-i", path, "-map", "0:v:0", "-fps_mode", "passthrough",
             "-vf", f"scale={W}:{H}:flags=area:out_range=full,format=gray", "-f", "rawvideo", "-"],
            check=True, stdout=subprocess.PIPE).stdout
        tmp = f"{out}.{os.getpid()}.npy"
        np.save(tmp, np.frombuffer(raw, np.uint8).reshape(-1, H, W))
        os.replace(tmp, out)
    fine = np.load(out, mmap_mode="r")
    small = out[: -len(".gray.npy")] + ".small.npy"
    if not os.path.exists(small):
        tmp = f"{small}.{os.getpid()}.npy"
        np.save(tmp, coarse(np.asarray(fine)))
        os.replace(tmp, small)
    return fine, np.load(small)


def coarse(frames):
    n = frames.shape[0]
    return frames.reshape(n, H // 10, 10, W // 10, 10).mean(axis=(2, 4)).astype(np.float32).reshape(n, -1)


def best_match(shot, fine, small):
    d = np.abs(small - coarse(shot[None])[0]).mean(axis=1)
    # A repeating pattern has many frames alike at this size; all of them stand.
    close = [i for i in np.argsort(d)[:400] if d[i] <= d.min() * 1.3 + 0.5]
    near = {int(i) + o for i in close for o in (-1, 0, 1)}
    s = shot.astype(np.int16)
    return min((float(np.abs(fine[i].astype(np.int16) - s).mean()), i) for i in near if 0 <= i < len(fine))


def judge(shot, expected, indexes):
    fits = {name: best_match(shot, *ix) for name, ix in indexes.items()}
    s = shot.astype(np.int16)
    frame = {name: indexes[name][0][f[1]].astype(np.int16) for name, f in fits.items()}

    def duel(a, b):
        """How much better a fits than b where they differ; None: they do not."""
        where = np.abs(frame[a] - frame[b]) > DIFFERS
        if where.sum() < FEWEST_PIXELS:
            return None
        return (np.abs(frame[b] - s)[where].mean() + 1) / (np.abs(frame[a] - s)[where].mean() + 1)

    best = min(fits, key=lambda n: fits[n][0])
    for other in fits:
        d = duel(other, best) if other != best else None
        if d is not None and d > 1:
            best = other
    margins = [duel(best, o) for o in fits if o != best]
    if fits[best][0] > UNKNOWN_OVER:
        verdict = "unknown"
    elif any(m is None or m < SURE_BY for m in margins):
        verdict = "unsure"
    else:
        verdict = "right" if best == expected else "wrong"
    return {"verdict": verdict, "best": best, "error": round(fits[best][0], 2), "frame": fits[best][1],
            "margin": round(float(min((m for m in margins if m is not None), default=0)), 2)}


def main():
    job = json.load(open(sys.argv[1]))
    indexes = {os.path.basename(p): index(job["cache"], p) for p in job["streams"]}
    # The exact loop: a microsecond off is minutes off after 28 million laps.
    loops = {os.path.basename(p): tuner.source(job["cache"], p)["loop"] for p in job["streams"]}
    out = []
    for s in job["shots"]:
        shot = np.frombuffer(base64.b64decode(s["gray"]), np.uint8).reshape(H, W)
        v = judge(shot, s["file"], indexes)
        loop = loops[v["best"]]
        shown = v["frame"] * loop / len(indexes[v["best"]][0])
        out.append({"sample": s["sample"], "k": s["k"], **v, "behind_live_s": round((s["unix_ms"] / 1000 - shown) % loop, 2), "loop_s": loop})
    json.dump(out, sys.stdout)


if __name__ == "__main__":
    main()
