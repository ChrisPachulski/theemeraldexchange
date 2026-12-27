"""ffmpeg / ffprobe / print-args subprocess work. No policy lives here."""
import json
import math
import os
import re
import signal
import subprocess
import tempfile
import time


class StepError(RuntimeError):
    """A step failed; `detail` is safe to journal once scrubbed."""

    def __init__(self, what, detail=""):
        super().__init__(what)
        self.what, self.detail = what, detail


def _stop_group(proc):
    """Stop our own child and whatever it started: SIGTERM, then SIGKILL."""
    try:
        os.killpg(proc.pid, signal.SIGTERM)
        proc.wait(timeout=10)
    except (ProcessLookupError, subprocess.TimeoutExpired):
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()


class Preempted(Exception):
    """Our own child was stopped because the box is wanted for something else."""


def run(cmd, timeout, cwd=None, nice=None, capture_stdout=False, should_abort=None,
        poll_secs=2.0):
    """Run to completion in its own process group; kill only that group on timeout.

    Returns (returncode, stdout, stderr_tail). returncode is None on timeout.
    `should_abort()` is asked every `poll_secs` while the child runs; a truthy
    answer (the reason) stops the child at once and raises Preempted.
    """
    if nice:
        cmd = ["nice", "-n", str(int(nice)), *cmd]
    with tempfile.TemporaryFile() as err, tempfile.TemporaryFile() as out:
        proc = subprocess.Popen(  # noqa: S603 (argv list, no shell)
            cmd,
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            stdout=out if capture_stdout else subprocess.DEVNULL,
            stderr=err,
            start_new_session=True,
        )
        deadline = time.monotonic() + timeout
        try:
            while True:
                left = deadline - time.monotonic()
                if left <= 0:
                    _stop_group(proc)
                    rc = None
                    break
                try:
                    rc = proc.wait(timeout=min(left, poll_secs) if should_abort else left)
                    break
                except subprocess.TimeoutExpired:
                    reason = should_abort() if should_abort else None
                    if reason:
                        # The exception handler owns cleanup. Signalling a reaped
                        # group again can race a disappearing or reused PID.
                        raise Preempted(str(reason)) from None
        except BaseException:  # Ctrl-C / SIGTERM: never leave our child running
            _stop_group(proc)
            raise
        err.seek(0)
        tail = err.read()[-3000:].decode("utf-8", "replace")
        out.seek(0)
        return rc, out.read().decode("utf-8", "replace") if capture_stdout else "", tail


def _ffprobe_json(ffprobe, args, timeout=120):
    rc, out, err = run([ffprobe, "-v", "error", *args, "-of", "json"], timeout, capture_stdout=True)
    if rc != 0:
        raise StepError("ffprobe failed", err)
    return json.loads(out or "{}")


def _rate(text):
    try:
        num, _, den = str(text).partition("/")
        val = float(num) / float(den or 1)
        return val if math.isfinite(val) and val > 0 else None
    except (ValueError, ZeroDivisionError):
        return None


def detect_hdr(video):
    """Same labels as media-core's probe (crates/media-core/src/probe.rs)."""
    for sd in video.get("side_data_list") or []:
        kind = sd.get("side_data_type", "")
        if "Dolby Vision" in kind or "DOVI" in kind:
            prof = sd.get("dv_profile")
            return f"Dolby Vision P{prof}" if isinstance(prof, int) else "Dolby Vision"
    return {"smpte2084": "HDR10", "arib-std-b67": "HLG"}.get(video.get("color_transfer"))


def facts_from_probe(doc, path, frame_level_dv=False):
    """The grant-shaped `file` object plus what the bench itself needs."""
    streams = doc.get("streams") or []
    video = next(
        (s for s in streams if s.get("codec_type") == "video"
         and not (s.get("disposition") or {}).get("attached_pic")),
        None,
    )
    if video is None:
        raise StepError("no video stream")
    fmt = doc.get("format") or {}
    duration = float(fmt.get("duration") or 0)
    hdr = detect_hdr(video)
    if hdr is None and frame_level_dv:
        hdr = "Dolby Vision"
    audio = [
        {
            "index": s.get("index", 0),
            "codec": s.get("codec_name"),
            "channels": s.get("channels"),
            "language": (s.get("tags") or {}).get("language"),
        }
        for s in streams
        if s.get("codec_type") == "audio"
    ]
    tag = (video.get("codec_tag_string") or "").strip() or None
    return {
        "file": {
            "path": path,
            "container": (fmt.get("format_name") or "").split(",")[0].strip() or None,
            "size_bytes": int(fmt.get("size") or 0),
            "duration_secs": int(duration) if duration > 0 else None,
            "video_codec": video.get("codec_name"),
            "video_height": video.get("height"),
            "video_profile": video.get("profile"),
            "video_codec_tag": tag,
            "hdr_format": hdr,
            "audio_tracks_json": json.dumps(audio),
            "subtitle_tracks_json": "[]",
        },
        "duration": duration,
        "fps": _rate(video.get("avg_frame_rate")) or _rate(video.get("r_frame_rate")) or 24.0,
        "width": video.get("width"),
    }


