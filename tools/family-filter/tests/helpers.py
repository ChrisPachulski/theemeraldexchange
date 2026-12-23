"""Test helpers: synthetic clips are built in a temp dir at test time and never committed.

They exist to find bugs in the plumbing. They say nothing about accuracy on films.
"""
import os
import shutil
import subprocess
import sys

import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.dirname(HERE)
if TOOL not in sys.path:
    sys.path.insert(0, TOOL)

HAVE_FFMPEG = bool(shutil.which("ffmpeg") and shutil.which("ffprobe"))


def solid(n, w, h, rgb):
    f = np.empty((n, h, w, 3), dtype=np.uint8)
    f[:] = np.asarray(rgb, dtype=np.uint8)
    return f


def alternate(seconds, fps, hz, a, b, w=64, h=36, region=None, base=None):
    """Frames alternating colour a/b at `hz` full cycles per second.
    region = (x0, y0, x1, y1) limits the flashing to a rectangle over `base`."""
    n = int(seconds * fps)
    frames = solid(n, w, h, base if base is not None else a)
    half = fps / (2.0 * hz)
    for i in range(n):
        col = a if int(i / half) % 2 == 0 else b
        if region:
            x0, y0, x1, y1 = region
            frames[i, y0:y1, x0:x1] = col
        else:
            frames[i] = col
    return frames


def encode(frames, fps, path, subs=None):
    """Encode RGB frames to an H.264 file; optionally mux an SRT as a subtitle track."""
    n, h, w, _ = frames.shape
    cmd = ["ffmpeg", "-nostdin", "-v", "error", "-y",
           "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{w}x{h}", "-r", str(fps), "-i", "-"]
    if subs:
        cmd += ["-i", subs, "-c:s", "srt" if path.endswith(".mkv") else "mov_text"]
    cmd += ["-c:v", "libx264", "-preset", "ultrafast", "-crf", "12", "-pix_fmt", "yuv420p",
            "-g", "30", path]
    subprocess.run(cmd, input=frames.tobytes(), check=True)
    return path


def textured(n, w, h, seed):
    """A static, distinctive picture repeated n times (one 'shot')."""
    rng = np.random.default_rng(seed)
    base = rng.integers(0, 256, size=3)
    yy, xx = np.mgrid[0:h, 0:w]
    img = np.stack([(base[c] + (xx * (seed + 1 + c) * 3 + yy * (c + 2) * 5) % 90) % 256
                    for c in range(3)], axis=-1).astype(np.uint8)
    return np.repeat(img[None], n, axis=0)
