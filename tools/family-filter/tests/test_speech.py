import types
import unittest

import numpy as np

import helpers  # noqa: F401
import language
import model_files
import pipeline
import speech
import spans

RATE = speech.RATE


def tone(spans_ms, total_ms, level=8000):
    """Noise bursts standing in for words, silence elsewhere."""
    rng = np.random.default_rng(1)
    a = np.zeros(total_ms * RATE // 1000, dtype=np.int16)
    for s, e in spans_ms:
        i, j = s * RATE // 1000, e * RATE // 1000
        a[i:j] = rng.integers(-level, level, j - i)
    return a


def word(w, s, e, p=0.9):
    return {"word": w, "start_ms": s, "end_ms": e, "prob": p}


class WordListTest(unittest.TestCase):
    def terms(self, text):
        return [(h.term, h.level) for h in speech.find_hits(language.Cue(0, 0, 1000, text))]

    def test_contractions_are_not_swear_words(self):
        for text in ("He'll have it.", "And he\u2019ll go", "Who're you?"):
            self.assertEqual(self.terms(text), [], text)
        self.assertEqual(self.terms("What the hell?"), [("hell", 1)])

    def test_mild_words_exclamations_and_levels(self):
        self.assertEqual(self.terms("Jeez, what the heck."), [("jeez", 1), ("heck", 1)])
        self.assertEqual(self.terms("God, no!"), [("god", 1)])
        self.assertEqual(self.terms("God bless you. I believe in God."), [])
        self.assertEqual(self.terms("Move your ass."), [("ass", 2)])

    def test_version_1_is_left_as_it_was(self):
        old = [(h.term, h.level) for h in language.find_hits(language.Cue(0, 0, 1000, "He'll kick my ass, jeez"))]
        self.assertEqual(old, [("hell", 1), ("ass", 1)])


class QuietEdgesTest(unittest.TestCase):
    def test_edges_land_in_the_gaps_around_the_word(self):
        audio = tone([(1000, 1400), (1520, 1900), (2050, 2500)], 4000)
        s, e = speech.quiet_edges(audio, 1540, 1880)
        self.assertTrue(1400 <= s <= 1520, s)
        self.assertTrue(1900 <= e <= 2050, e)

    def test_without_a_gap_the_word_is_still_covered_with_padding(self):
        audio = tone([(0, 4000)], 4000)
        s, e = speech.quiet_edges(audio, 1500, 1900)
        self.assertLessEqual(s, 1500 - speech.START_PAD)
        self.assertGreaterEqual(s, 1500 - speech.START_REACH)
        self.assertGreaterEqual(e, 1900 + speech.END_PAD)
        self.assertLessEqual(e, 1900 + speech.END_REACH)

    def test_silence_mutes_no_more_than_the_padding(self):
        s, e = speech.quiet_edges(np.zeros(RATE * 4, np.int16), 1500, 1900)
        self.assertEqual((s, e), (1500 - speech.START_PAD, 1900 + speech.END_PAD))

    def test_at_the_very_start_and_end_of_the_film(self):
        audio = tone([(0, 300), (1700, 2000)], 2000)
        s, _ = speech.quiet_edges(audio, 20, 280, 2000)
        _, e = speech.quiet_edges(audio, 1720, 1990, 2000)
        self.assertGreaterEqual(s, 0)
        self.assertEqual(e, 2000)

    def test_envelope_is_centred(self):
        audio = tone([(1000, 1100)], 2000)
        env = speech.envelope(audio, 900, 1200)
        loud = np.flatnonzero(env > env.max() / 3) * speech.HOP_MS + 900
        self.assertLessEqual(abs(loud[0] - 1000), 10)
        self.assertLessEqual(abs(loud[-1] - 1100), 10)


class TranscriptMarksTest(unittest.TestCase):
    AUDIO = tone([(1000, 1300), (1400, 1600), (1700, 2100), (2300, 2600)], 5000)

    def test_only_the_word_is_muted(self):
        seg = {"logprob": -0.2, "text": "", "words": [
            word(" What", 1000, 1300), word(" the", 1400, 1600), word(" fuck", 1700, 2100), word(" man?", 2300, 2600)]}
        marks = speech.marks_from_transcript([seg], self.AUDIO, 5000)
        self.assertEqual(len(marks), 1)
        m = marks[0]
        self.assertEqual((m["category"], m["level"], m["action"], m["note"]), ("language", 3, "mute", "f***"))
        self.assertTrue(1600 <= m["start_ms"] <= 1700 and 2100 <= m["end_ms"] <= 2300, m)
        self.assertEqual(m["detector"], speech.SPEECH_DETECTOR)

    def test_phrase_and_split_tokens(self):
        seg = {"logprob": -0.2, "text": "", "words": [
            word(" Son", 1000, 1300), word(" of", 1300, 1350), word(" a", 1400, 1600), word(" bitch!", 1700, 2100)]}
        marks = speech.marks_from_transcript([seg], self.AUDIO, 5000)
        self.assertEqual(len(marks), 1)
        self.assertLessEqual(marks[0]["start_ms"], 1000)
        self.assertGreaterEqual(marks[0]["end_ms"], 2100)

    def test_clean_speech_and_empty_segments(self):
        seg = {"logprob": -0.2, "text": "", "words": [word(" Good", 1000, 1300), word(" class.", 1400, 1600)]}
        self.assertEqual(speech.marks_from_transcript([seg, {"logprob": 0, "text": "", "words": []}], self.AUDIO), [])


class ConfirmedHitsTest(unittest.TestCase):
    def seg(self, *words, at=1000):
        return {"logprob": -0.2, "text": "", "words": [word(" " + w, at + 400 * i, at + 400 * i + 300)
                                                       for i, w in enumerate(words)]}

    def terms(self, plain, primed):
        return [h.term for h, _ in speech.confirmed_hits(plain, primed)]

    def test_a_word_only_the_primed_pass_heard_needs_its_surroundings_to_agree(self):
        plain = [self.seg("Get", "your", "got", "hands", "off", "me")]
        self.assertEqual(self.terms(plain, [self.seg("Get", "your", "goddamn", "hands", "off", "me")]), ["goddamn"])

    def test_an_unlikely_word_in_good_surroundings_is_not_believed(self):
        plain = [self.seg("not", "even", "that", "because", "people", "are", "not")]
        primed = self.seg("not", "even", "that", "fuck", "people", "are", "not")
        primed["words"][3]["prob"] = 0.1
        self.assertEqual(self.terms(plain, [primed]), [])

    def test_the_prompt_repeated_over_ordinary_speech_is_not_believed(self):
        plain = [self.seg("because", "they", "are", "going", "to", "advocate", "for", "you", "there")]
        primed = [self.seg("God", "damn", "it,", "you", "son", "of", "a", "bitch.")]
        self.assertEqual(self.terms(plain, primed), [])
        self.assertEqual(self.terms([], primed), [])

    def test_plain_hits_always_count_and_are_not_doubled(self):
        both = [self.seg("Oh", "shit,", "run")]
        self.assertEqual(self.terms(both, both), ["shit"])
        self.assertEqual(self.terms(both, []), ["shit"])

    def test_a_lone_exclamation_needs_something_said_there(self):
        self.assertEqual(self.terms([self.seg("Shoot!")], [self.seg("Shit!")]), ["shit"])
        self.assertEqual(self.terms([], [self.seg("Shit!")]), [])


class FakeAligner:
    def __init__(self, words, heard=()):
        self.words, self.calls, self.heard = words, [], heard

    def transcribe(self, audio):
        return [{"text": "", "logprob": -0.2, "words": list(self.heard)}]

    def align(self, audio, start_ms, end_ms, text):
        self.calls.append((start_ms, end_ms, text))
        return self.words


class SubtitleMarksTest(unittest.TestCase):
    AUDIO = tone([(1000, 1300), (1400, 1900), (2100, 2500)], 6000)
    CUES = [language.Cue(0, 900, 3000, "Oh shit, run!"), language.Cue(1, 4000, 5000, "Nothing here.")]

    def test_subtitles_say_what_and_speech_says_when(self):
        al = FakeAligner([word(" Oh", 1000, 1300), word(" shit,", 1400, 1900), word(" run!", 2000, 2500)])
        marks, stats = speech.marks_from_subtitles(self.CUES, self.AUDIO, al, 6000)
        self.assertEqual(len(al.calls), 1)                   # only the cue with a listed word
        self.assertEqual(stats, {"aligned": 1, "searched": 0, "whole_cue": 0})
        self.assertTrue(1300 <= marks[0]["start_ms"] <= 1400 and 1900 <= marks[0]["end_ms"] <= 2110, marks)

    def test_an_unsure_alignment_mutes_the_whole_cue(self):
        for words in ([], [word(" Oh", 1000, 1300), word(" shit,", 1400, 1900, 0.001), word(" run!", 2000, 2500)],
                      [word(" Oh", 1000, 1300), word(" shit,", 1400, 1410), word(" run!", 2000, 2500)]):
            marks, stats = speech.marks_from_subtitles(self.CUES, self.AUDIO, FakeAligner(words), 6000)
            self.assertEqual((marks[0]["start_ms"], marks[0]["end_ms"]), (900, 3000))
            self.assertEqual(stats["whole_cue"], 1)

    def test_a_subtitle_out_of_step_is_found_by_searching(self):
        cue = [language.Cue(0, 9000, 9900, "Oh shit, run!")]
        heard = [word(" Oh", 0, 300), word(" shit,", 400, 900)]      # times count from 8 s before the cue
        marks, stats = speech.marks_from_subtitles(cue, self.AUDIO, FakeAligner([], heard), 20000)
        self.assertEqual(stats, {"aligned": 0, "searched": 1, "whole_cue": 0})
        self.assertTrue(1300 <= marks[0]["start_ms"] <= 1400 and 1900 <= marks[0]["end_ms"] <= 2110, marks)

    def test_searching_does_not_take_the_word_of_a_neighbouring_line(self):
        cues = [language.Cue(0, 9000, 9900, "Oh shit, run!"), language.Cue(1, 10500, 12000, "Shit, no.")]
        heard = [word(" Shit,", 9600, 10000)]                # 10.6 s: inside the second cue
        marks, _ = speech.marks_from_subtitles(cues[:1], self.AUDIO, FakeAligner([], heard), 20000)
        self.assertGreater(marks[0]["start_ms"], 10000)       # alone, it would be taken
        marks, _ = speech.marks_from_subtitles(cues, self.AUDIO, FakeAligner([], heard), 20000)
        self.assertEqual((marks[0]["start_ms"], marks[0]["end_ms"]), (9000, 9900))

    def test_two_of_the_same_word_get_their_own_times(self):
        cue = [language.Cue(0, 900, 3000, "Shit, shit.")]
        al = FakeAligner([word(" Shit,", 1000, 1300), word(" shit.", 2000, 2500)])
        marks, _ = speech.marks_from_subtitles(cue, self.AUDIO, al, 6000)
        self.assertEqual(len(marks), 2)
        self.assertGreater(marks[1]["start_ms"], marks[0]["end_ms"])


class ByEarTest(unittest.TestCase):
    """A film without subtitles is checked by listening, and the document says so."""

    def run_pass(self, usable, subs_cues=None):
        info = types.SimpleNamespace(duration_ms=5000)
        words = [word(w, 1000 + 400 * i, 1300 + 400 * i) for i, w in enumerate("well what is that".split())]
        listener = types.SimpleNamespace(listen=lambda audio: ([{"words": words}], [{"words": words}]))
        stubs = {(speech, "usable"): lambda s: usable, (speech, "confirmed_hits"): lambda a, b: [],
                 (pipeline.media, "extract_subtitles"): lambda *a: None,
                 (language, "load_subtitles"): lambda p: subs_cues}
        real = {k: getattr(*k) for k in stubs}
        for (m, n), f in stubs.items():
            setattr(m, n, f)
        try:
            audio = None if subs_cues else np.zeros(5 * RATE, np.int16)
            return pipeline.language_pass("film", info, "s.srt" if subs_cues else None, "en", audio, None,
                                          lambda: listener, [])
        finally:
            for (m, n), f in real.items():
                setattr(m, n, f)

    def test_listening_alone_is_flagged(self):
        self.assertEqual(self.run_pass(True), ([], True))

    def test_what_cannot_be_heard_is_not_checked(self):
        self.assertIsNone(self.run_pass(False))

    def test_subtitles_are_not_by_ear(self):
        marks, by_ear = self.run_pass(True, [language.Cue(0, 1000, 2000, "What the hell?")])
        self.assertEqual((len(marks), by_ear), (1, False))


class UsableTest(unittest.TestCase):
    def seg(self, n, lp):
        return {"words": [word(" a", 0, 1)] * n, "logprob": lp, "text": ""}

    def test_noise_or_another_language_does_not_count_as_checked(self):
        self.assertFalse(speech.usable([self.seg(30, -1.6), self.seg(5, -0.3)]))
        self.assertTrue(speech.usable([self.seg(30, -0.4), self.seg(10, -1.6)]))
        self.assertTrue(speech.usable([]))


class StreamChoiceTest(unittest.TestCase):
    def test_english_first_then_untagged_and_never_commentary(self):
        def s(i, lang, side=False):
            return {"index": i, "language": lang, "side": side}
        self.assertEqual(speech.pick_stream([s(0, "fre"), s(1, "eng", True), s(2, "eng")])["index"], 2)
        self.assertEqual(speech.pick_stream([s(0, "fre"), s(1, "")])["index"], 1)
        self.assertEqual(speech.pick_stream([s(0, "fre")])["index"], 0)
        self.assertIsNone(speech.pick_stream([]))


def _ready():
    try:
        import faster_whisper  # noqa: F401
    except ImportError:
        return False
    return model_files.present(speech.MODEL)


@unittest.skipUnless(_ready(), "speech model not present (python3 model_files.py --download speech)")
class SpeechModelTest(unittest.TestCase):
    """Plumbing only: silence must give no words and an alignment must stay inside its window."""

    @classmethod
    def setUpClass(cls):
        cls.speech = speech.Speech()

    def test_silence_has_no_words(self):
        self.assertEqual(self.speech.transcribe(np.zeros(RATE * 5, np.int16)), [])

    def test_alignment_returns_every_word_inside_the_window(self):
        audio = tone([(1500, 1800), (2000, 2400)], 5000)
        words = self.speech.align(audio, 1000, 4000, "hello there")
        self.assertEqual([w["word"].strip() for w in words], ["hello", "there"])
        for w in words:
            self.assertTrue(1000 <= w["start_ms"] <= w["end_ms"] <= 4000, w)


if __name__ == "__main__":
    unittest.main()
