import os
import random
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402
import tslib  # noqa: E402

VPID, APID = 0x100, 0x101


def stream(frames=40, start=900000, step=3600, pcr_every=1, es=None):
    """Video PES packets (PTS, DTS, PCR) interleaved with audio packets."""
    out = bytearray()
    for i in range(frames):
        ts = start + i * step
        body = es(i) if es else b"\x00\x00\x01\x41" + bytes([i & 0xFF]) * 20
        pes = tslib.build_pes(0xE0, ts + step, ts, body)
        out += tslib.build_packet(VPID, pes, cc=i, pusi=True,
                                  pcr=(ts - 9000) if i % pcr_every == 0 else None)
        out += tslib.build_packet(APID, tslib.build_pes(0xC0, ts, None, b"\xff\xf1" + b"a" * 30),
                                  cc=i, pusi=True)
    return out


class Fields(unittest.TestCase):
    def test_pts_roundtrip_at_the_edges(self):
        buf = bytearray(b"\x21\x00\x01\x00\x01")
        for value in (0, 1, 12345678, tslib.WRAP - 1, 0x155555555, 0x0AAAAAAAA):
            tslib.write_ts(buf, 0, value)
            self.assertEqual(tslib.read_ts(buf, 0), value)
            self.assertEqual(buf[0] >> 4, 2, "prefix kept")
            self.assertTrue(buf[0] & 1 and buf[2] & 1 and buf[4] & 1, "marker bits set")

    def test_write_wraps_at_33_bits(self):
        buf = bytearray(b"\x21\x00\x01\x00\x01")
        tslib.write_ts(buf, 0, tslib.WRAP + 7)
        self.assertEqual(tslib.read_ts(buf, 0), 7)

    def test_pcr_roundtrip_keeps_extension(self):
        buf = bytearray(6)
        for base, ext in ((0, 0), (tslib.WRAP - 1, 299), (123456789, 17)):
            tslib.write_pcr(buf, 0, base, ext)
            self.assertEqual(tslib.read_pcr(buf, 0), (base, ext))

    def test_built_packets_are_valid(self):
        buf = stream(4)
        tslib.check(buf)
        self.assertEqual(tslib.count(buf), 8)
        pid, pusi, tei, afc, cc, payload = tslib.header(buf, 0)
        self.assertEqual((pid, pusi, tei, cc), (VPID, True, False, 0))
        self.assertEqual(buf[payload:payload + 3], b"\x00\x00\x01")

    def test_check_rejects_bad_sync(self):
        buf = stream(2)
        buf[188] = 0
        with self.assertRaises(tslib.TsError):
            tslib.check(buf)
        with self.assertRaises(tslib.TsError):
            tslib.check(buf[:100])


