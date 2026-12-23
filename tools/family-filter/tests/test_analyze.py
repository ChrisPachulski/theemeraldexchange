import contextlib
import hashlib
import io
import json
import os
import subprocess
import tempfile
import unittest

import numpy as np

import helpers
import analyze
import spans

SRT = """1
00:00:01,000 --> 00:00:03,000
Hello there.

2
00:00:05,000 --> 00:00:07,000
What the fuck is that?
"""


def sha(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


@unittest.skipUnless(helpers.HAVE_FFMPEG, "ffmpeg not installed")
class AnalyzeCliTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        d = cls.tmp.name
        fps = 30
        frames = np.concatenate([
            helpers.textured(fps * 4, 160, 90, 1),
            helpers.alternate(3, fps, 10, (0, 0, 0), (255, 255, 255), w=160, h=90),
            helpers.textured(fps * 3, 160, 90, 2),
            helpers.solid(fps * 4, 160, 90, (230, 10, 10)),
            helpers.textured(fps * 4, 160, 90, 3),
        ])
        cls.duration = len(frames) * 1000 // fps
        cls.subs = os.path.join(d, "film.srt")
        with open(cls.subs, "w", encoding="utf-8") as f:
            f.write(SRT)
        cls.film = helpers.encode(frames, fps, os.path.join(d, "film.mp4"))
        cls.film_subs = helpers.encode(frames[:fps * 8], fps, os.path.join(d, "withsubs.mkv"), subs=cls.subs)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def run_cli(self, *args):
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rc = analyze.main(["--analyzer", "v1", *args])
        return rc, err.getvalue()

    def test_full_run_writes_contract_document_and_leaves_film_untouched(self):
        out = os.path.join(self.tmp.name, "marks.json")
        shots_out = os.path.join(self.tmp.name, "shots.json")
        before = sha(self.film), os.path.getmtime(self.film)
        rc, _ = self.run_cli(self.film, "--subs", self.subs, "--media-kind", "movie", "--media-id", "12",
                             "-o", out, "--detectors", "flashing,language,visual",
                             "--visual-detector", "test-double", "--shots-out", shots_out, "-q")
        self.assertEqual(rc, 0)
        self.assertEqual((sha(self.film), os.path.getmtime(self.film)), before)
        with open(out, encoding="utf-8") as f:
            doc = json.load(f)
        self.assertEqual(list(doc), ["media_kind", "media_id", "analyzer_version", "duration_ms",
                                     "analysis_secs", "checked", "marks"])
        self.assertEqual(doc["checked"], ["flashing", "language", "sex", "violence"])
        self.assertEqual((doc["media_kind"], doc["media_id"], doc["analyzer_version"]), ("movie", 12, "0.1.0"))
        self.assertAlmostEqual(doc["duration_ms"], self.duration, delta=100)
        self.assertIsInstance(doc["analysis_secs"], float)
        self.assertGreater(doc["analysis_secs"], 0)
        self.assertEqual(spans.validate_document(doc), [])
        allowed = {"category", "level", "start_ms", "end_ms", "action", "confidence", "detector", "note"}
        for m in doc["marks"]:
            self.assertLessEqual(set(m), allowed)
        by = {m["category"]: m for m in doc["marks"]}
        self.assertEqual(set(by), {"flashing", "language", "violence"})
        self.assertEqual((by["flashing"]["level"], by["flashing"]["action"]), (3, "skip"))
        self.assertLessEqual(by["flashing"]["start_ms"], 4000)
        self.assertGreaterEqual(by["flashing"]["end_ms"], 7000)
        self.assertEqual((by["language"]["start_ms"], by["language"]["end_ms"], by["language"]["action"]),
                         (5000, 7000, "mute"))
        # The test double's span snaps onto the real cuts around the red shot.
        self.assertEqual((by["violence"]["start_ms"], by["violence"]["end_ms"]), (10000, 14000))
        with open(shots_out, encoding="utf-8") as f:
            cuts = json.load(f)
        for want in (7000, 10000, 14000):
            self.assertIn(want, cuts)
        self.assertEqual(cuts, sorted(cuts))

    def test_embedded_subtitles_are_used_when_no_subs_given(self):
        out = os.path.join(self.tmp.name, "m2.json")
        rc, err = self.run_cli(self.film_subs, "--media-kind", "movie", "--media-id", "3", "-o", out,
                               "--detectors", "language", "--word-timing", "estimate", "-q")
        self.assertEqual(rc, 0)
        self.assertIn("embedded subtitle track", err)
        with open(out, encoding="utf-8") as f:
            marks = json.load(f)["marks"]
        self.assertEqual(len(marks), 1)
        self.assertEqual(marks[0]["level"], 3)
        self.assertGreaterEqual(marks[0]["start_ms"], 5000)
        self.assertLessEqual(marks[0]["end_ms"], 7000)
        self.assertLess(marks[0]["end_ms"] - marks[0]["start_ms"], 1000)

    def test_no_subtitles_is_reported_not_silently_clean(self):
        out = os.path.join(self.tmp.name, "m3.json")
        rc, err = self.run_cli(self.film, "--media-kind", "movie", "--media-id", "3", "-o", out,
                               "--detectors", "language", "-q")
        self.assertEqual(rc, 0)
        self.assertIn("NOT CHECKED", err)
        with open(out, encoding="utf-8") as f:
            self.assertEqual(json.load(f)["checked"], [])

    def test_a_forced_or_foreign_track_does_not_count_as_checked(self):
        out = os.path.join(self.tmp.name, "m5.json")
        for i, args in enumerate((["-metadata:s:s:0", "language=fre"], ["-disposition:s:0", "forced"])):
            film = os.path.join(self.tmp.name, f"track{i}.mkv")
            subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", self.film_subs, "-map", "0", "-c", "copy",
                            *args, film], check=True, stdin=subprocess.DEVNULL)
            rc, err = self.run_cli(film, "--media-kind", "movie", "--media-id", "3", "-o", out,
                                   "--detectors", "language", "-q")
            self.assertEqual(rc, 0)
            self.assertIn("NOT CHECKED", err)
            with open(out, encoding="utf-8") as f:
                doc = json.load(f)
            self.assertEqual((doc["checked"], doc["marks"]), ([], []))

    def test_refuses_to_write_over_the_film_and_unknown_detectors(self):
        for args in ([self.film, "--media-kind", "movie", "--media-id", "1", "-o", self.film],
                     [self.film, "--media-kind", "movie", "--media-id", "1", "-o", "x.json",
                      "--detectors", "magic"]):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                analyze.main(args)

    def test_missing_model_is_an_error_not_an_empty_result(self):
        out = os.path.join(self.tmp.name, "m4.json")
        empty = os.path.join(self.tmp.name, "nomodel")
        os.makedirs(empty, exist_ok=True)
        rc, err = self.run_cli(self.film, "--media-kind", "movie", "--media-id", "1", "-o", out,
                               "--detectors", "visual", "--model-dir", empty, "-q")
        self.assertEqual(rc, 2)
        self.assertFalse(os.path.exists(out))


if __name__ == "__main__":
    unittest.main()
