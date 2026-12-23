#!/usr/bin/env python3
"""Flashing-lights detector to the WCAG 2.3.1 "three flashes or below threshold" definition.

Implemented from the WCAG 2.2 glossary entries "general flash and red flash
thresholds", "flash" and "relative luminance":

* relative luminance L = 0.2126 R + 0.7152 G + 0.0722 B on linearised sRGB;
* a general flash is a pair of opposing changes in relative luminance of 10 %
  or more of the maximum (1.0) where the darker image is below 0.80;
* a red flash is a pair of opposing transitions involving a saturated red
  (WCAG 2.2 working definition: one state has R / (R + G + B) >= 0.8 and the
  two states differ by more than 0.2 in the CIE 1976 UCS chromaticity diagram);
* content fails when there are more than three general flashes, or more than
  three red flashes, within any one-second period, unless the combined area of
  concurrently flashing regions is no more than 25 % of any 10 degree visual
  field, estimated as a 341 x 256 px rectangle anywhere on a 1024 x 768 screen.

The film is fitted to that 1024x768 reference and analysed on a grid of 16 px
cells (64x36 for 16:9), every frame, per cell. Averaging over a cell also
gives the standard's exception for fine balanced patterns (noise, small
checkerboards): they average to a steady grey.

Level 3 = fails the threshold. Level 2 = near it: exactly three flashes per
second over a failing area, or a failing flash rate over half the area.

This measures the film as encoded. A projector, a phone held close, HDR tone
mapping or a huge screen all change what reaches the eye. A help, not a guarantee.
"""
from __future__ import annotations

import argparse
import json
import sys
from dataclasses import dataclass
from typing import Optional, Sequence

import numpy as np

import spans

LUM_STEP = 0.10          # 10 % of maximum relative luminance
DARK_LIMIT = 0.80        # the darker image must be below this
MAX_FLASHES = 3          # more than this many per second fails
REF_W, REF_H = 1024, 768
BLOCK_W, BLOCK_H = 341, 256
AREA_SHARE = 0.25
RED_RATIO = 0.8
CLEAR_RHYTHM = 0.8       # v2: how closely cells must follow the common signal to be reported as "near"
RED_UV_DIST = 0.2
# R+G+B (linear) below this is treated as black: no hue, never "saturated red".
RED_MIN_SUM = 0.02
D65_UV = (0.19783, 0.46832)

_LUT = np.arange(256, dtype=np.float64) / 255.0
_LUT = np.where(_LUT <= 0.04045, _LUT / 12.92, ((_LUT + 0.055) / 1.055) ** 2.4).astype(np.float32)
_LUMA = np.array([0.2126, 0.7152, 0.0722], dtype=np.float32)
_XYZ = np.array([[0.4124, 0.3576, 0.1805],
                 [0.2126, 0.7152, 0.0722],
                 [0.0193, 0.1192, 0.9505]], dtype=np.float32)


def relative_luminance(rgb8: np.ndarray) -> np.ndarray:
    """WCAG relative luminance of 8-bit sRGB pixels (..., 3) -> (...)."""
    return _LUT[rgb8] @ _LUMA


def _uv(lin: np.ndarray) -> np.ndarray:
    xyz = lin @ _XYZ.T
    den = xyz[..., 0] + 15.0 * xyz[..., 1] + 3.0 * xyz[..., 2]
    dark = lin.sum(axis=-1) < RED_MIN_SUM
    den = np.where(dark, 1.0, den)
    u = np.where(dark, D65_UV[0], 4.0 * xyz[..., 0] / den)
    v = np.where(dark, D65_UV[1], 9.0 * xyz[..., 1] / den)
    return np.stack([u, v], axis=-1)


def _max_block_sum(mask: np.ndarray, bw: int, bh: int) -> int:
    """Largest count of set cells in any bh x bw window."""
    h, w = mask.shape
    bw, bh = min(bw, w), min(bh, h)
    ii = np.zeros((h + 1, w + 1), dtype=np.int32)
    ii[1:, 1:] = mask.cumsum(axis=0).cumsum(axis=1)
    s = ii[bh:, bw:] - ii[:-bh, bw:] - ii[bh:, :-bw] + ii[:-bh, :-bw]
    return int(s.max())


