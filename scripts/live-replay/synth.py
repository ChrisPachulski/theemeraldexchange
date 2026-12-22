#!/usr/bin/env python3
"""Build synthetic bad-feed captures, one per fault class.

  synth.py --set dev    --seed A --out DIR
  synth.py --set sealed --seed B --out DIR

Both sets hold the same fault classes; the set name and seed pick the
parameters (when the fault hits, GOP, durations, picture size), so a grader
can hold one set back. Material is lavfi test video and a sine tone only.
ffmpeg makes the clean stream; the faults ffmpeg cannot produce are cut into
the transport stream by tslib. Each capture is checked for its fault and the
evidence is written to meta.json ("verification").
"""

import argparse
import json
import os
import random
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402
import tslib  # noqa: E402

HZ = tslib.HZ


def run(cmd, timeout=600):
    return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout)


def has_encoder(name):
    out = run(["ffmpeg", "-hide_banner", "-encoders"]).stdout.decode("utf-8", "replace")
    return any(line.split()[1:2] == [name] for line in out.splitlines() if line.strip())


def encode(tmp, p):
    """One clean MPEG-TS from lavfi sources. ``p`` is the picture/GOP spec."""
    out = os.path.join(tmp, "base.ts")
    src = "testsrc2=size=%dx%d:rate=%s" % (p["w"], p["h"], p.get("src_fps", p["fps"]))
    if p.get("film"):
        src += ",fps=%d" % p["fps"]
    if p.get("freeze_at"):
        src += ",trim=duration=%.3f,tpad=stop_mode=clone:stop_duration=3600" % p["freeze_at"]
    keys = p["keyframes"]
    force = keys if isinstance(keys, str) else ",".join("%.3f" % k for k in keys)
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin", "-y",
           "-f", "lavfi", "-i", src,
           "-f", "lavfi", "-i", "sine=frequency=%d:sample_rate=48000" % p["tone"],
           "-t", "%.3f" % p["duration"], "-pix_fmt", "yuv420p"]
    if p["codec"] == "hevc":
        cmd += ["-c:v", "libx265", "-preset", "ultrafast", "-forced-idr", "1",
                "-x265-params", "log-level=error:keyint=9999:min-keyint=1:scenecut=0:open-gop=0:repeat-headers=1",
                "-b:v", "500k"]
    else:
        cmd += ["-c:v", "libx264", "-preset", "veryfast", "-bf", "2", "-g", "9999",
                "-sc_threshold", "0", "-b:v", "600k", "-maxrate", "800k", "-bufsize", "1200k"]
    cmd += ["-force_key_frames", force]
    if p["audio"] == "mp2":
        cmd += ["-c:a", "mp2", "-b:a", "128k", "-ac", "2"]
    else:
        cmd += ["-c:a", "aac", "-b:a", "96k", "-ac", "2"]
    cmd += ["-f", "mpegts", out]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError("ffmpeg encode failed: %s" % r.stderr.decode("utf-8", "replace")[-400:])
    with open(out, "rb") as f:
        return bytearray(f.read())


# ---------------------------------------------------------------- checks ----

def ff_packets(path, kind):
    """[(pts_time, is_key)] for one stream kind ('v' or 'a'), as ffprobe reads it."""
    r = run(["ffprobe", "-v", "error", "-select_streams", "%s:0" % kind,
             "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0", path])
    out = []
    for line in r.stdout.decode().splitlines():
        parts = line.split(",")
        try:
            out.append((float(parts[0]), "K" in (parts[1] if len(parts) > 1 else "")))
        except ValueError:
            continue
    return out


def ff_streams(path, extra=()):
    r = run(["ffprobe", "-v", "error", *extra, "-show_entries",
             "stream=codec_type,codec_name,width,height,avg_frame_rate", "-of", "json", path])
    try:
        return json.loads(r.stdout.decode() or "{}").get("streams", [])
    except ValueError:
        return []


def ff_lines(args, needle, limit=3):
    """(count, first few) stderr lines containing ``needle``."""
    r = run(["ffmpeg", "-hide_banner", "-nostdin", *args])
    hits = [ln.strip() for ln in r.stderr.decode("utf-8", "replace").splitlines() if needle in ln]
    return len(hits), hits[:limit]


