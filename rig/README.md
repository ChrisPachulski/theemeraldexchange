# The playback rig

Plays real, awkward files through the **real** transcoder, the **real** ffmpeg
and a real browser, and passes a case only when a frame has actually been
decoded and the picture and sound keep going.

```sh
rig/run.sh                         # the whole matrix
rig/run.sh --only 'v-hevc-*'       # a subset (id globs, comma-separated or repeated)
rig/run.sh --list                  # ids, categories, notes
rig/run.sh --json out/results.json # where to write (matrix.html lands beside it)
```

Exit code: `0` every non-blocked case passed, `1` a case failed, `2` the
harness itself could not run. Output: `rig/out/results.json` and a
self-contained `rig/out/matrix.html`. Nothing under `rig/out/` or `rig/.cache/`
is committed.

What it found on `main` is in [FINDINGS.md](FINDINGS.md). The evidence blocks
there come from `node rig/tools/evidence.mjs rig/out/results.json [id-glob …]`.

### Interactive recovery

Run `node rig/tools/repair.mjs` after compiling the gateway, media-core and
transcoder. Use the same browser and FFmpeg settings as the matrix. Set
`RIG_SERVER_FFMPEG` to the absolute FFmpeg path if it is outside `/usr/bin`.
The tool checks two damaged copies through the production player. Once each
copied HLS stream is decoding picture and audio before the damaged interval,
it triggers a real `MediaSource.endOfStream('decode')` if a natural
`MEDIA_ERR_DECODE` has not already fired, so decoder error concealment does
not bypass recovery while the forced conversion still processes the corrupt
bytes. For the irregular-GOP case, it uses a dedicated repair-only fixture
variant that keeps the `0..9.2 s` keyframes and `10–11 s` damage while adding
one recovery keyframe at `11.5 s` so seconds `12–13` remain decodable across
libx264 thread layouts. It verifies automatic video conversion recovery during
active playback without a click, then checks decoded audio, the source clock,
the scrubber and the saved position after a delayed progress event. The raw
matrix still runs the unmodified clips (including the original no-anchor
irregular clip) and reports a damaged copy that stops without this player
recovery.

### Runtime

A full run took 20–27 minutes on a shared 4-core machine with the fixtures
cached. The first run also encodes them, roughly a quarter of an hour more
(the two-hour and 4K clips dominate).

## What one case does

1. **Fixture.** A 6–12 s clip is synthesised with the local ffmpeg from a
   recipe in `lib/matrix.mjs` and cached in `rig/.cache/fixtures/` (the cache
   key is the recipe text plus the ffmpeg version). Every clip is the same
   moving colour-bar pattern with a **clock strip** burned in: four boxes spell
   the source second in binary, so a decoded frame says which second of the
   source it shows, whatever the container timestamps claim.
2. **Real stack.** `transcoder`, `media-core` and the gateway are booted from
   the build with a throwaway data dir. The clip sits in a one-movie-per-folder
   library that media-core scans; nothing is stubbed in the playback path.
   ffmpeg is `/usr/bin/ffmpeg` (`RIG_SERVER_FFMPEG` to change), reached through
   a six-line `exec` wrapper whose only job is to write down the argv — that is
   how the rig knows the plan (copy vs re-encode, audio op, subtitle op, `-ss`)
   without reading any Rust.
3. **Ask like the web player.** A page served by the rig's own origin (which
   reverse-proxies `/api/*` to the gateway, as the Vite dev server does) probes
   capabilities with the SPA's own `probedCaps()` and POSTs
   `/api/media/playback/movie/{id}` with a real session cookie.
4. **Play like the web player.** Progressive grants go to `<video src>`; HLS
   grants go to the hls.js version the checkout pins, configured by the SPA's
   own `buildHlsConfig(true)` and `attachHlsSource` (see "SPA adapter").
