#!/usr/bin/env python3
"""Score a marks document against a hand-labelled film (contract section 5).

    score.py marks.json labels.json [--filters all] [--shots shots.json] [--cues film.srt]

Marks are first turned into the cuts a viewer would get (contract section 4:
keep marks at or above the filter's minimum level, merge cuts that overlap or
are under 1500 ms apart, drop cuts under 200 ms, clamp to the film). Then, per
category and overall:

* strong-moment recall: a level-3 label is caught when at least 90 % of its
  duration lies inside cuts of its category;
* wrong cuts: cuts of a category that overlap no label of that category (any
  level) by at least 1 ms;
* edge quality: share of skip edges within 84 ms of a shot boundary (needs
  --shots), and share of mute edges at a subtitle-cue edge or outside speech
  (needs --cues; --silence adds measured silences). Reported separately;
* film removed (%): time skipped, so shredding shows. Muted time is separate.

The result is JSON on stdout; a short table goes to stderr.
"""
from __future__ import annotations

import argparse
import bisect
import json
import sys
from typing import Optional, Sequence

CATEGORIES = ("violence", "sex", "language", "flashing")
MERGE_GAP_MS = 1500
MIN_CUT_MS = 200
EDGE_TOLERANCE_MS = 84
CAUGHT_SHARE = 0.90

ALL_FILTERS = {
    "violence": {"action": "skip", "minLevel": 1},
    "sex": {"action": "skip", "minLevel": 1},
    "language": {"action": "mute", "minLevel": 1},
    "flashing": {"action": "skip", "minLevel": 1},
}


def parse_filters(text: str) -> dict:
    """`all`, a JSON object, or a path to a JSON file, in the Policy `filters` shape."""
    if text == "all":
        return {k: dict(v) for k, v in ALL_FILTERS.items()}
    if text.lstrip().startswith("{"):
        raw = json.loads(text)
    else:
        with open(text, encoding="utf-8") as f:
            raw = json.load(f)
    raw = raw.get("filters", raw)
    out = {}
    for cat, f in raw.items():
        if cat not in CATEGORIES:
            raise ValueError(f"unknown filter category {cat!r}")
        action = f.get("action", "off")
        if action not in ("off", "skip", "mute") or (action == "mute" and cat != "language"):
            raise ValueError(f"bad action {action!r} for {cat}")
        level = int(f.get("minLevel", 1))
        if not 1 <= level <= 3:
            raise ValueError(f"bad minLevel for {cat}")
        if action != "off":
            out[cat] = {"action": action, "minLevel": level}
    return out


def category_cuts(marks: Sequence[dict], category: str, filt: Optional[dict],
                  duration_ms: int) -> list[tuple[int, int]]:
    """The cuts a viewer with this filter gets from this category's marks."""
    if not filt or filt.get("action", "off") == "off":
        return []
    spans = []
    for m in marks:
        if m.get("category") != category or int(m.get("level", 0)) < filt["minLevel"]:
            continue
        s, e = max(0, int(m["start_ms"])), int(m["end_ms"])
        if duration_ms:
            e = min(e, duration_ms)
        if e > s:
            spans.append((s, e))
    spans.sort()
    merged: list[list[int]] = []
    for s, e in spans:
        if merged and s - merged[-1][1] < MERGE_GAP_MS:
            merged[-1][1] = max(merged[-1][1], e)
        else:
            merged.append([s, e])
    return [(s, e) for s, e in merged if e - s >= MIN_CUT_MS]


def union(spans: Sequence[tuple[int, int]]) -> list[tuple[int, int]]:
    out: list[list[int]] = []
    for s, e in sorted(spans):
        if out and s <= out[-1][1]:
            out[-1][1] = max(out[-1][1], e)
        else:
            out.append([s, e])
    return [(s, e) for s, e in out]


def total(spans: Sequence[tuple[int, int]]) -> int:
    return sum(e - s for s, e in union(spans))


def overlap(span: tuple[int, int], others: Sequence[tuple[int, int]]) -> int:
    """ms of `span` covered by the union of `others`."""
    s, e = span
    return sum(max(0, min(e, b) - max(s, a)) for a, b in union(others))


