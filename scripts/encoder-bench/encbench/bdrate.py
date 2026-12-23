"""Rate-quality math: PCHIP interpolation, BD-rate, bits needed for a score.

A curve is a list of (kbps, quality) points. Everything works on
log10(kbps) as a function of quality, the Bjontegaard convention, with
piecewise-cubic Hermite (PCHIP) interpolation, which cannot overshoot between
points the way the original cubic polynomial fit does.
"""
import math


def _edge_slope(h0, h1, m0, m1):
    d = ((2 * h0 + h1) * m0 - h0 * m1) / (h0 + h1)
    if d * m0 <= 0:
        return 0.0
    if m0 * m1 <= 0 and abs(d) > 3 * abs(m0):
        return 3 * m0
    return d


class Pchip:
    """Monotone piecewise-cubic interpolant through strictly increasing x."""

    def __init__(self, xs, ys):
        if len(xs) != len(ys) or len(xs) < 2:
            raise ValueError("need at least two points")
        if any(b <= a for a, b in zip(xs, xs[1:])):
            raise ValueError("x must be strictly increasing")
        self.xs, self.ys = list(map(float, xs)), list(map(float, ys))
        n = len(xs)
        h = [self.xs[i + 1] - self.xs[i] for i in range(n - 1)]
        m = [(self.ys[i + 1] - self.ys[i]) / h[i] for i in range(n - 1)]
        if n == 2:
            d = [m[0], m[0]]
        else:
            d = [0.0] * n
            for i in range(1, n - 1):
                if m[i - 1] * m[i] > 0:
                    w1, w2 = 2 * h[i] + h[i - 1], h[i] + 2 * h[i - 1]
                    d[i] = (w1 + w2) / (w1 / m[i - 1] + w2 / m[i])
            d[0] = _edge_slope(h[0], h[1], m[0], m[1])
            d[-1] = _edge_slope(h[-1], h[-2], m[-1], m[-2])
        # Per piece, p(s) = y + d*s + c2*s^2 + c3*s^3 with s = x - x_k.
        self._pieces = [
            (self.ys[i], d[i], (3 * m[i] - 2 * d[i] - d[i + 1]) / h[i],
             (d[i] + d[i + 1] - 2 * m[i]) / h[i] ** 2)
            for i in range(n - 1)
        ]

    def _piece(self, x):
        lo, hi = 0, len(self.xs) - 2
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if self.xs[mid] <= x:
                lo = mid
            else:
                hi = mid - 1
        return lo

    def __call__(self, x):
        if not self.xs[0] <= x <= self.xs[-1]:
            raise ValueError("outside the curve (no extrapolation)")
        k = self._piece(x)
        y, d, c2, c3 = self._pieces[k]
        s = x - self.xs[k]
        return y + s * (d + s * (c2 + s * c3))

    def integral(self, a, b):
        """Exact integral over [a, b], which must lie inside the curve."""
        if not self.xs[0] <= a <= b <= self.xs[-1]:
            raise ValueError("outside the curve (no extrapolation)")
        total = 0.0
        for k, (y, d, c2, c3) in enumerate(self._pieces):
            lo, hi = max(a, self.xs[k]), min(b, self.xs[k + 1])
            if hi <= lo:
                continue

            def anti(s):
                return s * (y + s * (d / 2 + s * (c2 / 3 + s * c3 / 4)))

            total += anti(hi - self.xs[k]) - anti(lo - self.xs[k])
        return total


def monotone_points(points, min_step=0.01):
    """Sort by rate and keep the points where quality still rises.

    A curve that has saturated (more bits, same score) or dipped from encoder
    noise would otherwise make quality non-invertible. Points that do not
    raise quality by min_step over the last kept point are dropped.
    """
    kept = []
    for kbps, q in sorted((float(k), float(q)) for k, q in points if k and k > 0):
        if not kept or (q - kept[-1][1] >= min_step and kbps > kept[-1][0]):
            kept.append((kbps, q))
    return kept


def _curve(points):
    pts = monotone_points(points)
    if len(pts) < 2:
        return None, pts
    return Pchip([q for _, q in pts], [math.log10(k) for k, _ in pts]), pts


def bd_rate(anchor, test):
    """Average bitrate change of `test` against `anchor` at equal quality.

    Returns a dict: bd_rate_pct (negative = test needs fewer bits), the
    quality range it was integrated over, and how many points each curve
    kept. bd_rate_pct is None with a `reason` when it cannot be computed.
    """
    ca, pa = _curve(anchor)
    ct, pt = _curve(test)
    out = {"bd_rate_pct": None, "anchor_points": len(pa), "test_points": len(pt)}
    if ca is None or ct is None:
        out["reason"] = "fewer than two usable points"
        return out
    lo, hi = max(pa[0][1], pt[0][1]), min(pa[-1][1], pt[-1][1])
    out["quality_lo"], out["quality_hi"] = round(lo, 3), round(hi, 3)
    if hi - lo <= 0:
        out["reason"] = "curves do not overlap in quality"
        return out
    avg = (ct.integral(lo, hi) - ca.integral(lo, hi)) / (hi - lo)
    out["bd_rate_pct"] = round((10 ** avg - 1) * 100, 3)
    return out


def rate_at_quality(points, quality):
    """(kbps, None) needed to reach `quality`, or (None, reason)."""
    curve, pts = _curve(points)
    if curve is None:
        return None, "fewer than two usable points"
    if quality < pts[0][1]:
        return None, "below the curve"
    if quality > pts[-1][1]:
        return None, "above the curve"
    return round(10 ** curve(quality), 1), None
