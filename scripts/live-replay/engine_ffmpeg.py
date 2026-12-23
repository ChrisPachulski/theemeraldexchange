#!/usr/bin/env python3
"""Run the engine's own ffmpeg command line against a feed and read its
stderr the way the engine's supervisor does.

  engine_ffmpeg.py --origin http://127.0.0.1:PORT --id 104 --seconds 45 --dir /tmp/out

This is a bench aid, not the engine: it never kills, redials or relaunches.
It reports what the supervisor WOULD see, so a fault shape can be checked at
the ffmpeg level without building the Rust crate. The argument list mirrors
``Remux::args`` in crates/iptv/src/remux.rs (minus the proxy flags) and the
line classifier mirrors ``Probe::line``; ``test_engine_args.py`` fails when the
two drift apart.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import threading
import time

USER_AGENT = "IPTVSmarters"
PROTOCOLS = "file,http,https,tcp,tls,crypto,httpproxy"
FIRST_SEGMENT_LIMIT_S = 18.0
PROBE_FAST = "1M"
PROBE_PATIENT = "10M"  # a channel that has not earned an early start, or declares a track late
STALL_S = 12.0
TS_STORM_LINES = 30
STORM_WINDOW_S = 10.0
TS_JUMP_RELAUNCH_US = 3600000000.0

VIDEO_RE = re.compile(r"Stream #\d+:\d+.*: Video: (\w+)")
SEG_OPEN_RE = re.compile(r"Opening '[^']*seg_(\d+)\.ts' for writing")
JUMP_RE = re.compile(r"timestamp discontinuity \(stream id=\d+\): (-?\d+)")
HTTP_ERROR_RE = re.compile(r"^\[https? @ [^\]]+\] HTTP error (\d{3})\b")
MEDIA_COMPLAINT_RE = re.compile(r"^\[(mpegts|h264|hevc|mpeg2video|aac|ac3|eac3|mp2|mp3)(float)? @ ")


def video_clock_filter():
    decode = "if(lte(DTS,PREV_OUTDTS),PREV_OUTDTS+max(DURATION,1),DTS)"
    initial = "if(between((STARTPTS-STARTDTS)*TB,0,1),STARTPTS-STARTDTS,0)"
    delay = "if(between((PTS-DTS)*TB,0,1),PTS-DTS,%s)" % initial
    return "setts=dts='if(eq(DTS,NOPTS),DTS,%s)':pts='if(eq(DTS,NOPTS),PTS,%s+%s)'" % (
        decode, decode, delay)


def engine_args(upstream, manifest="index.m3u8", reencode=False, resume=False, film=False, patient=False,
                preset="veryfast", threads=2, max_height=720):
    a = ["-hide_banner", "-loglevel", "info", "-nostats", "-nostdin",
         "-protocol_whitelist", PROTOCOLS,
         "-fflags", "+discardcorrupt+genpts", "-dts_delta_threshold", "1",
         "-probesize", "10M", "-analyzeduration", PROBE_PATIENT if patient else PROBE_FAST,
         "-rw_timeout", "15000000", "-user_agent", USER_AGENT, "-i", upstream]
    if reencode:
        scale = "scale=-2:min(%d\\,ih)" % max_height
        a += ["-c:v", "libx264", "-preset", preset, "-pix_fmt", "yuv420p", "-g", "48",
              "-force_key_frames", "expr:gte(t,n_forced*2)", "-threads", str(threads),
              "-vf", ("decimate=cycle=5," + scale) if film else scale]
    else:
        a += ["-c:v", "copy", "-copytb", "1", "-bsf:v", video_clock_filter()]
    a += ["-c:a", "aac", "-ac", "2", "-b:a", "160k",
          "-af", "aresample=async=1:min_hard_comp=0.020",
          "-avoid_negative_ts", "make_zero", "-max_muxing_queue_size", "1024",
          "-f", "hls", "-hls_time", "2", "-hls_list_size", "40", "-hls_flags",
          "delete_segments+append_list+omit_endlist+discont_start" if resume
          else "delete_segments+append_list+omit_endlist" if patient
          else "delete_segments+omit_endlist"]
    if not patient:
        a += ["-hls_init_time", "1"]
    a += ["-hls_segment_filename", "seg_%05d.ts", manifest]
    return a


class Probe:
    """Port of ``Probe`` in remux.rs: one stderr line in, one verdict out."""

    def __init__(self, reencode=False):
        self.reencode = reencode
        self.saw_output = False
        self.codec_decided = False
        self.storm_count = 0
        self.storm_start = None
        self.input_opened = False
        self.got_bytes = False
        self.http_status = None

    def provider_sent(self):
        if self.input_opened:
            return "video"
        if self.http_status is not None:
            return "refused"
        return "unreadable" if self.got_bytes else "nothing"

    def line(self, line, now):
        """('log', arm_stall) | ('reencode', codec) | ('watch_clock', reason)."""
        self.input_opened |= line.startswith("Input #")
        self.got_bytes |= bool(MEDIA_COMPLAINT_RE.search(line))
        m = HTTP_ERROR_RE.search(line)
        if m:
            self.http_status = int(m.group(1))
        if line.startswith("Output #"):
            self.saw_output = True
        if not self.codec_decided and not self.saw_output and not self.reencode:
            m = VIDEO_RE.search(line)
            if m:
                self.codec_decided = True
                codec = m.group(1).lower()
                if codec not in ("h264", "avc"):
                    return ("reencode", codec)
        arm = bool(SEG_OPEN_RE.search(line))
        if "timestamp discontinuity" in line:
            m = JUMP_RE.search(line)
            jump = float(m.group(1)) if m else 0.0
            if abs(jump) > TS_JUMP_RELAUNCH_US:
                return ("watch_clock", "single timestamp jump over an hour (jumpHours=%.2f)"
                        % (jump / 3.6e9))
            if self.storm_start is None or now - self.storm_start > STORM_WINDOW_S:
                self.storm_start = now
                self.storm_count = 0
            self.storm_count += 1
            if self.storm_count == TS_STORM_LINES:
                return ("watch_clock", "timestamp-discontinuity storm (lines=%d)" % self.storm_count)
        return ("log", arm)


def run(url, out_dir, seconds, reencode=False, resume=False, film=False, ffmpeg="ffmpeg",
        keep_lines=400):
    os.makedirs(out_dir, exist_ok=True)
    cmd = [ffmpeg] + engine_args(url, reencode=reencode, resume=resume, film=film)
    started = time.monotonic()
    child = subprocess.Popen(cmd, cwd=out_dir, stdin=subprocess.DEVNULL,
                             stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    probe = Probe(reencode)
    seg_times, verdicts, lines, counts = [], [], [], {}
    notable = ("timestamp discontinuity", "Non-monotonic", "non-existing PPS", "PPS id out of range",
               "Packet corrupt", "corrupt", "HTTP error", "Could not find codec parameters",
               "unspecified size", "Error", "error", "Invalid", "invalid", "timed out", "Timeout",
               "Input/output", "End of file", "Queue input is backward", "missing", "Missing")

    def reader():
        for raw in child.stderr:
            text = raw.decode("utf-8", "replace").strip()
            if not text:
                continue
            now = time.monotonic() - started
            kind, detail = probe.line(text, now)
            if kind == "log" and detail:
                seg_times.append(round(now, 3))
            elif kind != "log":
                verdicts.append({"t": round(now, 3), "verdict": kind, "detail": detail})
            for word in notable:
                if word in text:
                    counts[word] = counts.get(word, 0) + 1
            if len(lines) < keep_lines:
                lines.append("%7.3f %s" % (now, text))

    th = threading.Thread(target=reader, daemon=True)
    th.start()
    timed_out = False
    try:
        child.wait(timeout=seconds)
    except subprocess.TimeoutExpired:
        timed_out = True
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
    lived = time.monotonic() - started
    th.join(timeout=5)

    # What the supervisor's two deadlines would have done, had it been running.
    would = []
    if not seg_times and lived >= FIRST_SEGMENT_LIMIT_S:
        would.append("startup_timeout: no first segment in %.0f s" % FIRST_SEGMENT_LIMIT_S)
    marks = seg_times + [lived]
    for a, b in zip(marks, marks[1:]):
        if b - a > STALL_S:
            would.append("stall: no new segment for %.1f s after t=%.1f s" % (b - a, a))
    for v in verdicts:
        would.append("%s at t=%.1f s: %s" % (v["verdict"], v["t"], v["detail"]))
    gaps = [round(b - a, 3) for a, b in zip(seg_times, seg_times[1:])]
    playlist = os.path.join(out_dir, "index.m3u8")
    listed = 0
    if os.path.exists(playlist):
        with open(playlist) as f:
            listed = sum(1 for ln in f if ln.startswith("#EXTINF"))
    return {
        "exit_code": None if timed_out else child.returncode,
        "ran_until_stopped": timed_out,
        "lived_s": round(lived, 2),
        "provider_sent": probe.provider_sent(),
        "http_status": probe.http_status,
        "first_segment_ms": int(seg_times[0] * 1000) if seg_times else None,
        "segments_opened": len(seg_times),
        "segments_in_playlist": listed,
        "segment_open_gap_max_s": max(gaps) if gaps else None,
        "verdicts": verdicts,
        "supervisor_would": would,
        "stderr_counts": counts,
        "stderr": lines,
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--origin", default=os.environ.get("LIVESTART_ORIGIN"),
                    help="origin base URL (default $LIVESTART_ORIGIN)")
    ap.add_argument("--id", help="stream id at the origin")
    ap.add_argument("--url", help="full upstream URL instead of --origin/--id")
    ap.add_argument("--dir", required=True, help="output directory for the HLS files")
    ap.add_argument("--seconds", type=float, default=45.0)
    ap.add_argument("--reencode", action="store_true", help="the re-encode argument set")
    ap.add_argument("--film", action="store_true", help="re-encode with decimate (24 fps film)")
    ap.add_argument("--resume", action="store_true", help="relaunch flags (discont_start)")
    ap.add_argument("--stderr-lines", type=int, default=0, help="include this many stderr lines")
    ap.add_argument("--print-args", action="store_true", help="print the ffmpeg arguments and exit")
    a = ap.parse_args(argv)
    url = a.url or ("%s/live/u/p/%s.ts" % (a.origin.rstrip("/"), a.id) if a.origin and a.id else None)
    if not url:
        ap.error("give --url, or --origin (or $LIVESTART_ORIGIN) with --id")
    if a.print_args:
        print(json.dumps(engine_args(url, reencode=a.reencode or a.film, resume=a.resume, film=a.film)))
        return 0
    res = run(url, a.dir, a.seconds, reencode=a.reencode or a.film, resume=a.resume, film=a.film)
    res["stderr"] = res["stderr"][:a.stderr_lines]
    json.dump(res, sys.stdout, indent=1)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
