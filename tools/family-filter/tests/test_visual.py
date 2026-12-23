import os
import unittest

import numpy as np

import helpers  # noqa: F401
import visual
from visual import Thresholds

TH = {"violence": Thresholds(), "sex": Thresholds()}


class HysteresisTest(unittest.TestCase):
    def test_enter_and_exit(self):
        x = [0.1, 0.35, 0.6, 0.4, 0.32, 0.2, 0.4, 0.4, 0.1, 0.9]
        self.assertEqual(visual.hysteresis(x, 0.5, 0.3), [(1, 4), (9, 9)])

    def test_never_entering_gives_nothing(self):
        self.assertEqual(visual.hysteresis([0.4] * 10, 0.5, 0.3), [])

    def test_smooth_removes_single_spike_and_dropout(self):
        self.assertEqual(list(visual.smooth([0, 0, 1, 0, 0])), [0, 0, 0, 0, 0])
        self.assertEqual(list(visual.smooth([1, 1, 0, 1, 1])), [1, 1, 1, 1, 1])


class ScoresToMarksTest(unittest.TestCase):
    def scores(self, n=120, **spans_):
        out = {"violence": np.zeros(n, np.float32), "sex": np.zeros(n, np.float32)}
        for key, items in spans_.items():
            for a, b, v in items:
                out.setdefault(key.replace("_strong", ".strong"), np.zeros(n, np.float32))[a:b] = v
        return out

    def test_span_times_levels_and_action(self):
        s = self.scores(violence=[(20, 30, 0.9)], sex=[(60, 70, 0.55)])
        s["violence.strong"] = s["violence"].copy()
        marks = visual.scores_to_marks(s, 2.0, [], 60000, TH, "x")
        self.assertEqual([(m["category"], m["level"], m["start_ms"], m["end_ms"], m["action"]) for m in marks],
                         [("violence", 3, 9750, 14750, "skip"), ("sex", 1, 29750, 34750, "skip")])
        self.assertEqual(marks[0]["detector"], "x")
        self.assertAlmostEqual(marks[0]["confidence"], 0.9, places=3)

    def test_level_two_without_strong_evidence(self):
        s = self.scores(violence=[(20, 30, 0.7)])
        s["violence.strong"] = np.zeros(120, np.float32)
        self.assertEqual(visual.scores_to_marks(s, 2.0, [], 60000, TH, "x")[0]["level"], 2)

    def test_single_sample_spike_is_ignored_and_short_gaps_merge(self):
        s = self.scores(violence=[(10, 11, 0.95), (40, 46, 0.8), (48, 54, 0.8)])
        marks = visual.scores_to_marks(s, 2.0, [], 60000, TH, "x")
        self.assertEqual([(m["start_ms"], m["end_ms"]) for m in marks], [(19750, 26750)])

    def test_edges_snap_outward_to_shot_boundaries_within_two_seconds(self):
        s = self.scores(violence=[(20, 30, 0.9)])            # 9750 .. 14750
        cuts = [5000, 8200, 10500, 14000, 16000, 20000]
        m = visual.scores_to_marks(s, 2.0, cuts, 60000, TH, "x")[0]
        self.assertEqual((m["start_ms"], m["end_ms"]), (8200, 16000))
        # No boundary within 2 s on a side: that edge stays put.
        m = visual.scores_to_marks(s, 2.0, [1000, 30000], 60000, TH, "x")[0]
        self.assertEqual((m["start_ms"], m["end_ms"]), (9750, 14750))

    def test_clamped_to_duration(self):
        s = self.scores(n=20, sex=[(14, 20, 0.9)])
        m = visual.scores_to_marks(s, 2.0, [], 9600, TH, "x")[0]
        self.assertEqual(m["end_ms"], 9600)

    def test_sample_filter(self):
        self.assertEqual(visual.sample_filter(224, 16 / 9)[0], "scale=299:224:flags=bicubic,crop=224:224")
        self.assertEqual(visual.sample_filter(224, 1.0)[0], "scale=224:224:flags=bicubic,crop=224:224")


@unittest.skipUnless(helpers.HAVE_FFMPEG, "ffmpeg not installed")
class DoubleScorerPipelineTest(unittest.TestCase):
    def test_film_to_marks_with_the_test_double(self):
        import tempfile
        fps = 12
        grey = helpers.textured(fps * 6, 96, 54, 3)
        red = helpers.solid(fps * 5, 96, 54, (230, 10, 10))
        frames = np.concatenate([grey, red, helpers.textured(fps * 6, 96, 54, 8)])
        with tempfile.TemporaryDirectory() as tmp:
            clip = helpers.encode(frames, fps, os.path.join(tmp, "v.mp4"))
            marks = visual.detect_visual(clip, visual.DoubleScorer(), [6000, 11000], 17000)
        self.assertEqual([(m["category"], m["level"], m["start_ms"], m["end_ms"], m["detector"]) for m in marks],
                         [("violence", 3, 6000, 11000, "test-double")])


def _clip_ready():
    try:
        import clip_zs
        return clip_zs.model_present()
    except Exception:
        return False


@unittest.skipUnless(_clip_ready(), "CLIP model files or onnxruntime not present "
                                    "(python3 clip_zs.py --download)")
class ClipZeroShotTest(unittest.TestCase):
    """Runs only where the model has been downloaded. Checks plumbing, not accuracy."""

    @classmethod
    def setUpClass(cls):
        import clip_zs
        cls.clip_zs = clip_zs
        cls.scorer = clip_zs.ClipZeroShot()

    def test_tokenizer_matches_reference_ids(self):
        d = self.clip_zs.default_model_dir()
        tok = self.clip_zs.Tokenizer(os.path.join(d, "vocab.json"), os.path.join(d, "merges.txt"))
        self.assertEqual(tok.encode("a photo of a cat"), [49406, 320, 1125, 539, 320, 2368, 49407])

    def test_text_embeddings_group_sensibly(self):
        names = [p for g in self.clip_zs.PROMPTS.values() for p in g]
        t = self.scorer._text
        sims = t @ t[names.index("a nude woman")]
        self.assertGreater(sims[names.index("a movie scene of a naked person")], sims[names.index("a landscape")])

    def test_scores_are_probabilities_and_blank_frames_stay_under_threshold(self):
        frames = np.zeros((3, 224, 224, 3), np.uint8)
        frames[1] = 255
        frames[2] = helpers.textured(1, 224, 224, 4)[0]
        s = self.scorer.score(frames)
        for key in ("violence", "sex", "violence.strong", "sex.strong"):
            self.assertEqual(s[key].shape, (3,))
            self.assertTrue(((s[key] >= 0) & (s[key] <= 1)).all())
        self.assertTrue((s["violence"] < self.scorer.thresholds["violence"].enter).all())
        self.assertTrue((s["sex"] < self.scorer.thresholds["sex"].enter).all())


if __name__ == "__main__":
    unittest.main()
