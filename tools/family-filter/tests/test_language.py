import json
import os
import tempfile
import unittest

import helpers  # noqa: F401
import language as L

SRT = """1
00:00:01,000 --> 00:00:03,000
Hello there, <i>Michelle</i>.

2
00:00:04,000 --> 00:00:08,000
What the fuck
is this shit?

3
00:01:00,500 --> 00:01:02,000
{\\an8}Damn it!
"""

VTT = """WEBVTT - sample

NOTE this is a comment
with two lines

STYLE
::cue { color: lime }

intro
00:01.000 --> 00:03.000 align:start position:10%
<v Roger>Hello there.

01:00:04.000 --> 01:00:08.500
<c.yellow>You bastard.</c>
"""


def hits(text):
    return [(h.surface, h.level) for h in L.find_hits(L.Cue(0, 0, 3000, text))]


class ParseTest(unittest.TestCase):
    def test_srt(self):
        cues = L.parse_subtitles(SRT)
        self.assertEqual([(c.start_ms, c.end_ms, c.text) for c in cues], [
            (1000, 3000, "Hello there, Michelle."),
            (4000, 8000, "What the fuck is this shit?"),
            (60500, 62000, "Damn it!"),
        ])

    def test_vtt(self):
        cues = L.parse_subtitles(VTT)
        self.assertEqual([(c.start_ms, c.end_ms, c.text) for c in cues], [
            (1000, 3000, "Hello there."),
            (3604000, 3608500, "You bastard."),
        ])

    def test_crlf_bom_and_garbage_blocks(self):
        data = "\ufeff1\r\n00:00:01,000 --> 00:00:02,000\r\nShit.\r\n\r\nnot a cue\r\n\r\n2\r\nbroken --> line\r\nx\r\n"
        self.assertEqual(len(L.parse_subtitles(data)), 1)

    def test_load_latin1_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = os.path.join(tmp, "a.srt")
            with open(p, "wb") as f:
                f.write("1\n00:00:01,000 --> 00:00:02,000\nCaf\xe9, merde, shit.\n".encode("latin-1"))
            self.assertEqual(len(L.load_subtitles(p)), 1)


class MatchTest(unittest.TestCase):
    def test_tiers(self):
        self.assertEqual(hits("Damn, that's crap."), [("Damn", 1), ("crap", 1)])
        self.assertEqual(hits("You bastard, you little shit."), [("bastard", 2), ("shit", 2)])
        self.assertEqual(hits("Fuck off, you cunt."), [("Fuck", 3), ("cunt", 3)])
        self.assertEqual(hits("He wanted a blowjob.")[0][1], 3)
        self.assertEqual(hits("Shut up, faggot.")[0][1], 3)

    def test_inflections_and_compounds(self):
        for text, n in [("fucking fucked fucker fucks fuckin'", 5), ("shitty shittiest bullshit shithead", 4),
                        ("bitches bitching bitchy", 3), ("motherfucker Mother-fucker clusterfuck", 3),
                        ("crazy-ass half-assed dumbass", 3), ("fucked-up", 1)]:
            self.assertEqual(len(hits(text)), n, text)

    def test_phrases(self):
        self.assertEqual(hits("Son of a bitch!"), [("Son of a bitch", 2)])
        self.assertEqual(hits("Oh my God, a hand job?"), [("Oh my God", 1), ("hand job", 3)])
        self.assertEqual(hits("God damn it."), [("God damn", 2)])

    def test_obfuscation(self):
        for text, level in [("F**k!", 3), ("f*ck", 3), ("f***", 3), ("sh*t", 2), ("s***", 2), ("f---ing", 3),
                            ("b!tch", 2), ("a$$hole", 2), ("bull$hit", 2), ("@ss", 1), ("Fuuuuuck", 3),
                            ("Shiiiit", 2), ("F U C K", 3), ("motherf*****", 3), ("sh!t!", 2), ("FÜCK", 3)]:
            got = hits(text)
            self.assertEqual([lv for _, lv in got], [level], text)

    def test_scunthorpe_family_is_clean(self):
        clean = ("I'm in class and must assess the bass with the assassin. Pass the cocktail, Hancock. "
                 "The peacock in the cockpit of the Titanic. Scunthorpe, Essex, Sussex, Massachusetts. "
                 "Hello Michelle, a shell. Analysis by my therapist. A document, cumulative. "
                 "Shiitake mushrooms. A niggardly sum. Dickens and Dickinson. Butter, button, grass, glass. "
                 "A cocker spaniel. He pricked his finger. Arsenal. Matsushita. Penistone. Titular.")
        self.assertEqual(hits(clean), [])

    def test_names(self):
        for text in ["Dick Van Dyke was great.", "Mr. Dick Cheney is here.", "I read Moby Dick twice.",
                     "Ask Uncle Willy and Fanny.", "It was Van Dyke.", "Meet Pussy Galore."]:
            self.assertEqual(hits(text), [], text)
        self.assertEqual(hits("You're such a dick."), [("dick", 2)])
        self.assertEqual(hits("DON'T BE A DICK"), [("DICK", 2)])

    def test_ambiguous_name_at_sentence_start_is_reported_with_low_confidence(self):
        h = L.find_hits(L.Cue(0, 0, 1000, "Dick! Get over here."))
        self.assertEqual(len(h), 1)
        self.assertLessEqual(h[0].confidence, 0.5)

    def test_safe_contexts(self):
        for text in ["A chink in the armour.", "Spic and span.", "Cock-a-doodle-doo!", "A blue tit sang.",
                     "Summa cum laude.", "A bloody nose.", "Tit for tat.", "Homo sapiens."]:
            self.assertEqual(hits(text), [], text)
        self.assertEqual(hits("Bloody hell."), [("Bloody", 1), ("hell", 1)])

    def test_jesus_only_as_exclamation(self):
        self.assertEqual(hits("Jesus! What was that?"), [("Jesus", 1)])
        self.assertEqual(hits("And Jesus said to them"), [])
        self.assertEqual(hits("Jesus Christ!"), [("Jesus Christ", 1)])

    def test_numbers_are_not_leetspeak(self):
        self.assertEqual(hits("In 1984 it cost $5 at 455 Main St."), [])

    def test_known_limits_are_still_wrong(self):
        # Documented in the README: these need meaning, not spelling.
        self.assertEqual(hits("The farmer led his ass to water."), [("ass", 1)])
        self.assertEqual(hits("The bitch had six puppies."), [("bitch", 2)])


