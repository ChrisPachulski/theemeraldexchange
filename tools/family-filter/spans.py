"""Small pure helpers for turning per-sample flags into time spans and marks."""
from __future__ import annotations

import bisect
from typing import Iterable, Optional, Sequence

CATEGORIES = ("violence", "sex", "language", "flashing")


def merge_spans(spans: Iterable[tuple[int, int]], gap_ms: int = 0) -> list[tuple[int, int]]:
    out: list[list[int]] = []
    for s, e in sorted(spans):
        if out and s - out[-1][1] <= gap_ms:
            out[-1][1] = max(out[-1][1], e)
        else:
            out.append([s, e])
    return [(s, e) for s, e in out]


def nearest_cut(t: int, cuts: Sequence[int], max_ms: int, lo: Optional[int] = None,
                hi: Optional[int] = None) -> Optional[int]:
    """The cut closest to `t` within `max_ms`, restricted to [lo, hi] if given."""
    low = t - max_ms if lo is None else max(lo, t - max_ms)
    high = t + max_ms if hi is None else min(hi, t + max_ms)
    i, j = bisect.bisect_left(cuts, low), bisect.bisect_right(cuts, high)
    if i >= j:
        return None
    return min(cuts[i:j], key=lambda c: (abs(c - t), c))


def snap_span(start: int, end: int, cuts: Sequence[int], max_ms: int, outward_only: bool,
              core: Optional[tuple[int, int]] = None) -> tuple[int, int, bool, bool]:
    """Move span edges onto shot boundaries where one is close enough.

    outward_only: the span may only grow (start moves earlier, end later).
    core: when not outward-only, a (start, end) that must stay covered.
    Returns (start, end, start_snapped, end_snapped).
    """
    if outward_only:
        s = nearest_cut(start, cuts, max_ms, hi=start)
        e = nearest_cut(end, cuts, max_ms, lo=end)
    else:
        cs, ce = core if core else (end, start)
        s = nearest_cut(start, cuts, max_ms, hi=cs)
        e = nearest_cut(end, cuts, max_ms, lo=ce)
    return (start if s is None else s, end if e is None else e, s is not None, e is not None)


def make_mark(category: str, level: int, start_ms: int, end_ms: int, action: str,
              confidence: float, detector: str, note: str = "") -> dict:
    mark = {
        "category": category,
        "level": int(level),
        "start_ms": int(start_ms),
        "end_ms": int(end_ms),
        "action": action,
        "confidence": round(float(min(1.0, max(0.0, confidence))), 3),
        "detector": detector,
    }
    if note:
        mark["note"] = note[:120]
    return mark


def validate_document(doc: dict) -> list[str]:
    """Problems that would make a marks document violate the shared contract."""
    errs = []
    for key in ("media_kind", "media_id", "analyzer_version", "duration_ms", "analysis_secs", "checked", "marks"):
        if key not in doc:
            errs.append(f"missing {key}")
    for i, m in enumerate(doc.get("marks", [])):
        if m.get("category") not in CATEGORIES:
            errs.append(f"marks[{i}]: bad category {m.get('category')!r}")
        if m.get("level") not in (1, 2, 3):
            errs.append(f"marks[{i}]: bad level {m.get('level')!r}")
        if m.get("action") not in ("skip", "mute"):
            errs.append(f"marks[{i}]: bad action {m.get('action')!r}")
        s, e = m.get("start_ms"), m.get("end_ms")
        if not (isinstance(s, int) and isinstance(e, int) and 0 <= s < e):
            errs.append(f"marks[{i}]: bad span {s!r}..{e!r}")
    checked = doc.get("checked", [])
    if len(set(checked)) != len(checked) or any(c not in CATEGORIES for c in checked):
        errs.append(f"bad checked list {checked!r}")
    unlisted = {m.get("category") for m in doc.get("marks", [])} - set(checked)
    if unlisted:
        errs.append(f"marks in categories not listed as checked: {sorted(map(str, unlisted))}")
    return errs