def remux_probe(path, needle, loglevel="info"):
    """Read the file the way the engine does (copy, keep DTS, 1 s jump threshold)."""
    return ff_lines(["-loglevel", loglevel, "-nostats", "-fflags", "+discardcorrupt+genpts",
                     "-dts_delta_threshold", "1", "-i", path, "-map", "0", "-c", "copy",
                     "-f", "null", "-"], needle)


def gop_stats(path):
    keys = [t for t, k in ff_packets(path, "v") if k]
    gaps = [round(b - a, 3) for a, b in zip(keys, keys[1:])]
    return {"keyframes": len(keys), "gop_min_s": min(gaps) if gaps else None,
            "gop_max_s": max(gaps) if gaps else None}


def raw_clock_steps(buf, pid, threshold_s=1.0):
    """Places the raw (un-unwrapped) DTS steps by more than ``threshold_s``."""
    st = tslib.stamps(buf, pid)
    out = []
    for (_i0, _p0, d0), (i1, _p1, d1) in zip(st, st[1:]):
        step = d1 - d0
        if abs(step) > threshold_s * HZ:
            out.append({"packet": i1, "step_s": round(step / HZ, 3)})
    return out


def frame_diffs(path, start_s, frames):
    """Mean absolute luma change between consecutive 64x36 thumbnails."""
    r = run(["ffmpeg", "-v", "error", "-nostdin", "-ss", "%.3f" % start_s, "-i", path,
             "-map", "0:v:0", "-frames:v", str(frames), "-vf", "scale=64:36:flags=area,format=gray",
             "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"])
    size = 64 * 36
    pics = [r.stdout[i:i + size] for i in range(0, len(r.stdout) - size + 1, size)]
    return [sum(abs(a - b) for a, b in zip(x, y)) / size for x, y in zip(pics, pics[1:])]


# --------------------------------------------------------------- classes ----

def base_params(rng, **over):
    w, h = rng.choice([(640, 360), (854, 480), (768, 432)])
    p = {"w": w, "h": h, "fps": rng.choice([25, 30]), "tone": rng.choice([330, 440, 554, 660]),
         "audio": rng.choice(["aac", "aac", "mp2"]), "codec": "h264",
         "duration": round(rng.uniform(72, 92), 1), "gop": rng.choice([1.0, 2.0])}
    p.update(over)
    p.setdefault("keyframes", "expr:gte(t,n_forced*%s)" % p["gop"])
    return p


class Built:
    """What a class builder hands back."""

    def __init__(self, buf, times, params, faults, end="cut", status=200, end_ms=None):
        self.buf, self.times, self.params, self.faults = buf, times, params, faults
        self.end, self.status, self.end_ms = end, status, end_ms
        self.checks = {}
        self.ok = True

    def expect(self, name, value, ok):
        self.checks[name] = value
        if not ok:
            self.ok = False
            self.checks.setdefault("failed", []).append(name)


def start_clean(tmp, rng, **over):
    p = base_params(rng, **over)
    buf = encode(tmp, p)
    times = tslib.packet_times(buf)
    return p, buf, times


def rebase(buf, rng, lo_h=1.0, hi_h=20.0):
    """Move the clock off ffmpeg's 1.4 s origin, like a feed joined mid-life."""
    hours = rng.uniform(lo_h, hi_h)
    tslib.shift_timestamps(buf, int(hours * 3600 * HZ))
    return round(hours, 3)


def c_clean(gop):
    def build(tmp, rng, path):
        p, buf, times = start_clean(tmp, rng, gop=gop)
        p["clock_base_h"] = rebase(buf, rng)
        b = Built(buf, times, p, [])
        return b
    return build


def v_clean(b, path):
    g = gop_stats(path)
    gop = b.params["gop"]
    b.expect("gop", g, g["gop_min_s"] is not None and abs(g["gop_min_s"] - gop) < 0.15
             and abs(g["gop_max_s"] - gop) < 0.15)
    n, lines = remux_probe(path, "timestamp discontinuity")
    b.expect("timestamp_discontinuity_lines", n, n == 0)
    b.expect("continuity_errors", sum(tslib.cc_errors(b.buf).values()), not tslib.cc_errors(b.buf))


