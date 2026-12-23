#!/usr/bin/env python3
"""python3 scripts/antenna-bench/test_judge.py  (needs ffmpeg and numpy)

Broadcasts a small made-up stream on paper (the packets a tuner would have sent
between two wall-clock times) and checks that the judge finds exactly the holes
that were cut into it."""
import os
import subprocess
import sys
import tempfile
import unittest

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import judge  # noqa: E402

LOOP_LAP = 1000


class Judge(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.dir = tempfile.TemporaryDirectory()
        cls.src = {}
        for codec, args in {"mpeg2": ["mpeg2video", "-b:v", "2M"], "h264": ["libx264", "-preset", "ultrafast", "-b:v", "2M"]}.items():
            path = os.path.join(cls.dir.name, f"{codec}.ts")
            subprocess.run(
                ["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=20", "-f", "lavfi",
                 "-i", "sine=duration=20", "-c:v", *args, "-g", "15", "-c:a", "ac3", "-muxrate", "4M", path], check=True)
            cls.src[codec] = path

    @classmethod
    def tearDownClass(cls):
        cls.dir.cleanup()

    def record(self, codec, spans, window, remux=False, uncarried=(), broken=0, tuned=None):
        """Score a recording holding the broadcast of each (from, to) in seconds."""
        s = judge.source(self.dir.name, self.src[codec])
        pk = judge.packets(self.src[codec])
        base = LOOP_LAP * s["loop"]
        out = []
        for a, b in spans:
            for t in np.arange(len(pk) * int(a // s["loop"]), len(pk) * (int(b // s["loop"]) + 1)):
                if a <= t / len(pk) * s["loop"] <= b:
                    out.append(pk[t % len(pk)])
        path = os.path.join(self.dir.name, "rec.ts")
        data = np.array(out)
        if broken:
            data = np.delete(data, np.arange(1000, 1000 + broken), axis=0)
        data.tofile(path)
        if remux:
            tidy = os.path.join(self.dir.name, "tidy.ts")
            subprocess.run(["ffmpeg", "-v", "quiet", "-y", "-i", path, "-c", "copy", tidy], check=True)
            path = tidy
        return judge.verdict({
            "cache": self.dir.name, "source": self.src[codec], "served": path, "on_disk": None,
            "start_unix_ms": (base + window[0]) * 1000, "stop_unix_ms": (base + window[1]) * 1000,
            "connections": [[(base + a) * 1000, (base + b) * 1000] for a, b in ([tuned] if tuned else spans)],
            "margin_s": 10, "uncarried": [[(base + a) * 1000, (base + b) * 1000] for a, b in uncarried],
        })

    def test_a_whole_recording_misses_nothing(self):
        for codec in self.src:
            v = self.record(codec, [(2, 18)], (4, 16))
            self.assertAlmostEqual(v["carried_s"], 12, delta=0.1, msg=codec)
            self.assertEqual(v["missing_s"], 0, codec)

    def test_a_stream_copy_is_recognised(self):
        for codec in self.src:
            v = self.record(codec, [(2, 18)], (4, 16), remux=True)
            self.assertEqual(v["missing_s"], 0, codec)

    def test_across_the_loop_and_longer_than_it(self):
        v = self.record("mpeg2", [(15, 45)], (16, 44))
        self.assertAlmostEqual(v["carried_s"], 28, delta=0.1)
        self.assertLess(v["missing_s"], 0.1)

    def test_a_hole_is_found_where_it_is(self):
        for codec in self.src:
            v = self.record(codec, [(2, 8), (11, 18)], (4, 16))
            self.assertAlmostEqual(v["missing_s"], 3, delta=0.15, msg=codec)
            a, b = v["gaps"][0][0], v["gaps"][-1][1]
            self.assertAlmostEqual(a, 4, delta=0.2, msg=codec)
            self.assertAlmostEqual(b, 7, delta=0.2, msg=codec)

    def test_late_start_and_the_right_lap(self):
        v = self.record("mpeg2", [(29, 34)], (6, 34))
        self.assertAlmostEqual(v["missing_s"], 23, delta=0.2)

    def test_a_channel_tuned_long_before_and_after(self):
        s = judge.source(self.dir.name, self.src["mpeg2"])
        v = self.record("mpeg2", [(24, 37)], (25, 36), tuned=(0, 5 * s["loop"]))
        self.assertLess(v["missing_s"], 0.1)

    def test_an_overlap_is_not_counted_twice(self):
        v = self.record("mpeg2", [(2, 10), (8, 18)], (4, 16))
        self.assertLess(v["missing_s"], 0.1)

    def test_what_was_never_sent_is_not_missing(self):
        v = self.record("mpeg2", [(2, 8), (11, 18)], (4, 16), uncarried=[(8, 11)])
        self.assertAlmostEqual(v["carried_s"], 9, delta=0.1)
        self.assertLess(v["missing_s"], 0.15)

    def test_damage_counts_as_missing(self):
        v = self.record("mpeg2", [(2, 18)], (2.1, 16), broken=30)
        self.assertGreater(v["missing_s"], 0)
        self.assertLess(v["missing_s"], 0.5)

    def test_an_unplayable_recording_misses_everything(self):
        s = self.record("mpeg2", [(2, 18)], (4, 16))
        self.assertEqual(s["missing_s"], 0)
        v = judge.verdict({
            "cache": self.dir.name, "source": self.src["mpeg2"], "served": None, "on_disk": None,
            "start_unix_ms": 1e12, "stop_unix_ms": 1e12 + 5000, "connections": [], "uncarried": []})
        self.assertAlmostEqual(v["missing_s"], v["carried_s"])


if __name__ == "__main__":
    unittest.main()
