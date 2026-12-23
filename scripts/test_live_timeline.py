"""Offline timeline fixtures. No NAS access or real playback."""
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import live_timeline as live


class TimelineTest(unittest.TestCase):
    def test_untrusted_log_fields_cannot_appear_in_the_timeline(self):
        prefix = "2026-12-12T11:00:03.123456789Z "
        gateway = [
            prefix + '<-- POST /api/iptv/stream/live/24680/grant [user] ua="private device"',
            prefix + "--> GET /api/iptv/stream/live/24680/remux/index.m3u8?t=private 503 15003ms [user]",
            prefix + "--> GET /api/iptv/stream/live/24680/remux/seg?t=private 200 1ms [user]",
            prefix + "--> GET /api/iptv/stream/live/24680/remux/seg?t=private 410 17ms [user]",
            prefix + "--> DELETE /api/iptv/sessions/private 200 3ms [user]",
            prefix + "--> POST /api/auth/login?token=private 401 5ms",
        ]
        worker = [prefix + "iptv::remux: no new segment (stallMs=12000); relaunching ffmpeg in place on the same feed session_id=private"]
        messages = [s for _, s in live.events(gateway, False)] + [s for _, s in live.events(worker, True)]
        self.assertEqual(messages, [
            "grant requested", "playlist HTTP 503 15003ms", "segment HTTP 410 17ms",
            "release HTTP 200 3ms", "worker retry on same feed",
        ])

    def test_history_survives_log_rotation_and_obeys_the_time_filter(self):
        with tempfile.TemporaryDirectory() as d:
            db = Path(d) / "iptv.db"
            with sqlite3.connect(db) as conn:
                self.assertEqual(list(live.history(db, 0)), [])
                schema = Path(__file__).resolve().parents[1] / "crates/iptv/migrations/0013_remux_runs.sql"
                conn.executescript(schema.read_text())
                conn.execute("INSERT INTO remux_runs (ended_ms,lived_ms,outcome,segments,retry_spawned) VALUES (3000,2000,'stall',4,1)")
            rows = list(live.history(db, 2))
            self.assertEqual(len(rows), 1)
            self.assertIn("stall", rows[0][1])
            self.assertIn("retry=1", rows[0][1])
            self.assertIn("provider_sent=- http=-", rows[0][1])
            self.assertEqual(list(live.history(db, 4)), [])
            with sqlite3.connect(db) as conn:
                conn.executescript(schema.with_name("0015_remux_run_provider.sql").read_text())
                conn.execute("INSERT INTO remux_runs (ended_ms,lived_ms,outcome,provider_sent,http_status) VALUES (5000,400,'error','refused',429)")
            self.assertIn("provider_sent=refused http=429", list(live.history(db, 4))[0][1])

    def test_failed_provider_checks_show_what_the_provider_answered(self):
        with tempfile.TemporaryDirectory() as d:
            db = Path(d) / "iptv.db"
            with sqlite3.connect(db) as conn:
                self.assertEqual(list(live.provider_checks(db, 0)), [])
                schema = Path(__file__).resolve().parents[1] / "crates/iptv/migrations/0014_provider_checks.sql"
                conn.executescript(schema.read_text())
                conn.execute("INSERT INTO provider_checks (at_ms,took_ms,cause,http_status,retry_after_s,tried) VALUES (3000,380,'http',429,60,0)")
                conn.execute("INSERT INTO provider_checks (at_ms,took_ms,cause,tried) VALUES (4000,15000,'timeout',1)")
            self.assertEqual([msg for _, msg in live.provider_checks(db, 2)], [
                "provider check failed cause=http http=429 retry_after_s=60 took_ms=380 playback=refused",
                "provider check failed cause=timeout http=- retry_after_s=- took_ms=15000 playback=tried",
            ])
            self.assertEqual(list(live.provider_checks(db, 5)), [])

    def test_provider_backoff_and_catalog_recovery_are_distinct(self):
        prefix = "2026-12-13T12:01:02.234567890Z iptv::sync: "
        log = [prefix + event for event in (
            "episode lookups paused reason=429",
            "no video from this feed; preferring a sibling stream_id=private",
            "resuming interrupted guide refresh",
            "interrupted guide refresh completed programmes=42",
            "feed check sweep failed error=database is locked",
        )]
        self.assertEqual([msg for _, msg in live.events(log, True)], [
            "worker episode lookups paused", "worker trying another feed next", "worker guide recovery started",
            "worker guide recovery finished", "worker idle check failed",
        ])

    def test_start_percentiles_and_stall_rates_overall_and_per_day(self):
        day = 86400000
        runs = [  # ended_ms, lived_ms, first_segment_ms, resumed, outcome
            (1000, 1800000, 2000, 0, "stop"),
            (2000, 900000, 4000, 0, "stall"),
            (3000, 900000, 1500, 1, "stop"),
            (day + 1000, 1800000, 10000, 0, "freeze"),
            (day + 2000, 18000, None, 0, "startup_timeout"),
            (day + 3000, 1782000, 6000, 0, "eof"),
        ]
        with tempfile.TemporaryDirectory() as d:
            db, export = Path(d) / "iptv.db", Path(d) / "export.csv"
            schema = Path(__file__).resolve().parents[1] / "crates/iptv/migrations/0013_remux_runs.sql"
            with sqlite3.connect(db) as conn:
                self.assertEqual(live.summary(live.remux_runs(db)), ["summary overall launches=0"])
                conn.executescript(schema.read_text())
                conn.executemany("INSERT INTO remux_runs (ended_ms,lived_ms,first_segment_ms,resumed,outcome) "
                                 "VALUES (?,?,?,?,?)", runs)
            export.write_text("id,ended_ms,lived_ms,first_segment_ms,segments,resumed,outcome\n" + "".join(
                "%d,%d,%d,%s,0,%d,%s\n" % (i, end, age, "" if first is None else first, resumed, outcome)
                for i, (end, age, first, resumed, outcome) in enumerate(runs)))
            want = [
                "summary overall launches=5 relaunches=1 first_segment_ms_p50=5000 first_segment_ms_p95=9400 "
                "first_listed_ms_p50=- first_listed_ms_p95=- long_probes=0 "
                "started=4 startup_timeouts=1 stalls=2 viewing_hours=2.00 stalls_per_hour=1.00 relaunches_per_hour=0.50",
                "summary 1970-01-01 launches=2 relaunches=1 first_segment_ms_p50=3000 first_segment_ms_p95=3900 "
                "first_listed_ms_p50=- first_listed_ms_p95=- long_probes=0 "
                "started=2 startup_timeouts=0 stalls=1 viewing_hours=1.00 stalls_per_hour=1.00 relaunches_per_hour=1.00",
                "summary 1970-01-02 launches=3 relaunches=0 first_segment_ms_p50=8000 first_segment_ms_p95=9800 "
                "first_listed_ms_p50=- first_listed_ms_p95=- long_probes=0 "
                "started=2 startup_timeouts=1 stalls=1 viewing_hours=1.00 stalls_per_hour=1.00 relaunches_per_hour=0.00",
            ]
            # The database copy and its CSV export score the same.
            self.assertEqual(live.summary(live.remux_runs(db)), want)
            self.assertEqual(live.summary(live.remux_runs(export)), want)
            self.assertEqual(live.summary(live.remux_runs(export, 86400)), ["summary overall " + want[2][19:], want[2]])
            cli = subprocess.run([sys.executable, "-B", live.__file__, "--remux-runs", str(export)],
                                 capture_output=True, text=True)
            self.assertEqual((cli.returncode, cli.stdout.splitlines()), (0, want))
            bad = subprocess.run([sys.executable, "-B", live.__file__, "--remux-runs", str(Path(d) / "missing.csv")],
                                 capture_output=True, text=True)
            self.assertEqual((bad.returncode, bad.stdout), (1, ""))

    def test_listed_time_is_scored_after_the_upgrade_and_repeated_probes_apart(self):
        folder = Path(__file__).resolve().parents[1] / "crates/iptv/migrations"
        with tempfile.TemporaryDirectory() as d:
            db = Path(d) / "iptv.db"
            with sqlite3.connect(db) as conn:
                for name in ("0013_remux_runs", "0015_remux_run_provider"):
                    conn.executescript((folder / (name + ".sql")).read_text())
                conn.execute("INSERT INTO remux_runs (ended_ms,lived_ms,first_segment_ms,outcome,provider_sent) "
                             "VALUES (1000,3600000,10000,'stop','video')")
                conn.executescript((folder / "0016_remux_run_start.sql").read_text())
                conn.executemany("INSERT INTO remux_runs (ended_ms,lived_ms,first_segment_ms,first_listed_ms,outcome) "
                                 "VALUES (?,?,?,?,?)", [(2000, 1500, None, None, "probe"), (3000, 0, 1200, 2200, "film")])
                self.assertEqual(conn.execute("SELECT id,first_segment_ms,provider_sent FROM remux_runs").fetchone(),
                                 (1, 10000, "video"))
            line = live.summary(live.remux_runs(db))[0]
            self.assertIn("launches=2 relaunches=0 first_segment_ms_p50=5600", line)
            self.assertIn("first_listed_ms_p50=2200 first_listed_ms_p95=2200 long_probes=1", line)

    def test_window_keeps_duration_and_timestamp_support(self):
        self.assertEqual(live.cutoff("1h30m", 6000), 600)
        self.assertEqual(live.cutoff("2026-12-13T00:00:00Z", 0), 1797120000)
        with self.assertRaises(ValueError):
            live.cutoff("1h;echo", 0)
