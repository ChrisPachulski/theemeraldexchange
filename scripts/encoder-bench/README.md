# Encoder bench

Measures what the transcoder's re-encode actually delivers: bitrate and VMAF,
per scene, for today's settings and for any alternative you describe in a data
file. It answers "what VMAF does the current ladder give on this library" and
"how many bits would setting X save at the same quality".

It never keeps its own copy of the encode settings. Every encode is the argv
that `transcoder print-args` prints (the service's own planning and argv code,
`crates/transcoder/src/print_args.rs`), run by the same ffmpeg the service
uses.

Python 3 standard library only, plus `ffmpeg` / `ffprobe` binaries.

## What one run does

For each title in the titles file, for each sampled scene, for each arm:

1. Ask `transcoder print-args` for the argv of a grant for this file at this
   start offset (`-ss N`, as a seek or resume grant has), with the arm's client
   caps. A plan that would copy the video, or direct-play, is recorded as
   `skipped`: there is no encode to measure.
2. Apply the arm's patch operations (none for the baseline arm), add `-t` to
   bound the encode to the scene, and run it into a temp dir.
3. Join the HLS segments in playlist order. Delivered bitrate is the video
   stream's packet bytes over its duration (`video_kbps`); `total_kbps` is the
   raw segment bytes, audio and mux overhead included.
4. Score VMAF against a reference at the encode's output size (below), with
   the scorer capped to `--vmaf-threads` and run under `nice`.
5. Append one line to `results.jsonl` and move on.

Scenes: `--scenes` (6) times `--scene-secs` (8 s), one per equal slice of the
runtime with a seeded random offset inside the slice, skipping the first and
last 5 %. Each start moves forward to the first whole second at or after the
next keyframe (the transcoder seeks in whole seconds). Same file, seed and
settings: same scenes.

### The reference, and the one flag to read

- SDR path (the plan does not tone-map): the reference is the source scene,
  decoded by the scorer ffmpeg, scaled to the encode's output size with
  ffmpeg's default bicubic (the kernel the transcoder's own `scale=-2:H`
  uses) and stored losslessly. `reference: "source"`.
- HDR and Dolby Vision (the plan tone-maps to SDR): VMAF against the HDR
  source would mostly score the tone-map, not the encoder. The reference is
  instead the transcoder's own argv for that scene with the rate control
  replaced by a near-lossless setting (the `reference` block of the arms
  file), so it went through the same tone-map filter.
  `reference: "tone-mapped"`. These scores say how much the encode lost
  after tone-mapping; they say nothing about the tone-map itself, and on the
  iGPU the reference is near-lossless (CQP 10), not lossless. `summary.md`
  counts them and marks them per arm.

Frames are paired by index. Before scoring, a cheap PSNR check tries the
pairing shifted by one frame either way and uses the best (`align_offset`,
normally 0); two ffmpeg builds can disagree by a frame after a seek, and an
unnoticed shift ruins VMAF on anything that moves.

## Files

| file | what |
|---|---|
| `bench.py` | entry point: `run`, `grade`, `report`, `pick-titles`, `bundle` |
| `evening.sh` | one unattended evening on the NAS (ships in the image, runs on the host) |
| `arms.json` | the arms (data) |
| `encbench/` | sampler, argv patching, runner, yield gate, journal, BD-rate, report |
| `tests/` | unit tests; CI runs them through `scripts/test_encoder_bench.py` |
| `make_test_clips.py` | synthetic lavfi sources for trying the bench without a library |
| `Dockerfile` | the bench image CI builds (transcoder image + python3 + VMAF scorer + this code) |

## Outputs (`--out-dir`, default `./encoder-bench-out`)

| file | what |
|---|---|
| `results.jsonl` | one line per (title key, scene, arm). The journal: a re-run skips what is there |
| `summary.json` | per title and per content class: every arm's kbps and VMAF (mean, harmonic mean, p5, p1, min), BD-rate, bits at equal quality |
| `summary.md` | the same, compact |
| `grade-<round>.json` / `.md` | sealed-set grade: per-class numbers only |
| `private/` | title key to path map, and the sealed set's per-title results. Never leaves the machine |

