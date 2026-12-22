#!/usr/bin/env python3
"""Find where people speak in a film.

Writes speech.json: {"duration_ms", "spans": [{"start_ms","end_ms","source"}],
"words": [{"start_ms","end_ms","text"}], "cues": [{"start_ms","end_ms","text"}]}.

Two independent detectors are kept side by side, because either alone misses
speech: a voice-activity model (hears shouts, whispers and unintelligible
voices the recogniser drops) and the recogniser's own word timings (hears
quiet words under music that the activity model drops). `describer gaps`
takes the union.

With `--center` the film's centre channel alone is heard (5.1 films carry
dialogue there, clear of music). `--merge OTHER.json` adds another pass's
spans to this one, so a film can be heard both ways and the union kept.
`subs OUT.json FILE.srt` adds a film's own subtitles to a finished pass as
speech: people timed them, so they catch quiet words both detectors miss.
Captions that are wholly in brackets (sounds, not speech) are skipped.

Usage: transcribe.py FILM OUT.json [--model small.en] [--center] [--merge OTHER.json]
       transcribe.py subs OUT.json FILE.srt
Needs: ffmpeg on PATH, `pip install faster-whisper`.
"""
import argparse
import json
import re
import subprocess
import sys
import tempfile


def srt_ms(stamp: str) -> int:
    h, m, rest = stamp.strip().split(":")
    sec, ms = rest.replace(".", ",").split(",")
    return ((int(h) * 60 + int(m)) * 60 + int(sec)) * 1000 + int(ms)


def spoken_cues(srt: str) -> list:
    """Timed cues of an SRT file that hold speech."""
    out = []
    for block in re.split(r"\n\s*\n", srt.replace("\r", "").lstrip("\ufeff").strip()):
        lines = block.strip().split("\n")
        at = next((i for i, l in enumerate(lines) if "-->" in l), None)
        if at is None:
            continue
        start, end = lines[at].split("-->")
        text = re.sub(r"<[^>]+>", "", " ".join(lines[at + 1:])).strip()
        if not re.sub(r"\([^)]*\)|\[[^\]]*\]", "", text).strip(" -\u266a"):
            continue
        out.append({"start_ms": srt_ms(start), "end_ms": srt_ms(end.split()[0]), "text": text})
    return out


def add_subs(out: str, srt: str) -> int:
    data = json.load(open(out))
    cues = spoken_cues(open(srt, encoding="utf-8", errors="replace").read())
    data["spans"] += [{"start_ms": c["start_ms"], "end_ms": c["end_ms"], "source": "subtitle"} for c in cues]
    data["spans"].sort(key=lambda s: (s["start_ms"], s["end_ms"]))
    data["cues"] = cues  # people wrote these: better than the recogniser's
    json.dump(data, open(out, "w"))
    print(f"{len(cues)} spoken subtitles added", file=sys.stderr)
    return 0


def main() -> int:
    if len(sys.argv) == 4 and sys.argv[1] == "subs":
        return add_subs(sys.argv[2], sys.argv[3])
    ap = argparse.ArgumentParser()
    ap.add_argument("film")
    ap.add_argument("out")
    ap.add_argument("--model", default="small.en")
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--center", action="store_true")
    ap.add_argument("--merge")
    a = ap.parse_args()

    from faster_whisper import WhisperModel
    import wave
    import numpy as np
    from faster_whisper.vad import VadOptions, get_speech_timestamps

    with tempfile.NamedTemporaryFile(suffix=".wav") as wav:
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-i", a.film, "-vn"]
            + (["-af", "pan=mono|c0=FC"] if a.center else ["-ac", "1"])
            + ["-ar", "16000", "-f", "wav", wav.name],
            check=True,
        )
        with wave.open(wav.name, "rb") as w:
            pcm = w.readframes(w.getnframes())
        audio = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
    duration_ms = int(len(audio) * 1000 / 16000)

    spans = []
    vad = get_speech_timestamps(
        audio, VadOptions(threshold=0.35, min_silence_duration_ms=250, speech_pad_ms=120)
    )
    for s in vad:
        spans.append({"start_ms": int(s["start"] / 16), "end_ms": int(s["end"] / 16), "source": "vad"})

    model = WhisperModel(a.model, device="cpu", compute_type="int8", cpu_threads=a.threads)
    segments, _ = model.transcribe(audio, word_timestamps=True, vad_filter=False,
                                   condition_on_previous_text=False)
    words, cues = [], []
    for seg in segments:
        if seg.no_speech_prob > 0.8:
            continue
        cues.append({"start_ms": int(seg.start * 1000), "end_ms": int(seg.end * 1000),
                     "text": seg.text.strip()})
        for w in seg.words or []:
            words.append({"start_ms": int(w.start * 1000), "end_ms": int(w.end * 1000),
                          "text": w.word.strip()})
            spans.append({"start_ms": int(w.start * 1000), "end_ms": int(w.end * 1000),
                          "source": "word"})
    if a.center:
        for s in spans:
            s["source"] += "_center"
    if a.merge:
        other = json.load(open(a.merge))
        spans += other["spans"]
        words += other["words"]
        cues += other["cues"]
        cues.sort(key=lambda c: c["start_ms"])
    spans.sort(key=lambda s: (s["start_ms"], s["end_ms"]))
    with open(a.out, "w") as f:
        json.dump({"duration_ms": duration_ms, "spans": spans, "words": words, "cues": cues}, f)
    print(f"{a.film}: {duration_ms} ms, {len(vad)} voice spans, {len(words)} words", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
