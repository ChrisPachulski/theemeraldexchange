#!/usr/bin/env python3
"""Shot boundaries for v2: hard cuts, dissolves and fades, with TransNet V2.

TransNet V2 (Soucek & Lokoc, 2020; MIT licence) looks at 100 frames of 48x27
pixels at a time and gives, for every frame, the probability that a transition
is centred there and that the frame lies inside a transition.

A `Boundary` is (start_ms, end_ms): the first frame of the new shot twice for a
hard cut; for a dissolve or fade, where the old picture starts to change and
where the new one stands alone. A skip begins at a boundary's start and ends
at a boundary's end, so neither half of a dissolve shows skipped material.
"""
from __future__ import annotations

import bisect
from typing import NamedTuple, Optional, Sequence

import numpy as np

import model_files

MODEL = "transnetv2"
W, H = 48, 27
WINDOW, STEP, CONTEXT = 100, 50, 25
THRESHOLD = 0.5
RANGE_LEVEL = 0.5        # many-hot probability that extends a transition
HARD_FRAMES = 2          # a transition of at most this many frames is a hard cut
MIN_SHOT_FRAMES = 4
BLANK_SPREAD = 4.0       # a frame whose pixel values spread less than this (of 255) shows nothing


class Boundary(NamedTuple):
    start_ms: int
    end_ms: int


class ShotNet:
    """Streaming detector: push every frame in order, then finish().

    The model is slow (about 1.5 s of one core per 50 frames), so windows run
    side by side on `workers` threads.
    """

    def __init__(self, fps: float, model_root: Optional[str] = None, workers: int = 2):
        import onnxruntime as ort
        from concurrent.futures import ThreadPoolExecutor
        so = ort.SessionOptions()
        so.intra_op_num_threads = 1
        so.log_severity_level = 3
        self._net = ort.InferenceSession(
            f"{model_files.require(MODEL, model_root)}/transnetv2.onnx", so,
            providers=["CPUExecutionProvider"])
        self._input = self._net.get_inputs()[0].name
        self.fps = float(fps)
        self._pool = ThreadPoolExecutor(workers)
        self._limit = 4 * workers
        self._windows: list = []
        self._buf: list[np.ndarray] = []
        self.blank: list[bool] = []      # per frame: nothing to see
        self._n = 0

    def push(self, frame: np.ndarray) -> None:
        """One (27, 48, 3) uint8 RGB frame; every frame of the film, in order."""
        if self._n == 0:
            self._buf = [frame] * CONTEXT
        self._buf.append(frame)
        self.blank.append(float(frame.std()) < BLANK_SPREAD)
        self._n += 1
        if len(self._buf) == WINDOW:
            self._submit()

    def _submit(self) -> None:
        x = np.stack(self._buf)
        self._buf = self._buf[STEP:]
        if len(self._windows) >= self._limit:
            self._windows[-self._limit].result()        # do not queue the whole film
        self._windows.append(self._pool.submit(self._run, x))

    def _run(self, x: np.ndarray):
        centre, inside = self._net.run(None, {self._input: x.astype(np.float32)[None]})[:2]
        keep = slice(CONTEXT, CONTEXT + STEP)
        return centre[0, keep, 0], inside[0, keep, 0]

    def finish(self) -> list[Boundary]:
        if self._n < 2:
            self._pool.shutdown()
            return []
        last = self._buf[-1]
        while len(self._windows) * STEP < self._n:
            self._buf += [last] * (WINDOW - len(self._buf))
            self._submit()
        done = [w.result() for w in self._windows]
        self._pool.shutdown()
        self.centre = np.concatenate([d[0] for d in done])[:self._n]
        self.inside = np.concatenate([d[1] for d in done])[:self._n]
        return with_blanks(boundaries(self.centre, self.inside, self.fps), self.blank, self.fps)


def blank_shots(shots: Sequence[tuple[int, int]], blank: Sequence[bool], fps: float) -> np.ndarray:
    """Which shots show nothing for at least nine tenths of their length."""
    b = np.asarray(blank, dtype=float)
    out = []
    for s, e in shots:
        part = b[int(s * fps / 1000):max(int(s * fps / 1000) + 1, int(e * fps / 1000))]
        out.append(len(part) > 0 and part.mean() >= 0.9)
    return np.array(out, dtype=bool)


def with_blanks(bounds: Sequence[Boundary], blank: Sequence[bool], fps: float) -> list[Boundary]:
    """Add a boundary where the picture goes blank for a second or more, and where it comes back.
    The model sees a slow fade into a long black as one shot."""
    out = list(bounds)
    i, n = 0, len(blank)
    while i < n:
        j = i
        while j < n and blank[j] == blank[i]:
            j += 1
        if blank[i] and j - i >= fps:
            for k in (i, j):
                t = int(round(k * 1000 / fps))
                if 0 < k < n and all(not (b.start_ms - 500 <= t <= b.end_ms + 500) for b in out):
                    out.append(Boundary(t, t))
        i = j
    return sorted(out)


def boundaries(centre: np.ndarray, inside: np.ndarray, fps: float) -> list[Boundary]:
    """Per-frame probabilities -> transitions. A hard cut fires on the last frame
    of the old shot."""
    n = len(centre)
    runs = []
    i = 0
    while i < n:
        if centre[i] < THRESHOLD:
            i += 1
            continue
        j = i
        while j + 1 < n and centre[j + 1] >= THRESHOLD:
            j += 1
        a, b = i, j
        while a > 0 and inside[a - 1] >= RANGE_LEVEL and i - a < 2 * fps:
            a -= 1
        while b + 1 < n and inside[b + 1] >= RANGE_LEVEL and b - j < 2 * fps:
            b += 1
        peak = i + int(np.argmax(centre[i:j + 1]))
        runs.append((a, b, peak, float(centre[peak])))
        i = j + 1
    out: list[tuple[int, int, float]] = []
    for a, b, peak, p in runs:
        first, end = (peak + 1, peak + 1) if b - a + 1 <= HARD_FRAMES else (a, b + 1)
        if first >= n:
            continue
        end = min(end, n - 1)
        if out and first - out[-1][1] < MIN_SHOT_FRAMES:
            if p > out[-1][2]:
                out[-1] = (first, end, p)
            continue
        out.append((first, end, p))
    return [Boundary(int(round(a * 1000 / fps)), int(round(b * 1000 / fps))) for a, b, _ in out]


def edge_times(bounds: Sequence[Boundary]) -> list[int]:
    """Every boundary time, for shots.json."""
    return sorted({t for b in bounds for t in b})


def shots_from(bounds: Sequence[Boundary], duration_ms: int) -> list[tuple[int, int]]:
    """Shots as spans that include the transitions at both ends: [start of the
    transition in, end of the transition out). Neighbours overlap in a dissolve."""
    starts = [0] + [b.start_ms for b in bounds]
    ends = [b.end_ms for b in bounds] + [duration_ms]
    return [(s, e) for s, e in zip(starts, ends) if e > s]


def shot_at(t: float, shots: Sequence[tuple[int, int]]) -> int:
    """Index of the shot on screen at t (the later one inside a dissolve)."""
    return max(0, bisect.bisect_right([s for s, _ in shots], t) - 1)
