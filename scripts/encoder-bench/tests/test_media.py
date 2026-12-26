"""Pure parts of the ffmpeg/ffprobe layer (no binaries run)."""
import json
import os
import tempfile
import unittest
from unittest.mock import patch

from encbench import media


class FactsTest(unittest.TestCase):
    DOC = {
        "format": {"format_name": "matroska,webm", "duration": "7265.42", "size": "30000000000"},
        "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "mjpeg",
             "disposition": {"attached_pic": 1}},
            {"index": 1, "codec_type": "video", "codec_name": "hevc", "height": 2160,
             "width": 3840, "profile": "Main 10", "codec_tag_string": "[0][0][0][0]",
             "color_transfer": "smpte2084", "avg_frame_rate": "24000/1001",
             "disposition": {"attached_pic": 0}},
            {"index": 2, "codec_type": "audio", "codec_name": "eac3", "channels": 6,
             "tags": {"language": "eng"}},
        ],
    }

    def test_grant_shaped_file_object(self):
        facts = media.facts_from_probe(self.DOC, "/media/x.mkv")
        f = facts["file"]
        self.assertEqual(f["container"], "matroska")
        self.assertEqual((f["video_codec"], f["video_height"], f["video_profile"]),
                         ("hevc", 2160, "Main 10"))
        self.assertEqual(f["hdr_format"], "HDR10")
        self.assertEqual(f["duration_secs"], 7265)
        self.assertEqual(f["size_bytes"], 30000000000)
        self.assertEqual(json.loads(f["audio_tracks_json"]),
                         [{"index": 2, "codec": "eac3", "channels": 6, "language": "eng"}])
        self.assertAlmostEqual(facts["fps"], 23.976, places=3)

    def test_hdr_labels_match_media_core(self):
        self.assertIsNone(media.detect_hdr({"color_transfer": "bt709"}))
        self.assertEqual(media.detect_hdr({"color_transfer": "arib-std-b67"}), "HLG")
        self.assertEqual(
            media.detect_hdr({"color_transfer": "smpte2084", "side_data_list": [
                {"side_data_type": "DOVI configuration record", "dv_profile": 5}]}),
            "Dolby Vision P5",
        )
        self.assertEqual(
            media.detect_hdr({"side_data_list": [{"side_data_type": "Dolby Vision Metadata"}]}),
            "Dolby Vision",
        )
        doc = json.loads(json.dumps(self.DOC))
        del doc["streams"][1]["color_transfer"]
        self.assertEqual(
            media.facts_from_probe(doc, "/m/x.mkv", frame_level_dv=True)["file"]["hdr_format"],
            "Dolby Vision",
        )

    def test_a_file_with_no_video_is_refused(self):
        with self.assertRaises(media.StepError):
            media.facts_from_probe({"streams": [{"codec_type": "audio"}]}, "/m/a.flac")


class ConcatTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)

    def write(self, name, data):
        with open(os.path.join(self.dir.name, name), "wb") as fh:
            fh.write(data)

    def test_ts_segments_join_in_playlist_order(self):
        self.write("seg_00010.ts", b"C")
        self.write("seg_00002.ts", b"B")
        self.write("seg_00001.ts", b"A")
        self.write("index.m3u8", b"#EXTM3U\n#EXTINF:2,\nseg_00001.ts\n#EXTINF:2,\n"
                                 b"seg_00002.ts\n#EXTINF:2,\nseg_00010.ts\n")
        out = os.path.join(self.dir.name, "all.bin")
        self.assertEqual(media.concat_segments(self.dir.name, out), (3, 3))
        with open(out, "rb") as fh:
            self.assertEqual(fh.read(), b"ABC")

    def test_fmp4_gets_its_init_segment_first(self):
        self.write("init.mp4", b"I")
        self.write("seg_00000.m4s", b"0")
        self.write("seg_00001.m4s", b"1")
        self.write("index.m3u8", b'#EXTM3U\n#EXT-X-MAP:URI="init.mp4"\n#EXTINF:2,\n'
                                 b"seg_00000.m4s\n#EXTINF:2,\nseg_00001.m4s\n")
        out = os.path.join(self.dir.name, "all.bin")
        self.assertEqual(media.concat_segments(self.dir.name, out), (2, 3))
        with open(out, "rb") as fh:
            self.assertEqual(fh.read(), b"I01")

    def test_no_segments_is_an_error(self):
        with self.assertRaises(media.StepError):
            media.concat_segments(self.dir.name, os.path.join(self.dir.name, "o"))


