#!/usr/bin/env python3
"""python3 scripts/antenna-bench/test_identify.py  (needs ffmpeg and numpy)

An interlaced pattern that nearly repeats itself every 2 s, except for a small
counter, shown the way a player shows it: deinterlaced, one field at a time.
The frame must be found by the counter, and an old picture must read as old."""
import os
import subprocess
import sys
import tempfile
import unittest

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import identify  # noqa: E402

PERIOD = 60  # frames


def counter(n):
    """An n-cell binary counter of frames, white blocks along the top."""
    return "".join(
        f",drawbox=x={16 + 32 * b}:y=16:w=28:h=28:color=white:t=fill:enable='mod(floor(n/2/{2 ** b}),2)'" for b in range(n))


class Identify(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.dir = tempfile.TemporaryDirectory()
        cls.path = os.path.join(cls.dir.name, "a.ts")
        other = os.path.join(cls.dir.name, "b.ts")
        # A bar crossing the picture once per PERIOD frames (two fields each).
        for path, extra in ((cls.path, ""), (other, ",negate")):
            graph = (f"color=gray:size=640x480:rate=60[a];color=black:size=60x300:rate=60[b];"
                     f"[a][b]overlay=y=100:x='mod(n,{2 * PERIOD})*5'{extra}{counter(9)},"
                     "tinterlace=mode=interleave_top,setfield=tff")
            subprocess.run(
                ["ffmpeg", "-v", "error", "-filter_complex", graph, "-frames:v", "300",
                 "-c:v", "mpeg2video", "-flags", "+ilme+ildct", "-b:v", "6M", "-g", "15", path], check=True)
        cls.indexes = {os.path.basename(p): identify.index(cls.dir.name, p) for p in (cls.path, other)}
        # What a viewer sees: fields made into pictures by another filter.
        cls.seen = identify.decode(cls.path, "yadif=mode=send_field,")

    @classmethod
    def tearDownClass(cls):
        cls.dir.cleanup()

    def test_the_pattern_really_repeats(self):
        woven = self.indexes["a.ts"][0][:300].astype(np.int16)
        self.assertLess(np.abs(woven[100] - woven[100 + PERIOD]).mean(), 3)
        self.assertGreater(np.abs(woven[100] - woven[100 + PERIOD // 2]).mean(), 6)

    def test_the_moment_is_found_among_near_repeats(self):
        for frame in range(20, 290, 17):
            v = identify.judge(self.seen[2 * frame], "a.ts", self.indexes)
            self.assertEqual(v["verdict"], "right", v)
            self.assertLessEqual(abs(v["frame"] - frame), 1, v)

    def test_another_stream_is_wrong(self):
        self.assertEqual(identify.judge(self.seen[200], "b.ts", self.indexes)["verdict"], "wrong")

    def test_a_moment_nothing_tells_apart_is_in_doubt(self):
        shot = self.seen[200].copy()
        shot[:20] = 180  # the counter is hidden: halfway between on and off
        self.assertLess(identify.judge(shot, "a.ts", self.indexes)["moment_margin"], identify.SURE_BY_MOMENT)


class Misread(unittest.TestCase):
    """A picture 2 s old was once read as 6 s old. make-broadcasts.sh's 480i
    pattern looks nearly the same 1798 frames apart, and a deinterlaced picture
    fitted the woven frame from the wrong end of the loop better than its own.
    Both ends, without the minute between them."""

    def test_the_two_ends_of_the_480i_loop(self):
        head, tail = 60, 1790
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "ends.ts")
            text = "drawtext=fontsize=22:fontcolor=white:box=1:boxcolor=black@0.85:boxborderw=8"
            graph = ("testsrc2=size=704x480:rate=60000/1001,scroll=horizontal=0.0114,"
                     f"{text}:x=40:y=62:text='field %{{eif\\:n\\:d\\:6}}',"
                     "tinterlace=mode=interleave_top,setfield=tff,"
                     f"{text}:x=40:y=40:text='MADE-UP TEST 9.2 480i MPEG-2  frame %{{eif\\:n\\:d\\:5}}',"
                     f"select='lt(n,{head})+gte(n,{tail})',setpts=N/(30000/1001)/TB")
            subprocess.run(
                ["ffmpeg", "-v", "error", "-filter_complex", graph, "-frames:v", str(head + 1920 - tail), "-pix_fmt", "yuv420p",
                 "-c:v", "mpeg2video", "-flags", "+ilme+ildct", "-g", "15", "-bf", "2", "-b:v", "3500k", "-aspect", "4:3", path], check=True)
            indexes = {"ends.ts": identify.index(d, path)}
            seen = identify.decode(path, "yadif=mode=send_field,")
            for frame in range(5, head - 2):
                for field in (0, 1):
                    v = identify.judge(seen[2 * frame + field], "ends.ts", indexes)
                    self.assertLessEqual(abs(v["frame"] - frame), 1, v)


if __name__ == "__main__":
    unittest.main()
