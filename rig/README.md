# The playback rig

The playback rig sends awkward files through the transcoder, FFmpeg and
Chromium. A case needs a decoded picture, a moving playhead and decoded
audio when the source has sound.

From the repository root, use [Node 26 or newer](../package.json) for this
checkout. List the cases without building anything.

```sh
rig/run.sh --list                  # ids, categories, notes
```

For playback, use Linux, [Rust 1.96](../rust-toolchain.toml), FFmpeg and
ffprobe. If the server's FFmpeg is outside `/usr/bin`, set `RIG_SERVER_FFMPEG`
to its absolute path and keep `ffprobe` beside it. Install the player
dependencies and Chromium, then try one clip.

```sh
npm ci
npx playwright install chromium
rig/run.sh --only v-h264-high-mkv
```

Use `--only` to select more cases, or omit it to run the matrix.

```sh
rig/run.sh                         # the whole matrix
rig/run.sh --only 'v-hevc-*'       # a subset (id globs, comma-separated or repeated)
rig/run.sh --json out/results.json # where to write (matrix.html lands beside it)
```

The matrix exits `0` if every non-blocked case passed, `1` for a failure
or `2` for a harness error. Open `rig/out/matrix.html` for the self-contained
report or read `rig/out/results.json` for details. Git ignores `rig/out/`
and `rig/.cache/`.

[FINDINGS.md](FINDINGS.md) records past runs on `main`. The evidence blocks
there come from `node rig/tools/evidence.mjs rig/out/results.json [id-glob …]`.

### Interactive recovery

Use the Node, npm, Chromium and FFmpeg setup above. [The recovery tool](tools/repair.mjs)
builds the SPA with Vite and uses the compiled server binaries.

```sh
cargo build -p gateway -p media-core -p transcoder --bins
node rig/tools/repair.mjs
```

The tool checks two damaged copies through the production player. It mocks
sign-in and unrelated library requests. Once the copied HLS stream decodes
picture and audio before the damage, it calls `MediaSource.endOfStream('decode')`
unless `MEDIA_ERR_DECODE` has already fired. That forces the recovery path
even if the decoder hides the error. Conversion still processes the corrupt bytes.

The irregular-GOP repair fixture keeps the `0..9.2 s` keyframes and `10–11 s`
damage. An extra keyframe at `11.5 s` keeps seconds `12–13` decodable across
libx264 thread layouts. The test checks that conversion starts without a click,
then checks audio, the source clock, the scrubber and the saved position after
a delayed progress event. The raw matrix uses the original clips, including
the irregular clip without the extra keyframe, and reports a stop as a failure.

### Runtime

A full run took 20–27 minutes on a shared 4-core machine with the fixtures
cached. The first run also encodes them, roughly a quarter of an hour more
(the two-hour and 4K clips dominate).

## What one case does

1. **Fixture.** Local FFmpeg builds a moving test pattern from a [recipe](lib/matrix.mjs).
   The default is 8 s. Recipes include 6 s clips, 12 s seeks, 14 s damage tests
   and two-hour titles. The [fixture cache](lib/fixtures.mjs) in `rig/.cache/fixtures/`
   keys on the recipe, extension, shared helpers, clock filter and FFmpeg version.
   Four boxes in the **clock strip** encode the source second modulo 16. Two more
   provide white and black references. The strip identifies the second within
   a 16 s cycle independently of container timestamps.
2. **Real stack.** `transcoder`, `media-core` and the gateway are booted from
   the build with a throwaway data dir. The clip sits in a one-movie-per-folder
   library that media-core scans; nothing is stubbed in the playback path.
   ffmpeg is `/usr/bin/ffmpeg` (`RIG_SERVER_FFMPEG` to change), reached through
   an [`exec` wrapper](lib/plan.mjs) that records the arguments. That is
   how the rig knows the plan (copy vs re-encode, audio op, subtitle op, `-ss`)
   without reading any Rust.
3. **Ask like the web player.** A page served by the rig's own origin (which
   reverse-proxies `/api/*` to the gateway, as the Vite dev server does) probes
   capabilities with the SPA's own `probedCaps()` and POSTs
   `/api/media/playback/movie/{id}` with a real session cookie.