5. **Judge** (`lib/judge.mjs`). A pass needs all of:
   - `requestVideoFrameCallback` fired and `videoWidth > 0`;
   - the frame, drawn to a canvas, is neither black nor a flat field;
   - the playhead advanced past the first frame (3 s for HLS, so the first
     2 s segment boundary is crossed; 1.5 s for a progressive file) with new
     frames presented;
   - audio bytes were decoded when the source has audio;
   - no fatal hls.js error, no hls.js media error other than a buffer stall,
     no `MediaError` on the element;
   - the first frame shows the expected source second (0–1, or the resume
     offset window);
   - the displayed shape matches the source's display aspect ratio;
   - subtitles (see "Subtitles" below); every source audio track is offered
     when the player asked for alternate renditions;
   - cases with `reach: N` keep playing until the picture shows source second
     N (used wherever the trouble is mid-file: a PTS jump, corrupt packets, an
     audio track that ends early).

Recorded per case: status, time to first frame (from the grant request to the
first presented frame), the plan, the reason, the source's ffprobe summary,
warnings, the ffmpeg command lines, a server log excerpt and the browser's
observations. A failing case is re-run three times and labelled `consistent`
or `flaky`.

### Statuses

| status | meaning |
| --- | --- |
| `pass` | every check above held |
| `fail` | a playback failure a viewer would hit |
| `blocked` | cannot be judged here, with the reason: the fixture cannot be synthesised (`needs a real … sample`), the server correctly passed through a codec this Chromium cannot decode (`needs branded Chrome`), the plan needs a working Vulkan GPU, or the commit's player has no such feature (audio-track switching before the web player asked for alternate renditions) |
| `harness-error` | the rig could not do its job (no binary, boot failure, sign-in rejected, page crash). Never a statement about playback |

## The matrix

`rig/run.sh --list` prints it. Categories: `video` (codecs, bit depths, HDR10,
HLG, Dolby Vision, interlaced, 4K, odd and anamorphic sizes, VFR, GOP shapes,
rotation), `audio` (AAC 1.0–7.1, AC-3, E-AC-3, TrueHD, DTS, FLAC, Opus, MP3,
PCM, multi-track, late/short/no audio, switching track), `subtitle` (SRT, ASS,
WebVTT, mov_text, PGS, VobSub, DVB), `timestamps` (negative and huge start
PTS, PTS jumps, rollover, non-monotonic DTS, no duration, truncated tails,
corrupt and dropped packets), `container`, `seek` (start mid-file, warm and
cold), `long` (a two-hour title: resume at 1 h 30, 10 s before the end),
`path` (apostrophes, brackets and accents in the file name), `force-hls`,
`wide-caps` and `native-manifest`.

Three request profiles besides the default:

- **default** — the capabilities this browser really has, as the SPA probes
  them. What a viewer on this browser gets.
- **`wide`** — claims HEVC/HDR/AC-3/E-AC-3/6-channel AAC so the server's
  copy-remux paths run. This Chromium cannot decode most of those, so a
  correct passthrough reports `blocked: needs branded Chrome`; a server-side
  failure (no segments, ffmpeg crash loop) still fails.
- **`native`** — the browser's real codecs plus `native_hls`, which makes the
  transcoder serve its synthesised whole-title VOD playlist (what the Apple
  apps get). hls.js stands in for AVPlayer: it proves the playlist and the
  segments agree and decode, not that AVPlayer accepts them.

`warm: true` cases first POST the transcoder's keyframe prewarm for the file.
In enforce mode this uses the local fixture principal. The rig checks for
a nonempty keyframe list matching the path, size and modification time.
If warmup fails, the result includes a warning and `observations.warmed.ok`
is false. Keep these results separate from confirmed warm runs.
A settled library is warm (the boot warmer has probed every file); a file
added a minute ago is cold; a copy-remux resume is planned differently in the
two states, so both are in the matrix. The boot warmer itself is switched off
(`TRANSCODER_KEYFRAME_WARM=0`) so the state of a case never depends on timing.

Ids are stable. Add cases; do not rename or reuse them.

## Subtitles

Subtitle fixtures say two known sentences at known title times, as a text
track or as pictures of that text (PGS, VobSub, DVB), under English audio.
A case declares the tracks a viewer must be offered and whether one must show
by itself (`subs: { expect, autoShow }` in `lib/matrix.mjs`).

The page finds the delivery route from the grant, so one rig serves both
contracts:

- `grant.subtitles` (tracks ready now) and `grant.subtitlesUrl` (asked at
  once, then after 1, 2, 4 … s while it answers `pending`, for at most 60 s):
  the player lists tracks itself;
- else the single `grant.subtitle` sidecar;
- else nothing is offered.

