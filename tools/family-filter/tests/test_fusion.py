import json
import os
import subprocess
import tempfile
import unittest

import numpy as np

import helpers
import fusion
import media
import model_files
import picture
import pipeline
import shots
import shots_net
import sound
from shots_net import Boundary


class BoundariesTest(unittest.TestCase):
    def curve(self, n, **at):
        c, i = np.zeros(n), np.zeros(n)
        return c, i

    def test_hard_cut_is_the_first_frame_of_the_new_shot(self):
        c, i = self.curve(100)
        c[49] = i[49] = 0.9
        self.assertEqual(shots_net.boundaries(c, i, 25), [Boundary(2000, 2000)])

    def test_dissolve_has_a_start_and_an_end(self):
        c, i = self.curve(200)
        c[59:62] = 0.8
        i[50:70] = 0.9
        self.assertEqual(shots_net.boundaries(c, i, 25), [Boundary(2000, 2800)])

    def test_two_detections_of_one_cut_become_one(self):
        c, i = self.curve(100)
        c[49], c[51] = 0.9, 0.6
        self.assertEqual(len(shots_net.boundaries(c, i, 25)), 1)

    def test_a_long_blank_is_a_shot_of_its_own(self):
        blank = [False] * 100 + [True] * 100 + [False] * 50 + [True] * 10
        self.assertEqual(shots_net.with_blanks([], blank, 25), [Boundary(4000, 4000), Boundary(8000, 8000)])
        near = [Boundary(3800, 4100)]
        self.assertEqual(shots_net.with_blanks(near, blank, 25), near + [Boundary(8000, 8000)])

    def test_shots_include_the_transition_on_both_sides(self):
        got = shots_net.shots_from([Boundary(1000, 1000), Boundary(2000, 2800)], 5000)
        self.assertEqual(got, [(0, 1000), (1000, 2800), (2000, 5000)])
        self.assertEqual(shots_net.edge_times([Boundary(1000, 1000), Boundary(2000, 2800)]), [1000, 2000, 2800])


class PictureTest(unittest.TestCase):
    def test_crops_cover_the_whole_width(self):
        for w, h in ((640, 480), (854, 480), (1148, 480), (480, 640)):
            boxes = picture.crop_boxes(w, h)
            self.assertEqual((min(b[0] for b in boxes), max(b[2] for b in boxes)), (0, w))
            self.assertLessEqual(max(a[0] for a in boxes), min(b[2] for b in boxes))

    def test_black_bars_are_found_and_a_dark_film_is_left_alone(self):
        f = np.zeros((100, 200, 3), np.uint8)
        f[15:85] = 120
        self.assertEqual(picture.active_area([f]), (15, 85, 0, 200))
        self.assertEqual(picture.active_area([np.zeros((100, 200, 3), np.uint8)]), (0, 100, 0, 200))

    def test_every_shot_gets_a_frame(self):
        shots_ = [(0, 100), (100, 1100), (1100, 61100), (61100, 61200)]
        got = picture.pick_samples(shots_, 122)
        self.assertEqual([len(g) for g in got], [1, 1, 3, 1])
        self.assertTrue(all(3 <= k <= 122 for k in got[2]))

    def test_group_scores_are_relative_to_the_neutral_prompts(self):
        n = len(picture.GROUPS)
        text = np.eye(n, dtype=np.float32)
        s = picture.group_scores(text[:1], text, np.arange(n))
        self.assertGreater(s[0, 0], 0)
        self.assertEqual(s[0, 1], 0)


class SoundTest(unittest.TestCase):
    def test_mel_of_a_tone_peaks_at_the_tone(self):
        t = np.arange(16000) / 16000
        m = sound.log_mel(np.sin(2 * np.pi * 1000 * t).astype(np.float32))
        self.assertEqual(m.shape[0], 64)
        centre = 2595 * np.log10(1 + 1000 / 700) / (2595 * np.log10(1 + 8000 / 700)) * 65 - 1
        self.assertAlmostEqual(float(m.mean(axis=1).argmax()), centre, delta=1.5)

    @unittest.skipUnless(model_files.present(sound.MODEL), "sound model not present")
    def test_silence_is_silent(self):
        out = sound.SoundTagger().scan(np.zeros(16000 * 3, np.int16))
        self.assertEqual(out.shape, (3, len(sound.KEYS)))
        self.assertEqual(float(out.max()), 0.0)


def flat_model(cat, feature, scale=1.0):
    names = fusion.FEATURES[cat]
    reg = {"mean": [0.0] * len(names), "scale": [scale] * len(names),
           "weights": [4.0 if n == feature else 0.0 for n in names], "bias": -4.0}
    return {"any": reg, "strong": reg, "neighbour_share": 0.0, "enter": 0.5, "stay": 0.3, "bridge": 1,
            "level2": 0.6, "level3": 0.5}


