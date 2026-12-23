#!/usr/bin/env python3
"""Spoken swear words: what was said and when, from the film's audio.

Two ways in, both ending in one `mute` mark per word:

* with subtitles, they say WHAT was said and the speech model says WHEN: for
  each cue holding a listed word, the cue's text is aligned to the audio
  around the cue. Only those cues are processed, so this is quick;
* without subtitles, the whole soundtrack is transcribed (Whisper small.en
  through faster-whisper) and the same word list runs over the transcript.

Each mute covers the whole word: the model's word times are padded by their
measured error, then each edge moves outward to the quietest nearby moment of
the audio. When a subtitle word cannot be found in the audio with reasonable
certainty, the whole cue is muted instead.

Whisper mishears, skips quiet or shouted speech, and is English only.
A help, not a guarantee.
"""
from __future__ import annotations

import subprocess
from typing import Iterable, Optional, Sequence

import numpy as np

import language
import media
import model_files
import spans

RATE = 16000
MODEL = "whisper-small.en"
# Primes the model to write swear words out instead of dropping or softening them.
PROMPT = "Uncensored, word for word: What the fuck? Holy shit! You son of a bitch. God damn it, you bastard."
# Every edge first moves out by *_PAD (typical model error), then on to the
# quietest moment before *_REACH.
START_PAD, START_REACH = 60, 260
END_PAD, END_REACH = 110, 320
SLACK_MS = 1500          # audio looked at either side of a subtitle cue
MIN_WORD_PROB = 0.05     # below this an aligned subtitle word is not trusted
GOOD_LOGPROB = -1.0      # typical transcript segment below this: not usable English speech

SPEECH_DETECTOR = "speech-lexicon"
ALIGNED_DETECTOR = "subs-speech-aligned"


# -------------------------------------------------------------------- audio

def audio_streams(path: str) -> list[dict]:
    import json
    out = subprocess.run(["ffprobe", "-v", "error", "-print_format", "json", "-show_streams",
                          "-select_streams", "a", path], capture_output=True, check=True).stdout
    res = []
    for i, s in enumerate(json.loads(out).get("streams", [])):
        d = s.get("disposition") or {}
        res.append({"index": i, "language": ((s.get("tags") or {}).get("language") or "").lower(),
                    "side": bool(d.get("comment") or d.get("visual_impaired") or d.get("descriptions"))})
    return res


def pick_stream(streams: Sequence[dict], want=("en", "eng")) -> Optional[dict]:
    """The English track if tagged, else an untagged one, else the first. Never prefer commentary."""
    def rank(s):
        lang = 0 if s["language"] in want else 1 if s["language"] in ("", "und") else 2
        return (s["side"], lang, s["index"])
    return min(streams, key=rank, default=None)


def load_audio(path: str, stream: int = 0) -> np.ndarray:
    """The soundtrack as 16 kHz mono int16, sample 0 at the film's time zero."""
    cmd = ["ffmpeg", "-nostdin", "-v", "error", "-i", path, "-map", f"0:a:{stream}",
           "-af", "aresample=async=1:first_pts=0", "-ac", "1", "-ar", str(RATE), "-f", "s16le", "-"]
    r = subprocess.run(cmd, capture_output=True)
    if r.returncode != 0 and not r.stdout:
        raise media.MediaError(f"audio decode failed: {r.stderr.decode(errors='replace').strip()}")
    return np.frombuffer(r.stdout, dtype=np.int16)


def as_float(audio: np.ndarray) -> np.ndarray:
    return audio if audio.dtype == np.float32 else audio.astype(np.float32) / 32768.0


# -------------------------------------------------------------------- edges

HOP_MS = 5


