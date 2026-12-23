import os
import sys
import tempfile
import threading
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import score  # noqa: E402

PLAYLIST = """#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-DISCONTINUITY
#EXTINF:2.000000,
seg_00007.ts
#EXTINF:1.500000,
seg_00008.ts
#EXT-X-DISCONTINUITY
#EXTINF:2.000000,
seg_00009.ts
"""


def seg(first, end, key=True, mono=True, audio=True, video=True):
    f = {"video": None, "audio": None}
    if video:
        f["video"] = {"packets": 50, "first_pts": first, "end_pts": end, "dts_monotonic": mono,
                      "starts_on_keyframe": key}
    if audio:
        f["audio"] = {"packets": 90, "first_pts": first + 0.02, "end_pts": end + 0.02,
                      "dts_monotonic": True, "starts_on_keyframe": True}
    return f


def rec(name, probe, disc=False, skipped=False):
    return {"uri": name, "probe": probe, "discontinuity": disc, "skipped_before": skipped}


class Playlist(unittest.TestCase):
    def test_parse(self):
        seq, target, segs, ended = score.parse_playlist(PLAYLIST)
        self.assertEqual((seq, target, ended), (7, 2.0, False))
        self.assertEqual(segs, [(2.0, "seg_00007.ts", True), (1.5, "seg_00008.ts", False),
                                (2.0, "seg_00009.ts", True)])
        self.assertTrue(score.parse_playlist(PLAYLIST + "#EXT-X-ENDLIST\n")[3])


class PlayerModel(unittest.TestCase):
    def test_starts_on_the_rule_and_plays_in_real_time(self):
        p = score.Player(start_segments=3)
        p.add_segment(2.0, 1.0)
        p.add_segment(2.0, 1.5)
        self.assertIsNone(p.started_at)
        p.add_segment(2.0, 4.0)
        self.assertEqual(p.started_at, 4.0)
        p.advance(7.0)
        self.assertAlmostEqual(p.playhead, 3.0)
        self.assertEqual(p.stalls, [])

    def test_start_buffer_rule(self):
        p = score.Player(start_buffer=3.0)
        p.add_segment(2.0, 1.0)
        self.assertIsNone(p.started_at)
        p.add_segment(2.0, 2.0)
        self.assertEqual(p.started_at, 2.0)

    def test_running_dry_is_a_stall_until_the_next_segment(self):
        p = score.Player(start_segments=1)
        p.add_segment(2.0, 0.0)
        p.advance(1.0)
        p.advance(5.0)          # ran dry at t=2
        self.assertAlmostEqual(p.playhead, 2.0)
        self.assertAlmostEqual(p.stall_since, 2.0)
        p.add_segment(2.0, 6.5)  # stall ends
        self.assertEqual(len(p.stalls), 1)
        self.assertAlmostEqual(p.stalls[0]["at_s"], 2.0)
        self.assertAlmostEqual(p.stalls[0]["seconds"], 4.5)
        p.advance(7.5)
        self.assertAlmostEqual(p.playhead, 3.0)

    def test_resume_buffer_keeps_the_stall_open(self):
        p = score.Player(start_segments=1, resume_buffer=3.0)
        p.add_segment(2.0, 0.0)
        p.advance(3.0)
        p.add_segment(2.0, 4.0)
        self.assertEqual(p.stalls, [])
        p.add_segment(2.0, 5.0)
        self.assertAlmostEqual(p.stalls[0]["seconds"], 3.0)

    def test_open_stall_is_counted_at_the_end(self):
        p = score.Player(start_segments=1)
        p.add_segment(2.0, 0.0)
        p.finish(10.0)
        self.assertEqual(len(p.stalls), 1)
        self.assertAlmostEqual(p.stalls[0]["seconds"], 8.0)
        self.assertTrue(p.stalls[0]["open"])

    def test_playlist_end_is_not_a_stall(self):
        p = score.Player(start_segments=1)
        p.add_segment(2.0, 0.0)
        p.finish(10.0, ended=True)
        self.assertEqual(p.stalls, [])

    def test_never_started_has_no_stalls(self):
        p = score.Player(start_segments=3)
        p.add_segment(2.0, 0.0)
        p.finish(30.0)
        self.assertIsNone(p.started_at)
        self.assertEqual(p.stalls, [])


