# Encoder bench

Measures what the transcoder's re-encode actually delivers: bitrate and VMAF,
per scene, for today's settings and for any alternative you describe in a data
file. It answers "what VMAF does the current ladder give on this library" and
"how many bits would setting X save at the same quality".

Each arm starts with `transcoder print-args`, using the service's planner
and ffmpeg argument builder in `crates/transcoder/src/print_args.rs`.
The baseline keeps those settings. Other arms apply patches from `arms.json`.

**First run on a development machine.** Use a Unix shell at the repository
root with Rust, Cargo, Python 3 (standard library), ffmpeg and ffprobe.
The test clips need `libx265`, AAC and `zscale`. Generate the clips, then
inspect a single baseline without running a scoring encode.

```sh
export CARGO_TARGET_DIR="$PWD/target/encoder-bench"
cargo build -p transcoder --bin transcoder
bench_dir=$(mktemp -d /tmp/encoder-bench.XXXXXX)
python3 scripts/encoder-bench/make_test_clips.py "$bench_dir/clips"
python3 scripts/encoder-bench/bench.py run --dry-run --encoder cpu \
  --titles-file "$bench_dir/clips/titles.tsv" --out-dir "$bench_dir/out" \
  --print-args-cmd "\"$CARGO_TARGET_DIR/debug/transcoder\" print-args" \
  --arms baseline-1080 --scenes 1 --scene-secs 4
```

