import os
import tempfile
import unittest

import numpy as np

import helpers
import flashing

BLACK, WHITE, RED, GREY = (0, 0, 0), (255, 255, 255), (255, 0, 0), (128, 128, 128)
FPS = 30


def run(frames, fps=FPS):
    det = flashing.FlashDetector(fps)
    for f in frames:
        det.push(f)
    return det.finish()


def worst(frames, fps=FPS):
    return max((e.level for e in run(frames, fps)), default=0)


class RelativeLuminanceTest(unittest.TestCase):
    def test_reference_values(self):
        px = np.array([[0, 0, 0], [255, 255, 255], [255, 0, 0], [0, 255, 0], [0, 0, 255], [128, 128, 128]],
                      dtype=np.uint8)
        got = flashing.relative_luminance(px)
        for g, want in zip(got, [0.0, 1.0, 0.2126, 0.7152, 0.0722, 0.2158]):
            self.assertAlmostEqual(float(g), want, places=3)


class GeneralFlashTest(unittest.TestCase):
    def test_full_frame_10hz_fails(self):
        ev = run(helpers.alternate(4, FPS, 10, BLACK, WHITE))
        self.assertEqual([e.level for e in ev], [3])
        self.assertTrue(ev[0].general)
        self.assertLessEqual(ev[0].start_ms, 500)
        self.assertGreaterEqual(ev[0].end_ms, 3900)

    def test_full_frame_2hz_passes(self):
        self.assertEqual(run(helpers.alternate(6, FPS, 2, BLACK, WHITE)), [])

    def test_exactly_three_per_second_is_near_not_fail(self):
        self.assertEqual(worst(helpers.alternate(6, FPS, 3, BLACK, WHITE)), 2)

    def test_four_per_second_fails(self):
        self.assertEqual(worst(helpers.alternate(6, 24, 4, BLACK, WHITE), fps=24), 3)

    def test_small_region_10hz_passes(self):
        # 1 % of the frame (10 % of each side): 6x4 = 24 cells, under 25 % of a
        # 341x256 block (85 cells).
        self.assertEqual(run(helpers.alternate(4, FPS, 10, BLACK, WHITE, region=(10, 10, 16, 14),
                                               base=GREY)), [])

    def test_ten_percent_of_frame_10hz_fails(self):
        # 10 % of a 16:9 frame is ~230 cells: well over a quarter of the 10-degree block.
        self.assertEqual(worst(helpers.alternate(4, FPS, 10, BLACK, WHITE, region=(20, 12, 40, 24),
                                                 base=GREY)), 3)

    def test_area_between_half_and_full_limit_is_near(self):
        # 8x7 = 56 cells: over half of 85, under 85.
        self.assertEqual(worst(helpers.alternate(4, FPS, 10, BLACK, WHITE, region=(4, 4, 12, 11),
                                                 base=GREY)), 2)

    def test_scattered_small_regions_do_not_combine_across_the_screen(self):
        frames = helpers.alternate(4, FPS, 10, BLACK, WHITE, region=(0, 0, 6, 5), base=GREY)
        other = helpers.alternate(4, FPS, 10, BLACK, WHITE, region=(58, 31, 64, 36), base=GREY)
        frames[:, 31:36, 58:64] = other[:, 31:36, 58:64]
        self.assertEqual(run(frames), [])

    def test_small_luminance_step_passes(self):
        # 8-bit 100 <-> 118 is a relative luminance step of about 0.05.
        self.assertEqual(run(helpers.alternate(4, FPS, 10, (100,) * 3, (118,) * 3)), [])

    def test_bright_pair_passes_when_darker_state_is_at_least_0_8(self):
        # sRGB 232 has relative luminance ~0.81; white is 1.0.
        self.assertEqual(run(helpers.alternate(4, FPS, 10, (232,) * 3, WHITE)), [])

    def test_slow_fades_pass(self):
        ramp = np.concatenate([np.linspace(0, 255, 45), np.linspace(255, 0, 45)] * 3)
        frames = np.stack([np.full((36, 64, 3), int(v), np.uint8) for v in ramp])
        self.assertEqual(run(frames), [])

    def test_fine_checkerboard_averages_out_when_scaled(self):
        # At the analysis grid a sub-cell checkerboard inversion is steady grey.
        self.assertEqual(run(helpers.solid(120, 64, 36, GREY)), [])

    def test_two_bursts_far_apart_are_two_events(self):
        frames = np.concatenate([helpers.alternate(2, FPS, 10, BLACK, WHITE),
                                 helpers.solid(FPS * 5, 64, 36, GREY),
                                 helpers.alternate(2, FPS, 10, BLACK, WHITE)])
        self.assertEqual(len(run(frames)), 2)


