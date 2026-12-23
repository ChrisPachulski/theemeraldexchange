"""Summaries: common scenes, BD-rate wiring, class roll-up, sealed grade."""
import unittest

from encbench import report


def rec(title, klass, scene, arm, family, kbps, vmaf, baseline=False, group="1080",
        status="ok"):
    return {
        "title": title, "class": klass, "scene": scene, "arm": arm, "arm_fp": "f",
        "family": family, "group": group, "baseline": baseline, "status": status,
        "encoder": "cpu", "label": "software encoder, test clips, not the NAS",
        "vmaf_model": "vmaf_v0.6.1", "video_kbps": kbps, "video_encoder": "x",
        "target": f"{kbps}k", "out_height": 1080, "reference": "source",
        "align_offset": 0, "encode_speed": 2.0, "src": {"codec": "hevc", "height": 1080,
                                                        "hdr": None},
        "vmaf": {"mean": vmaf, "harmonic_mean": vmaf, "p1": vmaf - 4, "p5": vmaf - 2,
                 "min": vmaf - 6},
    }


def title_records(title, klass, hevc_ratio, scenes=(0, 1)):
    out = []
    for s in scenes:
        for kbps, vmaf in ((2000, 70), (4000, 80), (8000, 90), (16000, 96)):
            base = kbps == 8000
            out.append(rec(title, klass, s, "baseline-1080" if base else f"h264-{kbps}",
                           "baseline" if base else "h264", kbps, vmaf, baseline=base))
            out.append(rec(title, klass, s, f"hevc-{kbps}", "hevc", kbps * hevc_ratio, vmaf))
    return out


class ReportTest(unittest.TestCase):
    def test_bd_rate_and_bits_at_equal_quality(self):
        summary = report.summarise(title_records("t1", "animation", 0.6), "h264", (93.0,))
        group = summary["titles"]["t1"]["groups"]["1080"]
        self.assertAlmostEqual(group["bd_rate"]["hevc"]["bd_rate_pct"], -40.0, places=2)
        self.assertEqual(group["bd_rate"]["hevc"]["anchor_points"], 4, "baseline joins the curve")
        at_base = group["bits_at"]["baseline_vmaf"]
        self.assertEqual(at_base["vmaf"], 90)
        self.assertEqual(at_base["baseline_kbps"], 8000)
        self.assertAlmostEqual(at_base["kbps"]["hevc"], 4800.0, places=0)
        self.assertEqual(at_base["saving_pct"], {"hevc": 40.0})
        at93 = group["bits_at"]["vmaf_93"]["kbps"]
        self.assertAlmostEqual(at93["hevc"] / at93["h264"], 0.6, places=3)
        self.assertEqual(group["arms"]["baseline-1080"]["vmaf_p5"], 88)

    def test_only_scenes_every_arm_finished_are_compared(self):
        records = title_records("t1", "animation", 0.6)
        # A run cut off mid-scene: scene 1 lacks one arm.
        records = [r for r in records if not (r["scene"] == 1 and r["arm"] == "hevc-16000")]
        records.append(rec("t1", "animation", 1, "hevc-2000", "hevc", 99999, 10, status="failed"))
        group = report.summarise(records)["titles"]["t1"]["groups"]["1080"]
        self.assertEqual(group["scenes"], [0])

    def test_classes_roll_up_and_grade_hides_titles(self):
        records = (title_records("t1", "animation", 0.6) + title_records("t2", "animation", 0.8)
                   + title_records("t3", "sport", 0.5))
        full = report.summarise(records)
        anim = full["classes"]["animation"]["1080"]
        self.assertEqual(anim["titles"], 2)
        self.assertAlmostEqual(anim["bd_rate_pct"]["hevc"]["mean"], -30.0, places=2)
        self.assertEqual(anim["baseline"]["kbps"], 8000)
        self.assertEqual(full["classes"]["all"]["1080"]["titles"], 3)
        self.assertAlmostEqual(
            anim["bits"]["saving_pct_at_baseline_vmaf"]["hevc"]["mean"], 30.0, places=1)

        grade = report.summarise(records, include_titles=False)
        self.assertNotIn("titles", grade)
        text = report.markdown(grade, "Sealed-set grade")
        for key in ("t1", "t2", "t3"):
            self.assertNotIn(f"Title {key}", text)
        self.assertIn("animation / 1080 (2 titles)", text)
        self.assertIn("software encoder, test clips, not the NAS", text)

    def test_markdown_lists_arms_and_failures(self):
        records = title_records("t1", "dark", 0.7)
        records.append(dict(rec("t1", "dark", 0, "av1-x", "av1", 1, 1, status="failed"),
                            reason="encode failed (exit 1)"))
        summary = report.summarise(records)
        text = report.markdown(summary)
        self.assertIn("| baseline-1080 |", text)
        self.assertIn("BD-rate hevc: -30.0%", text)
        self.assertIn("av1-x: encode failed (exit 1)", text)
        self.assertEqual(summary["counts"]["failed"], 1)


if __name__ == "__main__":
    unittest.main()