def c_irregular(tmp, rng, path):
    keys, t = [0.0], 0.0
    dur = round(rng.uniform(72, 92), 1)
    while t < dur:
        t += rng.choice([0.5, 3.7]) if len(keys) < 3 else round(rng.uniform(0.5, 3.7), 2)
        keys.append(round(t, 2))
    p, buf, times = start_clean(tmp, rng, duration=dur, keyframes=keys, gop=None)
    p["clock_base_h"] = rebase(buf, rng)
    p["keyframes"] = keys
    return Built(buf, times, p, ["irregular-keyframes"])


def v_irregular(b, path):
    g = gop_stats(path)
    b.expect("gop", g, g["gop_min_s"] is not None and g["gop_min_s"] <= 0.7 and g["gop_max_s"] >= 3.0)


def c_wrap(tmp, rng, path):
    p, buf, times = start_clean(tmp, rng)
    at = round(rng.uniform(14, 40), 2)
    video, _audio, info = tslib.pids_by_kind(buf)
    first = tslib.pcrs(buf, info["pcr_pid"])[0][1]
    tslib.shift_timestamps(buf, tslib.WRAP - (first + int(at * HZ)))
    p["wrap_at_s"] = at
    return Built(buf, times, p, ["pts-wrap"])


def v_wrap(b, path):
    video, _a, _i = tslib.pids_by_kind(b.buf)
    steps = raw_clock_steps(b.buf, video)
    wraps = [s for s in steps if s["step_s"] < -90000]
    b.expect("raw_video_dts_wraps", wraps, len(wraps) == 1)
    if wraps:
        at = b.times[wraps[0]["packet"]]
        b.expect("wrap_seen_at_s", round(at, 2), abs(at - b.params["wrap_at_s"]) < 2.5)
    pk = ff_packets_raw(path)
    b.expect("ffprobe_uncorrected_pts_drop_s", pk, pk is not None and pk < -90000)


def ff_packets_raw(path):
    """Largest backwards PTS step ffprobe sees with overflow correction off."""
    r = run(["ffprobe", "-v", "error", "-correct_ts_overflow", "0", "-select_streams", "v:0",
             "-show_entries", "packet=dts_time", "-of", "csv=p=0", path])
    vals = []
    for line in r.stdout.decode().splitlines():
        try:
            vals.append(float(line.split(",")[0]))
        except ValueError:
            pass
    steps = [b2 - a for a, b2 in zip(vals, vals[1:])]
    return round(min(steps), 3) if steps else None


def c_jump(lo_s, hi_s, sign, tag):
    def build(tmp, rng, path):
        p, buf, times = start_clean(tmp, rng)
        size = round(rng.uniform(lo_s, hi_s), 2) * sign
        p["clock_base_h"] = rebase(buf, rng, 8.0, 20.0)
        at = round(rng.uniform(12, 40), 2)
        tslib.shift_timestamps(buf, int(size * HZ), start=tslib.packet_at(times, at))
        p["jump_at_s"], p["jump_s"] = at, size
        return Built(buf, times, p, [tag])
    return build


def v_jump(b, path):
    video, _a, _i = tslib.pids_by_kind(b.buf)
    steps = raw_clock_steps(b.buf, video)
    b.expect("raw_video_dts_steps", steps, len(steps) == 1
             and abs(steps[0]["step_s"] - b.params["jump_s"]) < 1.0)
    n, lines = remux_probe(path, "timestamp discontinuity")
    b.expect("ffmpeg_timestamp_discontinuity", {"lines": n, "first": lines}, n >= 1)


def c_storm(tmp, rng, path):
    p, buf, times = start_clean(tmp, rng)
    p["clock_base_h"] = rebase(buf, rng, 4.0, 20.0)
    at, span = round(rng.uniform(14, 34), 2), round(rng.uniform(6.0, 9.0), 1)
    step, size = rng.choice([0.2, 0.25, 0.3]), round(rng.uniform(2.0, 9.0), 2)
    t, flips = at, 0
    while t < at + span:
        if flips % 2 == 0:
            tslib.shift_timestamps(buf, int(size * HZ), start=tslib.packet_at(times, t),
                                   end=tslib.packet_at(times, t + step))
        t += step
        flips += 1
    p.update(storm_at_s=at, storm_span_s=span, storm_step_s=step, storm_jump_s=size)
    return Built(buf, times, p, ["clock-storm"])