class RedFlashTest(unittest.TestCase):
    def test_saturated_red_black_5hz_fails_as_red(self):
        ev = run(helpers.alternate(4, FPS, 5, RED, BLACK))
        self.assertEqual([e.level for e in ev], [3])
        self.assertTrue(ev[0].red)

    def test_dark_red_against_black_fails_on_red_alone(self):
        # Luminance step is only ~0.04, so the general test cannot see it.
        ev = run(helpers.alternate(4, FPS, 5, (120, 0, 0), BLACK))
        self.assertEqual([(e.level, e.general, e.red) for e in ev], [(3, False, True)])

    def test_red_2hz_passes(self):
        self.assertEqual(run(helpers.alternate(6, FPS, 2, RED, BLACK)), [])

    def test_red_to_near_red_is_not_a_red_transition(self):
        # Same hue family: chromaticity distance under 0.2 and tiny luminance step.
        self.assertEqual(run(helpers.alternate(4, FPS, 5, (255, 0, 0), (255, 40, 30))), [])

    def test_unsaturated_pink_flash_is_not_red(self):
        ev = run(helpers.alternate(4, FPS, 5, (255, 150, 150), (120, 60, 60)))
        self.assertTrue(all(not e.red for e in ev))


def run_tight(frames, fps):
    """The detector as v2 uses it."""
    det = flashing.FlashDetector(fps, tight=True, together=True)
    for f in frames:
        det.push(f)
    return det.finish()


class TightBoundsTest(unittest.TestCase):
    """v2: an episode runs from its first to its last flash transition."""

    def strobe(self, fps, hz, start, end, total, moving=False):
        frames = helpers.solid(int(total * fps), 64, 36, GREY)
        if moving:                      # a bright bar sweeping over the picture all the time
            for i in range(len(frames)):
                frames[i, :, (i * 2) % 60:(i * 2) % 60 + 4] = WHITE
        a, b = int(start * fps), int(end * fps)
        frames[a:b] = helpers.alternate(end - start, fps, hz, BLACK, WHITE)[:b - a]
        return frames

    def test_mark_covers_the_strobe_and_overshoots_by_padding_at_most(self):
        for fps, hz, moving in ((24, 5, False), (24, 5, True), (30, 10, False), (25, 4, True), (60, 7, False)):
            with self.subTest(fps=fps, hz=hz, moving=moving):
                ev = run_tight(self.strobe(fps, hz, 3, 5, 10, moving), fps)
                self.assertEqual([e.level for e in ev], [3])
                m = flashing.events_to_marks(ev, [], 10000, pad_ms=250)[0]
                frame = 1000 / fps
                self.assertLessEqual(m["start_ms"], 3000)
                self.assertGreaterEqual(m["start_ms"], 3000 - 250 - frame)
                self.assertGreaterEqual(m["end_ms"], 5000)
                self.assertLessEqual(m["end_ms"], 5000 + 250 + frame)

    def test_with_shot_cuts_the_overshoot_stays_within_the_snap_distance(self):
        ev = run_tight(self.strobe(24, 5, 3, 5, 10), 24)
        m = flashing.events_to_marks(ev, [3000, 5042], 10000)[0]
        self.assertEqual((m["start_ms"], m["end_ms"]), (3000, 5042))
        m = flashing.events_to_marks(ev, [2400, 5700], 10000)[0]
        self.assertGreaterEqual(m["start_ms"], 3000 - 250 - 500)
        self.assertLessEqual(m["end_ms"], 5042 + 250 + 500)

    def test_a_smaller_flash_after_a_big_one_stays_covered(self):
        frames = self.strobe(30, 5, 2, 4, 12)
        small = helpers.alternate(4, 30, 5, BLACK, WHITE, region=(20, 10, 34, 24), base=GREY)
        frames[120:240] = small                         # 4.0 .. 8.0 s, about 8 % of the picture
        ev = run_tight(frames, 30)
        self.assertLessEqual(ev[0].start_ms, 2100)
        self.assertGreaterEqual(ev[-1].end_ms, 7850)
        self.assertLessEqual(ev[-1].end_ms, 8100)

    def test_same_levels_as_v1_and_never_wider(self):
        for hz in (2, 3, 4, 10):
            frames = self.strobe(30, hz, 3, 5, 10)
            v1, v2 = run(frames), run_tight(frames, 30)
            self.assertEqual([e.level for e in v1], [e.level for e in v2])
            for a, b in zip(v1, v2):
                self.assertGreaterEqual(b.start_ms, a.start_ms)
                self.assertLessEqual(b.end_ms, a.end_ms)


