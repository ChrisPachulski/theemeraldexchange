"""Arms are data: expansion and argv patching."""
import json
import os
import unittest

from encbench import argvpatch

BASE = [
    "-hide_banner", "-ss", "600", "-i", "/media/a.mkv", "-map", "0:v:0",
    "-c:v", "libx264", "-preset", "fast", "-b:v", "10000k", "-maxrate", "15000k",
    "-bufsize", "30000k", "-force_key_frames", "expr:gte(t,n_forced*2)",
    "-vf", "scale=-2:1080,format=yuv420p", "-c:a", "aac",
    "-f", "hls", "-hls_time", "2", "-hls_segment_filename", "/s/seg_%05d.ts", "/s/index.m3u8",
]
ARMS_FILE = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "arms.json")


class PatchTest(unittest.TestCase):
    def test_no_operations_leaves_the_argv_alone(self):
        self.assertEqual(argvpatch.apply_patch(BASE, []), BASE)

    def test_rate_point(self):
        out = argvpatch.apply_patch(BASE, [
            {"op": "set", "flag": "-b:v", "value": "{kbps}k"},
            {"op": "scale", "flag": "-maxrate", "from": "-b:v", "factor": 1.5},
            {"op": "scale", "flag": "-bufsize", "from": "-b:v", "factor": 3},
        ], {"kbps": 3500})
        self.assertEqual(argvpatch.flag_value(out, "-b:v"), "3500k")
        self.assertEqual(argvpatch.flag_value(out, "-maxrate"), "5250k")
        self.assertEqual(argvpatch.flag_value(out, "-bufsize"), "10500k")
        self.assertEqual(len(out), len(BASE))
        self.assertEqual(BASE[12], "10000k", "the input argv is not modified")

    def test_codec_swap_to_fmp4(self):
        out = argvpatch.apply_patch(BASE, [
            {"op": "set", "flag": "-c:v", "value": "libsvtav1"},
            {"op": "set", "flag": "-preset", "value": "8"},
            {"op": "insert", "before": "-f", "args": ["-g", "{gop}"]},
            {"op": "insert", "before": "-hls_segment_filename",
             "args": ["-hls_segment_type", "fmp4"]},
            {"op": "sub", "flag": "-hls_segment_filename", "pattern": r"\.ts$", "repl": ".m4s"},
            {"op": "remove", "flag": "-force_key_frames"},
        ], {"gop": 48})
        self.assertEqual(argvpatch.flag_value(out, "-c:v"), "libsvtav1")
        self.assertEqual(argvpatch.flag_value(out, "-preset"), "8")
        self.assertEqual(argvpatch.flag_value(out, "-g"), "48")
        self.assertLess(out.index("-g"), out.index("-f"))
        self.assertEqual(argvpatch.flag_value(out, "-hls_segment_filename"), "/s/seg_%05d.m4s")
        self.assertNotIn("-force_key_frames", out)
        self.assertNotIn("expr:gte(t,n_forced*2)", out)
        self.assertEqual(out[-1], "/s/index.m3u8")

    def test_set_on_a_missing_flag(self):
        with self.assertRaises(argvpatch.PatchError):
            argvpatch.apply_patch(BASE, [{"op": "set", "flag": "-global_quality", "value": "20"}])
        out = argvpatch.apply_patch(
            BASE, [{"op": "set", "flag": "-crf", "value": "20", "missing": "insert"}]
        )
        self.assertEqual(out[out.index("-f") - 2 : out.index("-f")], ["-crf", "20"])
        same = argvpatch.apply_patch(
            BASE, [{"op": "set", "flag": "-crf", "value": "20", "missing": "skip"}]
        )
        self.assertEqual(same, BASE)

    def test_a_flag_spelled_like_the_input_path_is_not_patched(self):
        argv = ["-i", "-b:v", "-b:v", "1k", "out"]
        out = argvpatch.apply_patch(argv, [{"op": "set", "flag": "-b:v", "value": "2k"}])
        self.assertEqual(out, ["-i", "-b:v", "-b:v", "2k", "out"])

    def test_failed_sub_and_unknown_op_are_errors(self):
        with self.assertRaises(argvpatch.PatchError):
            argvpatch.apply_patch(BASE, [{"op": "sub", "flag": "-vf", "pattern": "zzz", "repl": ""}])
        with self.assertRaises(argvpatch.PatchError):
            argvpatch.apply_patch(BASE, [{"op": "bogus", "flag": "-vf"}])

    def test_duration_bound_goes_right_after_the_input(self):
        out = argvpatch.inject_duration(BASE, 8)
        at = out.index("-i")
        self.assertEqual(out[at : at + 4], ["-i", "/media/a.mkv", "-t", "8"])
        self.assertEqual(len(out), len(BASE) + 2)


