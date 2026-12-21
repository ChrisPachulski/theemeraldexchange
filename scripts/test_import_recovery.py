import contextlib
import io
import json
from pathlib import Path
from types import SimpleNamespace
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import import_recovery as recovery


class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.row = dict(
            id=21,
            downloadId="job",
            title="Show.S01E02.The.Way.Home.1080p.WEB",
            trackedDownloadState="importBlocked",
            status="completed",
            protocol="usenet",
            downloadClient="SABnzbd",
            seriesId=2,
            episodeId=9,
            series={"title": "Show"},
            statusMessages=[dict(messages=["release was matched to series by ID"])],
        )
        self.media = dict(height=1080, audio=["eng"], channels=2, seconds=1300)

    def test_title_overrides_release_number(self):
        eps = [dict(title="The Way Home!", id=44), dict(title="Something Else", id=9)]
        self.assertEqual(recovery.match_episode(self.row["title"], eps)["id"], 44)
        self.assertIsNone(recovery.match_episode(self.row["title"], eps + eps))
        self.assertIsNone(recovery.match_episode("Show.S01E02.1080p.WEB", eps))

    def test_quality_and_audio(self):
        decide = recovery.action
        self.assertEqual(decide(self.media, self.media), "keep")
        self.assertEqual(decide(self.media, dict(self.media, height=480)), "upgrade")
        for changes in [
            dict(height=480, audio=["eng", "jpn"]),
            dict(seconds=300),
            dict(audio=["und"]),
            dict(height=480, channels=6),
        ]:
            self.assertEqual(decide(self.media, dict(self.media, **changes)), "review")

    def test_shared_download_or_changed_state(self):
        for rows in [[self.row, self.row], [dict(self.row, status="downloading")], []]:
            with patch.object(recovery, "queue", return_value=rows), self.assertRaises(ValueError):
                recovery.perform("sonarr", self.row, dict(action="keep"))

    def test_ignore_only_after_verification(self):
        with (
            patch.object(recovery, "queue", return_value=[self.row]),
            patch.object(recovery, "request", return_value={"episodeFileId": 7}) as api,
            patch.object(recovery, "source", return_value=Path("/file")),
        ):
            recovery.perform(
                "sonarr", self.row, dict(action="keep", episode=44, previous=7, path="/file")
            )
            api.assert_called_with(
                "sonarr",
                "queue/21?removeFromClient=false&blocklist=false&skipRedownload=true",
                "DELETE",
            )

    def test_failed_upgrade_does_not_ignore(self):
        with (
            patch.object(recovery, "queue", return_value=[self.row]),
            patch.object(recovery, "request", return_value={"episodeFileId": 7}) as api,
            patch.object(recovery, "source", return_value=Path("/file")),
            patch.object(recovery, "upgrade", side_effect=RuntimeError),
            self.assertRaises(RuntimeError),
        ):
            recovery.perform(
                "sonarr", self.row, dict(action="upgrade", episode=44, previous=7, path="/file")
            )
        self.assertEqual(api.call_count, 1)

    def test_no_untrusted_path(self):
        for path in ("/etc/passwd", "/data/../x"):
            with self.assertRaises(ValueError):
                recovery.local(path)

    def test_pending_and_retry_budget(self):
        row = dict(self.row, trackedDownloadState="importPending", statusMessages=[])
        with (
            TemporaryDirectory() as tmp,
            patch.object(recovery, "queue", return_value=[row]),
            patch.object(recovery, "perform") as perform,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            args = SimpleNamespace(
                state=Path(tmp), service="radarr", apply=False, only=None, limit=8
            )
            recovery.run(args)
            perform.assert_not_called()
            self.assertFalse((args.state / "state.json").exists())
            args.apply = True
            for now, n in [(0, 0), (599, 0), (600, 1), (1200, 2), (2999, 2), (3000, 3), (11000, 3)]:
                with patch.object(recovery.time, "time", return_value=now):
                    recovery.run(args)
                    self.assertEqual(perform.call_count, n)
            self.assertEqual(
                json.loads((args.state / "activity.jsonl").read_text().splitlines()[-1])["action"],
                "review",
            )

    def test_non_media_errors_are_not_corruption(self):
        with patch.object(
            recovery.subprocess,
            "run",
            return_value=SimpleNamespace(returncode=1, stderr=b"Input/output error"),
        ):
            self.assertFalse(recovery.corrupt("radarr", "/file"))

    def test_review_unknown_errors(self):
        row = dict(self.row, statusMessages=[dict(messages=["permission denied"])])
        for service in recovery.BASE:
            self.assertEqual(recovery.plan(service, row, {})["action"], "review")