class Clock(unittest.TestCase):
    def test_stamps_and_pcrs_are_read(self):
        buf = stream(5)
        st = tslib.stamps(buf, VPID)
        self.assertEqual([(p, d) for _i, p, d in st][:2], [(903600, 900000), (907200, 903600)])
        self.assertEqual(tslib.stamps(buf, APID)[0][1:], (900000, 900000))
        self.assertEqual(tslib.pcrs(buf)[0], (0, 891000))

    def test_shift_moves_every_field_in_range_only(self):
        buf = stream(10)
        before = tslib.stamps(buf, VPID)
        changed = tslib.shift_timestamps(buf, 90000, start=10)  # from the 6th frame on
        after = tslib.stamps(buf, VPID)
        self.assertEqual(after[:5], before[:5])
        self.assertEqual([(p - 90000, d - 90000) for _i, p, d in after[5:]],
                         [(p, d) for _i, p, d in before[5:]])
        # 5 video packets x (PCR + PTS + DTS) + 5 audio PTS
        self.assertEqual(changed, 5 * 3 + 5)
        tslib.check(buf)

    def test_shift_to_the_wrap_wraps_mid_stream(self):
        buf = stream(20, start=900000)
        tslib.shift_timestamps(buf, tslib.WRAP - (900000 + 10 * 3600))
        dts = [d for _i, _p, d in tslib.stamps(buf, VPID)]
        self.assertEqual(dts[9], tslib.WRAP - 3600)
        self.assertEqual(dts[10], 0)
        drops = [b - a for a, b in zip(dts, dts[1:]) if b < a]
        self.assertEqual(drops, [3600 - tslib.WRAP])
        # PTS leads DTS by one frame, so it wraps one frame sooner.
        pts = [p for _i, p, _d in tslib.stamps(buf, VPID)]
        self.assertEqual(pts[9], 0)
        self.assertEqual(tslib.unwrap(dts), [dts[0] + i * 3600 for i in range(20)])

    def test_negative_shift_wraps_backwards(self):
        buf = stream(2, start=1000)
        tslib.shift_timestamps(buf, -2000)
        self.assertEqual(tslib.stamps(buf, VPID)[0][2], tslib.WRAP - 1000)

    def test_packet_times_follow_pcr(self):
        buf = stream(50, step=3600)  # one PCR per 40 ms, two packets per PCR
        times = tslib.packet_times(buf)
        self.assertEqual(len(times), 100)
        self.assertAlmostEqual(times[0], 0.0)
        self.assertAlmostEqual(times[2], 0.04)
        self.assertAlmostEqual(times[1], 0.02)
        self.assertAlmostEqual(times[98], 49 * 0.04)
        self.assertAlmostEqual(times[99], 49 * 0.04 + 0.02, places=3)
        self.assertEqual(tslib.packet_at(times, 1.0), 50)

    def test_packet_times_survive_a_pcr_wrap(self):
        buf = stream(50, start=tslib.WRAP - 20 * 3600 + 9000)
        times = tslib.packet_times(buf)
        self.assertTrue(all(b > a for a, b in zip(times, times[1:])))
        self.assertAlmostEqual(times[98], 49 * 0.04)

    def test_no_pcr_gives_no_times(self):
        self.assertEqual(tslib.packet_times(stream(3, pcr_every=99)), [])


class Packets(unittest.TestCase):
    def test_null_pid_keeps_layout(self):
        buf = stream(10)
        size = len(buf)
        hit = tslib.null_pid(buf, [APID], start=4, end=12)
        self.assertEqual(hit, 4)
        self.assertEqual(len(buf), size)
        tslib.check(buf)
        pids = [tslib.pid_of(buf, i * 188) for i in range(20)]
        self.assertEqual(pids[4:12], [VPID, tslib.NULL_PID] * 4)
        self.assertEqual(pids[:4], [VPID, APID] * 2)
        self.assertEqual(len(tslib.stamps(buf, APID)), 6)

    def test_gap_breaks_continuity_until_renumbered(self):
        buf = stream(10)
        self.assertEqual(tslib.cc_errors(buf), {})
        tslib.null_pid(buf, [APID], start=4, end=10)
        self.assertEqual(tslib.cc_errors(buf), {APID: 1})
        tslib.renumber_cc(buf, APID)
        self.assertEqual(tslib.cc_errors(buf), {})

    def test_dropping_packets_shows_as_continuity_errors(self):
        buf = stream(10)
        out = tslib.drop_packets(buf, [6, 7])
        self.assertEqual(tslib.count(out), 18)
        self.assertEqual(tslib.cc_errors(out), {VPID: 1, APID: 1})

    def test_corrupt_is_seeded_and_confined(self):
        a, kept_a, stats_a = tslib.corrupt(stream(400), random.Random(7), 200, 600, 0.05, 0.05)
        b, kept_b, stats_b = tslib.corrupt(stream(400), random.Random(7), 200, 600, 0.05, 0.05)
        self.assertEqual((bytes(a), kept_a, stats_a), (bytes(b), kept_b, stats_b))
        clean = stream(400)
        self.assertEqual(a[:200 * 188], clean[:200 * 188])
        self.assertEqual(a[-200 * 188:], clean[-200 * 188:])
        self.assertGreater(stats_a["dropped_packets"], 5)
        self.assertGreater(stats_a["bit_flipped_packets"], 5)
        self.assertEqual(len(kept_a), tslib.count(a))
        self.assertTrue(tslib.cc_errors(a))
        tslib.check(a)
        c, _k, _s = tslib.corrupt(stream(400), random.Random(8), 200, 600, 0.05, 0.05)
        self.assertNotEqual(bytes(a), bytes(c))