4. **Play like the web player.** Progressive grants go to `<video src>`; HLS
   grants go to the hls.js version the checkout pins, configured by the SPA's
   own `buildHlsConfig(true)` and `attachHlsSource` (see "SPA adapter").
5. **Judge.** The [judge](lib/judge.mjs) checks the [player's observations](page/player.js).
   - **Picture.** `requestVideoFrameCallback` must fire, with positive width and height.
     The first canvas sample must have peak luma of at least 40 and standard
     deviation of at least 6. The displayed aspect ratio must be within 4% of
     the source's when known.
   - **Progress.** At least five frames must be presented. The playhead must
     advance 3 s past the first frame for HLS (past the first 2 s boundary)
     or 1.5 s for progressive playback. A case can override `needAdvance`.
     The near-end seek requires 0.8 s.
   - **Position.** When readable, the first frame's clock strip must match
     second 0–1, the resume offset −2 to +1 s, or the case's `firstSec` window,
     modulo 16. An unreadable first strip produces a warning and skips this check.
   - **Continuity.** For `reach: N`, the highest strip value must reach at least
     N, for example after a PTS jump, corrupt packets or an early audio ending.
     A `film` case also requires every second in its range except declared `lost`
     seconds. A backward step followed by the next second counts as a repeat.
     The limit is 2 s by default and 4 s for the irregular damaged GOP.
   - **Sound and subtitles.** The browser must decode audio bytes when the source
     has sound. HLS must offer all source tracks when asked for alternate audio.
     Cases can also check the FFmpeg track map, switching and [subtitles](#subtitles).
   - **Errors.** Fatal hls.js errors and an element `MediaError` fail the case.
     Nonfatal hls.js media errors also fail except `bufferStalledError`,
     `bufferNudgeOnStall` and `bufferSeekOverHole`, which produce warnings.

Recorded per case: status, time to first frame (from the grant request to the
first presented frame), the plan, the reason, the source's ffprobe summary,
warnings, the ffmpeg command lines, a server log excerpt and the browser's
observations. The first attempt determines the result. By default a failed
case gets three retries. All attempts must fail for `consistent`, otherwise
the label is `flaky`.

### Statuses

| status | meaning |
| --- | --- |
| `pass` | every check above held |
| `fail` | a playback failure a viewer would hit |
| `blocked` | A fixture is unavailable (`needs a real … sample`), a wide profile received media the browser self-test cannot decode (`needs branded Chrome`), or this checkout's web player lacks alternate HLS audio for a switching case. |
| `harness-error` | the rig could not do its job (no binary, boot failure, sign-in rejected, page crash). Never a statement about playback |

<details>
<summary>Why a successful server response can still fail a playback case</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  fixture["Generated media case"] --> grant["Request playback"]
  grant --> type{"Delivery?"}
  type -->|"HLS"| hls["Fetch a playlist and segments"]
  type -->|"Progressive"| file["Read the file"]
  hls --> browser["Chromium player"]
  file --> browser
  browser --> video["Check presented frames and playhead"]
  browser -->|"Source has sound"| audio["Check decoded audio"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  class fixture request
  class grant,hls,file service
  class type decision
  class browser,video,audio gateway
```

</details>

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

The [player](page/player.js) sends four capability profiles.

- **Default** uses the browser's probed capabilities.
- **`wide`** advertises H.264, HEVC, AV1, HDR, HEVC in fMP4, AC-3, E-AC-3,
  AAC up to six channels and alternate audio. It exercises copy-remux paths.
- **`wide-dv`** also sets `dolby_vision: true` for the two wide Dolby Vision cases.
- **`native`** keeps the probed codecs, sets `native_hls: true` and removes
  `alt_audio`. Chromium still plays via hls.js. The [gateway](../crates/gateway/src/proxy/transcode.rs)
  forwards its User-Agent. The [transcoder](../crates/transcoder/src/routes.rs)
  checks for `CoreMedia` in that header before serving native whole-title VOD
  playlists. The flag alone cannot prove that path or AVPlayer compatibility.

For either wide profile, a failed passthrough is `blocked` only when the rig
saw media bytes and the browser self-test failed for the copied codec.
A server failure that delivers no media still fails.

`warm: true` cases first POST the transcoder's keyframe prewarm for the file.
In enforce mode this uses the local fixture principal. The rig checks for
a nonempty keyframe list matching the path, size and modification time.
If warmup fails, the result includes a warning and `observations.warmed.ok`
is false. Keep these results separate from confirmed warm runs.
A settled library can have a warm keyframe cache while a new file is still
cold. Copy-remux resumes can differ, so the matrix covers both. The rig sets
`TRANSCODER_KEYFRAME_WARM=0` by default to keep the boot warmer from racing
the cases.

Ids are stable. Add cases; do not rename or reuse them.

## Subtitles

<details>
<summary>Exercise text, bitmap and OCR paths and select a font</summary>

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

The judge checks subtitle brightness only when the plan burns the subtitle in. `fresh: true`
puts the file in the library when its case starts, so nothing — no earlier
scan, play or overnight job — has prepared it. Image tracks need the server's
OCR tool. The [stack](lib/stack.mjs) passes `TRANSCODER_TESSERACT_BIN` from
`RIG_TESSERACT` or the first existing `/usr/bin/tesseract` or `/usr/local/bin/tesseract`.
Set `RIG_SUB_FONT` to a TrueType font if the fixture generator cannot find one.

</details>

## Running it on another commit

The matrix talks to the built binaries through their environment and HTTP API.
For an older checkout without `rig/`, copy the directory from a clean tree
and use a separate target directory. Install that checkout's dependencies
with its supported Node version.

<details>
<summary>Build the other checkout and select the compatible player adapter</summary>

```sh
cp -r rig /path/to/other/checkout/
cd /path/to/other/checkout
export CARGO_TARGET_DIR="$PWD/target"        # see the warning below
npm ci
rig/run.sh
```

Copying `rig/` alone covers the default matrix. Warm cases in
`RIG_PRINCIPAL_MODE=enforce` also import [the fixture principal helper](../scripts/antenna-bench/lib/jwe.mjs).
Interactive recovery uses [the SPA builder](../sim/lib/browser.js), its `sim/`
dependencies and the [CSP server](../tests/e2e/helpers/cspServer.ts) and
[mock API](../tests/e2e/helpers/mockApi.ts) from the e2e suite. Run that check
in a checkout with compatible helpers and player code.

For playback, [`run.sh`](run.sh) builds `transcoder` and `media-core` with
`cargo build --bins`, plus `gateway` when `crates/gateway` exists. `--list`,
`--gen-only` and `--help` skip the build. An up-to-date build took about a
second in earlier runs. **Avoid shared target directories.** Two checkouts
created in the same second can have identical source mtimes, and Cargo can
reuse another checkout's compiled crates. A previous run saw
`origin/main` fail to compile against a branch's `emerald-contracts`, leaving
the previous build's binaries in `debug/`. Give each checkout its own
`CARGO_TARGET_DIR`, or `touch` the sources of the one being built.
`RIG_SKIP_BUILD=1` and `RIG_BIN_DIR` skip the build.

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
| No `/api/transcode/warm` | Try `/warm` after a 404. An unverified warmup carries a warning. |
| No library scan trigger | The boot scan is used |
| hls.js version | Look for the locked version in the checkout or `rig/.cache/npm`, then try an npm install into the cache. Check `meta.player.hls_version` and `meta.player.hls_from` for the actual version and any fallback. |

For the full matrix, check the tools on this machine.

- **FFmpeg.** The Linux fixture recipes use `ffmpeg` and `ffprobe` with libx264,
  libx265, libsvtav1, libvpx, libopus, libmp3lame and `drawtext`. They use `PATH`
  unless overridden. The server uses its own FFmpeg path and derives the
  sibling `ffprobe` path by replacing the final `ffmpeg`.
- **Chromium.** The [launcher](lib/browser.mjs) looks for Playwright in
  `NODE_PATH`, `/opt/node-tools` and the checkout. Try `RIG_CHROME_PATH` or
  `RIG_BROWSER_CHANNEL` for a Chrome that decodes HEVC in the `wide` cases.
  Check `meta.browser.how` for the browser that actually launched.
- **Dolby Vision only.** The [generator](lib/dovi.mjs) looks for `dovi_tool`
  at `RIG_DOVI_TOOL`, then `~/.cargo/bin/dovi_tool`, then on `PATH`
  (`cargo install --git https://github.com/quietvoid/dovi_tool`). MKV needs
  `mkvmerge` (mkvtoolnix) on `PATH`. MP4 needs `MP4Box` (gpac) instead.
  Missing tools block the affected cases with `needs a real Dolby Vision sample`.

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

</details>

## Environment knobs

| variable | effect |
| --- | --- |
| `CARGO_TARGET_DIR`, `RIG_BIN_DIR` | where the binaries are |
| `RIG_SKIP_BUILD=1`, `RIG_BUILD_JOBS` | skip the build or limit Cargo jobs (default 3) |
| `RIG_SERVER_FFMPEG` | the ffmpeg the transcoder runs (default `/usr/bin/ffmpeg`) |
| `RIG_FFMPEG`, `RIG_FFPROBE` | executables for making and probing fixtures |
| `RIG_GEN_JOBS` | parallel fixture encodes (default 2) |
| `RIG_CHROME_PATH`, `RIG_BROWSER_CHANNEL` | which browser |
| `RIG_GATEWAY=shim` | use the gateway shim even when a Rust gateway exists |
| `RIG_PRINCIPAL_MODE` | `off`/`log`/`enforce` for the internal-principal check (default `log`; `off` with the shim) |
| `RIG_KEYFRAME_WARM=1` | leave the transcoder's boot keyframe warmer on |
| `RIG_NO_SPA=1` | skip the SPA adapter |
| `RIG_TESSERACT`, `RIG_SUB_FONT` | OCR executable for the server and TrueType font for image fixtures |
| `RIG_DOVI_TOOL` | path to `dovi_tool` for Dolby Vision fixtures |
| `RIG_MIN_FREE_MB` | free space required under the cache after fixture generation (default 1500 MB) |
| `RIG_SCAN_TIMEOUT_MS` | library scan deadline (default 240000 ms) |
| `RIG_RUST_LOG` | override the stack's per-service `RUST_LOG` defaults |
| `RIG_CACHE_DIR`, `RIG_OUT_DIR` | relocate `.cache/` and `out/` |

Flags: `--only`, `--json`, `--html`, `--retries N` (default 3), `--deadline-ms N`
(per case, default 60000), `--list`, `--gen-only`, `--keep` (keep the work dir
with logs, scratch and the ffmpeg argv log).

## Limits worth knowing

- **Local FFmpeg.** The [production image](../crates/transcoder/Dockerfile)
  installs Debian's dynamically linked FFmpeg and Intel VAAPI runtime.
  The rig sets `TRANSCODER_FORCE_CPU=1` for software video encoding with
  libx264. This leaves VAAPI/QSV/NVENC untested. `meta.host.ffmpeg` and
  `meta.host.server_ffmpeg` record the fixture and server builds.
- **Fixture limits.** The FFmpeg 6.1 build used for the recorded runs could
  not encode E-AC-3 7.1, TrueHD 7.1, DTS-HD MA, Atmos or PGS. The rig builds
  PGS in `lib/fixtures.mjs` from text drawn by `drawtext`, converts it to
  VobSub with `-fix_sub_duration`, then converts VobSub to DVB.
- **Audio is proven decoded, not heard.** The check is Chromium's decoded
  byte counter; silence would pass.
- **Colour and Vulkan.** Frame samples include `chroma`. The rendering probe
  records `meta.host.vulkan`. Neither value triggers a warning, a block or a
  failure by itself.
- **Dolby Vision profile 5 fixtures** carry valid signalling and a valid RPU
  over ordinary PQ video, not IPT-PQ-C2. Decodability only.
- **Movies only.** Episodes, YouTube-library videos and music tracks take the
  same grant route but are not in the matrix.
- **Time to first frame is this machine's.** There is no separate timing target.
  The case still needs a decoded frame and enough playback before the deadline.
- **A flaky label can be a state change, not noise**: `--retries` replays the
  same title, and the transcoder may have learned something from the first
  play.