Every offered track's WebVTT is fetched and parsed. The verdict:

- **delivered** — some track holds each expected sentence (case- and
  punctuation-insensitive, at least 60 % of the words, which is the slack an
  OCR needs) starting within 1 s and ending within 1.5 s of the expected
  title time;
- **shown by itself** — for a forced track, the player's startup choice is
  that track. The choice is the SPA's own `startupSubtitleIndex` with
  `DEFAULT_PLAYBACK_PREFS` where the commit lists tracks, and
  `<track default={forced}>` for the single sidecar;
- **on screen** — the chosen track (or, when none opens by itself, the one a
  viewer would pick: the wanted language, plain before forced) is mounted as
  a `<track>`, its cues moved onto the session's clock the way the SPA does
  (`shiftCues`, by `grant.startSecs` after a resume), and the active cue is
  sampled while the session plays: the right sentence must be up while its
  title time is playing, and no other.

A picture is only inspected when the plan burns the subtitle in. `fresh: true`
puts the file in the library when its case starts, so nothing — no earlier
scan, play or overnight job — has prepared it. Image tracks need the server's
OCR tool: the rig passes `TRANSCODER_TESSERACT_BIN` when `/usr/bin/tesseract`
exists (`RIG_TESSERACT` to point elsewhere).

## Running it on another commit

The rig is black-box: it depends on the built binaries, their environment
variables and their HTTP API. Copy the directory and run it:

```sh
cp -r rig /path/to/other/checkout/
cd /path/to/other/checkout
export CARGO_TARGET_DIR=/somewhere/not/shared    # see the warning below
rig/run.sh
```

`run.sh` always runs `cargo build -p transcoder -p media-core` (plus
`-p gateway` when `crates/gateway` exists) before the matrix: a no-op of about
a second when the binaries are current, and it replaces binaries another
checkout left under the same names. **It is not a guarantee on a shared
target dir**: two checkouts created in the same second have identical source
mtimes, and cargo then reuses the other checkout's compiled crates (seen:
`origin/main` failing to compile against a branch's `emerald-contracts`, and
the previous build's binaries still sitting in `debug/`). Give each checkout
its own `CARGO_TARGET_DIR`, or `touch` the sources of the one being built.
`RIG_SKIP_BUILD=1` never invokes cargo; `RIG_BIN_DIR` points at prebuilt
binaries (and skips the build).

Binaries are looked up in `RIG_BIN_DIR`, `$CARGO_TARGET_DIR/{debug,release}`,
then `<repo>/target/…`. With `RIG_SKIP_BUILD=1` on a shared target dir you
get whatever was built last; the rig warns when a binary is older than its
crate's sources, and cannot know more than that.

What changes across history, and what the rig does about it:

| difference | handling |
| --- | --- |
| No Rust gateway (before the `gateway` crate, the gateway was a Node server needing a native addon build) | The rig answers the gateway's one playback route itself, with the same two media-core calls both gateways make, and proxies `/api/media` and `/api/transcode` to the real services (`lib/server.mjs`, "gateway shim"). `meta.stack.gateway` says `rig-shim`. `RIG_GATEWAY=shim` forces this on any commit |
| Session cookie format | The cookie is minted by hand (JWE `dir`/`A256GCM`, HKDF `eex/session/v1`). A 401/403 on the first authenticated call is a `harness-error` that says so |
| Env var names, health routes, binary names | A superset is set; several names/paths are probed (`lib/stack.mjs`) |
| SPA player source moved or changed | See below — the rig falls back and says so in `meta.player.adapter` |
| No `/api/transcode/warm` | `warm` cases run cold and carry a warning |
| No library scan trigger | The boot scan is used |
| hls.js version | Taken from the checkout's `package-lock.json`: its `node_modules` if installed, else installed once into `rig/.cache/npm` |

Needs on the machine: Linux (it has only been run there), Node 20+, `ffmpeg`/`ffprobe` with libx264, libx265,
libsvtav1, libvpx, libopus, libmp3lame; Playwright with a Chromium (resolved
from `NODE_PATH`, `/opt/node-tools`, or the checkout; `RIG_CHROME_PATH` or
`RIG_BROWSER_CHANNEL` to pick a browser — do that to run the `wide` cases on a
Chrome that decodes HEVC). Optional, for the Dolby Vision fixtures only:
`dovi_tool` (`cargo install --git https://github.com/quietvoid/dovi_tool`),
`mkvmerge` (mkvtoolnix) and `MP4Box` (gpac). Without them those cases report
`blocked: needs a real Dolby Vision sample`.

