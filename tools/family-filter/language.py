#!/usr/bin/env python3
"""Baseline language detector: swear-word matching on subtitles (SRT, WebVTT).

Pipeline: parse cues -> tokenise -> normalise each token (case, accents,
leetspeak, masking, stretched letters) -> look it up in the tiered lexicon ->
drop known-innocent contexts -> time each hit -> `language` mute marks.

Timing sources are pluggable (`WordTimer`). `CueTimer` mutes the whole cue
(edges fall on sentence edges). `EstimateTimer` guesses where the word sits in
the cue from its character position. `AlignedTimer` takes real word times from
a forced aligner or speech model and falls back to the estimate.

This reads what the subtitle says, not what is spoken: a film with no
subtitles, wrong subtitles or badly-timed subtitles is not covered.
A help, not a guarantee.
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import unicodedata
from dataclasses import dataclass
from typing import Iterable, Optional, Protocol, Sequence

import lexicon
import spans

DETECTOR = "subs-lexicon"
WORD_PAD_MS = 150
MIN_WORD_MS = 250

# ------------------------------------------------------------------ subtitles


@dataclass
class Cue:
    index: int
    start_ms: int
    end_ms: int
    text: str


_TS = r"(?:(\d+):)?(\d{1,2}):(\d{2})[.,](\d{1,3})"
_TIMING = re.compile(_TS + r"\s*-->\s*" + _TS)
_TAG = re.compile(r"<[^>]*>|\{\\[^}]*\}|\{[a-zA-Z]{1,2}\d*\}")


def _ms(h, m, s, frac) -> int:
    return ((int(h or 0) * 60 + int(m)) * 60 + int(s)) * 1000 + int(frac.ljust(3, "0"))


def clean_text(text: str) -> str:
    text = _TAG.sub("", text)
    text = text.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ")
    return re.sub(r"\s+", " ", text).strip()


def parse_subtitles(data: str) -> list[Cue]:
    """Parse SRT or WebVTT text. Malformed blocks are skipped, not fatal."""
    data = data.lstrip("\ufeff").replace("\r\n", "\n").replace("\r", "\n")
    cues: list[Cue] = []
    for block in re.split(r"\n[ \t]*\n", data):
        lines = [ln for ln in block.split("\n") if ln.strip() != ""]
        if not lines:
            continue
        head = lines[0].strip()
        if head.startswith(("WEBVTT", "NOTE", "STYLE", "REGION")):
            # A header block may be followed directly by a cue without a blank line only in broken files.
            if not any(_TIMING.search(ln) for ln in lines):
                continue
        at = next((i for i, ln in enumerate(lines[:3]) if _TIMING.search(ln)), None)
        if at is None:
            continue
        m = _TIMING.search(lines[at])
        start, end = _ms(*m.groups()[:4]), _ms(*m.groups()[4:])
        text = clean_text(" ".join(lines[at + 1:]))
        if end > start and text:
            cues.append(Cue(len(cues), start, end, text))
    cues.sort(key=lambda c: (c.start_ms, c.end_ms))
    for i, c in enumerate(cues):
        c.index = i
    return cues


def load_subtitles(path: str) -> list[Cue]:
    with open(path, "rb") as f:
        raw = f.read()
    encodings = ["utf-16"] if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else ["utf-8-sig", "cp1252", "latin-1"]
    for enc in encodings:
        try:
            return parse_subtitles(raw.decode(enc))
        except UnicodeError:
            continue
    return parse_subtitles(raw.decode("latin-1", errors="replace"))


# ------------------------------------------------------------------ lexicon

_VOWELS = set("aeiou")


def _forms(term: str, flags: str) -> set[str]:
    out = {term}
    if " " in term:
        return out
    double = (len(term) >= 3 and term[-1] not in _VOWELS and term[-1] not in "wxy"
              and term[-2] in _VOWELS and term[-3] not in _VOWELS)
    stem_e = term[:-1] if term.endswith("e") else term
    dbl = term + term[-1] if double else stem_e
    if "n" in flags or "v" in flags:
        out.add(term + ("es" if term.endswith(("s", "sh", "ch", "x", "z")) else "s"))
    if "v" in flags:
        out.update({dbl + "ed" if not term.endswith("e") else term + "d",
                    dbl + "ing", dbl + "in", dbl + "er", dbl + "ers"})
        if term.endswith("e"):
            out.update({stem_e + "ing", stem_e + "in", term + "r", term + "rs"})
    if "y" in flags:
        out.update({dbl + "y", dbl + "ier", dbl + "iest"})
    return out


@dataclass(frozen=True)
class Entry:
    level: int
    term: str
    ambiguous: bool
    namey: bool


def _build():
    words: dict[str, Entry] = {}
    phrases: dict[tuple[str, ...], Entry] = {}
    for level, term, flags in lexicon.ENTRIES:
        e = Entry(level, term, "a" in flags, "N" in flags)
        if " " in term:
            phrases[tuple(_norm_plain(w) for w in term.split())] = e
            continue
        for form in _forms(term.replace("-", ""), flags):
            if form not in words or words[form].level < level:
                words[form] = e
    return words, phrases


_LEET = str.maketrans({"@": "a", "$": "s", "0": "o", "1": "i", "3": "e", "!": "i", "4": "a",
                       "5": "s", "7": "t"})
_MASK = set("*#_")


def _norm_plain(tok: str) -> str:
    t = unicodedata.normalize("NFKD", tok.lower())
    t = "".join(ch for ch in t if not unicodedata.combining(ch))
    return t.replace("\u2019", "'")


WORDS, PHRASES = _build()
SAFE = [tuple(_norm_plain(w) for w in p.split()) for p in lexicon.SAFE_PHRASES]
_MAX_PHRASE = max(len(p) for p in PHRASES)
_BY_LEN: dict[int, list[str]] = {}
for _w in WORDS:
    _BY_LEN.setdefault(len(_w), []).append(_w)
_PRIORITY = {w: i for i, w in enumerate(lexicon.COMMON_FIRST)}


# ------------------------------------------------------------------ matching

@dataclass
class Token:
    raw: str
    start: int
    end: int
    sentence_start: bool
    word: str = ""       # plain normalised form, apostrophes kept


@dataclass
class Hit:
    cue: Cue
    start: int           # character offsets into cue.text
    end: int
    level: int
    term: str
    confidence: float
    surface: str


_TOKEN = re.compile(r"[^\W_]+(?:[*#@$!_'\u2019-]+[^\W_]+)*[*#@$!_-]*|[@$][^\W_*#@$!-]*[*#@$!_-]*[^\W_]*")
_TITLES = {"mr", "mrs", "ms", "miss", "dr", "sir", "uncle", "aunt", "auntie", "captain", "officer",
           "detective", "sergeant", "judge", "professor", "president", "senator", "king", "prince",
           "saint", "st", "lord", "lady", "old", "young", "little", "big", "cousin", "brother"}


def tokenize(text: str) -> list[Token]:
    toks = []
    prev_end = 0
    for m in _TOKEN.finditer(text):
        raw = m.group(0)
        end = m.end()
        # Trailing "!" and "-" are punctuation unless the token is otherwise masked ("sh!t" keeps its "!").
        while raw and raw[-1] in "!-'\u2019" and not (raw[-1] == "-" and raw.endswith("--") and len(raw.rstrip("-")) <= 2):
            raw, end = raw[:-1], end - 1
        if not raw:
            continue
        between = text[prev_end:m.start()]
        first = not toks or bool(re.search(r"[.!?\u2026:\u266a]|--|(^|\s)[-\u2013\u2014]\s*$", between))
        toks.append(Token(raw, m.start(), end, first, _norm_plain(raw)))
        prev_end = end
    return toks


def _lookup(word: str) -> Optional[tuple[Entry, float]]:
    """A plain lower-case candidate -> (entry, confidence)."""
    if not word or word in lexicon.INNOCENT:
        return None
    e = WORDS.get(word)
    if e:
        return e, 0.5 if e.ambiguous else 0.9
    for level, sub in lexicon.SUBSTRINGS:
        if sub in word:
            return Entry(level, sub, False, False), 0.85
    for level, affix in lexicon.AFFIXES:
        if len(word) > len(affix) + 1 and (word.startswith(affix) or word.endswith(affix)):
            return Entry(level, affix, False, False), 0.8
    return None


def _masked(pattern: str) -> Optional[tuple[Entry, float]]:
    """"f**k", "sh*t", "f---": a letter-anchored pattern with wildcards."""
    letters = sum(ch.isalpha() for ch in pattern)
    if letters == 0 or letters == len(pattern) or not pattern[0].isalpha():
        return None
    rx = re.compile("".join("." if ch == "." else re.escape(ch) for ch in pattern) + r"\Z")
    fits = [w for w in _BY_LEN.get(len(pattern), []) if rx.match(w)]
    if not fits:
        return None
    fits.sort(key=lambda w: (_PRIORITY.get(w, 10 ** 6), -WORDS[w].level, w))
    return WORDS[fits[0]], 0.6 if letters >= 2 else 0.5


def match_token(raw: str) -> Optional[tuple[Entry, float]]:
    """Level and confidence for one token, trying progressively looser readings."""
    plain = _norm_plain(raw)
    base = re.sub(r"'s\Z", "", plain)
    base = re.sub(r"in'\Z", "ing", base).replace("'", "")
    has_alpha = any(ch.isalpha() for ch in base)
    if not has_alpha:
        return None
    best: Optional[tuple[Entry, float]] = None

    def consider(found, penalty=0.0):
        nonlocal best
        if found and (best is None or found[0].level > best[0].level):
            best = (found[0], max(0.3, found[1] - penalty))

    simple = all(ch.isalpha() or ch == "-" for ch in base) and "--" not in base
    if simple:
        consider(_lookup(base.replace("-", "")))
        if "-" in base and not best:
            for part in base.split("-"):
                consider(_lookup(part))
    else:
        # Masked: "*", "#", "_" and runs of "-" stand for hidden letters.
        if any(ch in _MASK for ch in base) or "--" in base:
            pat = "".join("." if (ch in _MASK or ch == "-") else ch for ch in base)
            consider(_masked(pat))
            if not best and pat.rstrip(".") != pat:
                # "f***ing" style is covered above; "motherf*****" keeps its visible stem.
                consider(_lookup(pat.rstrip(".")), 0.1)
        # Leetspeak: only when letters are present too, so "1984" and "$5" stay numbers.
        leet = base.translate(_LEET)
        if leet != base and all(ch.isalpha() or ch == "-" for ch in leet):
            consider(_lookup(leet.replace("-", "")), 0.15)
    # Stretched letters: "fuuuck", "shiiit", "asssss".
    if not best and re.search(r"(.)\1\1", base):
        for keep in (1, 2):
            squeezed = re.sub(r"(.)\1{2,}", lambda m: m.group(1) * keep, base).replace("-", "")
            if squeezed.isalpha():
                consider(_lookup(squeezed), 0.1)
    return best


def _is_name_like(tokens: Sequence[Token], i: int, all_caps: bool) -> bool:
    """Capitalised like a proper noun, in a position where a common noun would not be."""
    raw = tokens[i].raw
    if all_caps or not (raw[:1].isupper() and raw[1:] == raw[1:].lower()):
        return False
    nxt = tokens[i + 1].raw if i + 1 < len(tokens) and not tokens[i + 1].sentence_start else ""
    prev = tokens[i - 1] if i > 0 and not tokens[i].sentence_start else None
    if nxt[:1].isupper() and nxt.lower() not in ("i", "i'm", "i'll", "i've", "i'd"):
        return True                      # "Dick Tracy", "Dick Van Dyke"
    if prev is not None:
        return True                      # mid-sentence capital: "old Dick said", "Moby Dick"
    return False


def find_hits(cue: Cue) -> list[Hit]:
    tokens = tokenize(cue.text)
    if not tokens:
        return []
    letters = [ch for ch in cue.text if ch.isalpha()]
    all_caps = bool(letters) and sum(ch.isupper() for ch in letters) > 0.8 * len(letters)
    words = [re.sub(r"'s\Z", "", t.word) for t in tokens]
    n = len(tokens)

    safe = [False] * n
    for i in range(n):
        for p in SAFE:
            if tuple(t.word for t in tokens[i:i + len(p)]) == p or tuple(words[i:i + len(p)]) == p:
                for j in range(i, i + len(p)):
                    safe[j] = True
        parts = tuple(words[i].split("-"))
        if len(parts) > 1 and any(parts[k:k + len(p)] == p for p in SAFE for k in range(len(parts))):
            safe[i] = True

    hits: list[Hit] = []
    used = [False] * n

    def add(i, j, entry, conf):
        hits.append(Hit(cue, tokens[i].start, tokens[j - 1].end, entry.level, entry.term, conf,
                        cue.text[tokens[i].start:tokens[j - 1].end]))
        for k in range(i, j):
            used[k] = True

    # Phrases first, longest first.
    for size in range(min(_MAX_PHRASE, n), 1, -1):
        for i in range(n - size + 1):
            if any(used[i:i + size]):
                continue
            e = PHRASES.get(tuple(t.word for t in tokens[i:i + size])) or PHRASES.get(tuple(words[i:i + size]))
            if e:
                add(i, i + size, e, 0.5 if e.ambiguous else 0.9)

    # Letters spelled out: "f u c k", "F.U.C.K." arrives as single-letter tokens.
    i = 0
    while i < n:
        j = i
        while j < n and len(tokens[j].word) == 1 and tokens[j].word.isalpha() and not used[j]:
            j += 1
        if j - i >= 3:
            found = _lookup("".join(t.word for t in tokens[i:j]))
            if found:
                add(i, j, found[0], 0.7)
        i = max(j, i + 1)

    for i, tok in enumerate(tokens):
        if used[i] or safe[i]:
            continue
        found = match_token(tok.raw)
        if not found:
            continue
        entry, conf = found
        if entry.namey and _is_name_like(tokens, i, all_caps):
            continue
        if entry.namey and tok.raw[:1].isupper() and not all_caps:
            conf = min(conf, 0.5)        # "Dick!" alone: insult or a man's name, cannot tell
        if entry.term == "bloody" and i + 1 < n and words[i + 1] in lexicon.LITERAL_BLOODY:
            continue
        add(i, i + 1, entry, conf)

    # "Jesus" / "Christ" alone count only as an exclamation: first word of a
    # sentence and followed by punctuation.
    for i, tok in enumerate(tokens):
        if used[i] or words[i] not in ("jesus", "christ") or not tok.sentence_start:
            continue
        after = cue.text[tok.end:tok.end + 1]
        if after in ("!", ",", ".", "", "?", "\u2026"):
            add(i, i + 1, Entry(1, words[i], True, False), 0.5)

    hits.sort(key=lambda h: h.start)
    return hits


# ------------------------------------------------------------------ timing

class WordTimer(Protocol):
    """Where in the film a hit is spoken. Plug in a forced aligner or a
    speech-to-text word timeline by implementing this."""
    name: str

    def locate(self, hit: Hit) -> tuple[int, int]: ...


class CueTimer:
    name = "cue"

    def locate(self, hit: Hit) -> tuple[int, int]:
        return hit.cue.start_ms, hit.cue.end_ms


class EstimateTimer:
    """Assume speech runs evenly through the cue, character by character."""
    name = "est"

    def __init__(self, pad_ms: int = WORD_PAD_MS, min_ms: int = MIN_WORD_MS):
        self.pad_ms, self.min_ms = pad_ms, min_ms

    def locate(self, hit: Hit) -> tuple[int, int]:
        cue = hit.cue
        total = max(len(cue.text), 1)
        dur = cue.end_ms - cue.start_ms
        s = cue.start_ms + dur * hit.start / total
        e = cue.start_ms + dur * hit.end / total
        if e - s < self.min_ms:
            mid = (s + e) / 2
            s, e = mid - self.min_ms / 2, mid + self.min_ms / 2
        s, e = s - self.pad_ms, e + self.pad_ms
        s, e = max(cue.start_ms, int(round(s))), min(cue.end_ms, int(round(e)))
        return (s, e) if e > s else (cue.start_ms, cue.end_ms)


class AlignedTimer:
    """Word times from outside: [{"word": "...", "start_ms": n, "end_ms": n}, ...].

    For each hit, the aligned word with the same normalised spelling nearest
    the estimated position (within the cue, +/- slack) is used; otherwise the
    estimate stands.
    """
    name = "aligned"

    def __init__(self, words: Iterable[dict], pad_ms: int = 80, slack_ms: int = 1000):
        self.words = sorted(
            ((int(w["start_ms"]), int(w["end_ms"]), re.sub(r"[^a-z]", "", _norm_plain(str(w["word"]))))
             for w in words), key=lambda w: w[0])
        self.pad_ms, self.slack_ms = pad_ms, slack_ms
        self.fallback = EstimateTimer()

    def locate(self, hit: Hit) -> tuple[int, int]:
        est = self.fallback.locate(hit)
        want = [re.sub(r"[^a-z]", "", _norm_plain(w)) for w in hit.surface.split()]
        lo, hi = hit.cue.start_ms - self.slack_ms, hit.cue.end_ms + self.slack_ms
        centre = (est[0] + est[1]) / 2
        best = None
        for k, (s, e, w) in enumerate(self.words):
            if e < lo or s > hi or not want or (w != want[0] and not match_token(w)):
                continue
            last = self.words[min(k + len(want) - 1, len(self.words) - 1)]
            cand = (s, last[1])
            if best is None or abs((cand[0] + cand[1]) / 2 - centre) < abs((best[0] + best[1]) / 2 - centre):
                best = cand
        if best is None:
            return est
        return max(0, best[0] - self.pad_ms), best[1] + self.pad_ms


# ------------------------------------------------------------------ marks

def mask(term: str) -> str:
    return " ".join(w[0] + "*" * (len(w) - 1) for w in term.split())


def marks_from_cues(cues: Sequence[Cue], timer: Optional[WordTimer] = None,
                    duration_ms: int = 0) -> list[dict]:
    timer = timer or CueTimer()
    whole_cue = isinstance(timer, CueTimer)
    detector = DETECTOR if whole_cue else f"{DETECTOR}-{timer.name}"
    out = []
    for cue in cues:
        hits = find_hits(cue)
        if not hits:
            continue
        if whole_cue:
            groups = [hits]
        else:
            groups = [[h] for h in hits]
        for g in groups:
            s, e = timer.locate(g[0])
            if duration_ms:
                s, e = min(s, duration_ms), min(e, duration_ms)
            if e <= s:
                continue
            terms = sorted({mask(h.term) for h in g})
            note = ", ".join(terms) if len(g) == 1 else f"{len(g)} words: " + ", ".join(terms)
            out.append(spans.make_mark("language", max(h.level for h in g), s, e, "mute",
                                       max(h.confidence for h in g), detector, note))
    out.sort(key=lambda m: (m["start_ms"], m["end_ms"]))
    return out


def detect_language(subs_path: str, word_timing: str = "cue", word_times_path: Optional[str] = None,
                    duration_ms: int = 0) -> list[dict]:
    cues = load_subtitles(subs_path)
    if word_times_path:
        with open(word_times_path, encoding="utf-8") as f:
            timer: WordTimer = AlignedTimer(json.load(f))
    elif word_timing == "estimate":
        timer = EstimateTimer()
    else:
        timer = CueTimer()
    return marks_from_cues(cues, timer, duration_ms)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Swear-word marks from a subtitle file (JSON on stdout).")
    ap.add_argument("subs")
    ap.add_argument("--word-timing", choices=("cue", "estimate"), default="cue")
    ap.add_argument("--word-times", help="JSON word timeline from a forced aligner / speech model")
    args = ap.parse_args(argv)
    json.dump(detect_language(args.subs, args.word_timing, args.word_times), sys.stdout, indent=1)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