def in_step(states: np.ndarray, cells: np.ndarray, agree: float = 0.5) -> tuple[np.ndarray, int]:
    """Which of `cells` switch together, and how often they do (v2).

    states: (frames, h, w), each cell's current side of its last 10 % change: +1 bright, -1 dark.
    The definition limits the area of flashes occurring *concurrently*. A patch of moving
    texture (smoke, waves, marching men, film grain) has cells that each change several times
    a second, but every one at its own moment. In a flash they share one rhythm: the states
    follow a common signal, or its exact opposite where a pattern reverses.
    Returns (cells that follow the common signal, number of times that signal switches).
    """
    x = states[:, cells].astype(np.float32)
    x -= x.mean(axis=0)
    norm = np.sqrt((x ** 2).sum(axis=0))
    ok = norm > 0
    x[:, ok] /= norm[ok]
    common = np.linalg.eigh(x @ x.T)[1][:, -1]          # strongest shared signal over time
    corr = common @ x
    follow = np.abs(corr) >= agree
    out = np.zeros_like(cells)
    out[cells] = follow
    if not follow.any():
        return out, 0
    m = (states[:, cells][:, follow] * np.sign(corr[follow])).mean(axis=1)
    side, switches = 0, 0
    for v in m:
        now = 1 if v >= 0.5 else -1 if v <= -0.5 else side
        if side and now != side:
            switches += 1
        side = now
    return out, switches


@dataclass
class FlashEvent:
    start_ms: int
    end_ms: int
    level: int
    general: bool
    red: bool
    peak_share: float   # flashing area as a multiple of the allowed 25 % block share
    peak_rate: float    # flashes per second in the busiest cell


