#!/usr/bin/env python3
"""Pluggable picture detectors for `violence` and `sex`.

    sample frames (default 2 fps)
      -> FrameScorer: per-frame scores in 0..1 for each category
      -> smooth (median of 3 samples)
      -> hysteresis: a span opens at `enter`, stays open while >= `exit`
      -> merge spans closer than `gap_ms`, drop spans under `min_ms`
      -> grow each edge outward to the nearest shot boundary within 2 s
      -> marks, level from the span's peak scores

A scorer is anything with `name`, `input_size`, `thresholds` and
`score(frames)`. `clip_zs.ClipZeroShot` is the off-the-shelf baseline.
`DoubleScorer` is a deterministic stand-in for tests; it knows nothing about
films.
"""
from __future__ import annotations

from dataclasses import dataclass
from typing import Iterable, Optional, Protocol, Sequence

import numpy as np

import spans

VISUAL_CATEGORIES = ("violence", "sex")
SNAP_MS = 2000


@dataclass
class Thresholds:
    enter: float = 0.5      # smoothed score that opens a span
    exit: float = 0.3       # span stays open while the score is at least this
    level2: float = 0.6     # peak score for "moderate"
    level3: float = 0.8     # peak "<category>.strong" score for "strong"
    min_ms: int = 1000
    gap_ms: int = 1500


class FrameScorer(Protocol):
    name: str                               # goes into each mark's `detector`
    input_size: int                         # frames are square RGB, this many px
    thresholds: dict                        # category -> Thresholds

    def score(self, frames: np.ndarray) -> dict:
        """(N, S, S, 3) uint8 -> {"violence": (N,), "sex": (N,), and optionally
        "violence.strong" / "sex.strong": (N,)}, every value in 0..1."""
        ...


class DoubleScorer:
    """Test double. Saturated red frames score as violence, saturated magenta
    as sex; brightness sets the strength. Deterministic, model-free, and
    meaningless on real films: never use its marks."""
    name = "test-double"
    input_size = 32

    def __init__(self):
        self.thresholds = {c: Thresholds() for c in VISUAL_CATEGORIES}

    def score(self, frames: np.ndarray) -> dict:
        f = frames.reshape(len(frames), -1, 3).astype(np.float32).mean(axis=1) / 255.0
        r, g, b = f[:, 0], f[:, 1], f[:, 2]
        violence = np.clip(r - np.maximum(g, b), 0, 1)
        sex = np.clip(np.minimum(r, b) - g, 0, 1)
        return {"violence": violence, "sex": sex, "violence.strong": violence, "sex.strong": sex}


def smooth(x: np.ndarray) -> np.ndarray:
    """Median of 3: removes one-sample spikes and one-sample dropouts."""
    x = np.asarray(x, dtype=np.float32)
    if len(x) < 3:
        return x.copy()
    p = np.concatenate([x[:1], x, x[-1:]])
    return np.median(np.stack([p[:-2], p[1:-1], p[2:]]), axis=0)


def hysteresis(x: Sequence[float], enter: float, exit: float) -> list[tuple[int, int]]:
    """Index spans [first, last] (inclusive) of runs that reach `enter` and stay >= `exit`.
    A run includes the samples around its peak that are at least `exit`."""
    x = np.asarray(x)
    out = []
    i, n = 0, len(x)
    while i < n:
        if x[i] < exit:
            i += 1
            continue
        j = i
        while j + 1 < n and x[j + 1] >= exit:
            j += 1
        if x[i:j + 1].max() >= enter:
            out.append((i, j))
        i = j + 1
    return out


