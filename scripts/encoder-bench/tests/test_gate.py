"""The yield gate, with every probe mocked."""
import datetime
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from encbench import gate


class FakeWorld:
    def __init__(self):
        self.now = 1000.0
        self.naps = []
        self.active = [0]
        self.load = [0.5]
        self.procs = set()
        self.cpu = [(0, 0)]
        self.logs = []

    def sleep(self, secs):
        self.naps.append(secs)
        self.now += secs

    def pop(self, seq):
        return seq.pop(0) if len(seq) > 1 else seq[0]

    def gate(self, **kw):
        def active(_url):
            value = self.pop(self.active)
            if isinstance(value, Exception):
                raise value
            return value

        return gate.YieldGate(
            sleep=self.sleep, clock=lambda: self.now,
            loadavg=lambda: self.pop(self.load),
            cpu_times=lambda: self.pop(self.cpu),
            active_sessions=active,
            process_check=lambda name: name in self.procs,
            log=self.logs.append, **kw,
        )


class GateTest(unittest.TestCase):
    def test_quiet_box_goes_straight_through(self):
        w = FakeWorld()
        g = w.gate(health_url="http://localhost/health", max_load=4.0)
        self.assertEqual(g.busy_reasons(), [])
        self.assertTrue(g.wait_until_clear())
        self.assertEqual(w.naps, [])

    def test_waits_while_a_session_is_active_then_proceeds(self):
        w = FakeWorld()
        w.active = [2, 1, 0]
        g = w.gate(health_url="http://localhost/health", retry_secs=30)
        self.assertTrue(g.wait_until_clear())
        self.assertEqual(w.naps, [30, 30])
        self.assertEqual(g.waited_secs, 60)
        self.assertIn("2 active session", w.logs[0])

    def test_unreadable_health_counts_as_busy(self):
        w = FakeWorld()
        w.active = [OSError("refused"), 0]
        g = w.gate(health_url="http://localhost/health")
        self.assertTrue(g.wait_until_clear())
        self.assertEqual(len(w.naps), 1)
        self.assertIn("unreadable", w.logs[0])

    def test_no_health_url_means_no_session_check(self):
        w = FakeWorld()
        w.active = [OSError("would fail")]
        self.assertEqual(w.gate().busy_reasons(), [])

    def test_load_and_named_process_block(self):
        w = FakeWorld()
        w.load = [5.5]
        w.procs = {"Plex Transcoder"}
        reasons = w.gate(max_load=4.0, process_names=["Plex Transcoder"]).busy_reasons()
        self.assertEqual(len(reasons), 2)
        self.assertIn("Plex Transcoder", reasons[0])
        self.assertIn("load 5.50", reasons[1])

    def test_plex_sessions_block_and_the_mid_step_check_skips_load(self):
        w = FakeWorld()
        w.load = [99.0]
        seen = []

        def plex(url, token):
            seen.append((url, token))
            return 1

        g = gate.YieldGate(plex_url="http://127.0.0.1:32400", plex_token="t0ken",
                           max_load=4.0, plex_sessions=plex, loadavg=lambda: 99.0)
        self.assertEqual(g.preempt_reasons(), ["Plex has 1 active session(s)"])
        self.assertEqual(len(g.busy_reasons()), 2, "load only counts between steps")
        self.assertEqual(seen[0], ("http://127.0.0.1:32400", "t0ken"))
        self.assertNotIn("t0ken", " ".join(g.busy_reasons()))
        # No token: Plex playback (direct play included) is simply not checked.
        self.assertEqual(gate.YieldGate(plex_url="http://x", plex_sessions=plex)
                         .preempt_reasons(), [])

        def broken(url, token):
            raise OSError("refused")

        g = gate.YieldGate(plex_url="http://x", plex_token="t", plex_sessions=broken)
        self.assertIn("unreadable", g.preempt_reasons()[0])

    def test_cpu_busy_fraction_is_sampled_over_an_interval(self):
        w = FakeWorld()
        w.cpu = [(100, 1000), (190, 1100)]  # 90% of the interval busy
        g = w.gate(max_cpu_busy=0.5, cpu_sample_secs=1)
        self.assertIn("cpu 90% busy", g.busy_reasons()[0])
        w.cpu = [(100, 1000), (120, 1100)]
        self.assertEqual(g.busy_reasons(), [])

    def test_gives_up_at_the_deadline_without_touching_anything(self):
        w = FakeWorld()
        w.active = [1]
        g = w.gate(health_url="http://localhost/health", retry_secs=30)
        self.assertFalse(g.wait_until_clear(deadline=w.now + 70))
        self.assertEqual(w.naps, [30, 30, 10], "the last nap is cut to the window end")
        self.assertFalse(g.wait_until_clear(deadline=w.now - 1))

    def test_parse_until_rolls_to_tomorrow_and_refuses_a_long_window(self):
        now = datetime.datetime(2026, 1, 5, 22, 30)
        self.assertEqual(
            datetime.datetime.fromtimestamp(gate.parse_until("23:45", now)),
            datetime.datetime(2026, 1, 5, 23, 45),
        )
        self.assertEqual(
            datetime.datetime.fromtimestamp(gate.parse_until("01:00", now)),
            datetime.datetime(2026, 1, 6, 1, 0),
        )
        with self.assertRaises(ValueError):
            gate.parse_until("21:00", now)  # 22.5 h away: a typo or another timezone


class ProcessTest(unittest.TestCase):
    """Match the program's basename in a Linux process table."""

    def test_only_argv_zero_matches_even_when_a_process_disappears(self):
        name = "Plex Transcoder Test"
        with tempfile.TemporaryDirectory() as proc:
            for pid, program in [(0, "sh"), (1, name), (2, None), (3, "other")]:
                entry = Path(proc, str(os.getpid() + pid))
                entry.mkdir()
                if program:
                    entry.joinpath("cmdline").write_bytes(
                        f"/usr/bin/{program}\0--yield-on-process\0{name}\0".encode()
                    )
            self.assertTrue(gate.process_running(name, proc))
            Path(proc, str(os.getpid() + 1), "cmdline").unlink()
            self.assertFalse(gate.process_running(name, proc))
            self.assertFalse(gate.process_running("sh", proc))

    @unittest.skipUnless(Path("/proc/self/cmdline").is_file(), "requires live Linux procfs")
    def test_a_command_line_that_mentions_the_name_is_not_it(self):
        name = "Plex Transcoder Test"
        proc = subprocess.Popen(["sh", "-c", "read x", "--yield-on-process", name], stdin=subprocess.PIPE)
        try:
            self.assertFalse(gate.process_running(name))
        finally:
            proc.kill()
            proc.communicate()
        # A shell waiting on its stdin, started under that name. Not a
        # renamed `sleep`: where coreutils is one multi-call binary, that
        # exits at once.
        proc = subprocess.Popen([f"/usr/lib/plexmediaserver/{name}", "-c", "read x"],
                                executable="/bin/sh", stdin=subprocess.PIPE)
        try:
            self.assertTrue(gate.process_running(name))
        finally:
            proc.kill()
            proc.communicate()
        self.assertFalse(gate.process_running(name))


if __name__ == "__main__":
    unittest.main()
