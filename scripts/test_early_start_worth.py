from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import early_start_worth as worth

DAY = worth.DAY_MS


def run(day, hour, minutes, outcome="stop", channel=None, first=10_000, resumed=0):
    end = day * DAY + hour * 3_600_000 + minutes * 60_000
    return {"ended_ms": end, "lived_ms": minutes * 60_000, "first_segment_ms": first,
            "first_listed_ms": None, "resumed": resumed, "outcome": outcome, "channel": channel}


class EarlyStartWorth(unittest.TestCase):
    def test_a_steady_household_gets_a_yes(self):
        rows = [run(d, h, 30) for d in range(7) for h in range(8, 20)]
        rows[5]["outcome"] = "stall"
        out = worth.report(rows)
        self.assertEqual(out[-1], "ANSWER: YES")
        self.assertIn("household: 84 starts, 1 of them ended by a fault", out)
        # 84 starts x 1.4 s against one fault x 2.7 s.
        self.assertTrue(any("more than 43.6 times" in line for line in out), out)

    def test_faults_on_most_starts_get_a_no(self):
        rows = [run(d, h, 30, "stall" if h % 4 else "stop") for d in range(7) for h in range(8, 20)]
        out = worth.report(rows)
        self.assertTrue(out[-1].startswith("ANSWER: NO. At worst"), out)
        self.assertTrue(any(line.startswith("  web") and line.endswith("YES") for line in out), out)
        self.assertTrue(any(line.startswith("  Apple TV") and line.endswith("NO") for line in out), out)

    def test_too_little_data_is_a_no_not_yet(self):
        self.assertIn("not yet", worth.report([run(0, 8, 30)] * 3)[-1])
        self.assertIn("no launch", worth.report([])[-1])

    def test_only_launches_that_played_for_a_viewer_count(self):
        rows = [run(0, 8, 30), run(0, 9, 5, resumed=1), run(0, 10, 1, "startup_timeout", first=None),
                run(0, 11, 1, "reencode"), {**run(0, 12, 0, "eof"), "lived_ms": 9_000}]
        self.assertEqual(worth.played(rows), rows[:1])

    def test_a_start_saves_no_more_than_it_took(self):
        saved, _ = worth.weigh([run(0, 8, 30, first=1_000)], "web")
        self.assertEqual(saved, [1.0, 1.0])

    def test_a_named_channel_earns_loses_and_regains_its_early_start(self):
        rows = [run(0, 8, 15, channel="7"), run(0, 9, 5, channel="7"), run(1, 8, 5, "eof", channel="7"),
                run(1, 9, 5, channel="7"), run(2, 9, 5, channel="7"), run(3, 9, 5, channel="7")]
        # The first earns it; the fault's day and the next are full starts.
        self.assertEqual(worth.earned(rows), [rows[1], rows[2], rows[5]])
        out = worth.report(rows)
        self.assertIn("channel 7: 3 starts, 1 of them ended by a fault", out)
        self.assertIn("3 of 6 starts would have been early ones.", out)

    def test_the_command_reads_an_export(self):
        with tempfile.TemporaryDirectory() as d:
            export = Path(d) / "remux-runs.csv"
            export.write_text("id,ended_ms,lived_ms,first_segment_ms,segments,resumed,outcome\n" + "".join(
                f"{i},{i * 7_200_000},1800000,10000,900,0,stop\n" for i in range(1, 85)))
            cli = subprocess.run([sys.executable, "-B", worth.__file__, str(export)], capture_output=True, text=True)
            self.assertEqual((cli.returncode, cli.stdout.splitlines()[-1]), (0, "ANSWER: YES"), cli.stderr)
            bad = subprocess.run([sys.executable, "-B", worth.__file__, str(Path(d) / "none.csv")],
                                 capture_output=True, text=True)
            self.assertEqual((bad.returncode, bad.stdout), (1, ""))


if __name__ == "__main__":
    unittest.main()