class TogetherTest(unittest.TestCase):
    """v2: cells must flash in step. Moving texture is not a flash, however busy."""

    @staticmethod
    def texture(seconds, fps, seed=0):
        """High-contrast blobs drifting quickly, like smoke or a marching crowd."""
        rng = np.random.default_rng(seed)
        big = rng.random((40, 200))
        for _ in range(2):
            big = (big + np.roll(big, 1, 0) + np.roll(big, 1, 1) + np.roll(big, -1, 1)) / 4
        big = np.clip((big - 0.5) * 6 + 0.5, 0, 1)
        n = int(seconds * fps)
        out = np.empty((n, 36, 64, 3), np.uint8)
        for i in range(n):
            out[i] = (np.roll(big, -i, axis=1)[2:38, :64, None] * 200 + 20).astype(np.uint8)
        return out

    def test_moving_texture_fools_v1_but_not_v2(self):
        frames = self.texture(5, 24)
        self.assertEqual(worst(frames, 24), 3)
        self.assertEqual([e for e in run_tight(frames, 24) if e.level == 3], [])

    def test_a_real_flash_over_moving_texture_is_still_found(self):
        for hz, region in ((5, None), (8, None), (6, (20, 10, 34, 22))):
            frames = self.texture(6, 24)
            on = np.array([int((i - 48) * 2 * hz / 24) % 2 == 1 for i in range(48, 96)])
            part = (slice(None), slice(None)) if region is None else (slice(region[1], region[3]),
                                                                      slice(region[0], region[2]))
            for i, lit in zip(range(48, 96), on):
                dim = frames[i][part] // 2
                frames[i][part] = dim + (110 if lit else 0)
            ev = [e for e in run_tight(frames, 24) if e.level == 3]
            self.assertEqual(len(ev), 1, (hz, region))
            self.assertLessEqual(ev[0].start_ms, 2300)
            self.assertGreaterEqual(ev[0].end_ms, 3700)

    def test_a_reversing_checkerboard_is_still_found(self):
        yy, xx = np.mgrid[0:36, 0:64]
        a = np.repeat((((yy // 4 + xx // 4) % 2) * 200 + 20).astype(np.uint8)[..., None], 3, axis=2)
        frames = np.stack([a if (i // 3) % 2 == 0 else 240 - a for i in range(90)])
        self.assertEqual(max(e.level for e in run_tight(frames, 30)), 3)

    def test_same_verdicts_as_v1_on_plain_flashes(self):
        for a, b in ((BLACK, WHITE), (RED, BLACK)):
            for hz in (2, 3, 5):
                for region in (None, (10, 6, 34, 30), (30, 15, 35, 19)):
                    frames = helpers.alternate(3, FPS, hz, a, b, region=region, base=GREY)
                    self.assertEqual(worst(frames), max((e.level for e in run_tight(frames, FPS)), default=0),
                                     (hz, region, a))


class MarksTest(unittest.TestCase):
    def test_padding_and_snapping(self):
        ev = [flashing.FlashEvent(10000, 12000, 3, True, False, 4.0, 10.0)]
        m = flashing.events_to_marks(ev, [9600, 12900], 60000)
        self.assertEqual((m[0]["start_ms"], m[0]["end_ms"]), (9600, 12250))
        self.assertEqual((m[0]["category"], m[0]["level"], m[0]["action"]), ("flashing", 3, "skip"))
        # A boundary inside the unpadded episode is never used.
        m = flashing.events_to_marks(ev, [10100, 11900], 60000)
        self.assertEqual((m[0]["start_ms"], m[0]["end_ms"]), (9750, 12250))

    def test_clamped_to_film(self):
        ev = [flashing.FlashEvent(0, 900, 2, True, False, 1.2, 3.0)]
        m = flashing.events_to_marks(ev, [], 1000)
        self.assertEqual((m[0]["start_ms"], m[0]["end_ms"], m[0]["level"]), (0, 1000, 2))


@unittest.skipUnless(helpers.HAVE_FFMPEG, "ffmpeg not installed")
class EncodedClipTest(unittest.TestCase):
    """Through a real encode/decode: YUV 4:2:0, limited range, scaling."""

    def check(self, frames, want_level, fps=FPS):
        with tempfile.TemporaryDirectory() as tmp:
            clip = helpers.encode(frames, fps, os.path.join(tmp, "c.mp4"))
            marks = flashing.detect_flashing(clip)
        self.assertEqual(max((m["level"] for m in marks), default=0), want_level, marks)
        return marks

    def test_10hz_black_white_fails(self):
        marks = self.check(helpers.alternate(4, FPS, 10, BLACK, WHITE, w=320, h=180), 3)
        self.assertEqual(marks[0]["detector"], "wcag-flash")

    def test_2hz_passes(self):
        self.check(helpers.alternate(4, FPS, 2, BLACK, WHITE, w=320, h=180), 0)

    def test_red_5hz_fails(self):
        self.check(helpers.alternate(4, FPS, 5, RED, BLACK, w=320, h=180), 3)

    def test_small_area_passes(self):
        self.check(helpers.alternate(4, FPS, 10, BLACK, WHITE, w=320, h=180,
                                     region=(144, 81, 176, 99), base=GREY), 0)

    def test_fine_checkerboard_inversion_passes(self):
        yy, xx = np.mgrid[0:180, 0:320]
        a = np.repeat((((xx + yy) % 2) * 255).astype(np.uint8)[..., None], 3, axis=2)
        frames = np.stack([a if (i // 2) % 2 == 0 else 255 - a for i in range(90)])
        self.check(frames, 0)


if __name__ == "__main__":
    unittest.main()