### SPA adapter

`lib/spaAdapter.mjs` is the only place that reads SPA source, and it is
optional. It lifts `buildHlsConfig` + `attachHlsSource` out of
`src/components/player/IptvPlayer.tsx` and `probedCaps` + `browserCaps` out of
`src/lib/api/media.ts` with the TypeScript compiler API — those declarations
and the same-file declarations they reference, nothing else — and injects
them into the page. On commits where the player still built its config inline,
the object literal passed to `new Hls({…})` is lifted instead (function-valued
options dropped). Each piece falls back on its own: if a file is missing, a
declaration was renamed, it now depends on an import, or there is no
`typescript` module, the page uses plain hls.js defaults, `loadSource` +
`attachMedia`, and the rig's own copy of the capability probe.
`meta.player.adapter` records which was used. `RIG_NO_SPA=1` forces the
fallback.

Tried on the tree of 2026-09-01 (`b902baaa`): gateway shim, hls.js 1.7.1 from
that lockfile, inline-literal config, that commit's `probedCaps`.

## Environment knobs

| variable | effect |
| --- | --- |
| `CARGO_TARGET_DIR`, `RIG_BIN_DIR` | where the binaries are |
| `RIG_SKIP_BUILD=1`, `RIG_BUILD_JOBS` | build control in `run.sh` |
| `RIG_SERVER_FFMPEG` | the ffmpeg the transcoder runs (default `/usr/bin/ffmpeg`) |
| `RIG_FFMPEG`, `RIG_FFPROBE` | the ffmpeg that makes and probes fixtures |
| `RIG_GEN_JOBS` | parallel fixture encodes (default 2) |
| `RIG_CHROME_PATH`, `RIG_BROWSER_CHANNEL` | which browser |
| `RIG_GATEWAY=shim` | use the gateway shim even when a Rust gateway exists |
| `RIG_PRINCIPAL_MODE` | `off`/`log`/`enforce` for the internal-principal check (default `log`; `off` with the shim) |
| `RIG_KEYFRAME_WARM=1` | leave the transcoder's boot keyframe warmer on |
| `RIG_NO_SPA=1` | skip the SPA adapter |
| `RIG_TESSERACT` | the tesseract binary handed to the transcoder for image subtitles |
| `RIG_CACHE_DIR`, `RIG_OUT_DIR` | relocate `.cache/` and `out/` |

Flags: `--only`, `--json`, `--html`, `--retries N` (default 3), `--deadline-ms N`
(per case, default 60000), `--list`, `--gen-only`, `--keep` (keep the work dir
with logs, scratch and the ffmpeg argv log).

## Limits worth knowing

- **Local ffmpeg 6.1, not the production build.** Production runs a static
  ffmpeg in Docker with hardware encoders; here every re-encode is libx264 on
  the CPU (`TRANSCODER_FORCE_CPU=1`). VAAPI/QSV/NVENC pipelines are not
  exercised. ffmpeg 6.1 cannot encode E-AC-3 7.1, TrueHD 7.1, DTS-HD MA or
  Atmos, and has no PGS encoder (the PGS stream is hand-built in
  `lib/fixtures.mjs` from text drawn by drawtext; the VobSub track is
  transcoded from it with `-fix_sub_duration`, the DVB track from the VobSub).
- **Audio is proven decoded, not heard.** The check is Chromium's decoded
  byte counter; silence would pass.
- **Colour is not asserted.** A weakly saturated picture is a warning only.
- **Dolby Vision profile 5 fixtures** carry valid signalling and a valid RPU
  over ordinary PQ video, not IPT-PQ-C2. Decodability only.
- **Movies only.** Episodes, YouTube-library videos and music tracks take the
  same grant route but are not in the matrix.
- **Time to first frame is this machine's.** A slow first frame is recorded,
  not failed, unless the player reported a fatal error on the way.
- **A flaky label can be a state change, not noise**: `--retries` replays the
  same title, and the transcoder may have learned something from the first
  play.