class FusionTest(unittest.TestCase):
    SHOTS = [(0, 2000), (2000, 4000), (4000, 5000), (5000, 9000), (9000, 12000)]

    def features(self, **kw):
        out = {n: np.zeros(5) for names in fusion.FEATURES.values() for n in names}
        out.update({k.replace("_", ":"): np.array(v, float) for k, v in kw.items()})
        for g in fusion.WORDS:
            out.setdefault(f"seen:{g}", np.zeros(5))
        for g in fusion.HEARD:
            out.setdefault(f"heard:{g}", np.zeros(5))
        return out

    def test_marks_run_from_shot_edge_to_shot_edge_and_bridge_one_weak_shot(self):
        model = {"violence": flat_model("violence", "see:action"), "sex": flat_model("sex", "nsfw")}
        got = fusion.marks(self.features(see_action=[0, 2, 0, 2, 0], seen_shooting=[0, 3, 0, 2, 0],
                                         heard_gun=[0, 0.6, 0, 0, 0]), self.SHOTS, model, 12000)
        self.assertEqual([(m["category"], m["start_ms"], m["end_ms"], m["level"], m["action"]) for m in got],
                         [("violence", 2000, 9000, 3, "skip")])
        self.assertEqual(got[0]["note"], "Looks like someone shooting, gunshots heard")

    def test_a_long_run_is_cut_at_its_weakest_boundary(self):
        shots_ = [(i * 10000, (i + 1) * 10000) for i in range(12)]
        p = np.full(12, 0.9)
        p[5] = p[6] = 0.4
        own = np.arange(12)
        self.assertEqual(fusion._split(0, 11, p, shots_, 90000, own), [(0, 5), (6, 11)])
        self.assertEqual(fusion._split(0, 11, p, shots_, 0, own), [(0, 11)])
        # Never inside a shot: pieces 4 to 7 are one shot here.
        got = fusion._split(0, 11, p, shots_, 90000, np.array([0, 1, 2, 3, 4, 4, 4, 4, 5, 6, 7, 8]))
        self.assertIn(got[0][1], (3, 7))

    def test_long_shots_are_judged_in_pieces_and_marked_whole(self):
        parts, owner = fusion.pieces([(0, 5000), (5000, 35000), (35000, 40000)])
        self.assertEqual(parts, [(0, 5000), (5000, 15000), (15000, 25000), (25000, 35000), (35000, 40000)])
        self.assertEqual(owner.tolist(), [0, 1, 1, 1, 2])
        model = {"violence": flat_model("violence", "see:action"), "sex": flat_model("sex", "nsfw")}
        got = fusion.marks(self.features(see_action=[0, 0, 3, 0, 0]), parts, model, 40000, owner=owner)
        self.assertEqual([(m["start_ms"], m["end_ms"]) for m in got], [(5000, 35000)])

    def test_more_frames_do_not_raise_a_score(self):
        rng = np.random.default_rng(0)
        usual = {x: [0.0, 1.0] for x in picture.GROUPS}
        g = rng.normal(size=(3000, len(picture.GROUPS))).astype(np.float32)
        few = fusion.shot_features([(0, 1000)] * 1000, np.arange(1000), g[:1000], np.zeros(1000), None, usual)
        many = fusion.shot_features([(0, 1000)] * 1000, np.repeat(np.arange(1000), 3), g, np.zeros(3000), None, usual)
        self.assertLessEqual(many["see:harm"].mean(), few["see:harm"].mean() + 0.05)

    def test_confidence_rises_with_the_evidence_and_stays_below_one(self):
        m = {"confidence": {"bias": 0.5, "any": 0.6, "strong": 0.2}}
        got = [fusion.confidence(m, {"any": a, "strong": s}) for a, s in ((0.6, 0.1), (0.9, 0.5), (0.99, 0.9))]
        self.assertEqual(got, sorted(got))
        self.assertLess(got[-1], 1.0)

    def test_nothing_seen_gives_nothing(self):
        model = {"violence": flat_model("violence", "see:action"), "sex": flat_model("sex", "nsfw")}
        self.assertEqual(fusion.marks(self.features(), self.SHOTS, model, 12000), [])

    def test_shot_features_take_the_best_crops_and_survive_no_sound(self):
        g = np.zeros((4, len(picture.GROUPS)), np.float32)
        g[:, picture.GROUPS.index("gore")] = [1, 3, 5, 7]
        f = fusion.shot_features([(0, 1000), (1000, 2000), (2000, 2500)], np.array([0, 1, 1, 1]), g,
                                 np.zeros(4), None, {x: [0.0, 1.0] for x in picture.GROUPS})
        self.assertEqual(f["see:harm"].tolist(), [1, 5, 1])       # the mean of 3, 5 and 7
        self.assertEqual(f["hear:gunfire"].tolist(), [0, 0, 0])

    def test_neighbours_pull_a_shot_towards_them(self):
        p = fusion.with_neighbours(np.array([0.9, 0.3, 0.9, 0.05, 0.05]), self.SHOTS, 0.35)
        self.assertGreater(p[1], 0.5)
        self.assertLess(p[4], 0.1)

    def test_a_blank_shot_is_never_suggested(self):
        model = {"violence": flat_model("violence", "hear:gunfire"), "sex": flat_model("sex", "nsfw")}
        f = self.features(hear_gunfire=[0, 2, 0, 0, 2])
        f["blank"] = shots_net.blank_shots(self.SHOTS, [False] * 225 + [True] * 75, 25)
        self.assertEqual(f["blank"].tolist(), [False, False, False, False, True])
        self.assertEqual([(m["start_ms"], m["end_ms"]) for m in fusion.marks(f, self.SHOTS, model, 12000)],
                         [(2000, 4000)])

    def test_shipped_weights_match_the_features(self):
        w = fusion.load_weights()
        for cat, names in fusion.FEATURES.items():
            self.assertEqual(tuple(w[cat]["features"]), names)
            for reg in ("any", "strong"):
                self.assertEqual({len(w[cat][reg][k]) for k in ("mean", "scale", "weights")}, {len(names)})