Privacy: results name a title only by a 12-hex key, an HMAC of its path under
a random salt kept in `private/title-map.json`. No path, file name or runtime
is written outside `private/`; ffmpeg error text is scrubbed of the path
before it is journaled. `encoder-bench-out/` is gitignored. `results.jsonl`
and the summaries are safe to copy off the box; `private/` is not, and the
titles files themselves list paths, so keep them next to it.

## The rate-quality numbers

- The headline (`hevc_vs_h264` at the top of the evening's results file): the
  bits HEVC needs against today's H.264 at equal VMAF, 1080p, as the
  geometric mean of the per-title BD-rates with a 95 % Student's t interval
  (on the log ratios) across titles. The
  tuning titles and the sealed ones are reported separately. With few titles
  the interval is wide; that is the honest width. One title gives none.
- `frame_offset_corrected` is not an error count: those scenes were a frame
  apart between the two ffmpeg builds and were re-paired before scoring.
- An RD curve is one family's arms inside one group (picture size), for one
  title, averaged over the scenes every arm of that title and group finished.
- Family `h264` is today's encoder with only the rate changed. The baseline
  arm (the unpatched argv) is one more point on that curve.
- BD-rate: average bitrate change at equal VMAF against the `h264` curve,
  Bjontegaard's method on log-rate with piecewise-cubic (PCHIP) interpolation,
  over the VMAF range both curves cover. Negative is fewer bits. Reported on
  mean VMAF and on 5th-percentile VMAF. Points where more bits did not raise
  the score (a saturated curve) are dropped first.
- Bits to reach a score: kbps each family needs for VMAF 93 (`--vmaf-targets`)
  and for the VMAF the baseline measured, with the saving against what the
  baseline spends. No extrapolation: outside a curve the answer is "above the
  curve" or "below the curve".
- Per content class: means over that class's titles.

## Arms file

`arms.json` is the only thing to edit to try another setting.

```json
{
  "id": "h264-1080-{kbps}k",
  "family": "h264",
  "group": "1080",
  "matrix": {"kbps": [2000, 3500, 5000, 7000, 14000]},
  "request": {"caps": {"max_height": 1080}},
  "patch": [
    {"op": "set", "flag": "-b:v", "value": "{kbps}k"},
    {"op": "scale", "flag": "-maxrate", "from": "-b:v", "factor": 1.5},
    {"op": "scale", "flag": "-bufsize", "from": "-b:v", "factor": 3}
  ]
}
```

- `matrix` expands to one arm per combination; values are `{name}` in any
  string. `{gop}` (source fps times the 2 s segment length), `{fps}` and
  `{encoder}` are also available in patches.
- `request` is merged over the top-level `request` and sent to print-args. It
  is shaped like the grant body: `caps` picks the ladder arm; `file` overrides
  a probe fact. A field print-args does not know (for example
  `"out_codec": "hevc"` sent to a binary from before that exists) makes the
  arm `skipped`, never silently run as something else. Environment variables
  the transcoder reads are inherited by print-args as usual.
- `points` is a list of value sets, one arm each, where `matrix` would make
  every combination. `only_if_failed` lists families this arm is a fallback
  for.
- `patch` operations: `set`, `remove`, `insert`, `scale`, `sub` (see
  `encbench/argvpatch.py`).
- `priority` orders the run: all titles get their priority-0 arms (the
  baselines) before any gets a priority-1 arm, and so on.
- `encoders` limits an arm to an encoder family (`cpu`, `vaapi`, `qsv`);
  `"enabled": false` parks it. `"baseline": true` marks the arm whose VMAF
  the equal-quality comparison uses (one per group).
- Changing an arm's definition gives it a new fingerprint, so it runs again;
  renaming it does not.

Shipped arms:

| arms, in the order they run | encoder | what |
|---|---|---|
| `baseline-1080`, `baseline-720` | all | today's argv, untouched |
| `h264-1080-*`, `hevc-1080-*` | all | the question: HEVC against H.264, the argv the transcoder prints for each codec with only the rate moved. On `vaapi` the QVBR quality target moves with the rate, because a fixed target stops spending bits on easy scenes and flattens the curve |
| `hevc-vbr-*`, then `hevc-full-*` | vaapi | fallbacks (`only_if_failed`): run only if the driver took none of the encodes before them |
| `*-ends` | all | the far ends of both 1080p curves |
| `h264-720-*`, `hevc-720-*` | all | the same at 720p |
| `h264-gq*` | vaapi | QVBR `global_quality` 18/20/26/29 at today's bitrate (23 is the baseline) |
| `av1-*` | cpu: libsvtav1 | AV1 in fMP4 segments, by argv patch |
| `av1-vaapi-*` | vaapi | off: needs ffmpeg 6.1+ and an iGPU with AV1 encode |

The HEVC arms ask `print-args` for the transcoder's own HEVC argv
(`"reencode_codecs": "hevc"`, with a client that takes it). No `hevc_vaapi`
arm has been run on hardware yet. One the driver rejects is journaled as
`failed` with ffmpeg's message and the run goes on. HDR scenes are scored
against one tone-mapped reference, made with the H.264 argv, for every codec.

## The scorer and the image

Debian's ffmpeg (the one in the transcoder image, the only one that can open
the iGPU) has no libvmaf, and the transcoder image has no Python. So the
bench runs from its own image, `scripts/encoder-bench/Dockerfile`: the
transcoder image of the same commit, plus `python3`, plus the pinned static
ffmpeg the gateway image already ships (`mwader/static-ffmpeg`) as
`/opt/encoder-bench/bin/ffmpeg-vmaf`, used for scoring only, plus this
directory's code and `evening.sh`. The build fails if that ffmpeg has no
libvmaf filter. Its build context is this directory behind an allowlist
`.dockerignore`: no titles file, result or env file can get in.