class RunTest(unittest.TestCase):
    def test_abort_hook_kills_the_child_and_its_group_promptly(self):
        import time
        asked = []

        def should_abort():
            asked.append(1)
            return "Plex Transcoder started" if len(asked) >= 2 else ""

        began = time.time()
        with patch.object(media, "_stop_group", wraps=media._stop_group) as stop:
            with self.assertRaises(media.Preempted) as caught:
                media.run(["sh", "-c", "sleep 60 & wait"], 120, should_abort=should_abort,
                          poll_secs=0.05)
            stop.assert_called_once()
        self.assertLess(time.time() - began, 15)
        self.assertIn("Plex Transcoder", str(caught.exception))

    def test_timeout_and_plain_completion(self):
        self.assertIsNone(media.run(["sleep", "30"], 0.2)[0])
        rc, out, _ = media.run(["sh", "-c", "echo hi"], 10, capture_stdout=True,
                               should_abort=lambda: "")
        self.assertEqual((rc, out), (0, "hi\n"))


class ScoreTest(unittest.TestCase):
    def test_pooled_statistics(self):
        scores = [float(x) for x in range(1, 101)]
        s = media.vmaf_stats(scores)
        self.assertEqual(s["mean"], 50.5)
        self.assertEqual(s["min"], 1.0)
        self.assertAlmostEqual(s["p5"], 5.95)
        self.assertAlmostEqual(s["p1"], 1.99)
        self.assertLess(s["harmonic_mean"], s["mean"])
        flat = media.vmaf_stats([80.0] * 10)
        self.assertEqual((flat["mean"], flat["harmonic_mean"], flat["p5"]), (80.0, 80.0, 80.0))
        with self.assertRaises(media.StepError):
            media.vmaf_stats([])

    def test_vmaf_command_caps_threads_and_pairs_frames_by_index(self):
        cmd = media.vmaf_cmd("ffmpeg", "d.bin", "r.bin", 1, "vmaf.json", "vmaf_v0.6.1", 2)
        graph = cmd[cmd.index("-lavfi") + 1]
        self.assertIn("model=version=vmaf_v0.6.1", graph)
        self.assertIn("n_threads=2", graph)
        self.assertIn("[0:v]select='gte(n,1)',settb", graph, "offset +1 drops an encode frame")
        self.assertIn("[1:v]settb", graph)
        self.assertEqual(cmd[cmd.index("-filter_threads") + 1], "2")
        back = media.vmaf_cmd("ffmpeg", "d", "r", -1, "l", "/models/custom.json", 2)
        graph = back[back.index("-lavfi") + 1]
        self.assertIn("[1:v]select='gte(n,1)'", graph)
        self.assertIn("model=path=/models/custom.json", graph)

    def test_psnr_line_parsing(self):
        err = "[Parsed_psnr_6 @ 0x1] PSNR y:41.2 u:45.0 v:45.1 average:42.31 min:39.0 max:44.0\n"
        self.assertEqual(media.parse_psnr(err), 42.31)
        self.assertIsNone(media.parse_psnr("nothing"))

    def test_source_reference_seeks_like_the_transcoder(self):
        cmd = media.source_reference_cmd("ff", "/m/a.mkv", 600, 8, 1920, 1080, "/t/r.bin", 2, True)
        self.assertLess(cmd.index("-ss"), cmd.index("-i"), "input seek, as the transcoder does")
        self.assertGreater(cmd.index("-t"), cmd.index("-i"))
        self.assertIn("scale=1920:1080,format=yuv420p", cmd)
        self.assertEqual(cmd[cmd.index("-qp") + 1], "0")
        self.assertIn("ffv1", media.source_reference_cmd("ff", "a", 0, 8, 2, 2, "o", 1, False))


if __name__ == "__main__":
    unittest.main()
