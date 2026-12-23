#!/usr/bin/env python3
"""Family-filter analyzer: read a film (and its subtitles), write a marks document.

    analyze.py FILM [--subs FILE] --media-kind movie --media-id N -o marks.json
               [--analyzer v2] [--detectors flashing,language,visual] [--shots-out shots.json]

--analyzer v1 (the default, and the comparison baseline) is the first version.
v2 adds word-level timing and transcription, sound, and fitted shot-level
picture detection; it needs the model files (model_files.py) and more time.

The film is only ever read. The output is the body for PUT /content-marks
(see upload.py). Marks are suggestions to skip or mute; nothing is cut out of
any file. A help, not a guarantee.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import tempfile
import time

import flashing
import language
import media
import shots
import spans

ANALYZER_VERSION = "0.1.0"
ALL_DETECTORS = ("flashing", "language", "visual")


def _log(quiet: bool, msg: str) -> None:
    if not quiet:
        print(msg, file=sys.stderr, flush=True)


def analyze(film: str, media_kind: str, media_id: int, detectors=("flashing", "language"),
            subs: str | None = None, word_timing: str = "cue", word_times: str | None = None,
            shots_in: str | None = None, visual_detector: str = "clip-zs", visual_fps: float = 2.0,
            model_dir: str | None = None, max_fps: float = 60.0, subs_language: str = "en",
            quiet: bool = True) -> tuple[dict, list[int], dict]:
    """Returns (marks document, cut times in ms, stats)."""
    t_start = time.monotonic()
    info = media.probe(film)
    film_secs = info.duration_ms / 1000.0
    stats: dict = {"film_secs": film_secs, "passes": {}, "notes": []}
    marks: list[dict] = []
    cuts: list[int] = []
    # Categories really looked at. The player names the rest as not checked.
    checked: set[str] = set()

    need_frames = info.has_video and ("flashing" in detectors or
                                      (("visual" in detectors) and not shots_in))
    if shots_in:
        cuts = shots.load_shots(shots_in)

    if need_frames:
        # One full-rate decode feeds both the shot detector and the flash detector.
        t0 = time.monotonic()
        fps = min(info.fps, max_fps)
        gw, gh = shots.grid_size(info.display_aspect)
        shot_det = None if shots_in else shots.ShotDetector(fps)
        flash_det = flashing.FlashDetector(fps, cell_px=flashing.REF_W / 64) \
            if "flashing" in detectors else None
        for _, frame in media.iter_frames(film, gw, gh, fps):
            if shot_det:
                shot_det.push(frame)
            if flash_det:
                flash_det.push(frame)
        if shot_det:
            cuts = shot_det.finish()
        if flash_det:
            checked.add("flashing")
            marks += flashing.events_to_marks(flash_det.finish(), cuts, info.duration_ms)
        stats["passes"]["shots+flashing" if flash_det else "shots"] = time.monotonic() - t0
        _log(quiet, f"shots/flashing pass done: {len(cuts)} cuts")
    elif "flashing" in detectors:
        stats["notes"].append("flashing: no video stream, not checked")

    if "language" in detectors:
        t0 = time.monotonic()
        with tempfile.TemporaryDirectory(prefix="family-filter-") as tmp:
            subs_path = subs
            if not subs_path:
                out = os.path.join(tmp, "embedded.srt")
                chosen = media.extract_subtitles(film, out, info, subs_language)
                tag = (chosen or {}).get("language") or ""
                if chosen and (chosen["forced"] or tag not in ("", "und", "en", "eng")):
                    # A forced track holds a few lines, and the word list is
                    # English: neither can say the film was checked.
                    stats["notes"].append(
                        f"language: embedded track {chosen['index']} is "
                        f"{'forced' if chosen['forced'] else tag}, not usable")
                elif chosen:
                    subs_path = out
                    stats["notes"].append(
                        f"language: used embedded subtitle track {chosen['index']} "
                        f"({chosen['codec']}, {chosen['language'] or 'no language tag'})")
            if subs_path:
                checked.add("language")
                marks += language.detect_language(subs_path, word_timing, word_times, info.duration_ms)
            else:
                stats["notes"].append("language: NOT CHECKED, no subtitle file and no embedded text track")
        stats["passes"]["language"] = time.monotonic() - t0

    if "visual" in detectors:
        if not info.has_video:
            stats["notes"].append("visual: no video stream, not checked")
        else:
            import visual
            t0 = time.monotonic()
            scorer = visual.make_scorer(visual_detector, model_dir)
            stats["passes"]["visual-load"] = time.monotonic() - t0
            t0 = time.monotonic()
            checked.update(("violence", "sex"))
            marks += visual.detect_visual(film, scorer, cuts, info.duration_ms, visual_fps)
            stats["passes"]["visual"] = time.monotonic() - t0

    marks.sort(key=lambda m: (m["start_ms"], m["end_ms"], m["category"]))
    doc = {
        "media_kind": media_kind,
        "media_id": int(media_id),
        "analyzer_version": ANALYZER_VERSION,
        "duration_ms": info.duration_ms,
        "analysis_secs": round(time.monotonic() - t_start, 1),
        "checked": sorted(checked),
        "marks": marks,
    }
    problems = spans.validate_document(doc)
    if problems:
        raise RuntimeError("internal error, invalid marks document: " + "; ".join(problems[:5]))
    stats["speed"] = {k: (round(film_secs / v, 1) if v > 0 else None) for k, v in stats["passes"].items()}
    return doc, cuts, stats


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        description="Analyze a film for family filters and write a marks document (JSON). "
                    "The film is never modified. A help, not a guarantee.")
    ap.add_argument("film")
    ap.add_argument("--subs", help="SRT or WebVTT file; default: an embedded text subtitle track")
    ap.add_argument("--subs-language", default="en", help="preferred embedded track language (default en)")
    ap.add_argument("--media-kind", required=True, help="media-core kind, e.g. movie")
    ap.add_argument("--media-id", required=True, type=int)
    ap.add_argument("-o", "--out", required=True, help="marks document to write")
    ap.add_argument("--analyzer", choices=("v1", "v2"), default="v2",
                    help="v2 (default): see pipeline.py; v1: the first version, kept for comparison")
    ap.add_argument("--detectors", default=None,
                    help="comma list of flashing,language,visual (default: flashing,language; all three with v2)")
    ap.add_argument("--shots-out", help="also write the cut list (JSON list of ms)")
    ap.add_argument("--shots-in", help="reuse a cut list instead of detecting cuts")
    ap.add_argument("--word-timing", choices=("cue", "estimate"), default="cue",
                    help="mute the whole subtitle cue (default) or an estimated word span")
    ap.add_argument("--word-times", help="JSON word timeline from a forced aligner / speech model")
    ap.add_argument("--models", help="v2 model root (default: $FAMILY_FILTER_MODELS or cache)")
    ap.add_argument("--threads", type=int, default=2, help="v2: processor threads for decoding and each model")
    ap.add_argument("--visual-detector", default="clip-zs", choices=("clip-zs", "test-double"))
    ap.add_argument("--visual-fps", type=float, default=2.0)
    ap.add_argument("--model-dir", help="CLIP model directory (default: $FAMILY_FILTER_MODEL_DIR or cache)")
    ap.add_argument("--max-fps", type=float, default=60.0, help="cap for the full-rate decode")
    ap.add_argument("--stats-out", help="write timings and notes as JSON")
    ap.add_argument("-q", "--quiet", action="store_true")
    args = ap.parse_args(argv)

    wanted = args.detectors or ("flashing,language,visual" if args.analyzer == "v2" else "flashing,language")
    detectors = tuple(d.strip() for d in wanted.split(",") if d.strip())
    unknown = [d for d in detectors if d not in ALL_DETECTORS]
    if unknown:
        ap.error(f"unknown detector(s): {', '.join(unknown)}")
    if not os.path.isfile(args.film):
        ap.error(f"no such film file: {args.film}")
    if os.path.abspath(args.out) == os.path.abspath(args.film):
        ap.error("refusing to write the marks document over the film")
    if args.analyzer == "v2":
        v1_only = {"--word-timing": args.word_timing != "cue", "--word-times": args.word_times,
                   "--shots-in": args.shots_in, "--visual-detector": args.visual_detector != "clip-zs",
                   "--visual-fps": args.visual_fps != 2.0, "--model-dir": args.model_dir}
        if any(v1_only.values()):
            ap.error("only for --analyzer v1: " + ", ".join(k for k, v in v1_only.items() if v))
    try:
        if args.analyzer == "v2":
            import pipeline
            doc, cuts, stats = pipeline.analyze(
                args.film, args.media_kind, args.media_id, detectors, args.subs, args.subs_language,
                args.models, args.max_fps, args.threads, lambda msg: _log(args.quiet, msg))
        else:
            doc, cuts, stats = analyze(
                args.film, args.media_kind, args.media_id, detectors, args.subs, args.word_timing,
                args.word_times, args.shots_in, args.visual_detector, args.visual_fps, args.model_dir,
                args.max_fps, args.subs_language, args.quiet)
    except (media.MediaError, FileNotFoundError, ImportError) as e:
        print(f"analyze: {e}", file=sys.stderr)
        return 2
    with open(args.out, "w", encoding="utf-8") as f:
        json.dump(doc, f, indent=1)
        f.write("\n")
    if args.shots_out:
        with open(args.shots_out, "w", encoding="utf-8") as f:
            json.dump(cuts, f)
            f.write("\n")
    if args.stats_out:
        with open(args.stats_out, "w", encoding="utf-8") as f:
            json.dump(stats, f, indent=1)
            f.write("\n")
    if not args.quiet:
        by = {}
        for m in doc["marks"]:
            by[m["category"]] = by.get(m["category"], 0) + 1
        print(f"{len(doc['marks'])} marks {by} in {doc['analysis_secs']} s "
              f"({stats['film_secs']:.0f} s of film)", file=sys.stderr)
        for k, v in stats["speed"].items():
            print(f"  {k}: {v} film-seconds per second", file=sys.stderr)
    for note in stats["notes"]:
        print(f"note: {note}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