Nothing compiles on the NAS. A CI workflow builds the image, smoke-tests it
(libvmaf present, `print-args` answers, one synthetic clip benched end to end
on the CPU encoder) and pushes one tag, `<base>-transcoder:bench-<full sha>`,
printing its digest. Deploys pull only `sha-<commit>` tags, so a bench tag is
never deployed.

`--ffmpeg-encode` and `--ffmpeg-vmaf` (env `TRANSCODER_FFMPEG_BIN`,
`ENCODER_BENCH_FFMPEG_VMAF`) keep the two binaries apart anywhere else.

## One evening on the NAS: `evening.sh`

`evening.sh` ships inside the image and runs on the NAS host, unattended (no
tty, no prompt). It is read from the image it then uses:

```sh
docker run --rm --entrypoint cat IMAGE@sha256:DIGEST /opt/encoder-bench/evening.sh \
  | bash -s -- --until 23:30
```

It needs no input. It finds the image it came from by a revision label and
runs that digest in `docker run --rm` containers (never compose, never a
build, never a retag) with the transcoder service's device, group, limits
(`--cpus 3 --memory 3g`, lowest CPU weight) and read-only library mount.
Nothing that is running is restarted or changed.

Parts, each independent: a part that fails is recorded as failed in the
results file and the rest go on.

| part | what | share of the window |
|---|---|---|
| `titles` | picks titles from media-core's `media.db` (below), unless `--titles` | seconds |
| `predictor` | `grade-preencode.sh` from the image: grades the pre-encode predictor on the watch history, totals only | at most 20 % |
| `baseline` | today's settings on every tuning title | first 25 % |
| `sweep` | the other arms, tier by tier across all titles. The first tier is the question itself: four HEVC bitrates against three of H.264 at 1080p; then the ends of both curves, the quality settings, 720p and AV1 | to 70 % |
| `sealed` | the sealed titles, baselines first; per-class numbers only | the rest |

At the end there is one file, by default
`/mnt/user/appdata/exchange-backend/encoder-bench-results.json` (`--results`
or `ENCODER_BENCH_RESULTS`): the status of each part, the summary and the
sealed grade, keyed by salted title keys, with no title or path (the writer
refuses to produce it if one appears). The work dir and the image are then
removed, so running again pulls the image again. Exit status is 0 if the
results file was written. If it is interrupted it stops its container, writes
what it has and cleans up the same way. The work dir must be new, empty or
left by an earlier run, because it is deleted.

