import contextlib
import io
import json
import os
import tempfile
import unittest

import helpers  # noqa: F401
import score

DUR = 600000


def mark(cat, level, s, e, action=None):
    return {"category": cat, "level": level, "start_ms": s, "end_ms": e,
            "action": action or ("mute" if cat == "language" else "skip"), "confidence": 0.9, "detector": "t"}


def label(cat, level, s, e):
    return {"category": cat, "level": level, "start_ms": s, "end_ms": e}


def run(marks, labels, filters="all", **kw):
    return score.score({"duration_ms": DUR, "marks": marks},
                       {"film": "t", "duration_ms": DUR, "labels": labels},
                       score.parse_filters(filters), **kw)


class CutPlanTest(unittest.TestCase):
    F = {"action": "skip", "minLevel": 1}

    def test_merge_under_1500ms_and_drop_under_200ms(self):
        marks = [mark("violence", 2, 1000, 2000), mark("violence", 2, 3499, 4000),
                 mark("violence", 2, 5500, 6000), mark("violence", 2, 20000, 20150)]
        self.assertEqual(score.category_cuts(marks, "violence", self.F, DUR), [(1000, 4000), (5500, 6000)])

    def test_min_level_and_clamp_and_off(self):
        marks = [mark("sex", 1, 1000, 2000), mark("sex", 3, DUR - 500, DUR + 900)]
        self.assertEqual(score.category_cuts(marks, "sex", {"action": "skip", "minLevel": 2}, DUR),
                         [(DUR - 500, DUR)])
        self.assertEqual(score.category_cuts(marks, "sex", {"action": "off", "minLevel": 1}, DUR), [])
        self.assertEqual(score.category_cuts(marks, "sex", None, DUR), [])

    def test_parse_filters(self):
        f = score.parse_filters('{"violence":{"action":"skip","minLevel":2},"sex":{"action":"off"}}')
        self.assertEqual(f, {"violence": {"action": "skip", "minLevel": 2}})
        with self.assertRaises(ValueError):
            score.parse_filters('{"violence":{"action":"mute"}}')
        self.assertEqual(score.parse_filters("all")["language"]["action"], "mute")


class RecallTest(unittest.TestCase):
    def test_caught_needs_90_percent_inside_cuts_of_same_category(self):
        labels = [label("violence", 3, 10000, 20000), label("violence", 3, 30000, 40000),
                  label("violence", 3, 50000, 60000), label("violence", 2, 70000, 80000)]
        marks = [mark("violence", 3, 10000, 19000),        # exactly 90 %: caught
                 mark("violence", 3, 30000, 38999),        # just under: missed
                 mark("sex", 3, 50000, 60000)]             # wrong category: missed
        r = run(marks, labels)["categories"]["violence"]
        self.assertEqual((r["strong_total"], r["strong_caught"], r["strong_recall"]), (3, 1, 0.3333))
        self.assertEqual([m["start_ms"] for m in r["missed_strong"]], [30000, 50000])
        self.assertEqual(r["labels"], 4)

    def test_coverage_can_come_from_several_cuts(self):
        labels = [label("sex", 3, 0, 10000)]
        marks = [mark("sex", 2, 0, 4600), mark("sex", 2, 6200, 10000)]      # 1600 ms apart: two cuts, 84 %
        self.assertEqual(run(marks, labels)["categories"]["sex"]["strong_caught"], 0)
        marks = [mark("sex", 2, 0, 4600), mark("sex", 2, 6000, 10000)]      # 1400 ms apart: merged
        self.assertEqual(run(marks, labels)["categories"]["sex"]["strong_caught"], 1)

    def test_no_strong_labels_gives_null_recall(self):
        r = run([], [label("violence", 2, 0, 1000)])
        self.assertIsNone(r["categories"]["violence"]["strong_recall"])
        self.assertIsNone(r["overall"]["strong_recall"])

    def test_min_level_filter_hides_low_marks(self):
        labels = [label("violence", 3, 10000, 20000)]
        marks = [mark("violence", 1, 10000, 20000)]
        self.assertEqual(run(marks, labels)["overall"]["strong_caught"], 1)
        strict = '{"violence":{"action":"skip","minLevel":2}}'
        self.assertEqual(run(marks, labels, strict)["overall"]["strong_caught"], 0)


class WrongCutsTest(unittest.TestCase):
    def test_cut_touching_any_level_label_by_1ms_is_not_wrong(self):
        labels = [label("violence", 1, 10000, 20000)]
        marks = [mark("violence", 2, 5000, 10001),     # overlaps by 1 ms
                 mark("violence", 2, 22000, 23000),    # overlaps nothing
                 mark("violence", 2, 30000, 31000)]
        r = run(marks, labels)["categories"]["violence"]
        self.assertEqual((r["cuts"], r["wrong_cuts"]), (3, 2))

    def test_cut_only_abutting_a_label_is_wrong(self):
        r = run([mark("sex", 2, 5000, 10000)], [label("sex", 2, 10000, 20000)])
        self.assertEqual(r["categories"]["sex"]["wrong_cuts"], 1)

    def test_label_of_another_category_does_not_excuse_a_cut(self):
        r = run([mark("sex", 2, 5000, 10000)], [label("violence", 3, 5000, 10000)])
        self.assertEqual(r["categories"]["sex"]["wrong_cuts"], 1)
        self.assertEqual(r["overall"]["wrong_cuts"], 1)