@unittest.skipUnless(helpers.HAVE_FFMPEG, "ffmpeg not installed")
class DecodeTest(unittest.TestCase):
    def test_one_decode_gives_the_same_thumbnails_as_v1_and_the_stills(self):
        fps = 24
        frames = np.concatenate([helpers.textured(fps * 2, 320, 180, s) for s in (1, 2)])
        with tempfile.TemporaryDirectory() as tmp:
            film = helpers.encode(frames, fps, os.path.join(tmp, "a.mp4"))
            info = media.probe(film)
            stills = os.path.join(tmp, "s.mkv")
            both = [(a.copy(), b.copy()) for a, b in pipeline.decode(film, info, fps, stills)]
            gw, gh = shots.grid_size(info.display_aspect)
            old = [f.copy() for _, f in media.iter_frames(film, gw, gh, fps)]
            self.assertEqual(len(both), len(old))
            self.assertLessEqual(max(int(np.abs(a.astype(int) - o).max()) for (a, _), o in zip(both, old)), 2)
            self.assertEqual(both[0][1].shape, (27, 48, 3))
            got = list(pipeline.read_stills(stills))
            self.assertEqual((len(got), got[0].shape[0]), (8, picture.SOURCE_HEIGHT))
            self.assertEqual(len(list(pipeline.decode(film, info, fps, None))), len(old))


V2_READY = model_files.present("transnetv2")
try:
    import onnxruntime  # noqa: F401
except ImportError:
    V2_READY = False


@unittest.skipUnless(V2_READY and helpers.HAVE_FFMPEG, "v2 model files not present (python3 model_files.py --download)")
class V2CommandTest(unittest.TestCase):
    def run_v2(self, tmp, film, *extra):
        out, sh = os.path.join(tmp, "m.json"), os.path.join(tmp, "s.json")
        r = subprocess.run(["python3", "-B", os.path.join(helpers.TOOL, "analyze.py"), "--analyzer", "v2", film,
                            "--media-kind", "movie", "--media-id", "7", "-o", out, "--shots-out", sh, "-q", *extra],
                           capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        with open(out, encoding="utf-8") as f, open(sh, encoding="utf-8") as g:
            return json.load(f), json.load(g), r.stderr

    def test_flash_cut_and_dissolve_without_sound(self):
        fps = 24
        a, b, c = (helpers.textured(fps * 3, 160, 90, s) for s in (3, 11, 6))
        mix = np.linspace(0, 1, fps)[:, None, None, None]
        dissolve = (b[:fps] * (1 - mix) + c[:fps] * mix).astype(np.uint8)
        strobe = helpers.alternate(2, fps, 6, (0, 0, 0), (255, 255, 255), w=160, h=90)
        with tempfile.TemporaryDirectory() as tmp:
            film = helpers.encode(np.concatenate([a, b, dissolve, c, strobe, a]), fps, os.path.join(tmp, "f.mp4"))
            doc, cuts, err = self.run_v2(tmp, film, "--detectors", "flashing,language")
        self.assertEqual(doc["analyzer_version"], "0.2.0")
        self.assertEqual(doc["checked"], ["flashing"])      # no soundtrack, no subtitles
        self.assertIn("NOT CHECKED", err)
        self.assertTrue(any(abs(x - 3000) <= 42 for x in cuts), cuts)
        self.assertTrue(any(6000 < x < 7000 for x in cuts) or any(abs(x - 6000) < 200 for x in cuts), cuts)
        self.assertEqual([m["category"] for m in doc["marks"]], ["flashing"])
        m = doc["marks"][0]
        self.assertLessEqual(m["start_ms"], 10000)
        self.assertGreaterEqual(m["start_ms"], 10000 - 800)
        self.assertLessEqual(m["end_ms"], 12000 + 800)

    def test_v1_options_are_refused(self):
        r = subprocess.run(["python3", "-B", os.path.join(helpers.TOOL, "analyze.py"), "--analyzer", "v2", __file__,
                            "--media-kind", "movie", "--media-id", "7", "-o", "/nonexistent/x", "--word-timing",
                            "estimate"], capture_output=True, text=True)
        self.assertEqual(r.returncode, 2)
        self.assertIn("only for --analyzer v1", r.stderr)


if __name__ == "__main__":
    unittest.main()