class FlashDetector:
    """Streaming detector: push every frame in order, then finish()."""

    def __init__(self, fps: float, cell_px: float = 16.0, tight: bool = False, together: bool = False):
        """tight: bound each episode by the first and last flash transitions that
        make up the failure (v2). Otherwise it covers the whole one-second
        counting windows, up to a second too wide on each side (v1).
        together: the flashing area must switch in step, see in_step() (v2)."""
        self.fps = float(fps)
        self.tight = tight
        self.together = together
        # tripped frame -> [(earlier frame, how many of the tripping cells changed then)]
        self._changes: dict[int, list[tuple[int, int]]] = {}
        self.window = max(1, int(round(self.fps)))         # frames in one second
        self.block_w = int(np.ceil(BLOCK_W / cell_px))
        self.block_h = int(np.ceil(BLOCK_H / cell_px))
        # 25 % of the true 341x256 px block, in cells.
        self.area_limit = AREA_SHARE * (BLOCK_W / cell_px) * (BLOCK_H / cell_px)
        self.fail_transitions = 2 * (MAX_FLASHES + 1)      # 4 flashes = 8 opposing changes
        self.near_transitions = 2 * MAX_FLASHES
        self._n = 0
        self._levels: list[int] = []
        self._kinds: list[int] = []      # bit 0 general, bit 1 red
        self._shares: list[float] = []
        self._rates: list[float] = []

    def _init(self, lin: np.ndarray, lum: np.ndarray) -> None:
        h, w = lum.shape
        self._ext = lum.copy()
        self._dir = np.zeros((h, w), dtype=np.int8)
        self._ring = np.zeros((self.window, h, w), dtype=bool)
        self._count = np.zeros((h, w), dtype=np.int16)
        self._rring = np.zeros((self.window, h, w), dtype=bool)
        self._rcount = np.zeros((h, w), dtype=np.int16)
        self._red_state = self._is_red(lin)
        self._other_lin = lin
        self._red_lin = lin.copy()
        if self.together:       # one frame more than the window: the state before its first change
            self._states = [np.zeros((self.window + 1, h, w), dtype=np.int8) for _ in range(2)]

    @staticmethod
    def _is_red(lin: np.ndarray) -> np.ndarray:
        total = lin.sum(axis=-1)
        return (total >= RED_MIN_SUM) & (lin[..., 0] >= RED_RATIO * total)

    def push(self, frame: np.ndarray) -> None:
        lin = _LUT[frame]
        lum = lin @ _LUMA
        if self._n == 0:
            self._init(lin, lum)
            self._n = 1
            self._levels.append(0)
            self._kinds.append(0)
            self._shares.append(0.0)
            self._rates.append(0.0)
            return
        slot = self._n % self.window

        # --- general flash: opposing luminance changes of >= 10 %, darker state < 0.80
        ext, d = self._ext, self._dir
        up = (d <= 0) & (lum - ext >= LUM_STEP) & (ext < DARK_LIMIT)
        down = (d >= 0) & (ext - lum >= LUM_STEP) & (lum < DARK_LIMIT)
        trans = up | down
        np.maximum(ext, lum, out=ext, where=(d > 0))
        np.minimum(ext, lum, out=ext, where=(d < 0))
        if trans.any():
            ext[trans] = lum[trans]
            d[up] = 1
            d[down] = -1
        self._count += trans
        self._count -= self._ring[slot]
        self._ring[slot] = trans

        # --- red flash: opposing transitions into / out of a saturated red
        red = self._is_red(lin)
        st = self._red_state
        if red.any() or st.any():
            uv = _uv(lin)
            to_red = ~st & red & (np.linalg.norm(uv - _uv(self._other_lin), axis=-1) > RED_UV_DIST)
            to_other = st & ~red & (np.linalg.norm(uv - _uv(self._red_lin), axis=-1) > RED_UV_DIST)
            rtrans = to_red | to_other
            st = (st | to_red) & ~to_other
            self._red_state = st
            keep_red = st & red
            keep_other = ~st & ~red
            self._red_lin[keep_red] = lin[keep_red]
            self._other_lin[keep_other] = lin[keep_other]
        else:
            rtrans = np.zeros_like(red)
            self._other_lin = lin
        self._rcount += rtrans
        self._rcount -= self._rring[slot]
        self._rring[slot] = rtrans

        if self.together:
            for hist, now in zip(self._states, (self._dir, np.where(self._red_state, 1, -1))):
                hist[self._n % (self.window + 1)] = now

        level, kind, share = 0, 0, 0.0
        for bit, count, ring in ((1, self._count, self._ring), (2, self._rcount, self._rring)):
            peak = int(count.max())
            if peak < self.near_transitions:
                continue
            fail_area = _max_block_sum(count >= self.fail_transitions, self.block_w, self.block_h) \
                if peak >= self.fail_transitions else 0
            near_area = _max_block_sum(count >= self.near_transitions, self.block_w, self.block_h)
            weak = False
            if self.together and near_area > self.area_limit:
                first = (self._n + 1) % (self.window + 1)
                history = np.roll(self._states[bit - 1], -first, axis=0)
                step, switches = in_step(history, count >= self.near_transitions)
                # Frames that follow the rhythm loosely extend a confirmed episode (level 1,
                # never reported alone). "Near" is a warning about something that passes, so
                # it asks for a clearer rhythm.
                weak = switches >= self.near_transitions \
                    and _max_block_sum(step, self.block_w, self.block_h) > self.area_limit
                clear, clear_switches = in_step(history, count >= self.near_transitions, CLEAR_RHYTHM)
                near_area = _max_block_sum(clear, self.block_w, self.block_h) \
                    if clear_switches >= self.near_transitions else 0
                fail_area = _max_block_sum(step & (count >= self.fail_transitions), self.block_w, self.block_h) \
                    if switches >= self.fail_transitions else 0
            lv = 0
            if fail_area > self.area_limit:
                lv = 3
            elif near_area > self.area_limit or (not self.together and fail_area > 0.5 * self.area_limit):
                lv = 2
            elif weak:
                lv = 1
            if lv:
                kind |= bit if lv > 1 else 0
                share = max(share, (fail_area if lv == 3 else near_area) / self.area_limit)
                if self.tight:
                    cells = count >= (self.fail_transitions if lv == 3 else self.near_transitions)
                    per_slot = ring[:, cells].sum(axis=1)
                    self._changes.setdefault(self._n, []).extend(
                        (self._n - (self._n - int(s)) % self.window, int(per_slot[s]))
                        for s in np.flatnonzero(per_slot))
            level = max(level, lv)
        self._levels.append(level)
        self._kinds.append(kind)
        self._shares.append(share)
        self._rates.append(max(int(self._count.max()), int(self._rcount.max())) / 2.0)
        self._n += 1

    def _tight_bounds(self, frames: Sequence[int]) -> tuple[int, int]:
        """First and last transition frames behind a run of tripped frames.

        Cells that trip because of the flash also change now and then from
        ordinary motion around it, so frames where fewer than a quarter as many
        cells change as in the busiest frame do not set the edges. Tripped
        frames whose whole one-second window lies outside those edges are a
        smaller flash of their own and extend them.
        """
        area: dict[int, int] = {}
        for n in frames:
            for f, count in self._changes[n]:
                area[f] = max(area.get(f, 0), count)
        peak = max(area.values())
        main = [f for f, count in area.items() if 4 * count >= peak]
        first, last = min(main), max(main)
        before = [n for n in frames if n < first]
        after = [n for n in frames if n - self.window + 1 > last]
        if before:
            first = min(first, self._tight_bounds(before)[0])
        if after:
            last = max(last, self._tight_bounds(after)[1])
        return first, last

    def finish(self) -> list[FlashEvent]:
        """Episodes at level 2 or 3, unpadded: each covers the one-second
        periods that tripped the threshold. Episodes less than 500 ms apart merge."""
        levels = np.asarray(self._levels, dtype=np.int8)
        idx = np.flatnonzero(levels >= 1)
        if idx.size == 0:
            return []
        ms = 1000.0 / self.fps
        events: list[FlashEvent] = []
        groups: list[list[int]] = [[int(idx[0])]]
        for i in idx[1:]:
            i = int(i)
            # Frame i's window reaches back one second; join if the windows touch within 500 ms.
            if (i - groups[-1][-1]) * ms <= 1000.0 + 500.0:
                groups[-1].append(i)
            else:
                groups.append([i])
        for g in groups:
            a, b = g[0], g[-1]
            sel = slice(a, b + 1)
            if levels[sel].max() < 2:
                continue
            start_ms, end_ms = max(0, int(round((a + 1) * ms - 1000.0))), int(round((b + 1) * ms))
            if self.tight:
                first, last = self._tight_bounds(g)
                start_ms, end_ms = int(round(first * ms)), int(round(last * ms))
            kinds = int(np.bitwise_or.reduce(np.asarray(self._kinds[sel], dtype=np.int8)))
            events.append(FlashEvent(
                start_ms=start_ms,
                end_ms=end_ms,
                level=int(levels[sel].max()),
                general=bool(kinds & 1),
                red=bool(kinds & 2),
                peak_share=float(max(self._shares[sel])),
                peak_rate=float(max(self._rates[sel])),
            ))
        return events