`--keep-state` keeps the work dir (titles lists, journal) and the image, so
the same command on another evening resumes instead of starting over.
`--dry-run` prints every command and starts nothing. `--max-minutes N`
instead of `--until`; a window over 8 hours is refused. A missing image is a
plain error (exit 3), never a build. `--help` lists the rest (`--titles`,
`--sealed`, `--media`, `--appdata`, `--work-dir`, `--encoder`, `--seed`).

### Titles picked from the database

With no `--titles`, `pick-titles` opens `media.db` read-only and immutable
and writes two disjoint lists with a fixed seed: tuning titles for `baseline`
and `sweep`, and sealed titles that only `grade` reads. A title is eligible
only if `print-args` says the baseline arm would re-encode its video.
Classes come from what the database holds: `hdr` and `dolby vision` from the
HDR label, everything else by codec and size (`sdr hevc 2160p`). The database
has no genre or content field, so film grain, animation, sport and dark are
not inferred; pass your own `--titles` / `--sealed` files with the class
column filled in to get those classes. Defaults: two tuning and one sealed
title per class, at most ten and five. `evening.sh` takes at most six and
three, with four scenes each, so that the baselines and the whole first tier
(about 220 encodes) and the sealed set (about 100) fit a three and a half
hour evening at 30 s an encode, an estimate until the NAS has been timed.

### What it yields to, and what it cannot see

Checked before every step and every 3 seconds while a step runs. If any of
these appears mid-encode, the bench stops its own ffmpeg at once, throws that
arm's partial work away, waits until the box is quiet and runs the arm again
(after three such interruptions the arm is left for another run):

- a session on this transcoder (its `/health` reports `active` > 0; an
  unreadable `/health` counts as busy);
- a Plex transcode: a process named `Plex Transcoder` (seen through
  `--pid host`);
- any Plex playback, direct play included: the bench asks Plex's
  `/status/sessions` (default `http://127.0.0.1:32400`,
  `ENCODER_BENCH_PLEX_URL`). The token comes from Plex's `Preferences.xml`
  (`PLEX_PREFS`), as in `import-plex-watch.sh`, or from
  `ENCODER_BENCH_PLEX_TOKEN`. It is passed to the container by name and never
  appears on a command line or in a log.

Without a token, Plex direct play is not detected. It starts no process
and leaves no trace the bench can read; it also costs Plex almost no CPU and
no iGPU, so what it shares with the bench is disk and network.

Between steps the bench also waits while the 1-minute load average is above
`--max-load` (4.0).

## Running the bench by hand

`evening.sh --dry-run` prints the exact `docker run` lines. The pieces, for a
manual run with your own titles file (`/bench` is any host dir writable by
uid 10003):

```sh
docker run --rm --network host --pid host --cpus 3 --memory 3g \
  --cap-drop ALL --security-opt no-new-privileges:true --read-only --tmpfs /tmp \
  --device /dev/dri/renderD128 --group-add 18 \
  -v "$MEDIA:/media:ro" -v "$BENCH_DIR:/bench" -v /etc/localtime:/etc/localtime:ro \
  -e TRANSCODER_HW_ENCODER=vaapi -e XDG_CACHE_HOME=/bench/tmp \
  IMAGE@sha256:DIGEST run \
    --titles-file /bench/titles.tsv --out-dir /bench/out --tmp-dir /bench/tmp \
    --until 23:30 --yield-on-process "Plex Transcoder"
```

- Titles file: one title per line, the path as the container sees it (under
  `/media`), a tab, the content class (`film grain`, `animation`, `sport`,
  `dark`, `hdr`, `dolby vision`, or anything else).
- `--network host` reaches the service's `http://127.0.0.1:8003/health` (the
  image's default `ENCODER_BENCH_HEALTH_URL`); `--pid host` is what lets
  `--yield-on-process` see Plex; `/etc/localtime` makes `--until` the NAS's
  clock; `XDG_CACHE_HOME` gives libplacebo (HDR tone-map) a writable cache.
