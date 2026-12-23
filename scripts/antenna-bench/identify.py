#!/usr/bin/env python3
"""Whose picture is it? Matches each screenshot the page took (320x180 grey,
as presented) against every frame of every stream on the air. argv[1]: JSON
{cache, streams: [path], shots: [{sample, k, file, gray}]}; `file` is the
stream the tuned channel carries. Prints [{sample, k, verdict, best, error,
margin, frame, behind_live_s, ...}]: verdict right | wrong | unsure (two streams fit about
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
# Pictures of one stream this many frames apart are different moments.
APART = 12
SURE_BY_MOMENT = 1.1


def index(cache, path):
    """Every picture of a stream, small, in two versions: the frames as coded
    and, for an interlaced stream, each field on its own (bwdif), since a player
    may show either. Returns (pictures, their coarse forms, each one's frame)."""
    st = os.stat(path)
    base = os.path.join(cache, f"{os.path.basename(path)}-{st.st_size}-{st.st_mtime_ns}.v2")
    if not os.path.exists(f"{base}.small.npy"):
        order = subprocess.run(
            ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=field_order", "-of", "csv=p=0", path],
            check=True, stdout=subprocess.PIPE, text=True).stdout.strip().split("\n")[0].strip(",")
        woven = decode(path, "")
        parts, frame = [woven], [np.arange(len(woven))]
        if order in ("tt", "bb", "tb", "bt"):
            fields = decode(path, "bwdif=mode=send_field:deint=all,")
            parts.append(fields)
            frame.append(np.minimum(np.arange(len(fields)) // 2, len(woven) - 1))
        every = np.concatenate(parts)
        save(f"{base}.gray.npy", every)
        save(f"{base}.frame.npy", np.concatenate(frame))
        save(f"{base}.small.npy", np.concatenate([coarse(p) for p in parts]))
    return np.load(f"{base}.gray.npy", mmap_mode="r"), np.load(f"{base}.small.npy"), np.load(f"{base}.frame.npy")


def decode(path, vf):
    raw = subprocess.run(
        ["ffmpeg", "-v", "error", "-nostdin", "-threads", "2", "-i", path, "-map", "0:v:0", "-fps_mode", "passthrough",
         "-vf", f"{vf}scale={W}:{H}:flags=area:out_range=full,format=gray", "-f", "rawvideo", "-"],
        check=True, stdout=subprocess.PIPE).stdout
    return np.frombuffer(raw, np.uint8).reshape(-1, H, W)


def save(out, array):
    tmp = f"{out}.{os.getpid()}.npy"
    np.save(tmp, array)
    os.replace(tmp, out)


def coarse(frames):
    n = frames.shape[0]
    return frames.reshape(n, H // 10, 10, W // 10, 10).mean(axis=(2, 4)).astype(np.float32).reshape(n, -1)


def duel(shot, a, b):
    """How much better picture a fits than b, judged only where the two differ;
    None: they hardly do."""
    where = np.abs(a - b) > DIFFERS
    if where.sum() < FEWEST_PIXELS:
        return None
    return (np.abs(b - shot)[where].mean() + 1) / (np.abs(a - shot)[where].mean() + 1)


def best_match(shot, fine, small, frame):
    """(error, picture, how surely it beats the same stream's pictures from
    another moment, the frame of its closest rival). A test pattern nearly
    repeats itself, so the plain error can prefer the wrong moment: the closest
    candidates are compared again only where they differ."""
    d = np.abs(small - coarse(shot[None])[0]).mean(axis=1)
    close = [i for i in np.argsort(d)[:400] if d[i] <= d.min() * 1.3 + 0.5]
    near = sorted({int(i) + o for i in close for o in (-1, 0, 1)} & set(range(len(fine))))
    s = shot.astype(np.int16)
    fits = sorted((float(np.abs(fine[i].astype(np.int16) - s).mean()), i) for i in near)
    rivals = []  # the best picture of each distinct moment
    for e, i in fits:
        if all(abs(int(frame[i]) - int(frame[j])) > APART for _, j in rivals):
            rivals.append((e, i))
        if len(rivals) == 12:
            break
    pic = {i: fine[i].astype(np.int16) for _, i in rivals}
    best = rivals[0]
    for r in rivals[1:]:
        m = duel(s, pic[r[1]], pic[best[1]])
        if m is not None and m > 1:
            best = r
    margin, rival = min(
        ((duel(s, pic[best[1]], pic[i]) or 1.0, int(frame[i])) for _, i in rivals if i != best[1]), default=(99.0, None))
    return best[0], best[1], margin, rival


def judge(shot, expected, indexes):
    fits = {name: best_match(shot, *ix) for name, ix in indexes.items()}
    s = shot.astype(np.int16)
    pic = {name: indexes[name][0][f[1]].astype(np.int16) for name, f in fits.items()}
    best = min(fits, key=lambda n: fits[n][0])
    for other in fits:
        d = duel(s, pic[other], pic[best]) if other != best else None
        if d is not None and d > 1:
            best = other
    margins = [duel(s, pic[best], pic[o]) for o in fits if o != best]
    error, i, sure, rival = fits[best]
    if error > UNKNOWN_OVER:
        verdict = "unknown"
    elif any(m is None or m < SURE_BY for m in margins):
        verdict = "unsure"
    else:
        verdict = "right" if best == expected else "wrong"
    return {"verdict": verdict, "best": best, "error": round(error, 2), "frame": int(indexes[best][2][i]),
            "margin": round(float(min((m for m in margins if m is not None), default=0)), 2),
            "moment_margin": round(float(sure), 2), "moment_rival": rival}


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
        frames = int(indexes[v["best"]][2].max()) + 1
        age = lambda frame: round((s["unix_ms"] / 1000 - frame * loop / frames) % loop, 2)
        out.append({"sample": s["sample"], "k": s["k"], **v, "behind_live_s": age(v["frame"]), "loop_s": loop,
                    # Set when the moment is in doubt: the age if the rival is it.
                    "or_behind_live_s": age(v["moment_rival"]) if v["moment_margin"] < SURE_BY_MOMENT else None})
    json.dump(out, sys.stdout)


if __name__ == "__main__":
    main()
