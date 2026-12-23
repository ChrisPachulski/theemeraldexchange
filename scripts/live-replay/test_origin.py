import http.client
import json
import os
import socket
import sys
import tempfile
import threading
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402
import origin  # noqa: E402
import record  # noqa: E402
import tslib  # noqa: E402
from test_tslib import VPID, stream  # noqa: E402


def cap(data, reads, end="cut", status=200, end_ms=None, **meta):
    m = {"label": meta.pop("label", "t"), "faults": meta.pop("faults", []), "end": end,
         "response": {"status": status, "headers": {"content-type": "video/mp2t"}}}
    if end_ms is not None:
        m["end_ms"] = end_ms
    elif reads:
        m["end_ms"] = reads[-1][0]
    return capture.Capture(bytes(data), reads, m)


class Rig:
    """An origin on a free port for one test."""

    def __init__(self, caps, pace=("recorded", 0.0), **kw):
        streams = {sid: origin.Stream(sid, c, pace) for sid, c in caps.items()}
        self.srv = origin.Origin(("127.0.0.1", 0), streams, hold_s=kw.pop("hold_s", 5.0), **kw)
        self.port = self.srv.server_address[1]
        self.thread = threading.Thread(target=self.srv.serve_forever, kwargs={"poll_interval": 0.02},
                                       daemon=True)
        self.thread.start()

    def close(self):
        self.srv.shutdown()
        self.srv.server_close()

    def get(self, path):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        c.request("GET", path)
        return c, c.getresponse()

    def arrivals(self, path, idle=1.0, total=10.0):
        """(status, [(seconds, bytes)], how it ended) reading the raw socket."""
        s = socket.create_connection(("127.0.0.1", self.port), timeout=5)
        t0 = time.monotonic()
        s.sendall(("GET %s HTTP/1.1\r\nHost: x\r\n\r\n" % path).encode())
        buf, got, end, head = b"", [], "eof", None
        s.settimeout(idle)
        while time.monotonic() - t0 < total:
            try:
                chunk = s.recv(65536)
            except socket.timeout:
                end = "silent"
                break
            if not chunk:
                break
            if head is None:
                buf += chunk
                if b"\r\n\r\n" not in buf:
                    continue
                head, chunk = buf.split(b"\r\n\r\n", 1)
                if not chunk:
                    continue
            got.append((time.monotonic() - t0, chunk))
        s.close()
        status = int(head.split(b" ")[1]) if head else 0
        return status, got, end


