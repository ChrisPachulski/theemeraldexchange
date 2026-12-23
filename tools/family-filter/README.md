# Family-filter analyzer

An offline tool that reads a film and its subtitles and writes a **marks
document**: a list of time spans where a player may *skip* (violence, sex,
flashing lights) or *mute* (language). The marks are uploaded to the server;
each person's own filter settings decide which of them apply during playback.

## The product rule

- **Skip or mute only.** The film file is opened for reading and nothing else.
  No altered copy is ever written. The output is a small JSON file.
- **A help, not a guarantee.** Every detector here misses things and flags
  things it should not. What was measured, on which material, is written
  under each version below. Do not describe a film as "safe" because it was
  analyzed.

Run it on a spare computer, not on the media server.

## Two versions

`analyze.py` runs version 2 (`analyzer_version` 0.2.0) unless told otherwise. It
is described under [Version 2](#version-2) below and checks all four categories.
It needs the v2 requirements and model files, and says so if they are missing.

`analyze.py --analyzer v1` is the first version: subtitle words, the flash test,
and a CLIP baseline with guessed thresholds (`--visual-detector clip-zs`). It is
kept as the comparison baseline, and it runs without any model files.

## Requirements

- Python 3 (developed and tested on 3.13), `numpy` (`pip install -r requirements.txt`)
- `ffmpeg` and `ffprobe` on `PATH`
- optional, for the picture detectors: `onnxruntime`
  (`pip install -r requirements-visual.txt`) and the CLIP model files
  (`python3 clip_zs.py --download`, about 600 MB, not part of this repository)

- for v2: `pip install -r requirements-v2.txt` and
  `python3 model_files.py --download` (about 950 MB, not part of this repository)

## Use

```sh
# 1. analyze (all four categories)
python3 analyze.py FILM.mkv --media-kind movie --media-id 12 -o marks.json \
    [--subs FILM.srt] [--detectors flashing,language,visual] [--shots-out shots.json]

# 2. look at the result against hand-made labels (optional)
python3 score.py marks.json labels.json --filters all --shots shots.json --cues FILM.srt

# 3. send it to the server (administrator credential, from the environment)
FAMILY_FILTER_SERVER=https://<your server> FAMILY_FILTER_TOKEN=<device token> \
    python3 upload.py marks.json            # add --dry-run to check without sending
```

`--media-kind` / `--media-id` are the title's identifiers in media-core.
Without `--subs`, an embedded text subtitle track is extracted (English
preferred, `--subs-language` to change). Picture subtitles (PGS, VobSub) cannot
be read. Without usable subtitles, version 2 listens to the soundtrack and sets
`by_ear`, so viewers are told to expect some misses; version 1 leaves
`language` out of `checked`, and the server then shows it as not checked.

`upload.py` replaces every *detected* mark of that title; marks added by hand
on the server are kept. It has no default server. It reads
`FAMILY_FILTER_TOKEN` (a device bearer token) or `FAMILY_FILTER_SESSION` (the
value of the `eex.session` browser cookie; the server's own origin is sent as
`Origin`, which the gateway requires for cookie-authenticated writes). The
credential must belong to an administrator.

## Output

```json
{ "media_kind": "movie", "media_id": 12, "analyzer_version": "0.1.0",
  "duration_ms": 5400000, "analysis_secs": 812.4,
  "by_ear": false, "checked": ["flashing", "sex", "violence"],
  "marks": [ { "category": "violence", "level": 3, "start_ms": 61200, "end_ms": 75840,
               "action": "skip", "confidence": 0.91, "detector": "clip-zs", "note": "..." } ] }
```

Categories `violence`, `sex`, `language`, `flashing`; levels 1 mild, 2
moderate, 3 strong. For flashing, 3 = exceeds the WCAG 2.3.1 threshold and
2 = near it. `shots.json` is a JSON list of cut times in ms.

## Version 2

```sh
python3 analyze.py --analyzer v2 FILM.mkv --media-kind movie --media-id 12 \
    -o marks.json [--subs FILM.srt] [--shots-out shots.json] [--threads 2]
```

One decode writes tiny copies of every frame (for shots and flashing) and two
larger frames a second to a temporary file (for the picture models), which is
deleted at the end. The film itself is only read.

| File | Purpose |
|---|---|
| `pipeline.py` | Runs the passes below and builds the document. |
| `shots_net.py` | Shot boundaries with TransNet V2: hard cuts, dissolves, fades. A dissolve has a start and an end; a skip begins at the start and ends at the end. |
| `flashing.py` (`tight`) | The same test and levels as v1; a mark now runs from the first to the last flash transition instead of covering the whole counting window. |
| `speech.py` | Word-level mutes. With English subtitles, they say what was said and the speech model says when; a word it cannot place mutes the whole cue. Without subtitles the soundtrack is transcribed. Edges go to the quietest nearby moment. |
| `sound.py` | Gunfire, explosions, screams, blows, once a second. Evidence only. |
| `picture.py` | CLIP ViT-L/14 against groups of prompts, and a small nudity classifier, on two frames or more per shot, black bars removed, two overlapping crops for wide films. |
| `fusion.py`, `fusion_weights.json` | Two small logistic regressions per category over seven named values per shot, then neighbouring shots are joined. Every mark's note names what drove it. |
| `fit_fusion.py` | Refits the weights from labelled films. |
| `model_files.py` | Pinned model downloads with SHA-256 checks. |

`checked` lists a category only when it was really looked at: `language` is left
out when there are no usable subtitles and the soundtrack is missing, tagged
with another language, or transcribes as noise.

### What was measured: language

On development material, never the sealed test films. Counts are small.

- **Word timing**, 60 LibriSpeech dev-other utterances, 33 speakers, read
  speech, 56 of them not used when the padding was set. Model against hand-checked alignments,
  1st / 50th / 99th percentile: word start -390 / -30 / +130 ms transcribed,
  -945 / -40 / +55 ms aligned to known text (the large negative values are
  pauses the model counts as part of the next word); word end
  -270 / -40 / +95 and -250 / -30 / +145 ms. With the final padding,
  on speakers not used to set it, 97.0 % of 794 transcribed and 98.3 % of 835
  aligned words were silent from edge to edge (20 ms tolerance). The mute
  starts a median 155 to 165 ms before the word; in this fast read speech most
  of a neighbouring word is lost about 60 % of the time.
- **Synthetic swearing** (words of known position spliced into spoken
  sentences; 39 words, 150 s): whole word silent for 37 with correct
  subtitles, 31 with subtitles three seconds late, 38 with no subtitles.
- **Natural swearing**, 64 utterances from The People's Speech whose captions
  contain a listed word: the captions turned out to be wrong for about half of
  them ("viewshed" captioned as "view shit"), so no rate is claimed. Where
  caption and model disagreed and both texts were read, the model was right in
  nearly every case.
- **Two clean films** (30 minutes of speech): no false mutes, two "darn"s
  found.
- Priming the model with swear words finds more of them, but it then also
  invents them over unclear sound (5 times in those 64 utterances). Requiring
  the surrounding words to agree with an unprimed transcript removed all five.

### What was measured: scenes

Thirty Prelinger Archives films (public domain, 1940s to 1960s, 6 hours),
labelled shot by shot from still frames by the AI agent that built the
detector; no person checked the labels. Weights and thresholds come from 22
films, by cross-validation in which films that share footage stay together.
Eight films (150 minutes) were held out by film; their figures come from
running the command itself and scoring the document it wrote.

| | strong moments caught | moderate or stronger | wrong cuts per film |
|---|---|---|---|
| Violence, cross-validated, any level | 16 of 16 | 104 of 107 | 2.5 |
| the same, level 3 only | 15 of 16 | | 0.14 |
| Violence, held out, any level | none in these films | 22 of 28 | 0.75 |
| the same, level 3 only | none in these films | | 0.13 |
| Sex, cross-validated, any level | 1 of 1 | 2 of 2 | 0 |
| Sex, held out, any level | none in these films | none | 0.75 |
| the same, level 3 only | none in these films | none | 0 |

Version 1's CLIP baseline on the same eight held-out films: 18 of 28 moderate
or stronger violent moments caught, 17.3 wrong violence cuts per film, up to
94 % of a film removed.

Read this with care:

- **All 16 strong moments are corpses and wounds in war footage** of the
  1940s, and none is in the held-out films. Fist fights, stabbings, modern
  special effects and animation are hardly there, so how many of those it
  catches is unknown.
- **Sex and nudity rest on two burlesque films.** No recall is claimed, and the
  confidence of a `sex` mark is capped at 0.6 for that reason. Wrong ones seen
  on the held-out films: a bath scene with a towel, swimwear, anatomy drawings,
  and dressed women in ordinary rooms. The last kind made up half of them until
  the threshold for `sex` was put back to its cross-validated value.
- The held-out result was looked at five times while the method was being
  finished: at a stricter threshold, at a looser one chosen on
  cross-validation alone, after an end-to-end run showed the command scoring
  long shots higher than the evaluation did, after a full run of the command,
  and once more after the `sex` threshold was changed. No setting was fitted to
  these films, but what they showed led to two of the changes, so they are no
  longer untouched.
- The held-out misses are mostly car crashes shown as darkness, blur and
  noise. A film about target shooting is marked for nearly half its length.
  In war films most of the running time is marked, because most of it is war.
- Without the sound features the same moments were found with more unlabelled
  film marked (22 % against 17 %). A regression on the raw CLIP embeddings was
  no better than the few named values (better in one film group of five).

For review, a mark is a run of whole shots of at most about 90 seconds, with a
note in plain words. `confidence` is the share of comparable marks that were
right in cross-validation. On the held-out films, violence marks at 0.75 or
more were right 23 times of 23, those under 0.25 7 times of 11.

### Sealed test: scenes did not pass

Scored once on films whose labels the builder of the detector never saw
(violence, sex and flashing together, swearing left out, every level on). The
bar was set beforehand: 80 % of strong moments with fewer than 5 wrong cuts per
film, on the final four films.

| | strong moments caught | wrong cuts per film | film removed |
|---|---|---|---|
| Final four films, version 1 | 5 of 5 | 33.0 | 69 % |
| **Final four films, version 2** | **3 of 5** | **6.3** | 61 % |
| the same, level 3 only | 3 of 5 | 1.0 | 24 % |
| Seven earlier films, version 1 | 20 of 21 | 37.9 | 66 % |
| Seven earlier films, version 2 | 20 of 21 | 3.6 | 42 % |
| the same, level 3 only | 17 of 21 | 0.6 | 20 % |

Version 2 missed the bar, so **scene marks are suggestions for a person to
approve, never applied automatically**. It gives far fewer wrong suggestions
than version 1, and all its violence and sex edges fall on a shot change, but
it marks long stretches: 37 % of the unlabelled footage in the final films, 58 %
in one of them. "Wrong cuts" counts such a stretch once. The counts are small,
each film was labelled once by an AI agent, and nearly all strong moments are
documentary footage.

### What was measured: flashing

Version 1 marked up to 71 % of an ordinary old film as flashing. The cause was
moving texture: smoke, crowds, water and grain, whose cells each cross the
10 % step several times a second at unrelated moments; not shot cuts. Version 2
asks that the flashing area switches in step, or in exact opposition for
reversing patterns. On seven films (77 minutes) level 3 marks went from 88 to
4 and level 2 marks from 110 to 8. Of the 4, two are uneven exposure in an old
print, which may really exceed the limit, and two are false (a turning wheel, a
row of shells). 120 failing flashes injected into real footage were all still
found at level 3; one, barely over the area limit, was marked 0.6 s late. The
eight held-out films, not labelled for flashing, got 12 flash marks in 150
minutes, 6 of them level 3; one pair is a welding torch, the rest were not
checked.

### What was measured: shot boundaries

47 joins made between real shots: version 2 found 24 of 24 cuts and 23 of 23
dissolves (0.5 and 1 s) with nothing extra; version 1 found 23 cuts and no
dissolve.

### Speed

Measured with `--threads 2` on a shared 4-core cloud machine, on 640x480 film.
Film-seconds analyzed per wall-clock second:

| Pass | Speed |
|---|---|
| decode, shot boundaries, flashing | 2.0x to 2.7x (the shot model takes most of it) |
| language, no subtitles | 2.6x to 6x, less on a busy machine |
| language, with subtitles | about 2 s per line that holds a listed word |
| sound | 50x |
| picture | 4.5x to 7x; wide films take twice as long (two crops) |
| everything, no subtitles | about 1.4x |
| flashing, violence and sex only | 2.0x over 150 minutes |

A two-hour film takes one and a half to three hours. Memory: 1.1 GB for the
picture passes alone; the speech model adds more.

## What each part of version 1 does

| File | Purpose |
|---|---|
| `shots.py` | Hard-cut detection from 64-px-wide frames: colour histograms over a 2x2 grid, a cut must stand out from its calmer side and persist for three frames. Dissolves, fades and wipes are not detected. |
| `flashing.py` | WCAG 2.3.1 general-flash and red-flash test, every frame, on a 16 px grid of the film fitted to 1024x768; fails when more than three flashes per second cover more than 25 % of any 341x256 px block. Marks are padded 250 ms and moved onto a shot boundary within 500 ms. |
| `language.py`, `lexicon.py` | Swear-word matching on SRT / WebVTT with a three-tier word list. |
| `visual.py` | Frame sampling (2 fps), smoothing, hysteresis, outward snapping to a shot boundary within 2 s; any scorer with `score(frames)` plugs in. |
| `clip_zs.py` | The baseline scorer: CLIP ViT-B/32 zero-shot against fixed text prompts. |
| `analyze.py` | The command above. One full-rate decode feeds shots and flashing; the picture detector makes a second pass. |
| `score.py` | Strong-moment recall, wrong cuts, edge quality and film removed, per category and overall. |
| `upload.py` | `PUT /api/media/content-marks`. |

### Flashing

Implemented from the WCAG 2.2 definitions of *general flash and red flash
thresholds*, *flash* and *relative luminance*. w3.org could not be reached
when this was written, so the text was not re-read at that time; check the
constants at the top of `flashing.py` against the current Recommendation
before relying on them. Choices the definition leaves open:

- "More than three flashes" is counted as eight or more opposing luminance
  changes in a cell within one second. Exactly three flashes per second over a
  failing area is reported as level 2.
- Saturated red uses the WCAG 2.2 working definition (R/(R+G+B) >= 0.8 and a
  chromaticity change over 0.2 in CIE 1976 u'v'). Black has no hue; it is
  treated as neutral, so red against black counts.
- The linearisation breakpoint is 0.04045 (sRGB), not the 0.03928 printed in
  older WCAG text; at 8 bits they give the same values.
- A region of 10 % of a 16:9 frame *does* fail: the limit is a quarter of a
  341x256 block, about 3.7 % of the frame.

It measures the file, not the room: screen size, viewing distance, brightness
and HDR tone mapping all change the real exposure.

### Language

Whole-word matching with inflections ("-ing", "-ed", plurals), compounds,
phrases ("son of a bitch"), and common disguises: masking (`f**k`, `sh*t`,
`f---ing`), leetspeak (`b!tch`, `a$$hole`), stretched letters (`fuuuck`),
spelled-out letters (`F U C K`), accents. Words inside other words are left
alone ("class", "assess", "Scunthorpe", "cocktail", "Sussex").

Timing: the whole cue by default, so mutes begin and end at sentence edges.
`--word-timing estimate` places the word by its character position in the
cue, padded 150 ms and clamped to the cue; this is a guess and will often be
early or late. `--word-times words.json` takes real word times
(`[{"word","start_ms","end_ms"}]`) from a forced aligner or a speech model;
`language.WordTimer` is the interface for any other source.

Handled where the spelling gives it away:

- names: "Dick Van Dyke", "Mr. Dick Cheney", "Moby Dick", "Pussy Galore" are
  skipped when capitalised like a name;
- fixed phrases: "a chink in the armour", "spic and span", "cum laude",
  "tit for tat", "blue tit", "cock-a-doodle-doo", "homo sapiens";
- "bloody" before a body part or object ("a bloody nose");
- "Jesus" / "Christ" only as an exclamation at the start of a sentence.

**Not handled** (needs meaning, not spelling):

- "Dick!" / "Dick, come here" at the start of a sentence: name or insult.
  Reported at level 2 with confidence 0.5.
- All-capitals subtitles: the name rule cannot work, so names are flagged.
- "ass" the animal, "bitch" the dog, "cock" the bird (outside a few fixed
  phrases), "fag" the cigarette, "faggot" the food, "queer" and "negro" used
  neutrally or in period dialogue, "spastic" in the medical sense.
- Words left out because they are far more often innocent: "ho", "hoe",
  "screw" alone, "balls", "knob", "git", "cracker", "redskin", "gypsy", "poof".
- Sexual talk made of ordinary words, innuendo, and insults that are not
  swear words.
- Anything not English.
- Words that are spoken but not subtitled, subtitles that are censored or
  paraphrased, and subtitles that are out of sync with the audio.
- A fully masked word with no letters (`****`, `@$$`).
- Song lyrics are treated like speech.

The word list spells out offensive words, slurs included. A filter cannot
mute what it cannot name.

### Violence and sex (optional, `--detectors visual`)

The baseline compares two frames per second with fixed text prompts
(violence, gore, nudity, sex, and many neutral scenes) using CLIP. Treat it as
a starting point for measurement:

- The prompts, the similarity gate and the thresholds are first guesses. They
  were spot-checked only against a handful of ordinary photographs (to see
  that those stay clean); they have never been run against known violent or
  sexual footage. Recall is unknown.
- It sees single frames at 224 px: no motion, no sound, no context. Implied
  violence, off-screen events and anything that happens between samples are
  invisible to it. Wide films are squeezed and centre-cropped; the edges of
  the picture are not seen.
- Expect false alarms on red lighting, sport, medical scenes, swimwear and
  kissing, and misses on dark or stylised scenes and animation.

`visual.DoubleScorer` is a deterministic stand-in used by the tests. It is not
a detector.

## Speed

Measured on a 4-core cloud machine that was running other heavy jobs at the
time (load average about 20), on a synthetic two-minute 1080p H.264 clip at
8 Mbit/s. Film-seconds analyzed per wall-clock second:

| Pass | Speed | Bound by |
|---|---|---|
| shots + flashing | 2.3x | ffmpeg decoding every frame at full resolution (the Python side alone runs at about 75x) |
| language | over 10,000x | nothing; it reads a text file |
| visual (CLIP ViT-B/32, 2 fps) | 1.1x | a second full decode plus about 4-7 frames/s of model time |
| all three together | 0.75x | |

An idle machine will be faster; these are the numbers that were measured, not
a promise.

## Tests

```sh
python3 -B -m unittest discover -s tools/family-filter/tests -p 'test_*.py' -v
```

Standard-library `unittest`, the same runner CI uses for `scripts/test_*.py`.
Test clips are generated with ffmpeg in a temporary directory and deleted;
tests that need ffmpeg or the CLIP model skip themselves when it is absent.
The synthetic clips find bugs in the plumbing. They are not evidence of
accuracy on films.

## Licences

| Component | Licence | Notes |
|---|---|---|
| This tool | the repository's `LICENSE` | |
| CLIP ViT-B/32 weights | MIT | OpenAI CLIP (github.com/openai/CLIP, MIT). Fetched as the ONNX export `Xenova/clip-vit-base-patch32` on huggingface.co, which is tagged `license: mit`; pinned to revision `6b7c5237` with SHA-256 checks in `clip_zs.py`. The `openai/clip-vit-base-patch32` model page itself carries no licence tag, and OpenAI's model card says the model was not intended for deployment without study of its behaviour in context. Not redistributed here. |
| Whisper small.en | MIT | OpenAI Whisper; CTranslate2 conversion `Systran/faster-whisper-small.en`, tagged MIT. |
| faster-whisper, CTranslate2 | MIT | v2 only. Brings the Silero voice-activity model (MIT). |
| CED-tiny | Apache-2.0 | `mispeech/ced-tiny` is tagged Apache-2.0; the ONNX export `k2-fsa/sherpa-onnx-ced-tiny-audio-tagging-2024-04-19` carries no tag of its own. Trained on AudioSet. |
| CLIP ViT-L/14 weights | MIT | OpenAI CLIP, as above; the ONNX export `onnx-community/clip-vit-large-patch14-ONNX` carries no tag of its own. |
| Marqo nsfw-image-detection-384 | Apache-2.0 | ONNX export `KanariKanaru/nsfw-image-detection-384-onnx`, Apache-2.0. |
| TransNet V2 | MIT | ONNX export `edgetools/transnetv2`, with the licence file. |
| tokenizers | Apache-2.0 | v2 only |
| Pillow | MIT-CMU (HPND) | v2 only |
| onnxruntime | MIT | optional dependency |
| numpy | BSD-3-Clause | |
| ffmpeg / ffprobe | LGPL or GPL depending on the build | run as separate programs, not linked |
| WCAG 2.2 definitions | W3C Document License | implemented from the definitions; no W3C text or code is included |
