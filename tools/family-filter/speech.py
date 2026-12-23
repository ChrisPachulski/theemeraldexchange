#!/usr/bin/env python3
"""Spoken swear words: what was said and when, from the film's audio.

Two ways in, both ending in one `mute` mark per word:

* with subtitles, they say WHAT was said and the speech model says WHEN: for
  each cue holding a listed word, the cue's text is aligned to the audio
  around the cue. Only those cues are processed, so this is quick;
* without subtitles, the whole soundtrack is transcribed (Whisper small.en
  through faster-whisper) and the same word list runs over the transcript.
  It is transcribed twice: plainly, and primed with swearing. Primed, the model
  writes down words it otherwise softens or drops, but over unclear sound it
  also invents them, so a word heard only by the primed pass counts only where
  the words around it agree with the plain pass.

Each mute covers the whole word: the model's word times are padded by their
measured error, then each edge moves outward to the quietest nearby moment of
the audio. When a subtitle word does not fit the audio around its cue, a wider
stretch is transcribed to look for it (subtitles are often seconds out of
step); if it is still not found, the whole cue is muted instead.

Whisper mishears, skips quiet or shouted speech, and is English only.
A help, not a guarantee.
"""
from __future__ import annotations

import bisect
import re
import subprocess
from typing import Iterable, Optional, Sequence

import numpy as np

import language
import lexicon
import media
import model_files
import spans

RATE = 16000
MODEL = "whisper-small.en"
# Primes the model to write swear words out instead of dropping or softening them.
PROMPT = "Uncensored, word for word: What the fuck? Holy shit! You son of a bitch. God damn it, you bastard."
# Every edge first moves out by *_PAD (typical model error), then on to the
# quietest moment before *_REACH.
START_PAD, START_REACH = 60, 150
END_PAD, END_REACH = 110, 320
SLACK_MS = 1500          # audio looked at either side of a subtitle cue
SEARCH_MS = 8000         # how far out of step a subtitle may be and still be put right
MIN_WORD_PROB = 0.05     # below this an aligned subtitle word is not trusted
CONTEXT_MS = 3000        # words this near a primed-only swear word must agree with the plain pass
PRIMED_PROB = 0.3        # and the word itself must be at least this likely
GOOD_LOGPROB = -1.0      # typical transcript segment below this: not usable English speech

SPEECH_DETECTOR = "speech-lexicon"
ALIGNED_DETECTOR = "subs-speech-aligned"


# -------------------------------------------------------------------- words

def find_hits(cue: language.Cue) -> list[language.Hit]:
    """language.find_hits with version 2's corrections (see the end of lexicon.py)."""
    hits = []
    for h in language.find_hits(cue):
        if language._norm_plain(h.surface) in lexicon.CONTRACTIONS:
            continue
        if h.term in lexicon.MODERATE:
            h.level = max(h.level, 2)
        hits.append(h)
    for tok in language.tokenize(cue.text):
        if any(h.start < tok.end and h.end > tok.start for h in hits):
            continue
        after = cue.text[tok.end:tok.end + 1]
        level = lexicon.EXTRA.get(tok.word)
        if not level and tok.sentence_start and after in ("!", ",", ".", "", "?", "\u2026"):
            level = lexicon.EXCLAMATIONS.get(tok.word)
        if level:
            hits.append(language.Hit(cue, tok.start, tok.end, level, tok.word, 0.6, tok.raw))
    return sorted(hits, key=lambda h: h.start)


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

    def listen(self, audio: np.ndarray) -> tuple[list[dict], list[dict]]:
        """The plain and the primed transcript, for confirmed_hits()."""
        return self.transcribe(audio, prompt=None), self.transcribe(audio)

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


def _segment_hits(segments: Iterable[dict]):
    for i, seg in enumerate(segments):
        if seg["words"]:
            cue, ranges = words_to_cue(seg["words"], i)
            for hit in find_hits(cue):
                ws = hit_words(hit, ranges, seg["words"])
                if ws:
                    yield seg, hit, ws


def _plain(word: str) -> str:
    return re.sub(r"[^a-z']", "", word.lower())


def confirmed_hits(plain: Sequence[dict], primed: Sequence[dict]) -> list[tuple[language.Hit, list[dict]]]:
    """Listed words with their timed words: all from the plain transcript, and those from the
    primed one that the plain one bears out."""
    out = [(hit, ws) for _, hit, ws in _segment_hits(plain)]
    heard = [w for seg in plain for w in seg["words"]]
    starts = [w["start_ms"] for w in heard]
    for seg, hit, ws in _segment_hits(primed):
        s, e = ws[0]["start_ms"], ws[-1]["end_ms"]
        if any(a[0]["start_ms"] < e and a[-1]["end_ms"] > s for _, a in out):
            continue
        if min(w["prob"] for w in ws) < PRIMED_PROB:
            continue
        near = [w for w in seg["words"] if w not in ws and w["end_ms"] > s - CONTEXT_MS and w["start_ms"] < e + CONTEXT_MS]
        i, j = bisect.bisect_left(starts, s - CONTEXT_MS - 700), bisect.bisect_right(starts, e + CONTEXT_MS + 700)
        around = heard[i:j]
        agree = sum(any(_plain(w["word"]) == _plain(v["word"]) and abs(w["start_ms"] - v["start_ms"]) < 700
                        for v in around) for w in near)
        if len(near) >= 2:
            good = agree >= 2 and 2 * agree >= len(near)
        else:                           # an exclamation on its own: something was said there, and clearly
            good = (min(w["prob"] for w in ws) >= 0.5
                    and any(v["start_ms"] < e and v["end_ms"] > s for v in around))
        if good:
            out.append((hit, ws))
    return sorted(out, key=lambda x: x[1][0]["start_ms"])


