"""The journal makes a re-run skip finished work."""
import os
import tempfile
import unittest

from encbench.journal import Journal


def rec(title="t1", scene=0, arm="a", fp="f1", status="ok", **extra):
    return {"title": title, "scene": scene, "arm": arm, "arm_fp": fp, "status": status, **extra}


class JournalTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.path = os.path.join(self.dir.name, "out", "results.jsonl")

    def test_a_new_process_sees_what_the_last_one_finished(self):
        first = Journal(self.path)
        self.assertFalse(first.is_done("t1", 0, "a", "f1"))
        first.append(rec())
        first.append(rec(scene=1, status="failed"))
        second = Journal(self.path)
        self.assertTrue(second.is_done("t1", 0, "a", "f1"))
        self.assertFalse(second.is_done("t1", 0, "b", "f1"))
        self.assertFalse(second.is_done("t2", 0, "a", "f1"))
        self.assertFalse(second.is_done("t1", 0, "a", "f2"), "a redefined arm runs again")
        self.assertTrue(second.is_done("t1", 1, "a", "f1"), "failures are not retried by default")
        self.assertFalse(second.is_done("t1", 1, "a", "f1", retry_failed=True))
        self.assertTrue(second.is_done("t1", 0, "a", "f1", retry_failed=True))

    def test_a_line_cut_short_by_a_crash_is_ignored(self):
        Journal(self.path).append(rec())
        with open(self.path, "a", encoding="utf-8") as fh:
            fh.write('{"title": "t1", "scene": 1, "arm": "a", "arm_')
        again = Journal(self.path)
        self.assertEqual(len(again.all()), 1)
        again.append(rec(scene=2))
        self.assertEqual(len(Journal(self.path).all()), 2)

    def test_the_latest_record_for_a_key_wins(self):
        j = Journal(self.path)
        j.append(rec(status="failed"))
        j.append(rec(status="ok", video_kbps=5))
        reread = Journal(self.path)
        self.assertEqual(len(reread.all()), 1)
        self.assertEqual(reread.get("t1", 0, "a", "f1")["status"], "ok")


if __name__ == "__main__":
    unittest.main()
