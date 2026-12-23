"""Automatic title picking from media.db, and the one results file."""
import json
import os
import sqlite3
import tempfile
import unittest

from encbench import titles


def make_db(path, rows):
    con = sqlite3.connect(path)
    con.execute(
        "CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, container TEXT,"
        " size_bytes INTEGER, duration_secs INTEGER, video_codec TEXT, video_height INTEGER,"
        " video_profile TEXT, video_codec_tag TEXT, hdr_format TEXT, audio_tracks_json TEXT)"
    )
    con.executemany(
        "INSERT INTO media_files (path, container, size_bytes, duration_secs, video_codec,"
        " video_height, video_profile, hdr_format, audio_tracks_json)"
        " VALUES (?, 'matroska', 1000000000, ?, ?, ?, 'Main', ?, '[]')",
        rows,
    )
    con.commit()
    con.close()


class PickTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.db = os.path.join(self.dir.name, "media.db")
        rows = []
        for i in range(8):
            rows.append((f"/media/hdr{i}.mkv", 6000, "hevc", 2160, "HDR10"))
            rows.append((f"/media/dv{i}.mkv", 6000, "hevc", 2160, "Dolby Vision P8"))
            rows.append((f"/media/sdr{i}.mkv", 6000, "hevc", 1080, None))
            rows.append((f"/media/h264-{i}.mp4", 6000, "h264", 1080, None))
        rows.append(("/media/short.mkv", 120, "hevc", 1080, None))
        rows.append(("/media/song.flac", 6000, None, None, None))
        rows.append(("/media/lonely-av1.mkv", 6000, "av1", 1080, None))
        make_db(self.db, rows)

    def pick(self, seed=1, **kw):
        rows = titles.read_candidates(self.db)
        return titles.pick(rows, lambda r: r["video_codec"] != "h264", seed=seed,
                           exists=lambda p: True, **kw)

    def test_database_is_read_without_touching_it(self):
        before = (os.path.getsize(self.db), sorted(os.listdir(self.dir.name)))
        os.chmod(self.db, 0o444)
        rows = titles.read_candidates(self.db)
        self.assertEqual(len(rows), 33, "audio-only and short files are left out")
        self.assertEqual((os.path.getsize(self.db), sorted(os.listdir(self.dir.name))), before)

    def test_lists_are_disjoint_seeded_and_only_reencoded_titles(self):
        tuning, sealed = self.pick()
        self.assertEqual((tuning, sealed), self.pick(), "same seed, same lists")
        self.assertNotEqual((tuning, sealed), self.pick(seed=2))
        paths = [p for p, _ in tuning + sealed]
        self.assertEqual(len(paths), len(set(paths)))
        self.assertFalse({p for p, _ in tuning} & {p for p, _ in sealed})
        self.assertFalse([p for p in paths if "h264" in p], "copy-able titles are never picked")
        self.assertNotIn("/media/short.mkv", paths)

    def test_classes_come_from_what_the_database_knows(self):
        tuning, sealed = self.pick()
        classes = [k for _, k in tuning]
        self.assertEqual(classes[:4], ["dolby vision", "dolby vision", "hdr", "hdr"])
        self.assertIn("sdr hevc 1080p", classes)
        self.assertIn("sdr av1 1080p", classes, "a class of one goes to tuning")
        self.assertEqual(sorted(k for _, k in sealed),
                         ["dolby vision", "hdr", "sdr hevc 1080p"])
        for klass in classes:
            for guess in ("grain", "animation", "sport", "dark"):
                self.assertNotIn(guess, klass, "content is never guessed")

    def test_caps_and_missing_files(self):
        tuning, sealed = self.pick(max_tune=3, max_sealed=1)
        self.assertEqual((len(tuning), len(sealed)), (3, 1))
        rows = titles.read_candidates(self.db)
        tuning, _ = titles.pick(rows, lambda r: True, exists=lambda p: "hdr3" in p)
        self.assertEqual(tuning, [("/media/hdr3.mkv", "hdr")])

    def test_written_files_are_private_and_parse_back(self):
        from encbench import runner
        path = os.path.join(self.dir.name, "titles.tsv")
        tuning, _ = self.pick()
        titles.write_titles(path, tuning, "tuning titles, seed 1")
        self.assertEqual(os.stat(path).st_mode & 0o777, 0o600)
        self.assertEqual(runner.read_titles(path), tuning)


class BundleTest(unittest.TestCase):
    def test_one_file_with_parts_summary_and_grades_and_no_paths(self):
        with tempfile.TemporaryDirectory() as out:
            os.makedirs(os.path.join(out, "private"))
            with open(os.path.join(out, "summary.json"), "w", encoding="utf-8") as fh:
                json.dump({"titles": {"abc123": {"class": "hdr"}}}, fh)
            with open(os.path.join(out, "grade-evening.json"), "w", encoding="utf-8") as fh:
                json.dump({"complete": False, "classes": {}}, fh)
            with open(os.path.join(out, "private", "title-map.json"), "w",
                      encoding="utf-8") as fh:
                json.dump({"salt": "00", "titles": {"abc123": {"path": "/media/Film/f.mkv"}}}, fh)
            doc = json.loads(titles.bundle(out, {"baseline": "ok", "sweep": "stopped-early"}))
            self.assertEqual(doc["parts"], {"baseline": "ok", "sweep": "stopped-early"})
            self.assertEqual(doc["grades"]["evening"]["complete"], False)
            self.assertIn("abc123", doc["summary"]["titles"])
            # A leak anywhere in the inputs stops the file from being written.
            with open(os.path.join(out, "summary.json"), "w", encoding="utf-8") as fh:
                json.dump({"oops": "error opening f.mkv"}, fh)
            with self.assertRaises(ValueError):
                titles.bundle(out)

    def test_the_predictor_totals_are_carried_along(self):
        with tempfile.TemporaryDirectory() as out:
            with open(os.path.join(out, "predictor.json"), "w", encoding="utf-8") as fh:
                json.dump({"status": "ok", "held_out": []}, fh)
            doc = json.loads(titles.bundle(out, {"predictor": "ok"}))
        self.assertEqual(doc["predictor"], {"status": "ok", "held_out": []})

    def test_an_evening_with_no_results_still_reports_its_parts(self):
        with tempfile.TemporaryDirectory() as out:
            doc = json.loads(titles.bundle(out, {"baseline": "failed-1"}))
            self.assertEqual(doc, {"parts": {"baseline": "failed-1"}, "summary": None,
                                   "grades": {}, "predictor": None,
                               "hevc_vs_h264": {"tuning": None, "sealed": None}})


if __name__ == "__main__":
    unittest.main()