def v_storm(b, path):
    video, _a, _i = tslib.pids_by_kind(b.buf)
    steps = raw_clock_steps(b.buf, video)
    b.expect("raw_video_dts_steps", len(steps), len(steps) >= 20)
    n, lines = remux_probe(path, "timestamp discontinuity")
    b.expect("ffmpeg_timestamp_discontinuity", {"lines": n, "first": lines}, n >= 30)


def c_late_params(codec):
    def build(tmp, rng, path):
        p, buf, times = start_clean(tmp, rng, codec=codec, gop=1.0)
        p["clock_base_h"] = rebase(buf, rng)
        late = round(rng.uniform(3.0, 9.0), 1)
        video, _a, _i = tslib.pids_by_kind(buf)
        p["neutered_nals"] = tslib.neuter_param_sets(buf, video, codec,
                                                    end=tslib.packet_at(times, late))
        p["params_from_s"] = late
        return Built(buf, times, p, ["late-codec-params", codec])
    return build


def v_late_params(b, path):
    codec = b.params["codec"]
    video, _a, _i = tslib.pids_by_kind(b.buf)
    first = tslib.param_set_packets(b.buf, video, codec)
    at = b.times[first[0]] if first else None
    b.expect("first_param_set_at_s", None if at is None else round(at, 2),
             at is not None and at >= b.params["params_from_s"] - 0.1)
    b.expect("neutered_nals", b.params["neutered_nals"], b.params["neutered_nals"] > 0)
    # A probe shorter than the delay cannot size the picture; the engine's 10 s can.
    short = ff_streams(path, ("-analyzeduration", "1000000", "-probesize", "200000"))
    full = ff_streams(path, ("-analyzeduration", "10000000", "-probesize", "10000000"))
    sv = next((s for s in short if s.get("codec_type") == "video"), {})
    fv = next((s for s in full if s.get("codec_type") == "video"), {})
    b.expect("short_probe_video", sv, not sv.get("width"))
    b.expect("engine_probe_video", fv, fv.get("codec_name") == codec and bool(fv.get("width")))
    needle = "non-existing PPS" if codec == "h264" else "PPS id out of range"
    n, lines = ff_lines(["-loglevel", "info", "-i", path, "-map", "0:v", "-t", "1", "-f", "null", "-"],
                        needle)
    b.expect("decoder_complaints", {"lines": n, "first": lines[:1]}, True)


def c_hevc(tmp, rng, path):
    p, buf, times = start_clean(tmp, rng, codec="hevc")
    p["clock_base_h"] = rebase(buf, rng)
    return Built(buf, times, p, ["hevc"])


def v_hevc(b, path):
    v = next((s for s in ff_streams(path) if s.get("codec_type") == "video"), {})
    b.expect("video_stream", v, v.get("codec_name") == "hevc")


def c_late_pmt(tmp, rng, path):
    p, buf, times = start_clean(tmp, rng)
    p["clock_base_h"] = rebase(buf, rng)
    late = round(rng.uniform(2.0, 6.0), 1)
    info = tslib.programs(buf)
    p["nulled_packets"] = tslib.null_pid(buf, [0, 0x11, info["pmt_pid"]],
                                         end=tslib.packet_at(times, late))
    p["tables_from_s"] = late
    return Built(buf, times, p, ["late-pat-pmt"])


def v_late_pmt(b, path):
    first = next((i for i in range(tslib.count(b.buf)) if tslib.pid_of(b.buf, i * 188) == 0), None)
    at = b.times[first] if first is not None else None
    b.expect("first_pat_at_s", None if at is None else round(at, 2),
             at is not None and at >= b.params["tables_from_s"] - 0.2)
    kinds = sorted(s.get("codec_type", "") for s in ff_streams(path))
    b.expect("streams_found_with_engine_probe", kinds, "video" in kinds)


