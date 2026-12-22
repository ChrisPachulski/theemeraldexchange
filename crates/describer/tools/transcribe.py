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

Usage: transcribe.py FILM OUT.json [--model small.en] [--center] [--merge OTHER.json]
Needs: ffmpeg on PATH, `pip install faster-whisper`.
"""
import argparse
import json
import subprocess
import sys
import tempfile


def main() -> int:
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
