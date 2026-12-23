import os
import tempfile
import unittest

import numpy as np

import helpers  # noqa: F401  (sets sys.path)
import shots
import spans


def run(frames, fps=24):
    det = shots.ShotDetector(fps)
    for f in frames:
        det.push(f)
    return det.finish()


class ShotDetectorTest(unittest.TestCase):
    def test_hard_cuts_found_at_first_frame_of_new_shot(self):
        frames = np.concatenate([helpers.textured(48, 64, 36, s) for s in (1, 2, 3)])
        self.assertEqual(run(frames), [2000, 4000])

    def test_static_and_slow_fade_have_no_cuts(self):
        self.assertEqual(run(helpers.textured(72, 64, 36, 5)), [])
        fade = np.stack([np.full((36, 64, 3), int(v), np.uint8) for v in np.linspace(0, 255, 96)])
        self.assertEqual(run(fade), [])

    def test_single_frame_flash_is_not_a_cut(self):
        frames = helpers.textured(72, 64, 36, 7).copy()
        frames[36] = 255
        self.assertEqual(run(frames), [])

    def test_noise_and_gentle_motion_have_no_cuts(self):
        rng = np.random.default_rng(0)
        base = helpers.textured(1, 80, 36, 9)[0]
        frames = np.stack([
            np.clip(base[:, i // 6:i // 6 + 64].astype(int) + rng.integers(-6, 7, (36, 64, 3)), 0, 255)
            for i in range(96)]).astype(np.uint8)
        self.assertEqual(run(frames), [])

    def test_min_shot_length(self):
        parts = [helpers.textured(48, 64, 36, 1), helpers.textured(2, 64, 36, 2),
                 helpers.textured(48, 64, 36, 3)]
        cuts = run(np.concatenate(parts))
        self.assertLessEqual(len(cuts), 1)

    def test_grid_size(self):
        self.assertEqual(shots.grid_size(16 / 9), (64, 36))
        self.assertEqual(shots.grid_size(4 / 3), (64, 48))
        self.assertEqual(shots.grid_size(2.39), (64, 27))
        self.assertEqual(shots.grid_size(1.0), (48, 48))

    @unittest.skipUnless(helpers.HAVE_FFMPEG, "ffmpeg not installed")
    def test_end_to_end_on_encoded_clip(self):
        frames = np.concatenate([helpers.textured(36, 160, 90, s) for s in (11, 12, 13, 14)])
        with tempfile.TemporaryDirectory() as tmp:
            clip = helpers.encode(frames, 24, os.path.join(tmp, "cuts.mp4"))
            out = os.path.join(tmp, "shots.json")
            self.assertEqual(shots.main([clip, "-o", out]), 0)
            self.assertEqual(shots.load_shots(out), [1500, 3000, 4500])


class SnapTest(unittest.TestCase):
    def test_nearest_cut(self):
        cuts = [1000, 2000, 5000]
        self.assertEqual(spans.nearest_cut(1900, cuts, 500), 2000)
        self.assertEqual(spans.nearest_cut(1400, cuts, 500), 1000)
        self.assertIsNone(spans.nearest_cut(3000, cuts, 500))
        self.assertIsNone(spans.nearest_cut(2100, cuts, 2000, lo=2100))
        self.assertEqual(spans.nearest_cut(2100, cuts, 3000, lo=2100), 5000)
        self.assertEqual(spans.nearest_cut(2100, cuts, 3000, hi=2100), 2000)

    def test_snap_outward_only_never_shrinks(self):
        cuts = [1000, 2000, 5000, 9000]
        self.assertEqual(spans.snap_span(2300, 4600, cuts, 2000, True), (2000, 5000, True, True))
        # Start grows back to 1000; no boundary within 2 s after the end.
        self.assertEqual(spans.snap_span(1800, 5200, cuts, 2000, True), (1000, 5200, True, False))
        self.assertEqual(spans.snap_span(6000, 6500, cuts, 500, True), (6000, 6500, False, False))

    def test_snap_nearest_keeps_core(self):
        cuts = [1000, 1300]
        # 1300 is nearer to the padded start but would cut into the core at 1250.
        self.assertEqual(spans.snap_span(1100, 3000, cuts, 500, False, core=(1250, 2900))[0], 1000)


if __name__ == "__main__":
    unittest.main()