DATA = bytes(stream(60))  # 120 packets
N = len(DATA)
THIRD = (N // 3 // 188) * 188
READS = [(0.0, 0, THIRD), (150.0, THIRD, THIRD), (700.0, 2 * THIRD, N - 2 * THIRD)]


class Pacing(unittest.TestCase):
    def setUp(self):
        self.rig = None

    def tearDown(self):
        if self.rig:
            self.rig.close()

    def test_bytes_arrive_exact_and_on_the_recorded_clock(self):
        self.rig = Rig({"7": cap(DATA, READS, end="closed")})
        status, got, end = self.rig.arrivals("/live/u/p/7.ts")
        self.assertEqual(status, 200)
        self.assertEqual(b"".join(c for _t, c in got), DATA)
        self.assertEqual(end, "eof")
        first = {}
        pos = 0
        for t, chunk in got:
            for i, (_ms, off, _ln) in enumerate(READS):
                if pos <= off < pos + len(chunk):
                    first[i] = t
            pos += len(chunk)
        self.assertLess(first[0], 0.12)
        self.assertGreaterEqual(first[1], 0.14)
        self.assertLess(first[1], 0.40)
        self.assertGreaterEqual(first[2], 0.69, "the 550 ms pause is replayed")
        self.assertLess(first[2], 1.0)

    def test_each_connection_replays_from_the_start(self):
        self.rig = Rig({"7": cap(DATA, READS, end="closed")})
        _s, a, _e = self.rig.arrivals("/live/u/p/7.ts")
        _s, b, _e = self.rig.arrivals("/live/other/creds/7.ts")
        self.assertEqual(b"".join(c for _t, c in a), DATA)
        self.assertEqual(b"".join(c for _t, c in b), DATA)

    def test_half_open_goes_silent_but_stays_open(self):
        self.rig = Rig({"8": cap(DATA, READS[:2], end="half-open", end_ms=150.0)})
        status, got, end = self.rig.arrivals("/live/u/p/8.ts", idle=1.2)
        self.assertEqual(status, 200)
        self.assertEqual(b"".join(c for _t, c in got), DATA[:2 * THIRD])
        self.assertEqual(end, "silent", "no FIN: the reader times out instead")

    def test_close_waits_for_the_recorded_end(self):
        self.rig = Rig({"9": cap(DATA, READS[:1], end="closed", end_ms=600.0)})
        t0 = time.monotonic()
        _status, got, end = self.rig.arrivals("/live/u/p/9.ts", idle=2.0)
        took = time.monotonic() - t0
        self.assertEqual(end, "eof")
        self.assertEqual(len(b"".join(c for _t, c in got)), THIRD)
        self.assertGreaterEqual(took, 0.58)
        self.assertLess(took, 1.2)

    def test_http_error_status_is_replayed(self):
        self.rig = Rig({"5": cap(b"", [], end="closed", status=403, end_ms=0.0)})
        c, r = self.rig.get("/live/u/p/5.ts")
        self.assertEqual(r.status, 403)
        self.assertEqual(r.read(), b"")
        c.close()

    def test_empty_200_then_close(self):
        self.rig = Rig({"6": cap(b"", [], end="closed", end_ms=200.0)})
        status, got, end = self.rig.arrivals("/live/u/p/6.ts")
        self.assertEqual((status, got, end), (200, [], "eof"))

    def test_url_shape_and_listing(self):
        self.rig = Rig({"7": cap(DATA, READS, end="closed", label="clean", faults=["pts-wrap"])})
        for path in ("/live/u/p/404.ts", "/live/u/7.ts", "/live/u/p/7.m3u8", "/7.ts", "/"):
            c, r = self.rig.get(path)
            self.assertEqual(r.status, 404, path)
            r.read()
            c.close()
        c, r = self.rig.get("/__captures")
        body = json.loads(r.read())
        c.close()
        self.assertEqual(r.getheader("Content-Type"), "application/json")
        self.assertEqual(body["7"]["label"], "clean")
        self.assertEqual(body["7"]["faults"], ["pts-wrap"])
        self.assertEqual(body["7"]["end"], "closed")

    def test_client_leaving_frees_the_connection(self):
        self.rig = Rig({"8": cap(DATA, READS[:1], end="half-open", end_ms=0.0)}, hold_s=30.0)
        s = socket.create_connection(("127.0.0.1", self.rig.port), timeout=5)
        s.sendall(b"GET /live/u/p/8.ts HTTP/1.1\r\n\r\n")
        time.sleep(0.3)
        s.close()
        deadline = time.monotonic() + 3
        while threading.active_count() > 2 and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertLessEqual(threading.active_count(), 2, "handler thread ended")

    def test_loop_replays_with_a_continuous_clock(self):
        data = bytes(stream(10, step=9000))  # 1 s of media, PCR every 100 ms
        reads = [(0.0, 0, len(data))]
        self.rig = Rig({"3": cap(data, reads, end="cut", end_ms=100.0)}, loop=True)
        st = self.rig.srv.streams["3"]
        self.assertEqual(st.lap_ticks, 90000)
        s = socket.create_connection(("127.0.0.1", self.rig.port), timeout=5)
        s.sendall(b"GET /live/u/p/3.ts HTTP/1.1\r\n\r\n")
        buf = b""
        while len(buf) < 3 * len(data) + 400:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
        s.close()
        body = bytearray(buf.split(b"\r\n\r\n", 1)[1][:3 * len(data)])
        self.assertEqual(body[:len(data)], data)
        dts = [d for _i, _p, d in tslib.stamps(body, VPID)]
        self.assertEqual(dts, [dts[0] + i * 9000 for i in range(30)], "no jump at the lap seam")

    def test_cut_without_loop_closes(self):
        self.rig = Rig({"3": cap(DATA, READS[:1], end="cut", end_ms=0.0)})
        _s, got, end = self.rig.arrivals("/live/u/p/3.ts")
        self.assertEqual(end, "eof")

    def test_live_clock_joins_where_the_feed_is_now(self):
        reads = [(i * 100.0, i * 188 * 2, 188 * 2) for i in range(60)]  # 6 s, 2 packets per 100 ms
        self.rig = Rig({"4": cap(DATA, reads, end="closed")}, live_clock=True)
        time.sleep(1.0)
        elapsed = time.monotonic() - self.rig.srv.started
        _s, got, _e = self.rig.arrivals("/live/u/p/4.ts", idle=0.5, total=0.6)
        body = b"".join(c for _t, c in got)
        self.assertTrue(body)
        at = DATA.find(body[:376])
        self.assertEqual(at % 188, 0)
        joined_ms = at / 376 * 100.0
        self.assertGreaterEqual(joined_ms, elapsed * 1000 - 150)
        self.assertLess(joined_ms, elapsed * 1000 + 400)
        self.assertEqual(body, DATA[at:at + len(body)])


class Schedules(unittest.TestCase):
    def test_pace_argument(self):
        self.assertEqual(origin.parse_pace("recorded"), ("recorded", 0.0))
        self.assertEqual(origin.parse_pace("realtime"), ("realtime", 0.0))
        self.assertEqual(origin.parse_pace("burst8"), ("burst", 8.0))
        self.assertEqual(origin.parse_pace("burst2.5"), ("burst", 2.5))
        for bad in ("burst", "burst0", "fast", "burst-1"):
            with self.assertRaises(Exception):
                origin.parse_pace(bad)

    def test_burst_sends_the_first_n_seconds_at_once(self):
        reads = [(i * 1000.0, i * 10, 10) for i in range(10)]
        c = cap(b"x" * 100, reads, end_ms=9500.0)
        out, end_ms = origin.schedule(c, ("burst", 4.0))
        self.assertEqual([t for t, _o, _l in out], [0, 0, 0, 0, 0, 1000, 2000, 3000, 4000, 5000])
        self.assertEqual([(o, ln) for _t, o, ln in out], [(o, ln) for _t, o, ln in reads])
        self.assertEqual(end_ms, 5500.0)

    def test_recorded_is_untouched(self):
        c = cap(DATA, READS, end_ms=900.0)
        self.assertEqual(origin.schedule(c, ("recorded", 0.0)), (READS, 900.0))

    def test_realtime_follows_pcr_not_the_recording(self):
        data = bytes(stream(100, step=3600))  # 4 s of media
        c = cap(data, [(0.0, 0, len(data))], end_ms=0.0)  # recorded as one burst
        out, _end = origin.schedule(c, ("realtime", 0.0))
        self.assertGreater(len(out), 50)
        self.assertAlmostEqual(out[-1][0], 3980.0, delta=30)
        self.assertEqual(sum(r[2] for r in out), len(data))
        self.assertTrue(all(b[0] >= a[0] for a, b in zip(out, out[1:])))

    def test_realtime_without_pcr_spreads_evenly(self):
        c = cap(b"z" * 100000, [(0.0, 0, 100000)], end_ms=2000.0)
        out, _end = origin.schedule(c, ("realtime", 0.0))
        self.assertAlmostEqual(out[-1][0], 2000.0)
        self.assertAlmostEqual(out[len(out) // 2][0], 1000.0, delta=120)

    def test_live_position(self):
        reads = [(i * 100.0, i * 188, 188) for i in range(50)]  # 5 s
        self.assertEqual(origin.live_position(reads, 5000.0, 0.0, False, True), (0, 0, 0, 0.0))
        self.assertEqual(origin.live_position(reads, 5000.0, 1230.0, False, True)[:3], (0, 13, 13 * 188))
        self.assertIsNone(origin.live_position(reads, 5000.0, 5000.0, False, True))
        self.assertEqual(origin.live_position(reads, 5000.0, 12230.0, True, True)[:3], (2, 23, 23 * 188))
        ragged = [(0.0, 0, 100), (100.0, 100, 300)]
        self.assertEqual(origin.live_position(ragged, 500.0, 50.0, False, True)[:3], (0, 1, 188))
        self.assertEqual(origin.live_position(ragged, 500.0, 50.0, False, False)[:3], (0, 1, 100))


class Recorder(unittest.TestCase):
    """record.py against the local origin: the only feed it is tested on."""

    def setUp(self):
        self.rig = None

    def tearDown(self):
        if self.rig:
            self.rig.close()

    def url(self, sid):
        return "http://127.0.0.1:%d/live/alice/hunter22/%s.ts" % (self.rig.port, sid)

    def test_records_bytes_timing_and_close(self):
        self.rig = Rig({"7": cap(DATA, READS, end="closed")})
        data, reads, facts = record.record(self.url("7"), 5)
        self.assertEqual(data, DATA)
        self.assertEqual(facts["end"], "closed")
        self.assertEqual(facts["response"]["status"], 200)
        self.assertEqual(sum(r[2] for r in reads), len(DATA))
        self.assertGreaterEqual(reads[-1][0], 650)
        self.assertNotIn("alice", repr(facts))
        self.assertNotIn("hunter22", repr(facts))

    def test_duration_bound_cuts(self):
        self.rig = Rig({"8": cap(DATA, READS[:1], end="half-open", end_ms=0.0)})
        t0 = time.monotonic()
        data, _reads, facts = record.record(self.url("8"), 1.0)
        self.assertEqual(facts["end"], "cut")
        self.assertLess(time.monotonic() - t0, 2.0)
        self.assertEqual(len(data), THIRD)

    def test_silence_is_recorded_as_half_open(self):
        self.rig = Rig({"8": cap(DATA, READS[:1], end="half-open", end_ms=0.0)})
        _data, _reads, facts = record.record(self.url("8"), 10.0, half_open_after=0.6)
        self.assertEqual(facts["end"], "half-open")
        self.assertLess(facts["end_ms"], 2000)

    def test_http_error_keeps_status_only(self):
        self.rig = Rig({"5": cap(b"", [], end="closed", status=403, end_ms=0.0)})
        data, reads, facts = record.record(self.url("5"), 5)
        self.assertEqual((data, reads, facts["end"], facts["response"]["status"]),
                         (b"", [], "closed", 403))

    def test_unreachable_host_leaves_no_trace_of_it(self):
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.close()
        _d, _r, facts = record.record("http://127.0.0.1:%d/live/alice/hunter22/1.ts" % port, 2)
        self.assertEqual(facts["end"], "closed")
        self.assertIn("error", facts)
        self.assertNotIn(str(port), repr(facts))
        self.assertNotIn("alice", repr(facts))

    def test_cap_and_labels(self):
        self.assertEqual(record.clamp_seconds(9999), 300.0)
        self.assertEqual(record.clamp_seconds(90), 90.0)
        self.assertEqual(record.safe_label("  news/1 <wrap>\n"), "news 1 wrap")
        url = "http://tv.example.test:8080/live/alice/hunter22/4412.ts"
        self.assertTrue(record.looks_like_secret("alice feed", url))
        self.assertTrue(record.looks_like_secret("tv.example.test", url))
        self.assertTrue(record.looks_like_secret("see http://x", url))
        self.assertFalse(record.looks_like_secret("news one freeze", url))
        self.assertEqual(record.source_hash(b"k", url), record.source_hash(b"k", url))
        self.assertNotEqual(record.source_hash(b"k", url), record.source_hash(b"j", url))

    def test_cli_refuses_a_git_checkout_and_writes_no_url(self):
        self.rig = Rig({"7": cap(DATA, READS, end="closed")})
        here = os.path.dirname(os.path.abspath(__file__))
        old_env, old_err = os.environ.get("LIVE_REPLAY_URL"), sys.stderr
        os.environ["LIVE_REPLAY_URL"] = self.url("7")
        sys.stderr = open(os.devnull, "w")
        try:
            with self.assertRaises(SystemExit):
                record.main(["--label", "x", "--out", os.path.join(here, "captures")])
            self.assertFalse(os.path.exists(os.path.join(here, "captures")))
            with tempfile.TemporaryDirectory() as d:
                if capture.inside_git_checkout(d):
                    self.skipTest("temp dir is inside a checkout")
                self.assertEqual(record.main(["--label", "news one", "--out", d, "--seconds", "5"]), 0)
                names = [n for n in os.listdir(d) if not n.startswith(".")]
                self.assertEqual(len(names), 1)
                c = capture.load(os.path.join(d, names[0]))
                self.assertEqual(c.data, DATA)
                self.assertEqual(c.meta["label"], "news one")
                for root, _dirs, files in os.walk(d):
                    for name in files + [root]:
                        self.assertNotIn("hunter22", name)
                    for name in files:
                        with open(os.path.join(root, name), "rb") as f:
                            blob = f.read()
                        for secret in (b"hunter22", b"alice", b"127.0.0.1", str(self.rig.port).encode()):
                            if name != "feed.ts" and name != ".hashkey":
                                self.assertNotIn(secret, blob, name)
        finally:
            sys.stderr.close()
            sys.stderr = old_err
            if old_env is None:
                del os.environ["LIVE_REPLAY_URL"]
            else:
                os.environ["LIVE_REPLAY_URL"] = old_env


if __name__ == "__main__":
    unittest.main()
