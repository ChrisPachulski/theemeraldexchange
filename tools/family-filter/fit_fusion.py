#!/usr/bin/env python3
"""Fit fusion_weights.json from labelled development films. Developers only.

    fit_fusion.py DATA_DIR --hold-out filmA,filmB -o fusion_weights.json

DATA_DIR holds one FILM.npz per film with the evidence and the labels:
    shots     (n, 2) start and end in ms of every piece, see fusion.pieces
    owner     (n,) the shot each piece is from
    violence, sex    (n,) hand label 0-3 per shot, -1 = not judged
    shot_of, groups, nsfw    as returned by pipeline.picture_evidence
    sounds    (seconds, sound.KEYS)
    group     films with the same group share footage and are never split
The films named in --hold-out take no part in the fit or in the choice of
thresholds; their result is printed at the end. Plain numpy, no randomness.
"""
from __future__ import annotations

import argparse
import glob
import json
import os
import sys

import numpy as np

import fusion
import picture
import score


def logistic(x: np.ndarray, y: np.ndarray, w: np.ndarray, l2: float, nonneg: bool = True) -> dict:
    """Weighted L2 logistic regression by projected Newton steps. Every feature is evidence FOR
    the category, so weights are kept at zero or above: silence never argues against a picture."""
    mean, scale = x.mean(axis=0), np.maximum(x.std(axis=0), 1e-3)
    z = np.hstack([(x - mean) / scale, np.ones((len(x), 1))])
    b = np.zeros(z.shape[1])
    free = np.ones(len(b), dtype=bool)
    reg = np.array([l2] * x.shape[1] + [0.0])
    for _ in range(200):
        p = 1 / (1 + np.exp(-np.clip(z @ b, -30, 30)))
        g = z.T @ (w * (p - y)) + reg * b
        if nonneg:
            free = (b > 1e-9) | (g < 0)
            free[-1] = True
        h = (z * (w * np.maximum(p * (1 - p), 1e-6))[:, None]).T @ z + np.diag(reg + 1e-9)
        step = np.zeros_like(b)
        step[free] = np.linalg.solve(h[np.ix_(free, free)], g[free])
        nb = b - step
        if nonneg:
            nb[:-1] = np.maximum(nb[:-1], 0)
        if np.abs(nb - b).max() < 1e-7:
            b = nb
            break
        b = nb
    return {"mean": [round(float(v), 4) for v in mean], "scale": [round(float(v), 4) for v in scale],
            "weights": [round(float(v), 4) for v in b[:-1]], "bias": round(float(b[-1]), 4)}


def load(directory: str) -> dict:
    films = {}
    for path in sorted(glob.glob(os.path.join(directory, "*.npz"))):
        d = np.load(path)
        films[os.path.basename(path)[:-4]] = {
            "shots": [tuple(map(int, s)) for s in d["shots"]], "group": str(d["group"]),
            "owner": d["owner"], "violence": d["violence"], "sex": d["sex"],
            "evidence": (d["shot_of"], d["groups"], d["nsfw"], d["sounds"])}
    return films


def usual_values(films: dict) -> dict:
    """Mean and spread of every prompt group on shots with no label, each film weighing the same."""
    out = {}
    for k, g in enumerate(picture.GROUPS):
        if g == "neutral":
            continue
        means, squares = [], []
        for f in films.values():
            shot_of, groups = f["evidence"][:2]
            clean = (f["violence"][shot_of] == 0) & (f["sex"][shot_of] == 0)
            if clean.sum() >= 10:
                means.append(groups[clean, k].mean())
                squares.append((groups[clean, k] ** 2).mean())
        m = float(np.mean(means))
        out[g] = [round(m, 3), round(float(np.sqrt(np.mean(squares) - m * m)), 3)]
    return out


def train(films: dict, cat: str, l2: float) -> dict:
    """The two regressions. Each film weighs the same; so do positives and negatives overall."""
    xs, any_y, strong_y, any_w, strong_w = [], [], [], [], []
    for f in films.values():
        y = f[cat]
        keep = y >= 0
        x = fusion.matrix(f["features"], cat)[keep]
        y = y[keep]
        xs.append(x)
        # Mild shots are neither clear positives nor clear negatives.
        any_y.append((y >= (1 if cat == "sex" else 2)).astype(float))
        any_w.append(np.where((y == 1) & (cat == "violence"), 0.0, 1.0) * 100 / np.sqrt(max(len(y), 1)))
        strong_y.append((y == 3).astype(float))
        strong_w.append(np.full(len(y), 100 / np.sqrt(max(len(y), 1))))
    x = np.concatenate(xs)
    out = {}
    for name, ys, ws in (("any", any_y, any_w), ("strong", strong_y, strong_w)):
        y, w = np.concatenate(ys), np.concatenate(ws)
        for c in (0, 1):
            total = w[y == c].sum()
            if total:
                w[y == c] *= len(y) / 2 / total
        out[name] = logistic(x, y, w, l2)
    return out