- If the service log says the full-hardware pipeline probe failed, add
  `--no-vaapi-hw-decode`.
- `--dry-run` prints every arm's argv and encodes nothing. `--arms
  'baseline-*'` measures only today's settings. The same command on another
  evening skips finished (title, scene, arm) results.

### Other limits

- One encode at a time; a second bench on the same temp dir refuses to start.
- `--until HH:MM` / `--max-minutes`: nothing starts after the window ends and
  the bench's own running ffmpeg is stopped at that moment.
- Encodes run at `nice 10`, scoring at `nice 19` on `--vmaf-threads` (2)
  threads. The bench never stops, signals or deprioritises anything that is
  not its own child.
- Temp space: one scene's references plus one encode, removed after each
  scene and on exit; capped by `--max-tmp-mb` (4096), and it stops if the
  disk has under `--min-free-mb` (1024) free. A lossless 1080p reference of
  8 s is a few hundred MB; an unscaled 4K one can pass 1 GB.

### How long it takes

Not measured on the NAS; an estimate. Per (scene, arm) expect a few seconds
of iGPU encode plus 15 to 30 seconds of scoring on two threads. With the
defaults (6 scenes, 26 arms for `vaapi`) that is roughly an hour per title
for everything and about five minutes per title for the two baseline arms.
Arms run in tiers (`priority` in `arms.json`): every title gets its baselines
before any title gets a sweep arm, so a short window still measures today's
settings everywhere.

## Sealed set

The tuning work reads `summary.*` for the titles in `--titles-file` and can
overfit to them. A second list, the sealed set, is only ever run by `grade`:

```sh
... IMAGE@sha256:DIGEST grade \
  --sealed-titles-file /bench/sealed.tsv --round r3 \
  --out-dir /bench/out --tmp-dir /bench/tmp --until 23:30
```

Its per-title results go to `out/private/sealed-<round>.jsonl`; the only
output is `grade-<round>.json` / `.md`: per content class, the baseline's
kbps and VMAF, each family's BD-rate, and old-versus-new bits at the
baseline's VMAF. A round is graded once (`--force` to redo). If the window
ends first, the same command resumes and the grade is written only when the
whole sealed set is done; `--allow-partial` (what `evening.sh` uses) writes
it from what finished, marked `"complete": false`.

## Trying it without a library (software encoders)

```sh
export CARGO_TARGET_DIR=$PWD/target-bench
cargo build -p transcoder
python3 scripts/encoder-bench/make_test_clips.py /tmp/eb-clips
python3 scripts/encoder-bench/bench.py run \
  --titles-file /tmp/eb-clips/titles.tsv --out-dir /tmp/eb-out \
  --encoder cpu --ffmpeg-encode /usr/bin/ffmpeg \
  --ffmpeg-vmaf /path/to/ffmpeg-with-libvmaf \
  --print-args-cmd "$CARGO_TARGET_DIR/debug/transcoder print-args" \
  --scenes 2 --scene-secs 4 --max-load 0 \
  --label "software encoder, test clips, not the NAS"
```

Such a run finds bugs in the bench. Its numbers (libx264/libx265/libsvtav1 on
synthetic clips) say nothing about the iGPU or about real films.

## Known limits

- VMAF model `vmaf_v0.6.1` on 8-bit 4:2:0 frames. A 10-bit arm is converted
  to 8-bit for scoring.
- An arm that changes the tone-map filter is still scored against the
  reference made with the transcoder's own tone-map.
- libsvtav1 ignores `-force_key_frames` (ffmpeg 6.1); the AV1 arms set `-g`
  instead. An AV1 output path in the transcoder would need the same.
- print-args does not repeat the grant's two ffprobe side-checks; the bench
  does the Dolby Vision frame probe itself and leaves the late-audio probe
  out (audio does not affect the video encode).

## Tests

```sh
python3 -B -m unittest discover -s scripts -p 'test_*.py'   # what CI runs
scripts/test-encoder-bench-evening.sh                        # evening.sh, docker stubbed
cargo test -p transcoder print_args
```
