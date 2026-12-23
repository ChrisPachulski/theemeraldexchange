#!/usr/bin/env python3
"""The v2 analysis: one decode, then shots, flashing, speech, sound, picture, fusion.

    decode once ->  every frame, tiny     -> flashing.py (tight bounds), shots_net.py
                    2 frames a second     -> picture.py, by shot
    soundtrack  ->  speech.py (language), sound.py (evidence for violence)
    fusion.py   ->  violence and sex marks on shot boundaries

analyze.py --analyzer v2 calls analyze() here; v1 does not touch this file.
"""
from __future__ import annotations

import os
import subprocess
import tempfile
import time
from typing import Iterator, Optional

import numpy as np

import flashing
import fusion
import language
import media
import picture
import shots
import shots_net
import sound
import spans
import speech

ANALYZER_VERSION = "0.2.0"


# ------------------------------------------------------------------- decode

def decode(path: str, info: media.MediaInfo, fps: float, stills: Optional[str],
           threads: int = 0) -> Iterator[tuple[np.ndarray, np.ndarray]]:
    """Yield (flash grid, 48x27) thumbnails of every frame from a single decode.
    `stills`: also write 2 frames a second, SOURCE_HEIGHT high, to this MJPEG file."""
    gw, gh = shots.grid_size(info.display_aspect)
    nw, nh = shots_net.W, shots_net.H
    w = max(gw, nw)
    graph = (("[0:v:0]split[a][c];" if stills else "[0:v:0]null[a];")
             + f"[a]fps={fps:.6f}:start_time=0,split[a1][a2];"
             f"[a1]scale={gw}:{gh}:flags=area,format=rgb24,pad={w}:{gh}[p];"
             f"[a2]scale={nw}:{nh}:flags=area,format=rgb24,pad={w}:{nh}[q];[p][q]vstack[tiny]")
    cmd = ["ffmpeg", "-nostdin", "-v", "error", "-y"]
    if threads:
        cmd += ["-threads", str(threads)]
    if stills:
        sw = int(round(picture.SOURCE_HEIGHT * (info.display_aspect or 16 / 9) / 2)) * 2
        graph += f";[c]fps={picture.SAMPLE_FPS}:start_time=0,scale={sw}:{picture.SOURCE_HEIGHT}[still]"
    cmd += ["-i", path, "-filter_complex", graph]
    if stills:
        cmd += ["-map", "[still]", "-c:v", "mjpeg", "-q:v", "3", "-f", "matroska", stills]
    cmd += ["-map", "[tiny]", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]
    size = w * (gh + nh) * 3
    with tempfile.TemporaryFile() as err:
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=err, bufsize=size * 8)
        n = 0
        try:
            while len(buf := proc.stdout.read(size)) == size:
                f = np.frombuffer(buf, np.uint8).reshape(gh + nh, w, 3)
                yield f[:gh, :gw], f[gh:, :nw]
                n += 1
            if proc.wait() != 0 and n == 0:
                err.seek(0)
                raise media.MediaError(f"ffmpeg decoded no frames: {err.read().decode(errors='replace').strip()}")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()


def read_stills(path: str) -> Iterator[np.ndarray]:
    info = media.probe(path)
    for _, f in media.iter_frames(path, info.width, info.height, picture.SAMPLE_FPS, vf="null"):
        yield f


# ------------------------------------------------------------------ picture

def picture_evidence(stills: str, shot_list, clip, nsfw, every_s: float = 4.0, most: int = 3):
    """(shot index of each crop, prompt-group scores, nudity log-odds) for the sampled frames."""
    probe_area, n = [], 0
    for f in read_stills(stills):
        if n % 60 == 0:
            probe_area.append(f)
        n += 1
    if n == 0:
        raise media.MediaError("no still frames were decoded")
    area = picture.active_area(probe_area)
    del probe_area
    wanted: dict[int, list[int]] = {}
    for i, frames in enumerate(picture.pick_samples(shot_list, n, every_s=every_s, most=most)):
        for f in frames:
            wanted.setdefault(f, []).append(i)
    shot_of, groups, odds = [], [], []
    for k, f in enumerate(read_stills(stills)):
        if k not in wanted:
            continue
        g = clip.groups(clip.embed(picture.crops(f, clip.size, area)))
        z = nsfw.score(picture.crops(f, nsfw.size, area))
        for i in wanted[k]:
            shot_of += [i] * len(g)
            groups.append(g)
            odds.append(z)
    return np.array(shot_of), np.concatenate(groups), np.concatenate(odds)


# ----------------------------------------------------------------- language

def language_pass(film: str, info: media.MediaInfo, subs: Optional[str], subs_language: str,
                  audio: Optional[np.ndarray], track: Optional[dict], recogniser, notes: list) -> Optional[tuple[list, bool]]:
    """`language` marks and whether they rest on listening alone, or None when the
    film could not be checked."""
    with tempfile.TemporaryDirectory(prefix="family-filter-") as tmp:
        cues = None
        if subs:
            cues = language.load_subtitles(subs)
        else:
            out = os.path.join(tmp, "embedded.srt")
            chosen = media.extract_subtitles(film, out, info, subs_language)
            tag = (chosen or {}).get("language") or ""
            if chosen and not chosen["forced"] and tag in ("", "und", "en", "eng"):
                cues = language.load_subtitles(out)
                notes.append(f"language: used embedded subtitle track {chosen['index']}")
    foreign = track is not None and track["language"] not in ("", "und", "en", "eng")
    if cues:
        if audio is None or foreign:
            notes.append("language: no English soundtrack to time the words by, whole subtitle cues are muted")
            return speech.marks_from_whole_cues(cues, info.duration_ms), False
        marks, counts = speech.marks_from_subtitles(cues, audio, recogniser(), info.duration_ms)
        notes.append(f"language: {counts['aligned']} words timed on the soundtrack, {counts['searched']} found "
                     f"by searching around their cue, "
                     f"{counts['whole_cue']} muted by whole cue")
        return marks, False
    if audio is None:
        notes.append("language: NOT CHECKED, no subtitles and no soundtrack")
        return None
    if foreign:
        notes.append(f"language: NOT CHECKED, no subtitles and the soundtrack is tagged {track['language']}")
        return None
    segments, primed = recogniser().listen(audio)
    if not speech.usable(segments):
        notes.append("language: NOT CHECKED, the soundtrack could not be transcribed as English")
        return None
    notes.append(f"language: transcribed, {sum(len(s['words']) for s in segments)} words")
    return speech.marks_from_hits(speech.confirmed_hits(segments, primed), audio, info.duration_ms), True


