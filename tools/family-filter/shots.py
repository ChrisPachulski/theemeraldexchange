#!/usr/bin/env python3
"""Shot boundary (hard cut) detection from low-resolution frames.

Each frame is reduced to colour histograms over a 2x2 grid of regions. A cut
is a frame whose histogram distance to the previous frame is large in absolute
terms, large relative to its neighbourhood, and persists (the frames after the
change look like each other and unlike the frames before), which rejects
single-frame flashes. Dissolves, fades and wipes are NOT detected.

Output (`shots.json`): a JSON list of cut times in ms, each the time of the
first frame of a new shot. 0 and the film's end are implied, not listed.
"""
from __future__ import annotations

import argparse
import json
import sys

import numpy as np

BINS = 8
GRID = 2


class ShotDetector:
    def __init__(self, fps: float, threshold: float = 0.20, ratio: float = 3.0,
                 min_shot_ms: int = 250):
        self.fps = float(fps)
        self.threshold = threshold
        self.ratio = ratio
        self.min_shot_ms = min_shot_ms
        self._hists: list[np.ndarray] = []

    def push(self, frame: np.ndarray) -> None:
        h, w, _ = frame.shape
        # Soft binning: each pixel is shared between its two nearest bins, so a
        # flat area drifting across a bin edge (a fade) moves weight gradually
        # instead of all at once.
        pos = np.clip(frame.astype(np.float32) * (BINS / 256.0) - 0.5, 0.0, BINS - 1.0)
        lo = np.minimum(pos.astype(np.intp), BINS - 2)
        frac = pos - lo
        feats = []
        for gy in range(GRID):
            for gx in range(GRID):
                ys = slice(gy * h // GRID, (gy + 1) * h // GRID)
                xs = slice(gx * w // GRID, (gx + 1) * w // GRID)
                n = max((ys.stop - ys.start) * (xs.stop - xs.start), 1)
                for c in range(3):
                    l, f = lo[ys, xs, c].ravel(), frac[ys, xs, c].ravel()
                    hist = np.bincount(l, weights=1.0 - f, minlength=BINS)
                    hist += np.bincount(l + 1, weights=f, minlength=BINS)
                    feats.append(hist / n)
        self._hists.append(np.concatenate(feats).astype(np.float32))

    @staticmethod
    def _dist(a: np.ndarray, b: np.ndarray) -> np.ndarray:
        # Mean over regions and channels of the half-L1 histogram distance: 0..1.
        return np.abs(a - b).sum(axis=-1) / (2.0 * GRID * GRID * 3)

    def distances(self) -> np.ndarray:
        if len(self._hists) < 2:
            return np.zeros(len(self._hists), dtype=np.float32)
        H = np.stack(self._hists)
        d = np.zeros(len(H), dtype=np.float32)
        d[1:] = self._dist(H[1:], H[:-1])
        return d

    def finish(self) -> list[int]:
        """Cut times in ms, ascending."""
        n = len(self._hists)
        if n < 3:
            return []
        H = np.stack(self._hists)
        d = self.distances()
        k = max(2, int(round(self.fps * 0.5)))  # neighbourhood half-width
        min_gap = max(1, int(round(self.min_shot_ms * self.fps / 1000.0)))
        csum = np.concatenate([[0.0], np.cumsum(d, dtype=np.float64)])
        found: list[tuple[int, float]] = []          # (frame, how much it stands out)
        for i in np.flatnonzero(d >= self.threshold):
            i = int(i)
            lo, hi = max(1, i - k), min(n, i + k + 1)
            # Stand out against the calmer side: a cut out of (or into) a busy
            # stretch is still a cut; a change with busy stretches both sides is not.
            before = (csum[i] - csum[lo]) / max(i - lo, 1)
            after = (csum[hi] - csum[i + 1]) / max(hi - i - 1, 1)
            calm = min(before, after)
            if d[i] < self.ratio * calm:
                continue
            # Persistence: the frames g after the change must differ from the
            # frames g before it, for g = 1..3. A flash of one or two frames
            # returns to the old picture and fails this.
            if i + 1 >= n:
                continue
            if any(float(self._dist(H[i + g], H[i - 1 - g])) < 0.6 * self.threshold
                   for g in (1, 2, 3) if i + g < n and i - 1 - g >= 0):
                continue
            found.append((i, float(d[i]) / (calm + 1e-3)))
        # Candidates closer than the minimum shot length compete; the one that
        # stands out most wins.
        cuts: list[int] = []
        for i, strength in sorted(found, key=lambda c: -c[1]):
            if all(abs(i - j) >= min_gap for j in cuts):
                cuts.append(i)
        cuts.sort()
        return [int(round(i * 1000.0 / self.fps)) for i in cuts]


def grid_size(display_aspect: float, width: int = 64) -> tuple[int, int]:
    """Analysis thumbnail size for a film of the given display aspect ratio.

    The film is fitted inside a 1024x768 reference screen and divided into
    16 px cells, so a 16:9 film is 64x36 cells. flashing.py relies on this
    scale; shot detection just needs something small.
    """
    aspect = display_aspect if display_aspect > 0 else 16 / 9
    if aspect >= 4 / 3:
        w, h = 1024.0, 1024.0 / aspect
    else:
        w, h = 768.0 * aspect, 768.0
    cell = 1024.0 / width
    return max(2, int(round(w / cell))), max(2, int(round(h / cell)))


def detect_shots(path: str, max_fps: float = 60.0, **kw) -> list[int]:
    import media
    info = media.probe(path)
    if not info.has_video:
        return []
    fps = min(info.fps, max_fps)
    gw, gh = grid_size(info.display_aspect)
    det = ShotDetector(fps, **kw)
    for _, frame in media.iter_frames(path, gw, gh, fps):
        det.push(frame)
    return det.finish()


def load_shots(path: str) -> list[int]:
    with open(path, encoding="utf-8") as f:
        doc = json.load(f)
    if isinstance(doc, dict):
        doc = doc.get("cuts_ms", [])
    return sorted(int(x) for x in doc)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Detect hard cuts; write a JSON list of cut times in ms.")
    ap.add_argument("film")
    ap.add_argument("-o", "--out", default="-")
    ap.add_argument("--threshold", type=float, default=0.20)
    args = ap.parse_args(argv)
    cuts = detect_shots(args.film, threshold=args.threshold)
    text = json.dumps(cuts)
    if args.out == "-":
        print(text)
    else:
        with open(args.out, "w", encoding="utf-8") as f:
            f.write(text + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