def subtract(spans, holes) -> list[tuple[int, int]]:
    out = []
    holes = union(holes)
    for s, e in union(spans):
        cur = s
        for a, b in holes:
            if b <= cur or a >= e:
                continue
            if a > cur:
                out.append((cur, a))
            cur = max(cur, b)
        if cur < e:
            out.append((cur, e))
    return out


def _near(t: int, points: Sequence[int], tol: int) -> bool:
    i = bisect.bisect_left(points, t)
    return any(0 <= j < len(points) and abs(points[j] - t) <= tol for j in (i - 1, i))


def _inside(t: int, spans: Sequence[tuple[int, int]]) -> bool:
    return any(s < t < e for s, e in spans)


def _share(good: int, n: int) -> Optional[float]:
    return round(good / n, 4) if n else None


def edge_stats(cuts, action, shot_points, cue_spans, silences) -> dict:
    edges = [t for c in cuts for t in c]
    if action == "skip":
        if shot_points is None:
            return {"edges": len(edges), "good": None, "share": None}
        good = sum(_near(t, shot_points, EDGE_TOLERANCE_MS) for t in edges)
    else:
        if cue_spans is None and silences is None:
            return {"edges": len(edges), "good": None, "share": None}
        cue_points = sorted({t for c in (cue_spans or []) for t in c})
        good = 0
        for t in edges:
            ok = False
            if cue_spans is not None:
                ok = _near(t, cue_points, EDGE_TOLERANCE_MS) or not _inside(t, cue_spans)
            if not ok and silences:
                ok = any(s <= t <= e for s, e in silences)
            good += ok
    return {"edges": len(edges), "good": good, "share": _share(good, len(edges))}


def score(marks_doc: dict, labels_doc: dict, filters: dict, shot_cuts: Optional[Sequence[int]] = None,
          cue_spans: Optional[Sequence[tuple[int, int]]] = None,
          silences: Optional[Sequence[tuple[int, int]]] = None) -> dict:
    duration = int(labels_doc.get("duration_ms") or marks_doc.get("duration_ms") or 0)
    marks = marks_doc.get("marks", [])
    labels = labels_doc.get("labels", [])
    shot_points = None
    if shot_cuts is not None:
        shot_points = sorted({0, duration, *[int(c) for c in shot_cuts]})

    result = {"film": labels_doc.get("film"), "duration_ms": duration, "filters": filters,
              "categories": {}, "overall": {}}
    skip_all, mute_all = [], []
    agg = {"strong_total": 0, "strong_caught": 0, "cuts": 0, "wrong_cuts": 0,
           "skip_edges": [0, 0, False], "mute_edges": [0, 0, False]}
    for cat in CATEGORIES:
        filt = filters.get(cat)
        cuts = category_cuts(marks, cat, filt, duration)
        action = filt["action"] if filt else "off"
        cat_labels = [(int(l["start_ms"]), int(l["end_ms"]), int(l["level"]))
                      for l in labels if l.get("category") == cat and int(l["end_ms"]) > int(l["start_ms"])]
        strong = [(s, e) for s, e, lv in cat_labels if lv == 3]
        missed, caught = [], 0
        for s, e in strong:
            cov = overlap((s, e), cuts) / (e - s)
            if cov >= CAUGHT_SHARE:
                caught += 1
            else:
                missed.append({"start_ms": s, "end_ms": e, "covered": round(cov, 3)})
        any_caught = sum(overlap((s, e), cuts) / (e - s) >= CAUGHT_SHARE for s, e, _ in cat_labels)
        label_spans = [(s, e) for s, e, _ in cat_labels]
        wrong = [{"start_ms": s, "end_ms": e} for s, e in cuts if overlap((s, e), label_spans) < 1]
        removed = total(cuts) if action == "skip" else 0
        muted = total(cuts) if action == "mute" else 0
        (skip_all if action == "skip" else mute_all).extend(cuts)
        edges = edge_stats(cuts, action, shot_points, cue_spans, silences) if action != "off" else None
        result["categories"][cat] = {
            "action": action,
            "labels": len(cat_labels),
            "labels_caught": any_caught,
            "strong_total": len(strong),
            "strong_caught": caught,
            "strong_recall": _share(caught, len(strong)),
            "missed_strong": missed,
            "cuts": len(cuts),
            "wrong_cuts": len(wrong),
            "wrong": wrong,
            "removed_ms": removed,
            "removed_pct": round(100.0 * removed / duration, 3) if duration else None,
            "muted_ms": muted,
            "muted_pct": round(100.0 * muted / duration, 3) if duration else None,
            "skip_edges": edges if action == "skip" else None,
            "mute_edges": edges if action == "mute" else None,
        }
        agg["strong_total"] += len(strong)
        agg["strong_caught"] += caught
        agg["cuts"] += len(cuts)
        agg["wrong_cuts"] += len(wrong)
        if edges and edges["good"] is not None:
            key = "skip_edges" if action == "skip" else "mute_edges"
            agg[key][0] += edges["edges"]
            agg[key][1] += edges["good"]
            agg[key][2] = True

    removed = total(skip_all)
    muted = total(subtract(mute_all, skip_all))     # a mute inside a skip is not heard anyway

    def pooled(key):
        n, good, measured = agg[key]
        return {"edges": n, "good": good, "share": _share(good, n)} if measured else None

    result["overall"] = {
        "strong_total": agg["strong_total"],
        "strong_caught": agg["strong_caught"],
        "strong_recall": _share(agg["strong_caught"], agg["strong_total"]),
        "cuts": agg["cuts"],
        "wrong_cuts": agg["wrong_cuts"],
        "removed_ms": removed,
        "removed_pct": round(100.0 * removed / duration, 3) if duration else None,
        "removed_minutes": round(removed / 60000.0, 2),
        "muted_ms": muted,
        "muted_pct": round(100.0 * muted / duration, 3) if duration else None,
        "skip_edges": pooled("skip_edges"),
        "mute_edges": pooled("mute_edges"),
    }
    return result


