# Family-filter analyzer

An offline tool that reads a film and its subtitles and writes a **marks
document**: a list of time spans where a player may *skip* (violence, sex,
flashing lights) or *mute* (language). The marks are uploaded to the server;
each person's own filter settings decide which of them apply during playback.

## The product rule

- **Skip or mute only.** The film file is opened for reading and nothing else.
  No altered copy is ever written. The output is a small JSON file.
- **A help, not a guarantee.** Every detector here misses things and flags
  things it should not. Nothing in this tool has been validated for accuracy
  on labelled films yet; `score.py` exists so that it can be. Do not describe
  a film as "safe" because it was analyzed.

Run it on a spare computer, not on the media server.

## Requirements

- Python 3 (developed and tested on 3.13), `numpy` (`pip install -r requirements.txt`)
- `ffmpeg` and `ffprobe` on `PATH`
- optional, for the picture detectors: `onnxruntime`
  (`pip install -r requirements-visual.txt`) and the CLIP model files
  (`python3 clip_zs.py --download`, about 600 MB, not part of this repository)

## Use

```sh
# 1. analyze (flashing + language by default)
python3 analyze.py FILM.mkv --media-kind movie --media-id 12 -o marks.json \
    [--subs FILM.srt] [--detectors flashing,language,visual] [--shots-out shots.json] \
    [--word-timing estimate]

# 2. look at the result against hand-made labels (optional)
python3 score.py marks.json labels.json --filters all --shots shots.json --cues FILM.srt

# 3. send it to the server (administrator credential, from the environment)
FAMILY_FILTER_SERVER=https://<your server> FAMILY_FILTER_TOKEN=<device token> \
    python3 upload.py marks.json            # add --dry-run to check without sending
```

`--media-kind` / `--media-id` are the title's identifiers in media-core.
Without `--subs`, an embedded text subtitle track is extracted (English
preferred, `--subs-language` to change). Picture subtitles (PGS, VobSub) cannot
be read. **If there are no subtitles the language check does not run**; the
tool says so on stderr, but the marks document has no field for "not checked",
so the server will show the film as analyzed all the same.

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
  "checked": ["flashing", "sex", "violence"],
  "marks": [ { "category": "violence", "level": 3, "start_ms": 61200, "end_ms": 75840,
               "action": "skip", "confidence": 0.91, "detector": "clip-zs", "note": "..." } ] }
```

Categories `violence`, `sex`, `language`, `flashing`; levels 1 mild, 2
moderate, 3 strong. For flashing, 3 = exceeds the WCAG 2.3.1 threshold and
2 = near it. `shots.json` is a JSON list of cut times in ms.

## What each part does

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
| onnxruntime | MIT | optional dependency |
| numpy | BSD-3-Clause | |
| ffmpeg / ffprobe | LGPL or GPL depending on the build | run as separate programs, not linked |
| WCAG 2.2 definitions | W3C Document License | implemented from the definitions; no W3C text or code is included |
