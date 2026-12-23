"""Fail when engine_ffmpeg.py no longer matches crates/iptv/src/remux.rs."""

import os
import re
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import engine_ffmpeg as ef  # noqa: E402

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
REMUX = os.path.join(REPO, "crates", "iptv", "src", "remux.rs")


def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


@unittest.skipUnless(os.path.exists(REMUX), "engine source not present")
class Drift(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.src = read(REMUX)
        start = cls.src.index("fn args(&self, p: &Plan, resume: bool)")
        cls.body = cls.src[start:cls.src.index("\n    fn spawn(", start)]
        cls.literals = set(re.findall(r'"((?:[^"\\]|\\.)*)"', cls.body))

    def tokens(self):
        out = []
        for kw in ({}, {"patient": True}, {"resume": True}, {"reencode": True}, {"reencode": True, "film": True}):
            out += ef.engine_args("URL", **kw)
        return out

    def test_every_flag_we_pass_is_in_the_engine(self):
        ours = set(self.tokens())
        computed = {"URL", "index.m3u8", ef.PROTOCOLS, ef.USER_AGENT, ef.video_clock_filter(), ef.PROBE_FAST,
                    "veryfast", "2", "scale=-2:min(720\\,ih)", "decimate=cycle=5,scale=-2:min(720\\,ih)"}
        missing = sorted(t for t in ours - computed if t not in self.literals)
        self.assertEqual(missing, [])

    def test_every_engine_flag_is_passed(self):
        ours = set(self.tokens())
        formats = {lit for lit in self.literals if "{" in lit}
        missing = sorted(lit for lit in self.literals - formats if lit not in ours)
        self.assertEqual(missing, [])

    def test_copy_arguments_keep_the_engine_order(self):
        ours = [t for t in ef.engine_args("URL") if t in self.literals]
        theirs = [m for m in re.findall(r'"((?:[^"\\]|\\.)*)"', self.body) if m in set(ours)]
        # The engine lists both -hls_flags values and the re-encode branch; keep the first sighting.
        seen, order = set(), []
        for t in theirs:
            if t not in seen:
                seen.add(t)
                order.append(t)
        mine, seen = [], set()
        for t in ours:
            if t not in seen:
                seen.add(t)
                mine.append(t)
        self.assertEqual(mine, order)

    def test_clock_filter_matches(self):
        for piece in ("if(lte(DTS,PREV_OUTDTS),PREV_OUTDTS+max(DURATION,1),DTS)",
                      "if(between((STARTPTS-STARTDTS)*TB,0,1),STARTPTS-STARTDTS,0)",
                      "if(between((PTS-DTS)*TB,0,1),PTS-DTS,{initial})",
                      "setts=dts='if(eq(DTS,NOPTS),DTS,{decode})':pts='if(eq(DTS,NOPTS),PTS,{decode}+{delay})'"):
            self.assertIn(piece, self.src)
        self.assertEqual(
            ef.video_clock_filter(),
            "setts=dts='if(eq(DTS,NOPTS),DTS,if(lte(DTS,PREV_OUTDTS),PREV_OUTDTS+max(DURATION,1),DTS))'"
            ":pts='if(eq(DTS,NOPTS),PTS,if(lte(DTS,PREV_OUTDTS),PREV_OUTDTS+max(DURATION,1),DTS)"
            "+if(between((PTS-DTS)*TB,0,1),PTS-DTS,if(between((STARTPTS-STARTDTS)*TB,0,1),STARTPTS-STARTDTS,0)))'")

    def test_stderr_patterns_match(self):
        for rx in (ef.VIDEO_RE, ef.SEG_OPEN_RE, ef.JUMP_RE, ef.HTTP_ERROR_RE, ef.MEDIA_COMPLAINT_RE):
            self.assertIn('r"%s"' % rx.pattern, self.src)

    def test_constants_match(self):
        s = self.src
        self.assertIn("FIRST_SEGMENT_LIMIT: Duration = Duration::from_secs(%d)" % ef.FIRST_SEGMENT_LIMIT_S, s)
        self.assertIn('PROBE_FAST: &str = "%s"' % ef.PROBE_FAST, s)
        self.assertIn('PROBE_PATIENT: &str = "%s"' % ef.PROBE_PATIENT, s)
        self.assertIn("TS_STORM_LINES: u32 = %d" % ef.TS_STORM_LINES, s)
        self.assertIn("TS_JUMP_RELAUNCH_US: f64 = 3_600_000_000.0", s)
        self.assertIn("stall: Duration::from_secs(%d)" % ef.STALL_S, s)
        self.assertIn("storm_window: Duration::from_secs(%d)" % ef.STORM_WINDOW_S, s)
        self.assertIn('pub const UPSTREAM_USER_AGENT: &str = "%s"' % ef.USER_AGENT,
                      read(os.path.join(os.path.dirname(REMUX), "streams.rs")))
        self.assertIn('FFMPEG_PROXIED_PROTOCOLS: &str = "%s"' % ef.PROTOCOLS[len("file,"):],
                      read(os.path.join(os.path.dirname(REMUX), "egress.rs")))


class ProbePort(unittest.TestCase):
    def test_hevc_input_asks_for_a_reencode(self):
        p = ef.Probe()
        self.assertEqual(p.line("Input #0, mpegts, from 'x':", 0), ("log", False))
        self.assertEqual(p.line("  Stream #0:0[0x100]: Video: hevc (Main) ([36][0][0][0] / 0x0024), yuv420p", 0),
                         ("reencode", "hevc"))
        self.assertEqual(p.provider_sent(), "video")

    def test_h264_input_and_output_dump_do_not(self):
        p = ef.Probe()
        self.assertEqual(p.line("  Stream #0:0[0x100]: Video: h264 (High)", 0), ("log", False))
        p2 = ef.Probe()
        p2.line("Output #0, hls, to 'index.m3u8':", 0)
        self.assertEqual(p2.line("  Stream #0:0: Video: hevc", 0), ("log", False))

    def test_segment_open_arms_the_stall_clock(self):
        p = ef.Probe()
        self.assertEqual(p.line("[hls @ 0x1] Opening 'seg_00003.ts' for writing", 0), ("log", True))
        self.assertEqual(p.line("[hls @ 0x1] Opening 'index.m3u8.tmp' for writing", 0), ("log", False))

    def test_hour_jump_and_storm(self):
        p = ef.Probe()
        kind, why = p.line("[vist#0:0/h264 @ 0x1] timestamp discontinuity (stream id=256): "
                           "-75906417689, new offset= 0", 0)
        self.assertEqual(kind, "watch_clock")
        self.assertIn("jumpHours=-21.09", why)
        p = ef.Probe()
        small = "[aist#0:1/aac @ 0x1] timestamp discontinuity (stream id=257): 5280000, new offset= -5280000"
        verdicts = [p.line(small, i * 0.1)[0] for i in range(30)]
        self.assertEqual(verdicts[:29], ["log"] * 29)
        self.assertEqual(verdicts[29], "watch_clock")
        p = ef.Probe()
        slow = [p.line(small, i * 11.0)[0] for i in range(40)]
        self.assertEqual(set(slow), {"log"}, "spread past the window, never a storm")

    def test_http_error_and_what_the_provider_sent(self):
        p = ef.Probe()
        p.line("[http @ 0x55] HTTP error 403 Forbidden", 0)
        self.assertEqual((p.http_status, p.provider_sent()), (403, "refused"))
        p = ef.Probe()
        self.assertEqual(p.provider_sent(), "nothing")
        p.line("[mpegts @ 0x1] Could not detect TS packet size, defaulting to non-FEC/DVHS", 0)
        self.assertEqual(p.provider_sent(), "unreadable")


if __name__ == "__main__":
    unittest.main()