def c_audio_gap(at_start):
    def build(tmp, rng, path):
        p, buf, times = start_clean(tmp, rng)
        p["clock_base_h"] = rebase(buf, rng)
        _v, audio, _i = tslib.pids_by_kind(buf)
        span = round(rng.uniform(3.0, 10.0), 1)
        at = 0.0 if at_start else round(rng.uniform(12, 40), 1)
        p["nulled_packets"] = tslib.null_pid(buf, [audio], start=tslib.packet_at(times, at),
                                             end=tslib.packet_at(times, at + span))
        tslib.renumber_cc(buf, audio)
        p["audio_gap_at_s"], p["audio_gap_s"] = at, span
        return Built(buf, times, p, ["audio-missing-at-start" if at_start else "audio-dropout"])
    return build


def v_audio_gap(b, path):
    a = [t for t, _k in ff_packets(path, "a")]
    v = [t for t, _k in ff_packets(path, "v")]
    gaps = [y - x for x, y in zip(a, a[1:])]
    lead = round(a[0] - min(v), 2) if a and v else None
    biggest = round(max(gaps), 2) if gaps else None
    want = b.params["audio_gap_s"]
    if b.params["audio_gap_at_s"] == 0.0:
        b.expect("audio_starts_after_video_s", lead, lead is not None and lead >= want - 1.6)
    else:
        b.expect("largest_audio_gap_s", biggest, biggest is not None and abs(biggest - want) < 1.0)
    b.expect("continuity_errors", sum(tslib.cc_errors(b.buf).values()), not tslib.cc_errors(b.buf))


def c_cut(end, tag, lo, hi):
    def build(tmp, rng, path):
        p, buf, times = start_clean(tmp, rng)
        p["clock_base_h"] = rebase(buf, rng)
        at = round(rng.uniform(lo, hi), 1)
        n = tslib.packet_at(times, at)
        p["bytes_stop_at_s"] = at
        return Built(buf[:n * 188], times[:n], p, [tag], end=end)
    return build


def v_cut(b, path):
    last = b.times[-1] if b.times else 0
    b.expect("last_byte_at_s", round(last, 2), abs(last - b.params["bytes_stop_at_s"]) < 0.2)
    b.expect("end", b.end, b.end in ("half-open", "closed"))


def c_pause(tmp, rng, path):
    p, buf, times = start_clean(tmp, rng)
    p["clock_base_h"] = rebase(buf, rng)
    at, span = round(rng.uniform(12, 40), 1), round(rng.uniform(3.0, 9.0), 1)
    times = [at + span if at <= t < at + span else t for t in times]
    p["pause_at_s"], p["pause_s"] = at, span
    return Built(buf, times, p, ["network-pause", "catch-up-burst"])


