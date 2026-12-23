#!/usr/bin/env python3
"""Shot-level fusion of picture and sound evidence into violence and sex marks.

For every shot a short list of named features (see FEATURES) goes into two
logistic regressions per category: "any" (is there something here at all) and
"strong" (is it level 3). The weights are in fusion_weights.json, a few dozen
readable numbers, fitted by fit_fusion.py on labelled development films.

Shots then vote with their neighbours, runs of flagged shots become one mark,
and every mark starts and ends on a shot boundary.

The marks are suggestions for a parent to approve, so each carries a note in
plain words, and a confidence that is the share of such marks that were right
on the development films, not the raw score.
"""
from __future__ import annotations

import json
import os
from typing import Optional, Sequence

import numpy as np

import picture
import sound
import spans

WEIGHTS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fusion_weights.json")
DETECTOR = "fusion-v2"
UNKNOWN_CONFIDENCE = 0.6

# Related prompt groups and sounds are pooled: a shot counts by its strongest
# member. The development films hold much war and accident footage and little of
# some other kinds (fist fights, say); pooling lets every kind use the same weight.
POOLS = {
    "see:action": ("fight", "shooting", "threat", "war", "explosion"),
    "see:harm": ("gore", "corpse", "injured", "crash"),
    "see:nudity": ("nude", "sex"),
    "see:skimpy": ("skimpy",),
}
SOUND_POOLS = {
    "hear:gunfire": ("gun", "explosion"),
    "hear:struggle": ("scream", "impact", "shout"),
}
# How a note names what was noticed.
WORDS = {
    "fight": "people fighting", "shooting": "someone shooting", "threat": "someone threatened with a weapon",
    "war": "battle scenes", "explosion": "an explosion or large fire", "gore": "blood or a wound",
    "corpse": "a body on the ground", "injured": "an injured person", "crash": "a crash or wreckage",
    "nude": "nudity", "sex": "a sex scene", "skimpy": "revealing clothes or a striptease",
}
HEARD = {
    "gun": "gunshots heard", "explosion": "explosions heard", "scream": "screaming heard",
    "impact": "blows or crashing heard", "shout": "shouting heard",
}
FEATURES = {
    "violence": ("see:action", "see:harm", "hear:gunfire", "hear:struggle"),
    "sex": ("see:nudity", "see:skimpy", "nsfw"),
}


PIECE_MS = 12000


def pieces(shots: Sequence[tuple[int, int]]) -> tuple[list[tuple[int, int]], np.ndarray]:
    """Shots, with those over 12 s cut into equal parts, and the shot each piece is from."""
    out, owner = [], []
    for i, (s, e) in enumerate(shots):
        n = max(1, int(np.ceil((e - s) / PIECE_MS)))
        for k in range(n):
            out.append((int(s + (e - s) * k / n), int(s + (e - s) * (k + 1) / n)))
            owner.append(i)
    return out, np.array(owner)


