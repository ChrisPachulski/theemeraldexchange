"""Rate-quality math against worked examples."""
import math
import unittest

from encbench import bdrate


class PchipTest(unittest.TestCase):
    def test_reproduces_a_straight_line_and_its_integral(self):
        p = bdrate.Pchip([0, 1, 3, 4], [1, 3, 7, 9])
        self.assertAlmostEqual(p(2.5), 6.0)
        self.assertAlmostEqual(p.integral(0, 4), 20.0)
        self.assertAlmostEqual(p.integral(0.5, 3.5), 15.0)

    def test_never_overshoots_monotone_data(self):
        p = bdrate.Pchip([0, 1, 2, 3, 4], [0, 0.1, 5, 5.1, 5.2])
        last = p(0)
        for i in range(1, 401):
            value = p(i / 100)
            self.assertGreaterEqual(value, last - 1e-12)
            last = value
        self.assertLessEqual(last, 5.2 + 1e-12)

    def test_refuses_to_extrapolate(self):
        p = bdrate.Pchip([0, 1], [0, 1])
        with self.assertRaises(ValueError):
            p(1.5)


class BdRateTest(unittest.TestCase):
    def test_constant_rate_ratio_is_exact(self):
        anchor = [(1000 * 2 ** i, 70 + 6 * i) for i in range(5)]
        test = [(k * 0.8, q) for k, q in anchor]
        self.assertAlmostEqual(bdrate.bd_rate(anchor, test)["bd_rate_pct"], -20.0, places=3)
        self.assertAlmostEqual(bdrate.bd_rate(test, anchor)["bd_rate_pct"], 25.0, places=3)
        self.assertAlmostEqual(bdrate.bd_rate(anchor, anchor)["bd_rate_pct"], 0.0, places=6)

    def test_classic_four_point_example(self):
        # The four-point PSNR data set used as the worked example by the
        # common Bjontegaard implementations. -4.417% is SciPy's
        # PchipInterpolator integrated over the shared PSNR range (computed
        # once with SciPy 1.x; SciPy is not a dependency of the bench).
        anchor = list(zip([9487.76, 4593.60, 2486.44, 1358.24],
                          [40.037, 38.615, 36.845, 34.851]))
        test = list(zip([9787.80, 4469.00, 2451.52, 1356.24],
                        [40.121, 38.651, 36.970, 34.987]))
        res = bdrate.bd_rate(anchor, test)
        self.assertAlmostEqual(res["bd_rate_pct"], -4.417, places=3)
        self.assertEqual((res["quality_lo"], res["quality_hi"]), (34.987, 40.037))

    def test_vmaf_shaped_curves_with_different_point_counts(self):
        # Same check against SciPy for curves shaped like the bench's own.
        anchor = list(zip([2000, 3500, 5000, 7000, 10000, 14000],
                          [71.2, 82.5, 88.1, 91.9, 94.6, 96.3]))
        test = list(zip([1000, 1750, 2500, 3500, 5000, 7000, 10000],
                        [68.0, 80.1, 86.3, 90.6, 93.8, 95.9, 97.2]))
        self.assertAlmostEqual(bdrate.bd_rate(anchor, test)["bd_rate_pct"], -43.143, places=3)
        kbps, reason = bdrate.rate_at_quality(anchor, 93.0)
        self.assertIsNone(reason)
        self.assertAlmostEqual(kbps, 7956.3, places=1)

    def test_no_answer_without_overlap_or_points(self):
        low = [(1000, 50), (2000, 60)]
        high = [(1000, 80), (2000, 90)]
        res = bdrate.bd_rate(low, high)
        self.assertIsNone(res["bd_rate_pct"])
        self.assertIn("overlap", res["reason"])
        self.assertIsNone(bdrate.bd_rate(low, [(1000, 55)])["bd_rate_pct"])

    def test_saturated_and_noisy_points_are_dropped(self):
        pts = [(1000, 80.0), (2000, 90.0), (3000, 89.5), (4000, 90.004), (8000, 95.0)]
        self.assertEqual(bdrate.monotone_points(pts), [(1000, 80.0), (2000, 90.0), (8000, 95.0)])

    def test_rate_at_quality_refuses_to_extrapolate(self):
        pts = [(1000, 80.0), (2000, 90.0), (4000, 95.0)]
        self.assertEqual(bdrate.rate_at_quality(pts, 97)[1], "above the curve")
        self.assertEqual(bdrate.rate_at_quality(pts, 70)[1], "below the curve")
        self.assertAlmostEqual(bdrate.rate_at_quality(pts, 90.0)[0], 2000.0)
        self.assertTrue(math.isclose(bdrate.rate_at_quality(pts, 80.0)[0], 1000.0))


if __name__ == "__main__":
    unittest.main()