class RemovedTest(unittest.TestCase):
    def test_removed_is_union_of_skips_and_mutes_are_separate(self):
        marks = [mark("violence", 3, 0, 60000), mark("sex", 3, 30000, 90000),
                 mark("language", 2, 50000, 52000), mark("language", 2, 100000, 103000)]
        r = run(marks, [])
        self.assertEqual(r["categories"]["violence"]["removed_pct"], 10.0)
        self.assertEqual(r["categories"]["sex"]["removed_pct"], 10.0)
        self.assertEqual(r["categories"]["language"]["removed_pct"], 0.0)
        self.assertEqual(r["categories"]["language"]["muted_ms"], 5000)
        self.assertEqual(r["overall"]["removed_ms"], 90000)
        self.assertEqual(r["overall"]["removed_pct"], 15.0)
        self.assertEqual(r["overall"]["removed_minutes"], 1.5)
        self.assertEqual(r["overall"]["muted_ms"], 3000)          # the mute inside a skip is dropped

    def test_language_as_skip_counts_as_removed(self):
        r = run([mark("language", 2, 0, 6000)], [], '{"language":{"action":"skip","minLevel":1}}')
        self.assertEqual(r["overall"]["removed_ms"], 6000)
        self.assertEqual(r["overall"]["muted_ms"], 0)


class EdgeQualityTest(unittest.TestCase):
    def test_skip_edges_within_84ms_of_a_shot_boundary(self):
        marks = [mark("violence", 3, 10000, 20084), mark("violence", 3, 30085, 40000),
                 mark("flashing", 3, 0, 5000), mark("sex", 2, DUR - 3000, DUR)]
        r = run(marks, [], shot_cuts=[5000, 10000, 20000, 30000, 39000])
        self.assertEqual(r["categories"]["violence"]["skip_edges"], {"edges": 4, "good": 2, "share": 0.5})
        self.assertEqual(r["categories"]["flashing"]["skip_edges"]["good"], 2)      # 0 counts as a boundary
        self.assertEqual(r["categories"]["sex"]["skip_edges"]["good"], 1)           # so does the film's end
        self.assertEqual(r["overall"]["skip_edges"], {"edges": 8, "good": 5, "share": 0.625})
        self.assertIsNone(r["overall"]["mute_edges"])

    def test_without_shots_edge_quality_is_not_reported(self):
        r = run([mark("violence", 3, 10000, 20000)], [])
        self.assertIsNone(r["categories"]["violence"]["skip_edges"]["share"])
        self.assertIsNone(r["overall"]["skip_edges"])

    def test_mute_edges_at_cue_edges_or_outside_speech(self):
        cues = [(10000, 14000), (20000, 24000)]
        marks = [mark("language", 3, 10000, 14000),     # both at cue edges
                 mark("language", 3, 21000, 22000),     # both mid-cue
                 mark("language", 3, 30000, 31000)]     # outside any cue
        r = run(marks, [], cue_spans=cues)
        self.assertEqual(r["categories"]["language"]["mute_edges"], {"edges": 6, "good": 4, "share": 0.6667})
        r = run(marks, [], cue_spans=cues, silences=[(20900, 21100)])
        self.assertEqual(r["categories"]["language"]["mute_edges"]["good"], 5)
        self.assertIsNone(r["categories"]["language"]["skip_edges"])


class CliTest(unittest.TestCase):
    def test_cli_prints_json_and_reads_shots_and_cues(self):
        with tempfile.TemporaryDirectory() as tmp:
            def put(name, obj):
                p = os.path.join(tmp, name)
                with open(p, "w", encoding="utf-8") as f:
                    f.write(obj if isinstance(obj, str) else json.dumps(obj))
                return p
            marks = put("marks.json", {"media_kind": "movie", "media_id": 1, "duration_ms": DUR, "marks": [
                mark("violence", 3, 10000, 20000), mark("language", 2, 1000, 3000)]})
            labels = put("labels.json", {"film": "x", "duration_ms": DUR, "labels": [
                label("violence", 3, 10000, 20000), label("language", 3, 1000, 3000)]})
            shots = put("shots.json", [10000, 20000])
            cues = put("a.srt", "1\n00:00:01,000 --> 00:00:03,000\nDamn.\n")
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                rc = score.main([marks, labels, "--filters", "all", "--shots", shots, "--cues", cues])
            self.assertEqual(rc, 0)
            r = json.loads(out.getvalue())
            self.assertEqual(r["overall"]["strong_recall"], 1.0)
            self.assertEqual(r["overall"]["wrong_cuts"], 0)
            self.assertEqual(r["overall"]["skip_edges"]["share"], 1.0)
            self.assertEqual(r["overall"]["mute_edges"]["share"], 1.0)
            self.assertIn("overall", err.getvalue())


if __name__ == "__main__":
    unittest.main()