class Judge(unittest.TestCase):
    def test_continuous_segments_pass(self):
        res = score.judge([rec("a", seg(10, 12)), rec("b", seg(12, 14)), rec("c", seg(14, 16))])
        self.assertTrue(res["ok"])
        self.assertEqual(res["timeline_breaks"], [])
        self.assertEqual(res["av_offset_max_s"], 0.02)

    def test_undeclared_jump_fails(self):
        res = score.judge([rec("a", seg(10, 12)), rec("b", seg(40, 42))])
        self.assertFalse(res["ok"])
        self.assertEqual(res["undeclared_breaks"], 2)  # video and audio
        self.assertEqual(res["timeline_breaks"][0]["step_s"], 28.0)

    def test_backward_step_fails(self):
        res = score.judge([rec("a", seg(10, 12)), rec("b", seg(11, 13))])
        self.assertFalse(res["ok"])

    def test_declared_discontinuity_is_allowed(self):
        res = score.judge([rec("a", seg(10, 12)), rec("b", seg(0, 2), disc=True)])
        self.assertTrue(res["ok"])
        self.assertTrue(all(b["declared"] for b in res["timeline_breaks"]))

    def test_window_skip_is_not_a_break(self):
        res = score.judge([rec("a", seg(10, 12)), rec("b", seg(30, 32), skipped=True)])
        self.assertTrue(res["ok"])

    def test_missing_tracks_fail(self):
        res = score.judge([rec("a", seg(10, 12, audio=False)), rec("b", seg(12, 14, video=False))])
        self.assertFalse(res["ok"])
        self.assertEqual((res["audio_missing"], res["video_missing"]), (["a"], ["b"]))

    def test_keyframe_and_dts_are_reported(self):
        res = score.judge([rec("a", seg(10, 12, key=False, mono=False))])
        self.assertEqual(res["not_keyframe_start"], ["a"])
        self.assertEqual(res["dts_not_monotonic"], ["a:video"])
        self.assertFalse(res["ok"])

    def test_nothing_probed_is_not_ok(self):
        self.assertFalse(score.judge([])["ok"])


class Watch(unittest.TestCase):
    def test_watches_a_directory_being_written(self):
        with tempfile.TemporaryDirectory() as d:
            playlist = os.path.join(d, "index.m3u8")

            def write(n, end=False):
                for i in range(n):
                    with open(os.path.join(d, "s%d.ts" % i), "wb") as f:
                        f.write(b"x" * 10)
                body = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n" + "".join(
                    "#EXTINF:0.5,\ns%d.ts\n" % i for i in range(n)) + ("#EXT-X-ENDLIST\n" if end else "")
                with open(playlist + ".tmp", "w") as f:
                    f.write(body)
                os.replace(playlist + ".tmp", playlist)

            def writer():
                time.sleep(0.4)
                write(2)            # 1.0 s of media at t=0.4
                time.sleep(2.0)
                write(4, end=True)  # the next second arrives 1 s late

            th = threading.Thread(target=writer)
            th.start()
            res = score.watch(playlist, duration=6.0, start_segments=2, poll=0.1, probe=False)
            th.join()
        self.assertTrue(res["started"])
        self.assertGreaterEqual(res["time_to_first_segment_ms"], 400)
        self.assertLess(res["time_to_first_segment_ms"], 900)
        self.assertEqual(res["segments_fetched"], 4)
        self.assertEqual(res["stalls"], 1)
        self.assertAlmostEqual(res["stalled_s"], 1.0, delta=0.4)
        self.assertGreaterEqual(res["playlist_errors"], 1)
        self.assertTrue(res["playlist_ended"])
        self.assertAlmostEqual(res["media_played_s"], 2.0, delta=0.01)
        self.assertLess(res["watched_s"], 5.0, "stops when an ended playlist is played out")


if __name__ == "__main__":
    unittest.main()