def probe_title(ffprobe, path):
    doc = _ffprobe_json(ffprobe, ["-show_format", "-show_streams", path])
    video = next((s for s in doc.get("streams") or [] if s.get("codec_type") == "video"), {})
    dv = False
    # The grant's back-fill: Profile 5 in Matroska has no stream-level DV box.
    if video.get("codec_name") in ("hevc", "h265") and detect_hdr(video) is None:
        rc, out, _ = run(
            [ffprobe, "-v", "error", "-select_streams", "v:0", "-read_intervals", "%+#1",
             "-show_frames", "-show_streams", "-print_format", "json", path],
            30, capture_stdout=True,
        )
        dv = rc == 0 and ("Dolby Vision" in out or "DOVI configuration" in out)
    return facts_from_probe(doc, path, frame_level_dv=dv)


def keyframes_near(ffprobe, path, t, window=20.0):
    """Video keyframe times in [t, t + window]; empty on any failure."""
    rc, out, _ = run(
        [ffprobe, "-v", "error", "-select_streams", "v:0",
         "-read_intervals", f"{max(0.0, t):.3f}%+{window:g}",
         "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0", path],
        120, capture_stdout=True,
    )
    if rc != 0:
        return []
    times = []
    for line in out.splitlines():
        parts = line.split(",")
        if len(parts) >= 2 and "K" in parts[1]:
            try:
                times.append(float(parts[0]))
            except ValueError:
                pass
    return sorted(times)