def _fmt(v, suffix=""):
    return "-" if v is None else f"{v}{suffix}"


def render(result: dict) -> str:
    lines = [f"film {result['film']}  ({result['duration_ms'] / 60000:.1f} min)",
             f"{'category':10} {'strong caught':>14} {'cuts':>5} {'wrong':>6} {'removed %':>10} "
             f"{'muted %':>8} {'skip edges':>11} {'mute edges':>11}"]

    def row(name, r):
        strong = f"{r['strong_caught']}/{r['strong_total']}"
        if r["strong_recall"] is not None:
            strong += f" ({100 * r['strong_recall']:.0f}%)"
        se, me = r.get("skip_edges"), r.get("mute_edges")
        lines.append(f"{name:10} {strong:>14} {r['cuts']:>5} {r['wrong_cuts']:>6} "
                     f"{_fmt(r['removed_pct']):>10} {_fmt(r['muted_pct']):>8} "
                     f"{_fmt(se and se['share']):>11} {_fmt(me and me['share']):>11}")

    for cat in CATEGORIES:
        row(cat, result["categories"][cat])
    row("overall", result["overall"])
    return "\n".join(lines)


def _load(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Score family-filter marks against labels.")
    ap.add_argument("marks")
    ap.add_argument("labels")
    ap.add_argument("--filters", default="all",
                    help="`all` (every category, every level), or a JSON object / file in the "
                         "Policy `filters` shape")
    ap.add_argument("--shots", help="shots.json from the analyzer: enables skip-edge quality")
    ap.add_argument("--cues", help="subtitle file (SRT/WebVTT): enables mute-edge quality")
    ap.add_argument("--silence", help="JSON list of [start_ms, end_ms] silences, counted as good mute edges")
    ap.add_argument("--json", help="also write the result to this file")
    args = ap.parse_args(argv)

    try:
        filters = parse_filters(args.filters)
    except (ValueError, OSError) as e:
        ap.error(f"--filters: {e}")
    shot_cuts = cue_spans = silences = None
    if args.shots:
        doc = _load(args.shots)
        shot_cuts = doc.get("cuts_ms", []) if isinstance(doc, dict) else doc
    if args.cues:
        import language
        cue_spans = [(c.start_ms, c.end_ms) for c in language.load_subtitles(args.cues)]
    if args.silence:
        silences = [(int(a), int(b)) for a, b in _load(args.silence)]
    result = score(_load(args.marks), _load(args.labels), filters, shot_cuts, cue_spans, silences)
    text = json.dumps(result, indent=1)
    print(text)
    if args.json:
        with open(args.json, "w", encoding="utf-8") as f:
            f.write(text + "\n")
    print(render(result), file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
