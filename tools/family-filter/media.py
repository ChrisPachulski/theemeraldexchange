"""ffprobe / ffmpeg helpers shared by the detectors.

Everything here reads the film; nothing writes to it. Frames come out of an
ffmpeg child process as raw RGB24 on a pipe, already scaled down, so the
Python side only ever handles thumbnails.
"""
from __future__ import annotations

import json
import shutil
import subprocess
from dataclasses import dataclass, field
from fractions import Fraction
from typing import Iterator, Optional

import numpy as np

TEXT_SUBTITLE_CODECS = {"subrip", "srt", "ass", "ssa", "webvtt", "mov_text", "text"}


class MediaError(RuntimeError):
    pass


def have_ffmpeg() -> bool:
    return bool(shutil.which("ffmpeg") and shutil.which("ffprobe"))


@dataclass
class MediaInfo:
    duration_ms: int
    fps: float
    width: int
    height: int
    display_aspect: float
    has_video: bool = True
    subtitle_streams: list = field(default_factory=list)  # [{index, codec, language, forced}]


def _ratio(text: Optional[str]) -> float:
    if not text or text in ("0/0", "N/A"):
        return 0.0
    try:
        return float(Fraction(text.replace(":", "/")))
    except (ValueError, ZeroDivisionError):
        return 0.0


def probe(path: str) -> MediaInfo:
    cmd = ["ffprobe", "-v", "error", "-print_format", "json", "-show_format", "-show_streams", path]
    try:
        out = subprocess.run(cmd, capture_output=True, check=True).stdout
    except FileNotFoundError as e:
        raise MediaError("ffprobe not found on PATH") from e
    except subprocess.CalledProcessError as e:
        raise MediaError(f"ffprobe failed: {e.stderr.decode(errors='replace').strip()}") from e
    doc = json.loads(out)
    streams = doc.get("streams", [])
    video = next(
        (s for s in streams if s.get("codec_type") == "video"
         and not (s.get("disposition") or {}).get("attached_pic")),
        None,
    )
    duration = float(doc.get("format", {}).get("duration") or 0.0)
    subs = []
    sub_pos = 0
    for s in streams:
        if s.get("codec_type") != "subtitle":
            continue
        tags = s.get("tags") or {}
        subs.append({
            "index": sub_pos,
            "codec": s.get("codec_name", ""),
            "language": (tags.get("language") or "").lower(),
            "forced": bool((s.get("disposition") or {}).get("forced")),
            "text": s.get("codec_name", "") in TEXT_SUBTITLE_CODECS,
        })
        sub_pos += 1
    if video is None:
        return MediaInfo(int(round(duration * 1000)), 0.0, 0, 0, 0.0, False, subs)
    if not duration:
        duration = float(video.get("duration") or 0.0)
    fps = _ratio(video.get("avg_frame_rate")) or _ratio(video.get("r_frame_rate")) or 25.0
    w, h = int(video["width"]), int(video["height"])
    sar = _ratio(video.get("sample_aspect_ratio")) or 1.0
    return MediaInfo(int(round(duration * 1000)), fps, w, h, (w * sar) / h, True, subs)


def iter_frames(path: str, width: int, height: int, fps: float,
                vf: Optional[str] = None, threads: int = 0) -> Iterator[tuple[int, np.ndarray]]:
    """Yield (index, frame) with frame an (height, width, 3) uint8 RGB array.

    The stream is forced to a constant `fps` on the film's own timeline
    (frame i is at i / fps seconds from presentation time zero), so indexes
    convert to player positions without per-frame timestamps.
    """
    chain = vf or f"scale={width}:{height}:flags=area"
    cmd = ["ffmpeg", "-nostdin", "-v", "error"]
    if threads:
        cmd += ["-threads", str(threads)]
    cmd += ["-i", path, "-map", "0:v:0", "-an", "-sn", "-dn",
            "-vf", f"fps={fps:.6f}:start_time=0,{chain}",
            "-pix_fmt", "rgb24", "-f", "rawvideo", "-"]
    size = width * height * 3
    try:
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=size * 8)
    except FileNotFoundError as e:
        raise MediaError("ffmpeg not found on PATH") from e
    index = 0
    try:
        while True:
            buf = proc.stdout.read(size)
            if len(buf) < size:
                break
            yield index, np.frombuffer(buf, dtype=np.uint8).reshape(height, width, 3)
            index += 1
        proc.stdout.close()
        err = proc.stderr.read().decode(errors="replace").strip()
        if proc.wait() != 0 and index == 0:
            raise MediaError(f"ffmpeg decoded no frames: {err}")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        for pipe in (proc.stdout, proc.stderr):
            if pipe and not pipe.closed:
                pipe.close()


def extract_subtitles(path: str, out_srt: str, info: Optional[MediaInfo] = None,
                      language: str = "en") -> Optional[dict]:
    """Write the best embedded text subtitle track to `out_srt`. None if there is none.

    Preference: a non-forced track in `language`, then any non-forced text
    track, then a forced one. Picture subtitles (PGS, VobSub) cannot be read
    without OCR and are ignored.
    """
    info = info or probe(path)
    text = [s for s in info.subtitle_streams if s["text"]]
    if not text:
        return None
    want = {language, {"en": "eng"}.get(language, language)}

    def rank(s):
        return (s["forced"], s["language"] not in want, s["index"])

    best = sorted(text, key=rank)[0]
    cmd = ["ffmpeg", "-nostdin", "-v", "error", "-y", "-i", path,
           "-map", f"0:s:{best['index']}", "-c:s", "srt", "-f", "srt", out_srt]
    res = subprocess.run(cmd, capture_output=True)
    if res.returncode != 0:
        raise MediaError(f"subtitle extraction failed: {res.stderr.decode(errors='replace').strip()}")
    return best