def shot_features(shots: Sequence[tuple[int, int]], shot_of: np.ndarray, groups: np.ndarray,
                  nsfw: np.ndarray, sounds: Optional[np.ndarray], usual: dict) -> dict:
    """One value per shot for every feature name.

    usual: {prompt group: [mean, spread]} on shots with nothing to report. Some
    prompts match everything a little; each group is measured against its own usual.

    shots: here and in the scoring below, the pieces from pieces(): a whole shot, or 12 s of a
    long one. Judging pieces of like length matters: the best of many frames always looks
    worse than the best of two, so long quiet shots would drift upwards.
    shot_of: piece index of each scored crop. A piece's picture value is the mean of its crops.
    sounds: (seconds, sound.KEYS), or None for a film without a soundtrack.
    """
    n = len(shots)
    out = {}

    def typical(values):
        v = np.full(n, np.nan, dtype=np.float32)
        for i in range(n):
            x = values[shot_of == i]
            x = x[np.isfinite(x)]
            if len(x):
                v[i] = x.mean()
        ok = np.isfinite(v)
        if not ok.all():
            v[~ok] = v[ok].min() if ok.any() else 0.0
        return v

    seen = {g: (typical(groups[:, k]) - usual[g][0]) / usual[g][1]
            for k, g in enumerate(picture.GROUPS) if g != "neutral"}
    for name, members in POOLS.items():
        out[name] = np.max([seen[g] for g in members], axis=0)
    out.update({f"seen:{g}": v for g, v in seen.items()})       # for the notes only
    out["nsfw"] = typical(np.clip(nsfw, -8, 8))
    for m in HEARD:
        v = np.zeros(n, dtype=np.float32)
        if sounds is not None and len(sounds):
            level = sounds[:, sound.KEYS.index(m)]
            for i, (s, e) in enumerate(shots):
                a, b = int(s // 1000), max(int(s // 1000) + 1, int(np.ceil(e / 1000)))
                if a < len(level):
                    v[i] = level[a:b].max()
        out[f"heard:{m}"] = v
    for name, members in SOUND_POOLS.items():   # small probabilities matter most
        out[name] = np.sqrt(np.max([out[f"heard:{m}"] for m in members], axis=0))
    return out


def matrix(features: dict, category: str) -> np.ndarray:
    return np.stack([features[f] for f in FEATURES[category]], axis=1).astype(np.float64)


def probability(model: dict, x: np.ndarray) -> np.ndarray:
    z = (x - np.array(model["mean"])) / np.array(model["scale"])
    return 1.0 / (1.0 + np.exp(-np.clip(z @ np.array(model["weights"]) + model["bias"], -30, 30)))


def with_neighbours(p: np.ndarray, shots: Sequence[tuple[int, int]], share: float,
                    reach_ms: int = 4000) -> np.ndarray:
    """Blend each shot's log-odds with those of the shots either side of it."""
    z = np.log(np.clip(p, 1e-6, 1 - 1e-6) / (1 - np.clip(p, 1e-6, 1 - 1e-6)))
    out = z.copy()
    for i in range(len(z)):
        near = [z[j] for j in (i - 1, i + 1) if 0 <= j < len(z) and
                (shots[i][0] - shots[j][1] < reach_ms if j < i else shots[j][0] - shots[i][1] < reach_ms)]
        if near:
            out[i] = (1 - share) * z[i] + share * float(np.mean(near))
    return 1.0 / (1.0 + np.exp(-out))


def load_weights(path: str = WEIGHTS) -> dict:
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def runs(p: np.ndarray, enter: float, stay: float, bridge: int = 1) -> list[tuple[int, int]]:
    """[first, last] shot runs that reach `enter`; shots at `stay` or more extend
    them, and up to `bridge` weaker shots between two runs are taken along."""
    out: list[list[int]] = []
    i, n = 0, len(p)
    while i < n:
        if p[i] < stay:
            i += 1
            continue
        j = i
        while j + 1 < n and p[j + 1] >= stay:
            j += 1
        if p[i:j + 1].max() >= enter:
            if out and i - out[-1][1] - 1 <= bridge:
                out[-1][1] = j
            else:
                out.append([i, j])
        i = j + 1
    return [(a, b) for a, b in out]


def found(features: dict, shots: Sequence[tuple[int, int]], model: dict, cat: str,
          owner: Optional[np.ndarray] = None) -> list[dict]:
    """Runs of flagged pieces for one category, grown to whole shots: first and last piece, peak scores.
    owner: the shot each piece is from (each its own shot if not given)."""
    m = model[cat]
    x = matrix(features, cat)
    p = with_neighbours(probability(m["any"], x), shots, m["neighbour_share"])
    strong = with_neighbours(probability(m["strong"], x), shots, m["neighbour_share"])
    if "blank" in features:             # nothing to see, so nothing to skip, whatever is heard
        p, strong = p * ~features["blank"], strong * ~features["blank"]
    owner = np.arange(len(p)) if owner is None else owner
    whole: list[tuple[int, int]] = []
    for a, b in runs(p, m["enter"], m["stay"], m["bridge"]):
        a, b = int(np.searchsorted(owner, owner[a])), int(np.searchsorted(owner, owner[b], "right")) - 1
        if whole and a <= whole[-1][1]:
            a = whole.pop()[0]
        whole.append((a, b))
    parts = [q for a, b in whole for q in _split(a, b, p, shots, m.get("longest_ms", 0), owner)]
    return [{"first": a, "last": b, "any": float(p[a:b + 1].max()), "strong": float(strong[a:b + 1].max())}
            for a, b in parts]


def _split(a: int, b: int, p: np.ndarray, shots: Sequence[tuple[int, int]], longest_ms: int,
           owner: np.ndarray) -> list[tuple[int, int]]:
    """Cut a run that is too long to judge in one look at its least certain shot boundary."""
    at = [k for k in range(a, b) if owner[k] != owner[k + 1]]
    if not longest_ms or not at or shots[b][1] - shots[a][0] <= longest_ms:
        return [(a, b)]
    whole = shots[b][1] - shots[a][0]
    best = min(at, key=lambda k: (p[k] + p[k + 1]) / 2
               + abs(shots[k][1] - shots[a][0] - whole / 2) / whole)       # weak, and not too near an end
    return _split(a, best, p, shots, longest_ms, owner) + _split(best + 1, b, p, shots, longest_ms, owner)


def confidence(model: dict, run: dict) -> float:
    """How often a run like this one was right on films the weights had not seen."""
    c = model.get("confidence")
    if not c:                   # too few examples to know: never claim to be sure
        return min(run["any"], UNKNOWN_CONFIDENCE)
    z = c["bias"] + c["any"] * _logit(run["any"]) + c["strong"] * _logit(run["strong"])
    return float(1.0 / (1.0 + np.exp(-z)))


def _logit(p: float) -> float:
    p = min(max(p, 1e-4), 1 - 1e-4)
    return float(np.log(p / (1 - p)))


def marks(features: dict, shots: Sequence[tuple[int, int]], model: dict, duration_ms: int = 0,
          categories: Sequence[str] = ("violence", "sex"), owner: Optional[np.ndarray] = None) -> list[dict]:
    out = []
    for cat in categories:
        m = model[cat]
        for run in found(features, shots, model, cat, owner):
            a, b = run["first"], run["last"]
            s, e = shots[a][0], shots[b][1]
            if duration_ms:
                e = min(e, duration_ms)
            if e <= s:
                continue
            level = 3 if run["strong"] >= m["level3"] else 2 if run["any"] >= m["level2"] else 1
            out.append(spans.make_mark(cat, level, s, e, "skip", confidence(m, run), DETECTOR,
                                       note(features, cat, a, b)))
    return sorted(out, key=lambda k: (k["start_ms"], k["end_ms"]))


def note(features: dict, cat: str, a: int, b: int) -> str:
    """What was noticed in shots a..b, in plain words, the clearest first."""
    pools = [k for k in FEATURES[cat] if k.startswith("see:")]
    seen = sorted(((float(features[f"seen:{g}"][a:b + 1].max()), g) for k in pools for g in POOLS[k]
                   if f"seen:{g}" in features), reverse=True)
    parts = [WORDS[g] for v, g in seen[:2] if v >= 1.0] or [WORDS[g] for _, g in seen[:1]]
    if cat == "violence":
        heard = sorted(((float(features[f"heard:{m}"][a:b + 1].max()), m) for m in HEARD
                        if f"heard:{m}" in features), reverse=True)
        parts += [HEARD[m] for v, m in heard[:1] if v >= 0.2]
    text = ", ".join(parts) or ("possible violence" if cat == "violence" else "possible nudity")
    return "Looks like " + text if parts else text