class TimingTest(unittest.TestCase):
    def setUp(self):
        self.cue = L.Cue(0, 10000, 14000, "What the fuck is this, you utter fool?")
        (self.hit,) = L.find_hits(self.cue)

    def test_cue_timing_is_whole_cue(self):
        self.assertEqual(L.CueTimer().locate(self.hit), (10000, 14000))

    def test_estimate_is_proportional_padded_and_clamped(self):
        s, e = L.EstimateTimer().locate(self.hit)
        n = len(self.cue.text)
        self.assertEqual(s, round(10000 + 4000 * 9 / n - 150))
        self.assertEqual(e, round(10000 + 4000 * 13 / n + 150))
        first = L.find_hits(L.Cue(0, 5000, 6000, "Shit, I forgot the keys at home again."))[0]
        s, e = L.EstimateTimer().locate(first)
        self.assertEqual(s, 5000)
        self.assertLessEqual(e, 6000)
        last = L.find_hits(L.Cue(0, 5000, 6000, "I forgot the keys at home again, shit"))[0]
        self.assertEqual(L.EstimateTimer().locate(last)[1], 6000)

    def test_aligned_timer_uses_supplied_word_times_and_falls_back(self):
        words = [{"word": "What", "start_ms": 10100, "end_ms": 10300},
                 {"word": "fuck", "start_ms": 12000, "end_ms": 12400}]
        self.assertEqual(L.AlignedTimer(words).locate(self.hit), (11920, 12480))
        self.assertEqual(L.AlignedTimer([]).locate(self.hit), L.EstimateTimer().locate(self.hit))


class MarksTest(unittest.TestCase):
    def test_cue_marks(self):
        marks = L.marks_from_cues(L.parse_subtitles(SRT))
        self.assertEqual([(m["start_ms"], m["end_ms"], m["level"], m["action"], m["category"]) for m in marks],
                         [(4000, 8000, 3, "mute", "language"), (60500, 62000, 1, "mute", "language")])
        self.assertEqual(marks[0]["detector"], "subs-lexicon")
        self.assertNotIn("fuck", json.dumps(marks))      # notes are masked

    def test_estimate_marks_one_per_word(self):
        marks = L.marks_from_cues(L.parse_subtitles(SRT), L.EstimateTimer())
        self.assertEqual([m["level"] for m in marks], [3, 2, 1])
        for m in marks[:2]:
            self.assertGreaterEqual(m["start_ms"], 4000)
            self.assertLessEqual(m["end_ms"], 8000)
            self.assertLess(m["end_ms"] - m["start_ms"], 1500)
        self.assertEqual(marks[0]["detector"], "subs-lexicon-est")

    def test_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = os.path.join(tmp, "a.vtt")
            with open(p, "w", encoding="utf-8") as f:
                f.write(VTT)
            self.assertEqual([m["level"] for m in L.detect_language(p, "estimate")], [2])


if __name__ == "__main__":
    unittest.main()
