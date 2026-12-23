"""The bench loop with the ffmpeg layer stubbed: resume, privacy, the window."""
import json
import os
import tempfile
import time
import unittest
from unittest import mock

from encbench import argvpatch, runner
from encbench.gate import YieldGate
from encbench.journal import Journal

ARMS = argvpatch.expand_arms(
    {"arms": [
        {"id": "baseline-1080", "family": "baseline", "group": "1080", "baseline": True},
        {"id": "h264-{kbps}", "family": "h264", "group": "1080", "matrix": {"kbps": [2000, 5000]},
         "patch": [{"op": "set", "flag": "-b:v", "value": "{kbps}k"}]},
    ]},
    "cpu",
)
FACTS = {
    "file": {"path": "/media/Secret Film (1999)/secret.mkv", "video_codec": "hevc",
             "video_height": 1080, "hdr_format": None},
    "duration": 600.0, "fps": 24.0, "width": 1920,
}
OK = {"status": "ok", "video_kbps": 5000.0, "encode_speed": 2.0,
      "vmaf": {"mean": 95.0, "harmonic_mean": 94.9, "p1": 90.0, "p5": 92.0, "min": 88.0}}


class BenchTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.out = os.path.join(self.dir.name, "out")
        for target, value in (
            ("probe_title", lambda ffprobe, path: FACTS),
            ("keyframes_near", lambda ffprobe, path, t: []),
        ):
            patcher = mock.patch.object(runner.media, target, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def bench(self, deadline=None, gate=None):
        cfg = {
            "ffprobe": "ffprobe", "scenes": 2, "scene_secs": 8.0, "seed": 1, "encoder": "cpu",
            "vmaf_model": "vmaf_v0.6.1", "label": "test", "dry_run": False,
            "retry_failed": False, "deadline": deadline, "step_timeout": 60,
            "tmp_dir": os.path.join(self.dir.name, "tmp"), "max_tmp_mb": 100, "min_free_mb": 0,
            "print_args_cmd": ["transcoder", "print-args"], "vaapi_hw_decode": True,
            "segment_secs": 2,
        }
        self.logs = []
        return runner.Bench(
            cfg, ARMS, {}, Journal(os.path.join(self.out, "results.jsonl")),
            runner.PrivateMap(os.path.join(self.out, "private", "title-map.json")),
            gate or YieldGate(), self.logs.append,
        )

    def test_a_second_run_skips_everything_the_first_one_finished(self):
        title = FACTS["file"]["path"]
        calls = []

        def run_arm(self_, arm, facts, path, start):
            calls.append((arm["id"], start))
            if len(calls) == 4:
                raise runner.Stop("window ended")
            return dict(OK)

        with mock.patch.object(runner.Bench, "run_arm", run_arm):
            self.assertEqual(self.bench().run([(title, "dark")]), "window ended")
            self.assertEqual(len(calls), 4)
            first = list(calls)
            # Baselines for every scene come before any sweep arm.
            self.assertEqual([a for a, _ in first[:2]], ["baseline-1080", "baseline-1080"])
            self.assertEqual(self.bench().run([(title, "dark")]), "done")
        resumed = calls[4:]
        self.assertEqual(len(resumed), 3, "only what the first run had not finished")
        self.assertFalse(set(resumed) & set(first[:3]))
        self.assertIn(first[3], resumed, "the arm that was cut off runs again")
        self.assertEqual(len(Journal(os.path.join(self.out, "results.jsonl")).all()), 6)
        with mock.patch.object(runner.Bench, "run_arm", run_arm):
            self.bench().run([(title, "dark")])
        self.assertEqual(len(calls), 7, "a third run has nothing left to do")

    def test_a_fallback_runs_only_when_its_first_choice_never_worked(self):
        arms = argvpatch.expand_arms({"arms": [
            {"id": "hevc-{k}", "family": "hevc", "points": [{"k": 1}, {"k": 2}], "priority": 1},
            {"id": "plan-b", "family": "b", "priority": 2, "only_if_failed": ["hevc"]},
            {"id": "plan-c", "family": "c", "priority": 3, "only_if_failed": ["hevc", "b"]},
        ]}, "cpu")

        def ran(broken):
            seen = []

            def run_arm(self_, arm, facts, path, start):
                seen.append(arm["id"])
                if arm["id"] in broken:
                    raise runner.StepError("encode")
                return dict(OK)

            bench = self.bench()
            bench.arms = arms
            bench.journal = Journal(os.path.join(self.dir.name, f"{len(broken)}.jsonl"))
            with mock.patch.object(runner.Bench, "run_arm", run_arm):
                bench.run([(FACTS["file"]["path"], "dark")])
            return set(seen)

        self.assertEqual(ran([]), {"hevc-1", "hevc-2"})
        self.assertEqual(ran(["hevc-1"]), {"hevc-1", "hevc-2"}, "one point works: no fallback")
        self.assertEqual(ran(["hevc-1", "hevc-2"]), {"hevc-1", "hevc-2", "plan-b"})
        self.assertEqual(ran(["hevc-1", "hevc-2", "plan-b"]),
                         {"hevc-1", "hevc-2", "plan-b", "plan-c"})

    def test_results_carry_a_salted_key_never_the_title(self):
        title = FACTS["file"]["path"]
        with mock.patch.object(runner.Bench, "run_arm", lambda *a: dict(OK)):
            self.bench().run([(title, "film grain")])
        with open(os.path.join(self.out, "results.jsonl"), encoding="utf-8") as fh:
            text = fh.read()
        self.assertNotIn("Secret", text)
        self.assertNotIn("secret.mkv", text)
        self.assertNotIn("/media", text)
        self.assertNotIn("Secret", "\n".join(self.logs))
        rec = json.loads(text.splitlines()[0])
        self.assertEqual(rec["class"], "film grain")
        self.assertEqual(rec["src"], {"codec": "hevc", "height": 1080, "hdr": None})
        with open(os.path.join(self.out, "private", "title-map.json"), encoding="utf-8") as fh:
            private = json.load(fh)
        self.assertEqual(private["titles"][rec["title"]]["path"], title)
        self.assertEqual(os.stat(os.path.join(self.out, "private", "title-map.json")).st_mode
                         & 0o777, 0o600)
        # Another box (another salt) gives the same file another key.
        other = runner.PrivateMap(os.path.join(self.dir.name, "other.json"))
        self.assertNotEqual(other.key_for(title), rec["title"])

    def test_failures_are_journaled_scrubbed_and_do_not_stop_the_run(self):
        title = FACTS["file"]["path"]

        def run_arm(self_, arm, facts, path, start):
            if arm["baseline"]:
                raise runner.StepError("encode failed (exit 1)", f"{path}: No such filter")
            return dict(OK)

        with mock.patch.object(runner.Bench, "run_arm", run_arm):
            self.assertEqual(self.bench().run([(title, "dark")]), "done")
        recs = Journal(os.path.join(self.out, "results.jsonl")).all()
        failed = [r for r in recs if r["status"] == "failed"]
        self.assertEqual(len(failed), 2)
        self.assertEqual(failed[0]["detail"], "<input>: No such filter")
        self.assertEqual(sum(r["status"] == "ok" for r in recs), 4)

    def test_nothing_starts_after_the_window_and_temp_is_cleaned(self):
        bench = self.bench(deadline=time.time() - 1)
        with mock.patch.object(runner.media, "print_args") as print_args:
            print_args.return_value = {
                "argv": ["-i", "x", "-c:v", "libx264", "-b:v", "1k", "-f", "hls", "o"],
                "reencodes_video": True, "plan": {},
            }
            with mock.patch.object(runner.media, "run") as run:
                why = bench.run([(FACTS["file"]["path"], "dark")])
                run.assert_not_called()
        self.assertEqual(why, "window ended")
        self.assertEqual(os.listdir(os.path.join(self.dir.name, "tmp")), [])

    def test_a_busy_box_is_waited_out_not_fought(self):
        state = {"active": 2, "naps": 0}

        def nap(_secs):
            state["naps"] += 1
            state["active"] = 0

        gate = YieldGate(health_url="http://localhost/health", sleep=nap,
                         active_sessions=lambda url: state["active"])
        bench = self.bench(gate=gate)
        bench.work = self.dir.name
        bench._refs = {}
        bench._checkpoint()
        self.assertEqual(state["naps"], 1)

    def test_copy_plans_are_skipped_without_encoding(self):
        bench = self.bench()
        bench.work = self.dir.name
        with mock.patch.object(runner.media, "print_args") as print_args:
            print_args.return_value = {"argv": ["-i", "x"], "reencodes_video": False}
            res = bench.run_arm(ARMS[0], FACTS, "/m/x.mkv", 10)
            self.assertEqual(res["status"], "skipped")
            request = print_args.call_args[0][1]
            self.assertEqual(request["start_secs"], 10)
            self.assertEqual(request["encoder"], "cpu")
            self.assertEqual(request["file"]["video_codec"], "hevc")
            print_args.return_value = {"argv": ["-i", "x"], "reencodes_video": True,
                                       "ignored_fields": ["out_codec"]}
            self.assertIn("out_codec", bench.run_arm(ARMS[0], FACTS, "/m/x.mkv", 10)["reason"])

    def test_a_viewer_stops_the_running_step_and_the_arm_is_retried(self):
        """Mid-encode: a real child process is killed, nothing is journaled,
        and the same arm runs again once the box is quiet."""
        state = {"active": 0, "polls": 0, "naps": 0}

        def active(_url):
            state["polls"] += 1
            if state["polls"] == 2:  # a session starts while our child runs
                state["active"] = 1
            return state["active"]

        def nap(_secs):
            state["naps"] += 1
            state["active"] = 0  # the viewer stopped

        gate = YieldGate(health_url="http://localhost/health", sleep=nap,
                         active_sessions=active)
        bench = self.bench(gate=gate)
        bench.cfg["preempt_poll_secs"] = 0.05
        runs = []

        def run_arm(self_, arm, facts, path, start):
            runs.append(arm["id"])
            if len(runs) == 1:
                marker = os.path.join(self_.work, "dist.bin")
                open(marker, "w").close()
                began = time.time()
                # The stand-in for ffmpeg: would run for a minute if not stopped.
                self_._step("encode", ["sleep", "60"], path)
                self.fail(f"child was not stopped ({time.time() - began:.1f}s)")
            self.assertFalse(os.path.exists(os.path.join(self_.work, "dist.bin")),
                             "the discarded attempt left nothing behind")
            return dict(OK)

        began = time.time()
        with mock.patch.object(runner.Bench, "run_arm", run_arm):
            self.assertEqual(bench.run([(FACTS["file"]["path"], "dark")]), "done")
        self.assertLess(time.time() - began, 20, "the child was killed promptly")
        self.assertEqual(runs[:2], ["baseline-1080", "baseline-1080"], "same arm retried")
        self.assertEqual(bench.preempted, 1)
        self.assertEqual(state["naps"], 1)
        recs = Journal(os.path.join(self.out, "results.jsonl")).all()
        self.assertEqual(len(recs), 6)
        self.assertTrue(all(r["status"] == "ok" for r in recs), "no record for the stopped try")

    def test_an_arm_preempted_again_and_again_is_left_for_another_evening(self):
        gate = YieldGate(sleep=lambda s: None)
        bench = self.bench(gate=gate)
        bench.cfg["preempt_retries"] = 1

        def run_arm(self_, arm, facts, path, start):
            if arm["baseline"]:
                raise runner.media.Preempted("Plex has 1 active session(s)")
            return dict(OK)

        with mock.patch.object(runner.Bench, "run_arm", run_arm):
            self.assertEqual(bench.run([(FACTS["file"]["path"], "dark")]), "done")
        recs = Journal(os.path.join(self.out, "results.jsonl")).all()
        self.assertEqual({r["arm"] for r in recs}, {"h264-2000", "h264-5000"})
        self.assertEqual(bench.preempted, 4)

    def test_tone_map_detection_reads_the_plan(self):
        self.assertTrue(runner.plan_tone_maps(
            {"video": {"Encode": {"codec": "hevc", "tone_map": True}}}))
        self.assertFalse(runner.plan_tone_maps(
            {"video": {"Encode": {"codec": "hevc", "tone_map": False}}}))
        self.assertTrue(runner.plan_tone_maps(
            {"video": {"EncodeH264": {"tone_map": True, "scale_to_height": 1080}}}))
        self.assertFalse(runner.plan_tone_maps({"video": {"EncodeH264": {"tone_map": False}}}))
        self.assertTrue(runner.plan_tone_maps({"video": {"EncodeDolbyVision": {}}}))
        self.assertFalse(runner.plan_tone_maps({"video": "Copy"}))

    def test_titles_file_has_a_class_column(self):
        path = os.path.join(self.dir.name, "titles.tsv")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write("# comment\n/media/a b.mkv\tFilm Grain\n\n/media/c.mkv\n")
        self.assertEqual(runner.read_titles(path),
                         [("/media/a b.mkv", "film grain"), ("/media/c.mkv", "unclassified")])


if __name__ == "__main__":
    unittest.main()