def events_to_marks(events: Sequence[FlashEvent], cuts: Sequence[int], duration_ms: int,
                    pad_ms: int = 250, snap_ms: int = 500) -> list[dict]:
    """Pad each episode, then move an edge onto a shot boundary within `snap_ms`
    provided the unpadded episode stays covered."""
    out = []
    for ev in events:
        s = max(0, ev.start_ms - pad_ms)
        e = min(duration_ms, ev.end_ms + pad_ms) if duration_ms else ev.end_ms + pad_ms
        s, e, _, _ = spans.snap_span(s, e, cuts, snap_ms, outward_only=False,
                                     core=(ev.start_ms, ev.end_ms))
        if e <= s:
            continue
        kinds = [k for k, on in (("general", ev.general), ("red", ev.red)) if on]
        note = (f"{' + '.join(kinds)} flash, up to {ev.peak_rate:.1f}/s, "
                f"{ev.peak_share:.1f}x allowed area")
        out.append(spans.make_mark("flashing", ev.level, s, e, "skip",
                                   0.9 if ev.level == 3 else 0.6, "wcag-flash", note))
    # Padding can make neighbours touch; merge, keeping the higher level.
    out.sort(key=lambda m: m["start_ms"])
    merged: list[dict] = []
    for m in out:
        if merged and m["start_ms"] <= merged[-1]["end_ms"]:
            last = merged[-1]
            last["end_ms"] = max(last["end_ms"], m["end_ms"])
            if m["level"] > last["level"]:
                last["level"], last["confidence"], last["note"] = m["level"], m["confidence"], m["note"]
        else:
            merged.append(m)
    return merged


def detect_flashing(path: str, cuts: Optional[Sequence[int]] = None, max_fps: float = 60.0) -> list[dict]:
    """One-file convenience: decode, detect, return marks."""
    import media
    import shots
    info = media.probe(path)
    if not info.has_video:
        return []
    fps = min(info.fps, max_fps)
    gw, gh = shots.grid_size(info.display_aspect)
    det = FlashDetector(fps, cell_px=REF_W / 64)
    sd = shots.ShotDetector(fps) if cuts is None else None
    for _, frame in media.iter_frames(path, gw, gh, fps):
        det.push(frame)
        if sd:
            sd.push(frame)
    if sd:
        cuts = sd.finish()
    return events_to_marks(det.finish(), list(cuts or []), info.duration_ms)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="WCAG 2.3.1 flashing check; prints flashing marks as JSON.")
    ap.add_argument("film")
    args = ap.parse_args(argv)
    json.dump(detect_flashing(args.film), sys.stdout, indent=1)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