class ParamSets(unittest.TestCase):
    def h264(self, i):
        key = i % 5 == 0
        sps = b"\x00\x00\x00\x01\x67\x64\x00\x1e" if key else b""
        pps = b"\x00\x00\x00\x01\x68\xee\x3c\x80" if key else b""
        return b"\x00\x00\x00\x01\x09\xf0" + sps + pps + b"\x00\x00\x01" + (
            b"\x65" if key else b"\x41") + bytes([i]) * 12

    def hevc(self, i):
        key = i % 5 == 0
        head = b""
        if key:
            head = (b"\x00\x00\x00\x01\x40\x01\x0c" + b"\x00\x00\x00\x01\x42\x01\x01"
                    + b"\x00\x00\x00\x01\x44\x01\xc1")
        return b"\x00\x00\x00\x01\x46\x01\x50" + head + b"\x00\x00\x01" + (
            b"\x26\x01" if key else b"\x02\x01") + bytes([i]) * 12

    def test_h264_param_sets_become_filler_before_the_cut(self):
        buf = stream(20, es=self.h264)
        self.assertEqual(tslib.keyframes(buf, VPID, "h264"), [0, 10, 20, 30])
        self.assertEqual(tslib.param_set_packets(buf, VPID, "h264"), [0, 10, 20, 30])
        before = bytes(buf)
        hit = tslib.neuter_param_sets(buf, VPID, "h264", end=20)
        self.assertEqual(hit, 4)  # SPS + PPS on two keyframes
        self.assertEqual(tslib.param_set_packets(buf, VPID, "h264"), [20, 30])
        self.assertEqual(tslib.keyframes(buf, VPID, "h264"), [0, 10, 20, 30], "slices untouched")
        diff = [i for i in range(len(buf)) if buf[i] != before[i]]
        self.assertEqual(len(diff), 4, "one header byte per NAL")
        self.assertTrue(all(buf[i] & 0x1F == 12 and buf[i] & 0xE0 == before[i] & 0xE0 for i in diff))
        self.assertEqual(tslib.stamps(buf, VPID), tslib.stamps(bytearray(before), VPID))

    def test_hevc_param_sets_become_filler(self):
        buf = stream(10, es=self.hevc)
        self.assertEqual(tslib.keyframes(buf, VPID, "hevc"), [0, 10])
        hit = tslib.neuter_param_sets(buf, VPID, "hevc", end=10)
        self.assertEqual(hit, 3)  # VPS + SPS + PPS
        self.assertEqual(tslib.param_set_packets(buf, VPID, "hevc"), [10])
        self.assertEqual(tslib.keyframes(buf, VPID, "hevc"), [0, 10])

    def test_nal_split_across_packets_is_found(self):
        # A PES whose SPS start code begins in one packet and ends in the next.
        es = b"\x00\x00\x00\x01\x09\xf0" + b"\xaa" * 157 + b"\x00\x00"
        pes = tslib.build_pes(0xE0, 9000, 9000, es)
        self.assertEqual(len(pes), 184)
        buf = bytearray(tslib.build_packet(VPID, pes, cc=0, pusi=True))
        buf += tslib.build_packet(VPID, b"\x01\x67\x42" + b"\x00\x00\x01\x65" + b"\x11" * 40, cc=1)
        units = list(tslib.pes_units(buf, VPID))
        self.assertEqual(len(units), 1)
        kinds = [k for _at, k in tslib.nal_positions(buf, units[0][1], "h264")]
        self.assertEqual(kinds, [9, 7, 5])
        self.assertEqual(tslib.neuter_param_sets(buf, VPID, "h264"), 1)
        self.assertEqual([k for _at, k in tslib.nal_positions(buf, units[0][1], "h264")], [9, 12, 5])