def evaluate(films: dict, model_for, cat: str) -> dict:
    """The contract's scores, pooled over films. model_for(name) -> weights for that film."""
    tot = {"films": 0, "strong": 0, "caught": 0, "moderate_up": 0, "moderate_up_caught": 0,
           "labels": 0, "labels_caught": 0, "cuts": 0, "wrong": 0,
           "removed_ms": 0, "clean_removed_ms": 0, "clean_ms": 0, "duration_ms": 0,
           "strong3": 0, "cuts3": 0, "wrong3": 0, "mild3": 0}
    per = {}
    for name, f in films.items():
        dur = f["shots"][-1][1]
        marks = fusion.marks(f["features"], f["shots"], model_for(name), dur, [cat], f["owner"])
        labels = [{"category": cat, "level": int(v), "start_ms": s, "end_ms": e}
                  for (s, e), v in zip(join(f["shots"], f[cat]), join_levels(f["shots"], f[cat]))]
        doc = {"film": name, "duration_ms": dur, "labels": labels}
        r = score.score({"marks": marks}, doc, score.ALL_FILTERS)["categories"][cat]
        # The same for a viewer who filters level 3 only.
        r3 = score.score({"marks": marks}, doc, {cat: {"action": "skip", "minLevel": 3}})["categories"][cat]
        cuts = score.category_cuts(marks, cat, score.ALL_FILTERS[cat], dur)
        spans_ = [(m["start_ms"], m["end_ms"]) for m in labels]
        serious = [(m["start_ms"], m["end_ms"]) for m in labels if m["level"] >= 2]
        tot["moderate_up"] += len(serious)
        tot["moderate_up_caught"] += sum(score.overlap(s, cuts) >= 0.9 * (s[1] - s[0]) for s in serious)
        r["clean_removed_ms"] = score.total(score.subtract(cuts, spans_))
        r["clean_removed_pct"] = round(100 * r["clean_removed_ms"] / dur, 1)
        per[name] = {k: r[k] for k in ("strong_total", "strong_caught", "labels", "labels_caught", "cuts",
                                       "wrong_cuts", "removed_pct", "clean_removed_pct")}
        for a, b in (("strong", "strong_total"), ("caught", "strong_caught"), ("labels", "labels"),
                     ("labels_caught", "labels_caught"), ("cuts", "cuts"), ("wrong", "wrong_cuts"),
                     ("removed_ms", "removed_ms"), ("clean_removed_ms", "clean_removed_ms")):
            tot[a] += r[b]
        tot["strong3"] += r3["strong_caught"]
        tot["cuts3"] += r3["cuts"]
        tot["wrong3"] += r3["wrong_cuts"]
        three = [(m["start_ms"], m["end_ms"]) for m in labels if m["level"] == 3]
        cuts3 = score.category_cuts(marks, cat, {"action": "skip", "minLevel": 3}, dur)
        tot["mild3"] += sum(score.overlap(c, three) < 1 for c in cuts3)
        tot["clean_ms"] += dur - score.total(spans_)
        tot["films"] += 1
        tot["duration_ms"] += dur
    return {"total": tot, "films": per}


def join(shots, levels):
    """Neighbouring shots with the same non-zero level are one labelled moment."""
    out, last = [], None
    for (s, e), v in zip(shots, levels):
        if v > 0 and v == last:
            out[-1] = (out[-1][0], e)
        elif v > 0:
            out.append((s, e))
        last = v
    return out


def join_levels(shots, levels):
    out, last = [], None
    for v in levels:
        if v > 0 and v != last:
            out.append(int(v))
        last = v
    return out


SETTINGS = {
    "violence": [dict(enter=e, stay=s, bridge=b, neighbour_share=n)
                 for e in (0.4, 0.5, 0.6, 0.7, 0.8, 0.9) for s in (0.2, 0.3, 0.4, 0.5, 0.6)
                 for b in (0, 1, 2) for n in (0.2, 0.35, 0.5) if s <= e],
}
SETTINGS["sex"] = SETTINGS["violence"]


LONGEST_MS = 90000      # a suggestion longer than this is cut in two for review


def cost(t: dict) -> float:
    """Missed strong moments weigh most; then missed moderate ones, wrong cuts (more beyond the
    target of two a film), and unlabelled film time removed, since a wrong cut can also hide as
    the far end of a right one."""
    miss = 1 - t["caught"] / t["strong"] if t["strong"] else 0.0
    other = 1 - t["moderate_up_caught"] / t["moderate_up"] if t["moderate_up"] else 0.0
    wrong = t["wrong"] / max(t["films"], 1)
    clean = t["clean_removed_ms"] / max(t["clean_ms"], 1)
    return 4 * miss + 1.5 * other + 0.25 * wrong + 0.5 * max(0.0, wrong - 2) + 2 * clean


def level3_cost(t: dict) -> float:
    """For someone who filters level 3 only: strong moments missed, then cuts with no strong moment in them."""
    miss = 1 - t["strong3"] / t["strong"] if t["strong"] else 0.0
    return 3 * miss + 0.25 * (t["wrong3"] + 0.5 * t["mild3"]) / max(t["films"], 1)