def envelope(audio: np.ndarray, start_ms: int, end_ms: int, win_ms: int = 20) -> np.ndarray:
    """RMS level every HOP_MS from start_ms to end_ms, each over a window centred there."""
    n = max(1, (end_ms - start_ms) // HOP_MS + 1)
    half = win_ms * RATE // 2000
    first = start_ms * RATE // 1000 - half
    last = first + (n - 1) * HOP_MS * RATE // 1000 + 2 * half
    seg = as_float(audio[max(0, first):max(0, last)])
    seg = np.pad(seg, (max(0, -first), max(0, last - max(first, 0) - len(seg))))
    c = np.concatenate([[0.0], np.cumsum(seg.astype(np.float64) ** 2)])
    at = np.arange(n) * HOP_MS * RATE // 1000
    return np.sqrt(np.maximum(c[at + 2 * half] - c[at], 0) / (2 * half))


def quiet_edges(audio: np.ndarray, start_ms: int, end_ms: int, duration_ms: int = 0) -> tuple[int, int]:
    """Widen a word's span so that both edges sit at the quietest nearby moment."""
    lo, hi = max(0, start_ms - START_REACH), max(0, start_ms - START_PAD)
    env = envelope(audio, lo, hi)
    # On a tie prefer the moment nearest the word: mute no more than needed.
    s = lo + HOP_MS * (len(env) - 1 - int(np.argmin(np.round(env[::-1], 4))))
    lo2, hi2 = end_ms + END_PAD, end_ms + END_REACH
    env = envelope(audio, lo2, hi2)
    e = lo2 + HOP_MS * int(np.argmin(np.round(env, 4)))
    if duration_ms:
        e = min(e, duration_ms)
    return min(s, hi), e


# -------------------------------------------------------------------- model

class Speech:
    def __init__(self, model_root: Optional[str] = None, threads: int = 2, compute_type: str = "int8"):
        from faster_whisper import WhisperModel
        from faster_whisper.tokenizer import Tokenizer
        self.model = WhisperModel(model_files.require(MODEL, model_root), device="cpu",
                                  compute_type=compute_type, cpu_threads=threads, local_files_only=True)
        self.tokenizer = Tokenizer(self.model.hf_tokenizer, self.model.model.is_multilingual)

    def transcribe(self, audio: np.ndarray, prompt: Optional[str] = PROMPT, beam: int = 5) -> list[dict]:
        """[{"text", "logprob", "words": [{"word", "start_ms", "end_ms", "prob"}]}]"""
        segs, _ = self.model.transcribe(
            as_float(audio), language="en", beam_size=beam, word_timestamps=True, vad_filter=True,
            vad_parameters={"min_silence_duration_ms": 700, "speech_pad_ms": 400, "threshold": 0.35},
            condition_on_previous_text=False, initial_prompt=None, hotwords=prompt,
            hallucination_silence_threshold=2.0)
        out = []
        for s in segs:
            words = [{"word": w.word, "start_ms": int(w.start * 1000), "end_ms": int(w.end * 1000),
                      "prob": float(w.probability)} for w in s.words or []]
            out.append({"text": s.text, "logprob": float(s.avg_logprob), "words": words})
        return out

    def align(self, audio: np.ndarray, start_ms: int, end_ms: int, text: str) -> list[dict]:
        """Word times for `text`, spoken somewhere in [start_ms, end_ms] (30 s at most)."""
        end_ms = min(end_ms, start_ms + 30000)
        clip = as_float(audio[start_ms * RATE // 1000:end_ms * RATE // 1000])
        if len(clip) < RATE // 10:
            return []
        from faster_whisper.audio import pad_or_trim
        feats = self.model.feature_extractor(clip)
        frames = min(feats.shape[-1], self.model.feature_extractor.nb_max_frames)
        enc = self.model.encode(pad_or_trim(feats))
        tokens = self.tokenizer.encode(" " + text.strip())[:200]
        got = self.model.find_alignment(self.tokenizer, [tokens], enc, frames)
        return [{"word": w["word"], "start_ms": start_ms + int(w["start"] * 1000),
                 "end_ms": start_ms + int(w["end"] * 1000), "prob": float(w["probability"])}
                for w in (got[0] if got else [])]


# -------------------------------------------------------------------- marks

def words_to_cue(words: Sequence[dict], index: int = 0) -> tuple[language.Cue, list[tuple[int, int]]]:
    """A transcript segment as a cue, and each word's character range in its text."""
    text, ranges = "", []
    for w in words:
        raw = w["word"]
        lead = len(raw) - len(raw.lstrip())
        if not text:
            raw, lead = raw.lstrip(), 0
        ranges.append((len(text) + lead, len(text) + len(raw)))
        text += raw
    return language.Cue(index, words[0]["start_ms"], words[-1]["end_ms"], text), ranges


def hit_words(hit: language.Hit, ranges, words) -> list[dict]:
    return [w for w, (a, b) in zip(words, ranges) if a < hit.end and b > hit.start]


def marks_from_transcript(segments: Iterable[dict], audio: np.ndarray, duration_ms: int = 0) -> list[dict]:
    out = []
    for i, seg in enumerate(segments):
        if not seg["words"]:
            continue
        cue, ranges = words_to_cue(seg["words"], i)
        for hit in language.find_hits(cue):
            ws = hit_words(hit, ranges, seg["words"])
            if not ws:
                continue
            s, e = quiet_edges(audio, ws[0]["start_ms"], ws[-1]["end_ms"], duration_ms)
            prob = min(w["prob"] for w in ws)
            if e > s:
                out.append(spans.make_mark("language", hit.level, s, e, "mute",
                                           hit.confidence * (0.5 + 0.5 * prob), SPEECH_DETECTOR,
                                           language.mask(hit.term)))
    return sorted(out, key=lambda m: (m["start_ms"], m["end_ms"]))


def marks_from_subtitles(cues: Sequence[language.Cue], audio: np.ndarray, aligner,
                         duration_ms: int = 0) -> tuple[list[dict], dict]:
    """`aligner` has align(audio, start_ms, end_ms, text). Returns marks and counts."""
    out, stats = [], {"aligned": 0, "whole_cue": 0}
    total_ms = len(audio) * 1000 // RATE
    for cue in cues:
        hits = language.find_hits(cue)
        if not hits:
            continue
        lo, hi = max(0, cue.start_ms - SLACK_MS), min(total_ms, cue.end_ms + SLACK_MS)
        words = aligner.align(audio, lo, hi, cue.text) if hi - lo > 200 else []
        ranges = _locate(words, cue.text)
        for hit in hits:
            ws = hit_words(hit, ranges, words)
            good = (ws and min(w["prob"] for w in ws) >= MIN_WORD_PROB
                    and 60 <= ws[-1]["end_ms"] - ws[0]["start_ms"] <= 1200 * len(ws))
            if good:
                s, e = quiet_edges(audio, ws[0]["start_ms"], ws[-1]["end_ms"], duration_ms)
                stats["aligned"] += 1
                det, conf = ALIGNED_DETECTOR, hit.confidence
            else:
                s, e = cue.start_ms, min(cue.end_ms, duration_ms or cue.end_ms)
                stats["whole_cue"] += 1
                det, conf = language.DETECTOR, hit.confidence
            if e > s:
                out.append(spans.make_mark("language", hit.level, s, e, "mute", conf, det,
                                           language.mask(hit.term)))
    return sorted(out, key=lambda m: (m["start_ms"], m["end_ms"])), stats


def _locate(words: Sequence[dict], text: str) -> list[tuple[int, int]]:
    out, at = [], 0
    for w in words:
        t = w["word"].strip()
        i = text.find(t, at) if t else -1
        if i < 0:
            out.append((at, at))
            continue
        out.append((i, i + len(t)))
        at = i + len(t)
    return out


def usable(segments: Sequence[dict]) -> bool:
    """False when the transcript as a whole looks like noise or another language."""
    scored = [(len(s["words"]), s["logprob"]) for s in segments if s["words"]]
    if sum(n for n, _ in scored) < 20:
        return True             # next to no speech: listened to, nothing found
    order = sorted(scored, key=lambda x: x[1])
    half, run = sum(n for n, _ in scored) / 2, 0
    for n, lp in order:
        run += n
        if run >= half:
            return lp >= GOOD_LOGPROB
    return True