def print_args(cmd, request, env=None):
    """Ask the transcoder for its argv. `cmd` is an argv list."""
    try:
        proc = subprocess.run(  # noqa: S603
            cmd, input=json.dumps(request), capture_output=True, text=True, timeout=60, env=env
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise StepError("print-args could not run", str(exc)) from exc
    if proc.returncode != 0:
        raise StepError("print-args failed", proc.stderr[-2000:])
    return json.loads(proc.stdout)


def concat_segments(session_dir, out_path):
    """Join the HLS output into one file, in playlist order.

    Returns (segment_count, bytes). MPEG-TS segments concatenate as they are;
    fMP4 segments need their init segment first (the playlist's EXT-X-MAP).
    """
    names, init = [], None
    playlist = os.path.join(session_dir, "index.m3u8")
    if os.path.exists(playlist):
        with open(playlist, encoding="utf-8", errors="replace") as fh:
            for line in fh:
                line = line.strip()
                m = re.match(r'#EXT-X-MAP:URI="([^"]+)"', line)
                if m:
                    init = os.path.basename(m.group(1))
                elif line and not line.startswith("#"):
                    names.append(os.path.basename(line))
    if not names:
        names = sorted(n for n in os.listdir(session_dir) if n.startswith("seg_"))
    if not names:
        raise StepError("encode wrote no segments")
    total = 0
    with open(out_path, "wb") as dst:
        for name in ([init] if init else []) + names:
            with open(os.path.join(session_dir, name), "rb") as src:
                while chunk := src.read(1 << 20):
                    dst.write(chunk)
                    total += len(chunk)
    return len(names), total


def video_stats(ffprobe, path):
    """Size, frame count, frame rate and payload bytes of the video stream."""
    doc = _ffprobe_json(
        ffprobe,
        ["-select_streams", "v:0", "-show_entries",
         "stream=codec_name,width,height,pix_fmt:packet=size,pts_time", path],
        timeout=300,
    )
    stream = (doc.get("streams") or [{}])[0]
    packets = doc.get("packets") or []
    sizes = [int(p["size"]) for p in packets if "size" in p]
    pts = sorted(float(p["pts_time"]) for p in packets if p.get("pts_time") not in (None, "N/A"))
    frames = len(sizes)
    if frames < 2 or len(pts) < 2 or pts[-1] <= pts[0]:
        raise StepError("output has no measurable video")
    fps = (len(pts) - 1) / (pts[-1] - pts[0])
    secs = frames / fps
    return {
        "codec": stream.get("codec_name"),
        "width": stream.get("width"),
        "height": stream.get("height"),
        "pix_fmt": stream.get("pix_fmt"),
        "frames": frames,
        "fps": round(fps, 3),
        "secs": secs,
        "video_bytes": sum(sizes),
        "video_kbps": round(sum(sizes) * 8 / secs / 1000, 1),
    }


def has_filter(ffmpeg, name):
    rc, out, _ = run([ffmpeg, "-hide_banner", "-filters"], 30, capture_stdout=True)
    return rc == 0 and re.search(rf"\s{re.escape(name)}\s", out) is not None


def has_encoder(ffmpeg, name):
    rc, out, _ = run([ffmpeg, "-hide_banner", "-encoders"], 30, capture_stdout=True)
    return rc == 0 and re.search(rf"\s{re.escape(name)}\s", out) is not None


def source_reference_cmd(ffmpeg, src, start, secs, width, height, out_path, threads, lossless_x264):
    """Lossless 8-bit copy of the source scene at the encode's output size.

    Scaling uses ffmpeg's default (bicubic), the same kernel the transcoder's
    own `scale=-2:H` uses, so the score reflects the encoder, not the scaler.
    """
    codec = (
        ["-c:v", "libx264", "-preset", "ultrafast", "-qp", "0"]
        if lossless_x264
        else ["-c:v", "ffv1", "-level", "3", "-g", "1"]
    )
    return [
        ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin", "-y",
        "-ss", str(start), "-fflags", "+genpts", "-i", src, "-t", f"{secs:g}",
        "-map", "0:v:0", "-an", "-sn",
        "-vf", f"scale={width}:{height},format=yuv420p",
        "-threads", str(threads), *codec, "-f", "matroska", out_path,
    ]


def _index_chain(skip):
    # Pair frames by index, not by container timestamps (TS and fMP4 start at
    # different offsets); `skip` drops leading frames to undo a seek mismatch.
    select = f"select='gte(n,{skip})'," if skip > 0 else ""
    return f"{select}settb=1/1000,setpts=N*40"


def psnr_cmd(ffmpeg, dist, ref, offset, frames=36):
    d, r = _index_chain(max(0, offset)), _index_chain(max(0, -offset))
    graph = (
        f"[0:v]{d},scale=480:270,format=yuv420p[d];"
        f"[1:v]{r},scale=480:270,format=yuv420p[r];[d][r]psnr=shortest=1"
    )
    return [ffmpeg, "-hide_banner", "-nostdin", "-loglevel", "info", "-i", dist, "-i", ref,
            "-lavfi", graph, "-frames:v", str(frames), "-f", "null", "-"]


def parse_psnr(stderr):
    hits = re.findall(r"PSNR .*?average:([0-9.]+|inf)", stderr)
    return float(hits[-1]) if hits else None


def vmaf_cmd(ffmpeg, dist, ref, offset, log_name, model, threads):
    model_arg = f"path={model}" if "/" in model else f"version={model}"
    d, r = _index_chain(max(0, offset)), _index_chain(max(0, -offset))
    graph = (
        f"[0:v]{d},format=yuv420p[d];[1:v]{r},format=yuv420p[r];"
        f"[d][r]libvmaf=model={model_arg}:n_threads={threads}:log_fmt=json:"
        f"log_path={log_name}:shortest=1:repeatlast=0"
    )
    return [ffmpeg, "-hide_banner", "-nostdin", "-loglevel", "error",
            "-threads", str(threads), "-i", dist, "-threads", str(threads), "-i", ref,
            "-filter_threads", str(threads), "-lavfi", graph, "-f", "null", "-"]


def percentile(sorted_values, pct):
    if not sorted_values:
        return None
    pos = (len(sorted_values) - 1) * pct / 100
    lo, hi = math.floor(pos), math.ceil(pos)
    return sorted_values[lo] + (sorted_values[hi] - sorted_values[lo]) * (pos - lo)


def vmaf_stats(scores):
    """Pooled per-frame scores: mean, harmonic mean, low percentiles, min."""
    if not scores:
        raise StepError("VMAF log has no frames")
    ordered = sorted(scores)
    return {
        "mean": round(sum(scores) / len(scores), 3),
        # libvmaf's convention: harmonic mean of (score + 1), minus 1.
        "harmonic_mean": round(len(scores) / sum(1 / (s + 1) for s in scores) - 1, 3),
        "p1": round(percentile(ordered, 1), 3),
        "p5": round(percentile(ordered, 5), 3),
        "min": round(ordered[0], 3),
        "frames": len(scores),
    }


def read_vmaf_log(path):
    with open(path, encoding="utf-8") as fh:
        doc = json.load(fh)
    return [f["metrics"]["vmaf"] for f in doc.get("frames", []) if "vmaf" in f.get("metrics", {})]