def fit_confidence(films: dict, model_for, cat: str) -> dict:
    """How often is a run right? Logistic fit on runs from films the weights had not seen, taken
    at a low threshold so that doubtful ones are among them. Two made-up runs, one right and one
    wrong, keep a perfect record from turning into certainty."""
    rows, right = [], []
    for name, f in films.items():
        m = {**model_for(name), "enter": 0.25, "stay": 0.25, "bridge": 0, "longest_ms": 0}
        for run in fusion.found(f["features"], f["shots"], {cat: m}, cat, f["owner"]):
            rows.append([fusion._logit(run["any"]), fusion._logit(run["strong"])])
            right.append(float((f[cat][run["first"]:run["last"] + 1] > 0).any()))
    if min(sum(right), len(right) - sum(right)) < 10:
        return {}
    mean = np.mean(rows, axis=0).tolist()
    x, y = np.array(rows + [mean, mean]), np.array(right + [1.0, 0.0])
    fit = logistic(x, y, np.ones(len(y)), 2.0)
    w = np.array(fit["weights"]) / np.array(fit["scale"])
    return {"bias": round(float(fit["bias"] - w @ np.array(fit["mean"])), 4),
            "any": round(float(w[0]), 4), "strong": round(float(w[1]), 4),
            "runs": len(rows), "right": int(sum(right))}


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("data")
    ap.add_argument("--hold-out", default="")
    ap.add_argument("--l2", type=float, default=30.0)
    ap.add_argument("--allow-wrong", type=float, default=0.0,
                    help="lower the threshold while cross-validated wrong cuts per film stay under this")
    ap.add_argument("--show-held-out", action="store_true", help="print the held-out result (once, at the end)")
    ap.add_argument("-o", "--out")
    args = ap.parse_args(argv)
    films = load(args.data)
    held = {n for n in args.hold_out.split(",") if n}
    if held - set(films):
        ap.error(f"unknown films: {sorted(held - set(films))}")
    fit = {n: f for n, f in films.items() if n not in held}
    if {f["group"] for f in fit.values()} & {films[n]["group"] for n in held}:
        ap.error("a held-out film shares footage with a fitted one")
    usual = usual_values(fit)
    for f in films.values():
        f["features"] = fusion.shot_features(f["shots"], *f["evidence"], usual)
    result = {"note": "Fitted by fit_fusion.py; see README.md for what the figures do and do not show.",
              "usual": usual}
    for cat in ("violence", "sex"):
        # Thresholds are chosen on predictions for films the regression had not seen.
        folds = {g: train({n: f for n, f in fit.items() if f["group"] != g}, cat, args.l2)
                 for g in {f["group"] for f in fit.values()}}
        def folded(extra):
            return lambda n: {cat: {**folds[fit[n]["group"]], **extra}}

        fixed = {"level2": 0.6, "level3": 0.5, "longest_ms": LONGEST_MS}
        costs = [cost(evaluate(fit, folded({**s, **fixed}), cat)["total"]) for s in SETTINGS[cat]]
        best = int(np.argmin(costs))
        extra = {**SETTINGS[cat][best], **fixed}
        # A person reviews every suggestion, so lean towards finding more: open the
        # threshold as far as the allowed number of wrong ones goes, where that catches more.
        caught = evaluate(fit, folded(extra), cat)["total"]["labels_caught"]
        for enter in np.arange(extra["enter"] - 0.05, 0.24, -0.05) if args.allow_wrong else ():
            enter = round(float(enter), 2)
            looser = {**extra, "enter": enter, "stay": min(extra["stay"], enter)}
            t = evaluate(fit, folded(looser), cat)["total"]
            if t["wrong"] > args.allow_wrong * t["films"]:
                break
            if t["labels_caught"] > caught:
                extra, caught = looser, t["labels_caught"]
        three = [(level3_cost(evaluate(fit, folded({**extra, "level3": v}), cat)["total"]), abs(v - 0.5), v)
                 for v in (0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9)]
        extra["level3"] = min(three)[2]
        extra["confidence"] = fit_confidence(fit, lambda n: {**folds[fit[n]["group"]], **extra}, cat)
        print(cat, "settings", extra, "cost", round(costs[best], 3))
        cv = evaluate(fit, folded(extra), cat)
        print(" cross-validated on the fitted films:", json.dumps(cv["total"]))
        for n, r in cv["films"].items():
            print("   ", n, r)
        final = {**train(fit, cat, args.l2), **extra}
        result[cat] = {"features": list(fusion.FEATURES[cat]), **final}
        if held and args.show_held_out:
            h = evaluate({n: films[n] for n in held}, lambda n: {cat: final}, cat)
            print(" HELD OUT:", json.dumps(h["total"]))
            for n, r in h["films"].items():
                print("   ", n, r)
    if args.out:
        with open(args.out, "w", encoding="utf-8") as f:
            json.dump(result, f, indent=1)
            f.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