class Tables(unittest.TestCase):
    def test_pat_and_pmt_are_parsed(self):
        pat = b"\x00" + bytes([0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00,
                               0x00, 0x01, 0xF0, 0x00]) + b"\x00" * 4
        pmt = b"\x00" + bytes([0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00,
                               0xE1, 0x00, 0xF0, 0x00,
                               0x24, 0xE1, 0x00, 0xF0, 0x00,
                               0x0F, 0xE1, 0x01, 0xF0, 0x00]) + b"\x00" * 4
        buf = bytearray(tslib.build_packet(0, pat, pusi=True))
        buf += tslib.build_packet(0x1000, pmt, pusi=True)
        info = tslib.programs(buf)
        self.assertEqual(info, {"pmt_pid": 0x1000, "pcr_pid": 0x100,
                                "streams": {0x100: 0x24, 0x101: 0x0F}})
        self.assertEqual(tslib.pids_by_kind(buf)[:2], (0x100, 0x101))


class CaptureFormat(unittest.TestCase):
    def test_reads_group_by_time_and_stamp_the_last_packet(self):
        times = [0.0, 0.005, 0.010, 0.030, 0.031, 5.0, 5.0, 5.0]
        reads = capture.reads_from_times(times, chunk_ms=20)
        self.assertEqual(reads, [(10.0, 0, 3 * 188), (31.0, 3 * 188, 2 * 188),
                                 (5000.0, 5 * 188, 3 * 188)])

    def test_reads_respect_the_size_cap(self):
        reads = capture.reads_from_times([1.0] * 1000, max_bytes=188 * 100)
        self.assertEqual(len(reads), 10)
        self.assertEqual(sum(r[2] for r in reads), 188000)

    def test_roundtrip_and_end_marker(self):
        data = bytes(stream(6))
        reads = [(0.0, 0, 376), (40.5, 376, 1880)]
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "cap")
            capture.write(path, data, reads, {"label": "x", "end": "half-open", "end_ms": 900.0,
                                             "faults": ["half-open"]})
            cap = capture.load(path)
            self.assertEqual(cap.data, data)
            self.assertEqual(cap.reads, reads)
            self.assertEqual((cap.end, cap.end_ms, cap.status), ("half-open", 900.0, 200))
            with open(os.path.join(path, "timing.jsonl")) as f:
                self.assertEqual(f.read().splitlines()[-1], '{"t_ms": 900.0, "off": 2256, "len": 0}')
            self.assertEqual(os.stat(os.path.join(path, "feed.ts")).st_mode & 0o777, 0o600)

    def test_load_rejects_timing_that_does_not_cover_the_feed(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "cap")
            capture.write(path, b"x" * 100, [(0.0, 0, 100)], {"end": "cut"})
            with open(os.path.join(path, "feed.ts"), "ab") as f:
                f.write(b"more")
            with self.assertRaises(ValueError):
                capture.load(path)

    def test_bad_end_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            with self.assertRaises(ValueError):
                capture.write(os.path.join(d, "c"), b"", [], {"end": "maybe"})

    def test_git_checkout_is_detected(self):
        here = os.path.dirname(os.path.abspath(__file__))
        self.assertIsNotNone(capture.inside_git_checkout(here))
        with tempfile.TemporaryDirectory() as d:
            if capture.inside_git_checkout(d) is None:
                os.mkdir(os.path.join(d, ".git"))
                sub = os.path.join(d, "a", "b")
                os.makedirs(sub)
                self.assertEqual(capture.inside_git_checkout(sub), os.path.realpath(d))


if __name__ == "__main__":
    unittest.main()