def v_pause(b, path):
    reads = capture.reads_from_times(b.times)
    gaps = [(y[0] - x[0], y) for x, y in zip(reads, reads[1:])]
    gap_ms, _after = max(gaps)
    t_resume = (b.params["pause_at_s"] + b.params["pause_s"]) * 1000
    burst = sum(r[2] for r in reads if abs(r[0] - t_resume) < 1.0)
    typical = sorted(r[2] for r in reads)[len(reads) // 2]
    b.expect("longest_silence_s", round(gap_ms / 1000, 2), abs(gap_ms / 1000 - b.params["pause_s"]) < 0.3)
    b.expect("burst_bytes_at_resume", {"burst": burst, "typical_read": typical}, burst > 20 * typical)


def c_no_keyframe(tmp, rng, path):
    wait = round(rng.uniform(3.0, 7.0), 1)
    dur = round(rng.uniform(72, 92), 1)
    keys = [0.0, wait + 0.6]
    while keys[-1] < dur:
        keys.append(round(keys[-1] + 2.0, 2))
    p, buf, times = start_clean(tmp, rng, duration=dur, keyframes=keys, gop=None)
    p["clock_base_h"] = rebase(buf, rng)
    # Join mid-GOP, on a table boundary, as a real tune-in does.
    k = tslib.packet_at(times, 0.6)
    while k < tslib.count(buf) and tslib.pid_of(buf, k * 188) != 0:
        k += 1
    t0 = times[k]
    p["no_keyframe_for_s"] = wait
    return Built(buf[k * 188:], [t - t0 for t in times[k:]], p, ["no-keyframe-at-start"])


def v_no_keyframe(b, path):
    video, _a, _i = tslib.pids_by_kind(b.buf)
    keys = tslib.keyframes(b.buf, video, "h264")
    at = b.times[keys[0]] if keys else None
    b.expect("first_keyframe_at_s", None if at is None else round(at, 2),
             at is not None and at >= b.params["no_keyframe_for_s"] - 0.8)
    first_video = next(i for i in range(tslib.count(b.buf)) if tslib.pid_of(b.buf, i * 188) == video)
    b.expect("video_before_first_keyframe_s", round(at - b.times[first_video], 2) if at else None,
             at is not None and at - b.times[first_video] >= 2.0)


def c_corrupt(tmp, rng, path):
    p, buf, times = start_clean(tmp, rng)
    p["clock_base_h"] = rebase(buf, rng)
    at, span = round(rng.uniform(10, 36), 1), round(rng.uniform(5.0, 15.0), 1)
    drop, flip = round(rng.uniform(0.01, 0.04), 3), round(rng.uniform(0.005, 0.02), 3)
    info = tslib.programs(buf)
    buf, kept, stats = tslib.corrupt(buf, rng, tslib.packet_at(times, at),
                                     tslib.packet_at(times, at + span), drop, flip,
                                     protect=(0, info["pmt_pid"]))
    p.update(corrupt_at_s=at, corrupt_span_s=span, drop_rate=drop, flip_rate=flip, **stats)
    return Built(buf, [times[i] for i in kept], p, ["corrupt-packets", "continuity-errors"])


def v_corrupt(b, path):
    errs = sum(tslib.cc_errors(b.buf).values())
    b.expect("continuity_errors", errs, errs >= 5)
    n, lines = remux_probe(path, "Packet corrupt", "debug")
    n2, lines2 = remux_probe(path, "Continuity check failed", "debug")
    b.expect("ffmpeg_corrupt_lines", {"lines": n, "first": lines[:2]}, True)
    b.expect("ffmpeg_continuity_lines", {"lines": n2, "first": lines2[:1]}, n2 >= 1)


def c_http_error(tmp, rng, path):
    status = rng.choice([401, 403, 404, 406, 456, 458, 500, 502, 503, 509])
    return Built(bytearray(), [], {"status": status}, ["http-error"], end="closed", status=status,
                 end_ms=0.0)


def v_http_error(b, path):
    b.expect("status", b.status, b.status >= 400 and len(b.buf) == 0)


def c_empty_close(tmp, rng, path):
    wait = round(rng.uniform(0.2, 4.0), 1)
    return Built(bytearray(), [], {"close_after_s": wait}, ["empty-body", "upstream-close"],
                 end="closed", end_ms=wait * 1000)


def v_empty_close(b, path):
    b.expect("bytes", len(b.buf), len(b.buf) == 0 and b.status == 200)


def c_burst_stall(tmp, rng, path):
    dur = round(rng.uniform(24, 50), 1)
    p, buf, times = start_clean(tmp, rng, duration=dur)
    p["clock_base_h"] = rebase(buf, rng)
    speed = round(rng.uniform(8, 20), 1)
    p["burst_speed"] = speed
    return Built(buf, [t / speed for t in times], p, ["burst-then-stall", "half-open"], end="half-open")


def v_burst_stall(b, path):
    media = tslib.summary(b.buf)["pcr_span_s"]
    wall = b.times[-1]
    b.expect("media_s_delivered_in_wall_s", {"media_s": media, "wall_s": round(wall, 2)},
             media / max(wall, 0.01) > 5 and b.end == "half-open")


def c_keepalive(tmp, rng, path):
    dur = round(rng.uniform(40, 60), 1)
    p, buf, times = start_clean(tmp, rng, duration=dur)
    video, audio, _i = tslib.pids_by_kind(buf)
    p["nulled_packets"] = tslib.null_pid(buf, [video, audio])
    return Built(buf, times, p, ["keepalive-no-media", "half-open"], end="half-open")


def v_keepalive(b, path):
    left = sorted({tslib.pid_of(b.buf, i * 188) for i in range(tslib.count(b.buf))})
    b.expect("pids_left", left, all(pid in (0, 0x11, 0x1000, tslib.NULL_PID) for pid in left))
    packets = len(ff_packets(path, "v")) + len(ff_packets(path, "a"))
    b.expect("media_packets_ffprobe_reads", packets, packets == 0)


def c_frozen(tmp, rng, path):
    at = round(rng.uniform(16, 30), 1)
    p, buf, times = start_clean(tmp, rng, freeze_at=at, gop=2.0)
    p["clock_base_h"] = rebase(buf, rng)
    _v, audio, _i = tslib.pids_by_kind(buf)
    p["nulled_packets"] = tslib.null_pid(buf, [audio], start=tslib.packet_at(times, at))
    p["frozen_from_s"] = at
    return Built(buf, times, p, ["frozen-picture", "audio-stops"])


def v_frozen(b, path):
    at = b.params["frozen_from_s"]
    before = frame_diffs(path, max(0.0, at - 6), 50)
    after = frame_diffs(path, at + 4, 50)
    b.expect("mean_luma_change", {"moving": round(sum(before) / max(1, len(before)), 3),
                                  "frozen": round(sum(after) / max(1, len(after)), 3)},
             bool(before) and bool(after) and max(after) < 0.5 and sum(before) / len(before) > 1.0)
    a = [t for t, _k in ff_packets(path, "a")]
    v = [t for t, _k in ff_packets(path, "v")]
    b.expect("video_runs_past_audio_s", round(max(v) - max(a), 2) if a and v else None,
             bool(a) and bool(v) and max(v) - max(a) > 20)


def c_film(tmp, rng, path):
    p, buf, times = start_clean(tmp, rng, src_fps=24, fps=30, film=True, gop=2.0)
    p["clock_base_h"] = rebase(buf, rng)
    return Built(buf, times, p, ["film-padded-30fps"])


def v_film(b, path):
    d = frame_diffs(path, 4, 151)
    still = [i for i, x in enumerate(d) if x < 0.25]
    spacing = sorted({y - x for x, y in zip(still, still[1:])})
    b.expect("repeated_frames", {"of": len(d), "repeated": len(still), "spacing": spacing},
             len(d) >= 100 and abs(len(still) / len(d) - 0.2) < 0.04 and spacing == [5])


# (name, stream id, builder, verifier, needs_encoder)
CLASSES = [
    ("clean_gop1", 101, c_clean(1.0), v_clean, None),
    ("clean_gop2", 102, c_clean(2.0), v_clean, None),
    ("irregular_gop", 103, c_irregular, v_irregular, None),
    ("pts_wrap", 104, c_wrap, v_wrap, None),
    ("jump_forward", 105, c_jump(8, 1500, 1, "clock-jump-forward"), v_jump, None),
    ("jump_backward", 106, c_jump(8, 1500, -1, "clock-jump-backward"), v_jump, None),
    ("jump_forward_hours", 107, c_jump(4000, 60000, 1, "clock-jump-forward"), v_jump, None),
    ("jump_backward_hours", 108, c_jump(4000, 25000, -1, "clock-jump-backward"), v_jump, None),
    ("clock_storm", 109, c_storm, v_storm, None),
    ("late_params_h264", 110, c_late_params("h264"), v_late_params, None),
    ("late_params_hevc", 111, c_late_params("hevc"), v_late_params, "libx265"),
    ("hevc_clean", 112, c_hevc, v_hevc, "libx265"),
    ("late_pat_pmt", 113, c_late_pmt, v_late_pmt, None),
    ("audio_dropout", 114, c_audio_gap(False), v_audio_gap, None),
    ("audio_late_start", 115, c_audio_gap(True), v_audio_gap, None),
    ("half_open", 116, c_cut("half-open", "half-open", 14, 36), v_cut, None),
    ("upstream_close", 117, c_cut("closed", "upstream-close", 8, 40), v_cut, None),
    ("pause_burst", 118, c_pause, v_pause, None),
    ("no_keyframe_start", 119, c_no_keyframe, v_no_keyframe, None),
    ("corrupt_packets", 120, c_corrupt, v_corrupt, None),
    ("http_error", 121, c_http_error, v_http_error, None),
    ("empty_close", 122, c_empty_close, v_empty_close, None),
    ("burst_then_stall", 123, c_burst_stall, v_burst_stall, None),
    ("keepalive_no_media", 124, c_keepalive, v_keepalive, None),
    ("frozen_no_audio", 125, c_frozen, v_frozen, None),
    ("film_padded_30", 126, c_film, v_film, None),
]


def build_one(name, sid, builder, verifier, set_name, seed, out):
    rng = random.Random("%s|%s|%s" % (set_name, seed, name))
    path = os.path.join(out, name)
    tmp = tempfile.mkdtemp(prefix="live-replay-synth-")
    try:
        b = builder(tmp, rng, path)
        reads = capture.reads_from_times(b.times) if b.times else []
        end_ms = b.end_ms if b.end_ms is not None else (reads[-1][0] if reads else 0.0)
        probe_file = os.path.join(tmp, "feed.ts")
        with open(probe_file, "wb") as f:
            f.write(b.buf)
        verifier(b, probe_file)
        meta = {
            "label": "%s:%s" % (set_name, name),
            "source": "synthetic",
            "stream_id": str(sid),
            "faults": b.faults,
            "end": b.end,
            "end_ms": end_ms,
            "response": {"status": b.status, "headers": {"content-type": "video/mp2t"}},
            "synth": {"class": name, "set": set_name, "params": b.params},
            "verification": dict(b.checks, ok=b.ok),
        }
        if b.buf:
            meta["ts"] = tslib.summary(b.buf)
        return capture.write(path, bytes(b.buf), reads, meta)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--set", choices=["dev", "sealed"], help="which split to build")
    ap.add_argument("--seed", help="any string; with --set it fixes every parameter")
    ap.add_argument("--out", help="output directory (must be outside any git checkout)")
    ap.add_argument("--only", help="comma-separated class names")
    ap.add_argument("--list", action="store_true", help="print the fault classes and exit")
    a = ap.parse_args(argv)
    if a.list:
        for name, sid, _b, _v, need in CLASSES:
            print("%d\t%s%s" % (sid, name, "\t(needs %s)" % need if need else ""))
        return 0
    if not (a.set and a.seed and a.out):
        ap.error("--set, --seed and --out are required")
    root = capture.inside_git_checkout(a.out if os.path.exists(a.out) else os.path.dirname(os.path.abspath(a.out)))
    if root:
        ap.error("refusing to write captures inside the git checkout at %s" % root)
    only = set(a.only.split(",")) if a.only else None
    os.makedirs(a.out, exist_ok=True)
    manifest_path = os.path.join(a.out, "manifest.json")
    streams = {}
    if only and os.path.exists(manifest_path):
        with open(manifest_path) as f:
            streams = json.load(f).get("streams", {})
    failed = []
    for name, sid, builder, verifier, need in CLASSES:
        if only and name not in only:
            continue
        if need and not has_encoder(need):
            print("skip  %-22s no %s encoder in this ffmpeg" % (name, need), file=sys.stderr)
            continue
        meta = build_one(name, sid, builder, verifier, a.set, a.seed, a.out)
        ok = meta["verification"]["ok"]
        print("%s  %-22s id=%d %6.1fs %8d bytes  %s" % (
            "ok  " if ok else "FAIL", name, sid, meta["duration_s"], meta["bytes"],
            ",".join(meta["faults"]) or "clean"), file=sys.stderr)
        if not ok:
            failed.append(name)
        streams[str(sid)] = {"dir": name, "label": meta["label"], "faults": meta["faults"]}
    with open(manifest_path, "w") as f:
        json.dump({"format": "live-replay-set/1", "set": a.set, "streams": streams}, f,
                  indent=2, sort_keys=True)
        f.write("\n")
    if failed:
        print("verification failed: %s" % ", ".join(failed), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