class ExpandTest(unittest.TestCase):
    DOC = {
        "request": {"caps": {"video_codecs": ["h264"]}},
        "arms": [
            {"id": "baseline-{height}", "family": "baseline", "group": "{height}",
             "baseline": True, "matrix": {"height": [1080, 720]},
             "request": {"caps": {"max_height": "{height}"}}},
            {"id": "x-{kbps}", "family": "h264", "group": "1080",
             "matrix": {"kbps": [1, 2, 3]},
             "patch": [{"op": "set", "flag": "-b:v", "value": "{kbps}k"}]},
            {"id": "gpu-only", "encoders": ["vaapi"]},
            {"id": "off", "enabled": False},
        ],
    }

    def test_matrix_expands_and_keeps_number_types(self):
        arms = argvpatch.expand_arms(self.DOC, "cpu")
        self.assertEqual([a["id"] for a in arms],
                         ["baseline-1080", "baseline-720", "x-1", "x-2", "x-3"])
        self.assertEqual(arms[1]["request"]["caps"],
                         {"video_codecs": ["h264"], "max_height": 720})
        self.assertEqual(arms[1]["group"], "720")
        self.assertEqual(arms[3]["patch"][0]["value"], "2k")
        self.assertIn("gpu-only", [a["id"] for a in argvpatch.expand_arms(self.DOC, "vaapi")])

    def test_fingerprint_follows_the_definition_not_the_id(self):
        a = argvpatch.expand_arms(self.DOC, "cpu")
        changed = json.loads(json.dumps(self.DOC))
        changed["arms"][1]["patch"].append({"op": "remove", "flag": "-maxrate"})
        b = argvpatch.expand_arms(changed, "cpu")
        self.assertEqual(a[0]["fp"], b[0]["fp"])
        self.assertNotEqual(a[2]["fp"], b[2]["fp"])

    def test_duplicate_ids_and_two_baselines_are_refused(self):
        with self.assertRaises(argvpatch.PatchError):
            argvpatch.expand_arms({"arms": [{"id": "a"}, {"id": "a"}]}, "cpu")
        with self.assertRaises(argvpatch.PatchError):
            argvpatch.expand_arms(
                {"arms": [{"id": "a", "baseline": True}, {"id": "b", "baseline": True}]}, "cpu"
            )

    def test_shipped_arms_file_patches_a_real_shaped_argv(self):
        with open(ARMS_FILE, encoding="utf-8") as fh:
            doc = json.load(fh)
        cpu = argvpatch.expand_arms(doc, "cpu")
        baselines = [a for a in cpu if a["baseline"]]
        self.assertEqual({a["group"] for a in baselines}, {"1080", "720"})
        self.assertTrue(all(a["patch"] == [] for a in baselines), "baseline = today's argv")
        for family in ("h264", "hevc", "av1"):
            for group in ("1080", "720"):
                points = [a for a in cpu if a["family"] == family and a["group"] == group]
                self.assertGreaterEqual(len(points), 5, f"{family}/{group}")
        for arm in cpu:
            out = argvpatch.apply_patch(BASE, arm["patch"], {"gop": 48})
            self.assertEqual(out[-1], "/s/index.m3u8")
        vaapi_base = [a if a != "libx264" else "h264_vaapi" for a in BASE]
        at = vaapi_base.index("-preset")
        vaapi_base[at : at + 2] = ["-low_power", "1", "-rc_mode", "QVBR", "-global_quality",
                                   "23", "-profile:v", "high", "-bf", "2"]
        for arm in argvpatch.expand_arms(doc, "vaapi"):
            argvpatch.apply_patch(vaapi_base, arm["patch"], {"gop": 48})
        for family in ("cpu", "vaapi", "qsv"):
            self.assertIn(family, doc["reference"])
        ref = argvpatch.apply_patch(vaapi_base, doc["reference"]["vaapi"])
        self.assertEqual(argvpatch.flag_value(ref, "-rc_mode"), "CQP")
        self.assertNotIn("-b:v", ref)


if __name__ == "__main__":
    unittest.main()