def scores_to_marks(scores: dict, fps: float, cuts: Sequence[int], duration_ms: int,
                    thresholds: dict, detector: str, snap_ms: int = SNAP_MS) -> list[dict]:
    step = 1000.0 / fps
    marks: list[dict] = []
    for cat in VISUAL_CATEGORIES:
        if cat not in scores:
            continue
        th: Thresholds = thresholds.get(cat) or Thresholds()
        raw = np.asarray(scores[cat], dtype=np.float32)
        sm = smooth(raw)
        strong = smooth(np.asarray(scores.get(cat + ".strong", raw), dtype=np.float32))
        # Each run is known bad from sample a to sample b. Until snapped, an
        # edge sits half a sample interval outside the run.
        merged: list[list[int]] = []
        for a, b in hysteresis(sm, th.enter, th.exit):
            if merged and (a - merged[-1][1] - 1) * step <= th.gap_ms:
                merged[-1][1] = b
            else:
                merged.append([a, b])
        for a, b in merged:
            if (b - a + 1) * step < th.min_ms:
                continue
            peak = float(sm[a:b + 1].max())
            peak_strong = float(strong[a:b + 1].max())
            level = 3 if peak_strong >= th.level3 else 2 if peak >= th.level2 else 1
            # Grow outward from the known-bad samples to a shot boundary within
            # snap_ms. A boundary between the last clean sample and the first
            # bad one is where the content most likely starts.
            core_s, core_e = int(round(a * step)), int(round(b * step)) + 1
            s, e, got_s, got_e = spans.snap_span(core_s, core_e, cuts, snap_ms, outward_only=True)
            if not got_s:
                s = int(max(0.0, (a - 0.5) * step))
            if not got_e:
                e = int((b + 0.5) * step)
            if duration_ms:
                e = min(e, duration_ms)
            if e <= s:
                continue
            marks.append(spans.make_mark(cat, level, s, e, "skip", peak, detector,
                                         f"peak {peak:.2f}, strong {peak_strong:.2f}"))
    # Snapping can make same-category neighbours overlap: fold them together.
    marks.sort(key=lambda m: (m["category"], m["start_ms"]))
    out: list[dict] = []
    for m in marks:
        if out and out[-1]["category"] == m["category"] and m["start_ms"] <= out[-1]["end_ms"]:
            last = out[-1]
            last["end_ms"] = max(last["end_ms"], m["end_ms"])
            if (m["level"], m["confidence"]) > (last["level"], last["confidence"]):
                last["level"], last["confidence"], last["note"] = m["level"], m["confidence"], m["note"]
        else:
            out.append(m)
    out.sort(key=lambda m: m["start_ms"])
    return out


def sample_filter(size: int, display_aspect: float) -> tuple[str, int, int]:
    """ffmpeg filter producing size x size frames, and that size.

    Wide films are squeezed horizontally to at most 4:3 before the centre crop,
    so the model sees 75 % of a 16:9 frame's width (56 % of a 2.39:1 frame's)
    rather than the middle square only. What happens at the far edges is not seen.
    """
    aspect = display_aspect if display_aspect > 0 else 16 / 9
    if aspect >= 1:
        w, h = int(round(size * min(aspect, 4 / 3))), size
    else:
        w, h = size, int(round(size / max(aspect, 3 / 4)))
    return f"scale={w}:{h}:flags=bicubic,crop={size}:{size}", size, size


def score_film(path: str, scorer: FrameScorer, fps: float = 2.0, batch: int = 16,
               progress=None) -> dict:
    """Sample the film and return {key: (N,) scores}."""
    import media
    info = media.probe(path)
    vf, w, h = sample_filter(scorer.input_size, info.display_aspect)
    chunks: dict[str, list[np.ndarray]] = {}
    buf: list[np.ndarray] = []

    def flush():
        if not buf:
            return
        for k, v in scorer.score(np.stack(buf)).items():
            chunks.setdefault(k, []).append(np.asarray(v, dtype=np.float32))
        buf.clear()

    for i, frame in media.iter_frames(path, w, h, fps, vf=vf):
        buf.append(frame)
        if len(buf) >= batch:
            flush()
            if progress:
                progress(i / fps)
    flush()
    return {k: np.concatenate(v) for k, v in chunks.items()}


def detect_visual(path: str, scorer: FrameScorer, cuts: Sequence[int], duration_ms: int,
                  fps: float = 2.0, progress=None) -> list[dict]:
    scores = score_film(path, scorer, fps, progress=progress)
    return scores_to_marks(scores, fps, cuts, duration_ms, scorer.thresholds, scorer.name)


def make_scorer(kind: str, model_dir: Optional[str] = None, **kw) -> FrameScorer:
    if kind == "clip-zs":
        import clip_zs
        return clip_zs.ClipZeroShot(model_dir, **kw)
    if kind == "test-double":
        return DoubleScorer()
    raise ValueError(f"unknown visual detector {kind!r}")