Look for JSON with `"arm": "baseline-1080"` and an `argv` array. Keep this
shell open for the [software scoring run](#trying-it-without-a-library-software-encoders).
For a NAS run, use [the prebuilt bench image](#the-scorer-and-the-image).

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

By default the runner requests six 8 s scenes (`--scenes`, `--scene-secs`).
It draws a seeded random start in each equal slice of the middle 90% of
the runtime. It rounds up to the whole second at or after the next known
keyframe, or rounds the candidate when no keyframe is found. Starts are
clamped to fit the file and overlaps are dropped. Short files can yield
fewer scenes. The same file, seed and settings give the same scenes.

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

Two ffmpeg builds can differ by a frame after a seek, which spoils VMAF
on moving pictures. The PSNR check tries offsets 0, +1 and −1 in that order.
After the first valid reading, a shift must improve the current selection
by **more than 1 dB**. `align_offset` records the choice (normally 0).
`--no-align-check` pairs frames by index.

<details>
<summary>What stays fixed across an encoder comparison?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  source["Selected title and scene"] --> args{{"transcoder print-args"}}
  args --> same["Baseline arguments"]
  args --> patches["Apply the chosen arm patch"]
  same --> baseline["Encode the baseline"]
  patches --> alternative["Encode the alternative"]
  baseline --> results["Compare bitrate and VMAF"]
  alternative --> results
  classDef source fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class source source
  class args,results gateway
  class same,patches,baseline,alternative service
```

</details>

## Files

| file | what |
|---|---|
| `bench.py` | entry point: `run`, `grade`, `report`, `pick-titles`, `bundle` |
| `evening.sh` | one unattended evening on the NAS (ships in the image, runs on the host) |
| `arms.json` | the arms (data) |
| `encbench/` | sampler, argv patching, runner, yield gate, journal, BD-rate, report |
| `tests/` | unit tests; CI runs them through `scripts/test_encoder_bench.py` |
| `make_test_clips.py` | synthetic lavfi sources for trying the bench without a library |
| `Dockerfile` | the bench image (transcoder image + python3 + VMAF scorer + this code) |

## Outputs (`--out-dir`, default `./encoder-bench-out`)

| file | what |
|---|---|
| `results.jsonl` | Append-only journal keyed by title, scene index, arm ID and fingerprint. The latest line for a key wins. |
| `summary.json` | Per title and group, each arm's kbps and VMAF (mean, harmonic mean, p5, p1, min), BD-rate and bits at equal quality. Class totals cover the baseline, BD-rate and bits. |
| `summary.md` | Compact tables for each title and class |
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
- An RD curve compares arms for one title and picture-size group. Only arms
  with successes participate. The curve uses scenes they all finished.
  The separate baseline summary uses every scene the baseline finished.
- Family `h264` changes the rate on CPU. On VAAPI it also adjusts QVBR
  quality. The unpatched baseline adds a point to that curve.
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

<details>
<summary>Define encoder settings relative to the baseline</summary>

Edit `arms.json` to try another setting. This example combines five CPU
H.264 rates in one matrix. The shipped file splits these rates across
priority tiers, so replace those entries to avoid duplicate IDs.

```json
{
  "id": "h264-1080-{kbps}k",
  "family": "h264",
  "group": "1080",
  "encoders": ["cpu"],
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
- The fingerprint covers `family`, `group`, the merged request and the patch.
  Changing any of them or renaming the arm triggers a new run. The journal
  skips matching entries, even failed or skipped ones. Pass `--retry-failed`
  to retry failures. Use a fresh output directory when changing the seed,
  scene length, encoder, binary or scoring model. Those settings alone do
  not invalidate a journal entry.

Shipped arms:

| arms, in the order they run | encoder | what |
|---|---|---|
| `baseline-1080`, `baseline-720` | all | today's argv, untouched |
| `h264-1080-*`, `hevc-1080-*` | cpu, vaapi | Three H.264 and four HEVC rates in the first sweep tier. On VAAPI the QVBR quality target moves with the rate because a fixed target flattens the curve on easy scenes. |
| `hevc-vbr-*`, then `hevc-full-*` | vaapi | Fallbacks. Each needs at least one failure and no success across the families in its `only_if_failed` list, anywhere in the journal. |
| `*-ends` | cpu, vaapi | The far ends of both 1080p curves |
| `h264-720-*`, `hevc-720-*` | cpu, vaapi | The same at 720p |
| `h264-gq*` | vaapi | QVBR `global_quality` 18/20/26/29 at today's bitrate (23 is the baseline) |
| `av1-*` | cpu: libsvtav1 | AV1 in fMP4 segments, by argv patch |
| `av1-vaapi-*` | vaapi | off: needs ffmpeg 6.1+ and an iGPU with AV1 encode |

The HEVC arms ask `print-args` for the transcoder's own HEVC argv
(`"reencode_codecs": "hevc"`, with a client that takes it). No `hevc_vaapi`
arm has been run on hardware yet. One the driver rejects is journaled as
`failed` with ffmpeg's message and the run goes on. HDR scenes are scored
against one tone-mapped reference, made with the H.264 argv, for every codec.

</details>

## The scorer and the image

Debian's ffmpeg (the one in the transcoder image, the only one that can open
the iGPU) has no libvmaf, and the transcoder image has no Python. So the
bench runs from its own image, `scripts/encoder-bench/Dockerfile`: the
transcoder image of the same commit, plus `python3`, plus the pinned static
ffmpeg the gateway image already ships (`mwader/static-ffmpeg`) as
`/opt/encoder-bench/bin/ffmpeg-vmaf`, used for scoring only, plus this
directory's code and `evening.sh`. The build fails if that ffmpeg has no
libvmaf filter. The main context is `scripts/encoder-bench`, restricted by
its `.dockerignore` allowlist. A second, named context supplies
`grade-preencode.sh` and `export-watch-history.sh` from `scripts/`. Keep
titles, results and environment files out of both contexts.

No repository workflow builds this image. Build it **off the NAS** from the
repository root using the published transcoder image of the same revision.
Use the Dockerfile's command with `--build-context scripts=scripts`.
Pass the image reference as the `TRANSCODER_IMAGE` build argument and the
full commit SHA as `BENCH_REV` (default `dev`). Publish under a
`bench-<full sha>` tag and record the digest. Normal deployments pull
`sha-<commit>` service tags. The NAS only needs the finished bench image.

`--ffmpeg-encode` and `--ffmpeg-vmaf` (env `TRANSCODER_FFMPEG_BIN`,
`ENCODER_BENCH_FFMPEG_VMAF`) keep the two binaries apart anywhere else.

## One evening on the NAS: `evening.sh`

Set `ENCODER_BENCH_IMAGE` to the full `IMAGE@sha256:DIGEST` reference of
the prebuilt bench image. Use Bash and Docker on the NAS host. Set
`MEDIA_LIBRARY_HOST_PATH` in the appdata `.env` or pass `--media DIR`.
The predictor step also needs sqlite3 and `timeout` on the host.

<details>
<summary>Set the time budget, run the image and inspect the safeguards</summary>

```sh
docker run --rm --entrypoint cat "${ENCODER_BENCH_IMAGE:?Set the bench image digest}" /opt/encoder-bench/evening.sh \
  | bash -s -- --image "$ENCODER_BENCH_IMAGE" --max-minutes 180
```

The host script runs unattended. Without an image reference it looks up
the first local image labelled `eex.encoder-bench.rev` for its revision
and uses the first repository digest or the local image ID. It never builds,
retags or restarts a service. The bench containers mount the library
read-only and use `--cpus 3 --cpu-shares 64 --memory 3g`. If
`/dev/dri/renderD128` exists, the script passes the device and its group
and defaults to VAAPI. Otherwise it defaults to CPU.

Parts, each independent: a part that fails is recorded as failed in the
results file and the rest go on.

| part | what | share of the window |
|---|---|---|
| `titles` | picks titles from media-core's `media.db` (below), unless `--titles` | seconds |
| `predictor` | `grade-preencode.sh` from the image: grades the pre-encode predictor on the watch history, totals only | at most 20 % |
| `baseline` | today's settings on every tuning title | first 25 % |
| `sweep` | Resumes the journal, then compares four HEVC rates against three H.264 rates at 1080p. Later tiers cover VAAPI fallbacks, curve ends, 720p, VAAPI quality settings and CPU AV1 as applicable. | to 70 % |
| `sealed` | the sealed titles, baselines first; per-class numbers only | the rest |

Check `parts` in the results file. Exit 0 on a real run means the file was
written, even if a part failed. The bundle includes available tuning
summaries, sealed grades and predictor totals. The writer rejects paths
and file names found in the private title maps. The default path is
`/mnt/user/appdata/exchange-backend/encoder-bench-results.json`. Override
it with `--results` or `ENCODER_BENCH_RESULTS`.

**The script deletes its work directory by default** and attempts to remove
the image. The work directory must be new, empty or marked by a previous
run. Set `--results` outside it. On interruption the script stops its bench
container and tries to save partial results before cleanup.

`--keep-state` preserves the title lists, journal and image for another
evening. It still removes the database copy and extracted host scripts.
`--dry-run` prints planned bench commands without starting those jobs.
The outer `docker run` still reads the script from the image. With an explicit
`--image` or `ENCODER_BENCH_IMAGE`, the script tries to pull a missing image
except in a dry run. A failed pull or missing local revision lookup exits 3.

The default window is 180 minutes. Use `--max-minutes N` or an end time
such as `--until 23:30`. A window over eight hours is refused. `--help` also
lists `--titles`, `--sealed`, `--media`, `--appdata`, `--work-dir`,
`--encoder` and `--seed`.

### Titles picked from the database

Unless you pass `--titles` or reuse a saved list, `evening.sh` gives
`pick-titles` a private copy of `media.db`. The picker opens it read-only
and immutable and writes disjoint tuning and sealed lists using a fixed seed.
It checks existing files with a video codec and at least ten minutes of
runtime by default. `print-args` must predict a video re-encode for the
first baseline arm.

The picker assigns `hdr` and `dolby vision` from the HDR label. Other
classes use codec and size (for example, `sdr hevc 2160p`). It does not infer
film grain, animation, sport or dark scenes. For those classes provide your
own `--titles` and `--sealed` files with the class column filled in.

The picker takes up to two tuning titles and one sealed title per class,
capped at ten and five overall. `evening.sh` lowers those caps to six and
three, with four scenes each. The original 3½-hour estimate assumed 30 s
per encode, about 220 tuning encodes and 100 sealed encodes for the
baselines and first sweep tier. The default window is three hours.

### What it yields to, and what it cannot see

The runner checks before heavy work and polls every three seconds during
ffmpeg steps. When a viewer needs the machine, it stops its own child,
discards partial output, waits for quiet and retries up to three times.
A fourth interruption leaves that arm unjournaled for another run.

It yields to the following activity.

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

Between steps the bench also waits while the one-minute load average
exceeds `--max-load` (4.0 for `bench.py`, 5 in `evening.sh`). If Plex
session checks are configured, an unreadable response also counts as busy.

</details>

## Running the bench by hand

For the NAS VAAPI example, set `MEDIA` to the absolute library path and
`BENCH_DIR` to a separate absolute work directory writable by UID 10003.
Put `titles.tsv` there. Use the image digest from the evening run. Define
this shell function once for both `run` and `grade`.

<details>
<summary>Define the container command, run the benchmark and grade the results</summary>

```sh
encoder_bench_container() {
  docker run --rm --network host --pid host --cpus 3 --cpu-shares 64 --memory 3g \
    --cap-drop ALL --security-opt no-new-privileges:true --read-only --tmpfs /tmp \
    --device /dev/dri/renderD128 --group-add "$(stat -c %g /dev/dri/renderD128)" \
    -v "${MEDIA:?Set MEDIA}:/media:ro" -v "${BENCH_DIR:?Set BENCH_DIR}:/bench" \
    -v /etc/localtime:/etc/localtime:ro \
    -e TRANSCODER_HW_ENCODER=vaapi -e XDG_CACHE_HOME=/bench/tmp \
    "${ENCODER_BENCH_IMAGE:?Set the bench image digest}" "$@"
}
encoder_bench_container run \
  --titles-file /bench/titles.tsv --out-dir /bench/out --tmp-dir /bench/tmp \
  --max-minutes 180 --yield-on-process "Plex Transcoder"
```

- Titles file: one title per line, the path as the container sees it (under
  `/media`), a tab, the content class (`film grain`, `animation`, `sport`,
  `dark`, `hdr`, `dolby vision`, or anything else).
- `--network host` reaches the service's `http://127.0.0.1:8003/health` (the
  image's default `ENCODER_BENCH_HEALTH_URL`); `--pid host` is what lets
  `--yield-on-process` see Plex transcodes. This manual command omits the
  Plex session token, so it misses direct play. `/etc/localtime` makes
  `--until` use the NAS clock. `XDG_CACHE_HOME` gives libplacebo (HDR
  tone-map) a writable cache.
- If the service log says the full-hardware pipeline probe failed, add
  `--no-vaapi-hw-decode`.
- `run --dry-run` prints the argv for selected re-encodes and encodes
  nothing. `--arms 'baseline-*'` measures only today's settings. The same
  command on another evening skips matching journal entries.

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

These are estimates. Allow a few seconds of iGPU encoding and 15 to 30 s
of two-thread scoring per scene and arm. VAAPI expands to 36 arms, including
eight conditional fallbacks. At six scenes and 28 regular arms, the original
estimate of roughly an hour per title covers the regular sweep, with about
five minutes for the two baselines. CPU expands to 38 arms and QSV to the
two baselines only.

Arms run in tiers (`priority` in `arms.json`): every title gets its baselines
before any title gets a sweep arm, so a short window still measures today's
settings everywhere.

</details>

## Sealed set

The tuning work reads `summary.*` for the titles in `--titles-file` and can
overfit to them. Keep a second list as `$BENCH_DIR/sealed.tsv`. Use the
[manual run function](#running-the-bench-by-hand) in the same shell.

```sh
encoder_bench_container grade \
  --sealed-titles-file /bench/sealed.tsv --round r3 \
  --out-dir /bench/out --tmp-dir /bench/tmp --max-minutes 180 \
  --yield-on-process "Plex Transcoder"
```

Its per-title results go to `out/private/sealed-<round>.jsonl`; the only
output is `grade-<round>.json` / `.md`: per content class, the baseline's
kbps and VMAF, each family's BD-rate, and old-versus-new bits at the
baseline's VMAF. A round is graded once (`--force` to redo). If the window
ends first, the same command resumes and the grade is written only when the
whole sealed set is done; `--allow-partial` (what `evening.sh` uses) writes
it from what finished, marked `"complete": false`.

## Trying it without a library (software encoders)

After the first run above, stay on the development machine in the same
shell. The full CPU sweep needs `libx264`, `libx265` and `libsvtav1`. Use
an ffmpeg with `libvmaf` for scoring. If that is a separate binary, set
`ENCODER_BENCH_FFMPEG_VMAF` to its absolute path first.

```sh
python3 scripts/encoder-bench/bench.py run \
  --titles-file "$bench_dir/clips/titles.tsv" --out-dir "$bench_dir/out" \
  --encoder cpu --ffmpeg-encode "$(command -v ffmpeg)" \
  --ffmpeg-vmaf "${ENCODER_BENCH_FFMPEG_VMAF:-$(command -v ffmpeg)}" \
  --print-args-cmd "\"$CARGO_TARGET_DIR/debug/transcoder\" print-args" \
  --scenes 2 --scene-secs 4 --max-load 0 \
  --label "software encoder, test clips, not the NAS"
```

Read `$bench_dir/out/summary.md` and check the failed and skipped counts.

Such a run finds bugs in the bench. Its numbers (libx264/libx265/libsvtav1 on
synthetic clips) say nothing about the iGPU or about real films.

## Known limits

- VMAF model `vmaf_v0.6.1` on 8-bit 4:2:0 frames. A 10-bit arm is converted
  to 8-bit for scoring.
- An arm that changes the tone-map filter is still scored against the
  reference made with the transcoder's own tone-map.
- In the ffmpeg 6.1 measurement, libsvtav1 ignored `-force_key_frames`.
  The bench's CPU AV1 arms patch in `-g` using twice the source fps. The
  transcoder's own software AV1 path sets `-svtav1-params keyint=2s` and
  `-crf 32`. Its segment length can drift by a frame, so use ffmpeg's
  playlist for that path. These arms measure the patched settings.
- `print-args` skips the grant's ffprobe side checks. The bench probes for
  Dolby Vision itself and omits the odd-size and late or short audio checks.

## Tests

Run these from the repository root on a development machine.

```sh
python3 -B -m unittest discover -s scripts -p 'test_*.py'   # what CI runs
scripts/test-encoder-bench-evening.sh                        # evening.sh, docker stubbed
cargo test -p transcoder print_args
```