# ---------------------------------------------------------------------- all

def analyze(film: str, media_kind: str, media_id: int, detectors=("flashing", "language", "visual"),
            subs: Optional[str] = None, subs_language: str = "en", model_root: Optional[str] = None,
            max_fps: float = 60.0, threads: int = 2, log=lambda msg: None) -> tuple[dict, list[int], dict]:
    """Returns (marks document, boundary times in ms, stats), like analyze.analyze."""
    t_start = time.monotonic()
    info = media.probe(film)
    film_secs = info.duration_ms / 1000.0
    stats: dict = {"film_secs": film_secs, "passes": {}, "notes": []}
    notes, passes = stats["notes"], stats["passes"]
    marks: list[dict] = []
    checked: set[str] = set()
    by_ear = False
    bounds: list = []
    want_picture = "visual" in detectors and info.has_video
    if not info.has_video and ("flashing" in detectors or "visual" in detectors):
        notes.append("no video stream: flashing, violence and sex not checked")

    def timed(name, t0):
        passes[name] = time.monotonic() - t0
        log(f"{name}: {passes[name]:.0f} s")

    # Fail on a missing model now, not after an hour of decoding.
    weights = fusion.load_weights() if want_picture else None
    clip = picture.Clip(model_root, threads) if want_picture else None
    nsfw = picture.Nsfw(model_root, threads) if want_picture else None
    if "language" in detectors:
        import model_files
        model_files.require(speech.MODEL, model_root)

    with tempfile.TemporaryDirectory(prefix="family-filter-") as tmp:
        stills = os.path.join(tmp, "stills.mkv") if want_picture else None
        if info.has_video and ("flashing" in detectors or want_picture):
            t0 = time.monotonic()
            fps = min(info.fps, max_fps)
            net = shots_net.ShotNet(fps, model_root, workers=threads)
            flash = flashing.FlashDetector(fps, cell_px=flashing.REF_W / 64, tight=True, together=True) \
                if "flashing" in detectors else None
            for grid, tiny in decode(film, info, fps, stills, threads):
                net.push(tiny)
                if flash:
                    flash.push(grid)
            bounds = net.finish()
            if flash:
                checked.add("flashing")
                lights = flashing.events_to_marks(flash.finish(), shots_net.edge_times(bounds), info.duration_ms)
                for m in lights:            # for a parent to read; the figures are in v1's note
                    m["note"] = ("Fast flashing over a large part of the picture" if m["level"] == 3
                                 else "Flashing close to the safety limit")
                marks += lights
            timed("decode+shots+flashing", t0)

        audio = track = None
        if "language" in detectors or want_picture:
            t0 = time.monotonic()
            track = speech.pick_stream(speech.audio_streams(film))
            if track:
                audio = speech.load_audio(film, track["index"])
                if not len(audio):
                    audio = None
            timed("audio", t0)

        if "language" in detectors:
            t0 = time.monotonic()
            got = language_pass(film, info, subs, subs_language, audio, track,
                                lambda: speech.Speech(model_root, threads), notes)
            if got is not None:
                checked.add("language")
                marks += got[0]
                by_ear = got[1]
            timed("language", t0)

        if want_picture:
            sounds = None
            if audio is not None:
                t0 = time.monotonic()
                sounds = sound.SoundTagger(model_root, threads).scan(audio)
                timed("sound", t0)
            else:
                notes.append("no soundtrack: violence judged on the picture alone")
            t0 = time.monotonic()
            shot_list = shots_net.shots_from(bounds, info.duration_ms)
            parts, owner = fusion.pieces(shot_list)
            evidence = picture_evidence(stills, parts, clip, nsfw)
            features = fusion.shot_features(parts, *evidence, sounds, weights["usual"])
            features["blank"] = shots_net.blank_shots(parts, net.blank, fps)
            found = fusion.marks(features, parts, weights, info.duration_ms, owner=owner)
            checked.update(("violence", "sex"))
            marks += found
            stats["shots"] = len(shot_list)
            timed("picture", t0)

    marks.sort(key=lambda m: (m["start_ms"], m["end_ms"], m["category"]))
    doc = {
        "media_kind": media_kind,
        "media_id": int(media_id),
        "analyzer_version": ANALYZER_VERSION,
        "duration_ms": info.duration_ms,
        "analysis_secs": round(time.monotonic() - t_start, 1),
        "by_ear": by_ear,
        "checked": sorted(checked),
        "marks": marks,
    }
    problems = spans.validate_document(doc)
    if problems:
        raise RuntimeError("internal error, invalid marks document: " + "; ".join(problems[:5]))
    stats["speed"] = {k: (round(film_secs / v, 1) if v > 0 else None) for k, v in passes.items()}
    return doc, shots_net.edge_times(bounds), stats