def marks_from_hits(hits: Iterable[tuple[language.Hit, list[dict]]], audio: np.ndarray,
                    duration_ms: int = 0) -> list[dict]:
    out = []
    for hit, ws in hits:
        s, e = quiet_edges(audio, ws[0]["start_ms"], ws[-1]["end_ms"], duration_ms)
        if e > s:
            prob = min(w["prob"] for w in ws)
            out.append(spans.make_mark("language", hit.level, s, e, "mute", hit.confidence * (0.5 + 0.5 * prob),
                                       SPEECH_DETECTOR, language.mask(hit.term)))
    return sorted(out, key=lambda m: (m["start_ms"], m["end_ms"]))


def marks_from_transcript(segments: Iterable[dict], audio: np.ndarray, duration_ms: int = 0) -> list[dict]:
    return marks_from_hits(((h, ws) for _, h, ws in _segment_hits(segments)), audio, duration_ms)


def marks_from_subtitles(cues: Sequence[language.Cue], audio: np.ndarray, aligner,
                         duration_ms: int = 0) -> tuple[list[dict], dict]:
    """`aligner` has align(audio, start_ms, end_ms, text) and transcribe(audio).
    Returns marks and counts."""
    out, stats = [], {"aligned": 0, "searched": 0, "whole_cue": 0}
    total_ms = len(audio) * 1000 // RATE
    listed = [(cue, find_hits(cue)) for cue in cues]
    for at, (cue, hits) in enumerate(listed):
        if not hits:
            continue
        lo, hi = max(0, cue.start_ms - SLACK_MS), min(total_ms, cue.end_ms + SLACK_MS)
        words = aligner.align(audio, lo, hi, cue.text) if hi - lo > 200 else []
        ranges = _locate(words, cue.text)
        nearby = None
        for k, hit in enumerate(hits):
            ws = hit_words(hit, ranges, words)
            good = (ws and min(w["prob"] for w in ws) >= MIN_WORD_PROB
                    and 60 <= ws[-1]["end_ms"] - ws[0]["start_ms"] <= 1200 * len(ws))
            if good:
                s, e = quiet_edges(audio, ws[0]["start_ms"], ws[-1]["end_ms"], duration_ms)
                stats["aligned"] += 1
                det, conf = ALIGNED_DETECTOR, hit.confidence
            else:
                if nearby is None:
                    # Not a word that another cue nearby already accounts for.
                    theirs = [(o.start_ms, o.end_ms, h.term) for o, hs in listed[max(0, at - 30):at + 31]
                              if o is not cue for h in hs]
                    nearby = [(term, w) for term, w in _search(audio, cue, aligner)
                              if not any(term == other and w[0] < e and w[1] > s for s, e, other in theirs)]
                same = [h.term for h in hits[:k]].count(hit.term)       # the n-th of its kind
                found = [w for term, w in nearby if term == hit.term][same:same + 1]
                if found:
                    s, e = quiet_edges(audio, *found[0], duration_ms)
                    stats["searched"] += 1
                    det, conf = ALIGNED_DETECTOR, hit.confidence * 0.9
                else:
                    s, e = cue.start_ms, min(cue.end_ms, duration_ms or cue.end_ms)
                    stats["whole_cue"] += 1
                    det, conf = language.DETECTOR, hit.confidence * 0.8
            if e > s:
                out.append(spans.make_mark("language", hit.level, s, e, "mute", conf, det,
                                           language.mask(hit.term)))
    return sorted(out, key=lambda m: (m["start_ms"], m["end_ms"])), stats


def marks_from_whole_cues(cues: Sequence[language.Cue], duration_ms: int = 0) -> list[dict]:
    """For subtitles with no soundtrack to time them by: one mark per cue."""
    out = []
    for cue in cues:
        hits = find_hits(cue)
        s, e = cue.start_ms, min(cue.end_ms, duration_ms or cue.end_ms)
        if hits and e > s:
            out.append(spans.make_mark("language", max(h.level for h in hits), s, e, "mute",
                                       max(h.confidence for h in hits), language.DETECTOR,
                                       ", ".join(sorted({language.mask(h.term) for h in hits}))))
    return out


def _search(audio: np.ndarray, cue: language.Cue, aligner) -> list[tuple[str, tuple[int, int]]]:
    """(term, (start, end)) of the listed words heard within SEARCH_MS of the cue, nearest first."""
    lo = max(0, cue.start_ms - SEARCH_MS)
    out = []
    for seg in aligner.transcribe(audio[lo * RATE // 1000:(cue.end_ms + SEARCH_MS) * RATE // 1000]):
        if not seg["words"]:
            continue
        c, ranges = words_to_cue(seg["words"])
        for hit in find_hits(c):
            ws = hit_words(hit, ranges, seg["words"])
            if ws:
                out.append((hit.term, (lo + ws[0]["start_ms"], lo + ws[-1]["end_ms"])))
    middle = (cue.start_ms + cue.end_ms) / 2
    return sorted(out, key=lambda x: abs((x[1][0] + x[1][1]) / 2 - middle))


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
