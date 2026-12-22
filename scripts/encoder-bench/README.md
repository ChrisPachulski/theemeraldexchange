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
| `bench.py` | entry point: `run`, `grade`, `report` |
| `arms.json` | the arms (data) |
| `encbench/` | sampler, argv patching, runner, yield gate, journal, BD-rate, report |
| `tests/` | unit tests; CI runs them through `scripts/test_encoder_bench.py` |
| `make_test_clips.py` | synthetic lavfi sources for trying the bench without a library |
| `Dockerfile` | the bench image CI builds (transcoder image + python3 + VMAF scorer) |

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
- `patch` operations: `set`, `remove`, `insert`, `scale`, `sub` (see
  `encbench/argvpatch.py`).
- `encoders` limits an arm to an encoder family (`cpu`, `vaapi`, `qsv`);
  `"enabled": false` parks it. `"baseline": true` marks the arm whose VMAF
  the equal-quality comparison uses (one per group).
- Changing an arm's definition gives it a new fingerprint, so it runs again;
  renaming it does not.

Shipped arms:

| arms | encoder | what |
|---|---|---|
| `baseline-1080`, `baseline-720` | all | today's argv, untouched |
| `h264-1080-*`, `h264-720-*` | all | same encoder, five other bitrates per size (six points with the baseline) |
| `h264-gq*` | vaapi | QVBR `global_quality` 18/20/26/29 (23 is the baseline) |
| `hevc-*` | cpu: libx265, vaapi: hevc_vaapi | HEVC in fMP4 segments, by argv patch |
| `av1-*` | cpu: libsvtav1 | AV1 in fMP4 segments, by argv patch |
| `av1-vaapi-*` | vaapi | off: needs ffmpeg 6.1+ and an iGPU with AV1 encode |

The `hevc_vaapi` arms have not been run on hardware. If the driver rejects a
flag, each is journaled as `failed` with ffmpeg's message and the run goes on;
fix the patch and run again.

## The scorer

Debian's ffmpeg (the one in the transcoder image, the only one that can open
the iGPU) has no libvmaf, and the transcoder image has no Python. So the
bench runs from its own image, `scripts/encoder-bench/Dockerfile`: the
CI-built transcoder image of the same commit, plus `python3`, plus the pinned
static ffmpeg the gateway image already ships (`mwader/static-ffmpeg`) as
`/opt/encoder-bench/bin/ffmpeg-vmaf`, used for scoring only. The build fails
if that binary has no libvmaf filter. CI pushes it on main as
`<image base>-encoder-bench:sha-<commit>` and `:main`; nothing compiles on
the NAS.

`--ffmpeg-encode` and `--ffmpeg-vmaf` (env `TRANSCODER_FFMPEG_BIN`,
`ENCODER_BENCH_FFMPEG_VMAF`) keep the two apart anywhere else.

## Running it on the NAS in an evening window

All commands run on the NAS. Nothing here restarts or changes a running
service.

1. Get the image. After the commit that adds this directory is on main and CI
   is green, with `IMAGE_BASE` as in `scripts/deploy-nas.sh`:

   ```sh
   BENCH_IMAGE="$IMAGE_BASE-encoder-bench:sha-<full commit sha>"
   docker pull "$BENCH_IMAGE"
   ```

   The image carries its own `transcoder` binary (for `print-args` only), so
   it measures the settings of that commit. Use the sha that is deployed.

2. Make the work dir, owned by the image's user (uid 10003):

   ```sh
   BENCH_DIR=/mnt/user/appdata/exchange-backend/encoder-bench
   mkdir -p "$BENCH_DIR" && chown 10003:10003 "$BENCH_DIR"
   ```

3. Write `$BENCH_DIR/titles.tsv`: one title per line, the path as the
   container sees it (under `/media`), a tab, then the content class. Classes
   are free text; the ones the reports are meant for are `film grain`,
   `animation`, `sport`, `dark`, `hdr`, `dolby vision`.

   ```
   # path<TAB>class
   /media/movies/Some Film (2019)/some-film.mkv	film grain
   /media/tv/Some Show/S01/e01.mkv	animation
   ```

   Titles the web client would direct-play or copy (H.264 at or under the
   arm's height) are skipped by the arms that would not re-encode them; HEVC,
   AV1, 10-bit and 4K titles are the ones that exercise the ladder.

4. Run, with the same device, group, media mount and limits as the
   `transcoder` service in `docker-compose.yml`. Set `MEDIA` to the host path
   of the library (`MEDIA_LIBRARY_HOST_PATH` in the deploy `.env`).

   ```sh
   docker run --rm --name encoder-bench \
     --network host --pid host \
     --cpus 3 --memory 3g \
     --cap-drop ALL --security-opt no-new-privileges:true \
     --read-only --tmpfs /tmp \
     --device /dev/dri/renderD128 --group-add 18 \
     -v "$MEDIA:/media:ro" \
     -v "$BENCH_DIR:/bench" \
     -v /etc/localtime:/etc/localtime:ro \
     -e TRANSCODER_HW_ENCODER=vaapi \
     -e XDG_CACHE_HOME=/bench/tmp \
     "$BENCH_IMAGE" run \
       --titles-file /bench/titles.tsv \
       --out-dir /bench/out --tmp-dir /bench/tmp \
       --until 23:30 \
       --yield-on-process "Plex Transcoder" \
       --label "NAS iGPU (h264_vaapi), real library"
   ```

   Add `--dry-run` first: it prints every arm's argv and encodes nothing.
   Add `--arms 'baseline-*'` for a first evening that only measures today's
   settings.

   - `--network host` lets the bench read the service's
     `http://127.0.0.1:8003/health` (the image's default
     `ENCODER_BENCH_HEALTH_URL`). `--pid host` is only for
     `--yield-on-process`: without it the container cannot see Plex's
     processes and that check never fires.
   - `/etc/localtime` makes `--until` the NAS's wall clock; without it the
     container's clock is UTC. `--max-minutes N` needs no clock at all.
   - `XDG_CACHE_HOME` gives libplacebo (HDR tone-map) a writable shader cache.
   - `TRANSCODER_HW_ENCODER=vaapi` selects the encoder family the service
     resolved at boot. If the service log says the full-hardware pipeline
     probe failed, add `--no-vaapi-hw-decode`.

5. Stop early with `docker stop encoder-bench` (or Ctrl-C). Run the same
   command another evening: finished (title, scene, arm) results are skipped.

6. Read `$BENCH_DIR/out/summary.md`. To take results off the NAS copy
   `results.jsonl`, `summary.json` and `summary.md`, never `out/private/` or
   the titles files.

### What keeps it out of the household's way

- One encode at a time; a second bench on the same temp dir refuses to start.
- Before every encode, reference build and scoring pass, the yield gate checks:
  the transcoder's `/health` reports no active session (`--max-active 0`; an
  unreadable `/health` counts as busy), the 1-minute load average is at most
  `--max-load` (4.0), no process named by `--yield-on-process` is running, and
  optionally the whole-machine CPU busy fraction (`--max-cpu-busy`). If any
  fails it sleeps `--yield-sleep` (30 s) and asks again. It never stops,
  signals or deprioritises anything that is not its own child.
- `--until HH:MM` / `--max-minutes`: nothing starts after the window ends and
  the bench's own running ffmpeg is stopped at that moment. A window longer
  than `--max-window-hours` (8) is refused as a probable typo.
- Encodes run at `nice 10`, scoring at `nice 19` on `--vmaf-threads` (2)
  threads, and the container is capped like the service (`--cpus 3`).
- Temp space: one scene's references plus one encode, removed after each
  scene and on exit; capped by `--max-tmp-mb` (4096) and it stops if the disk
  has under `--min-free-mb` (1024) free. A lossless 1080p reference of 8 s is
  a few hundred MB; an unscaled 4K one can pass 1 GB.

What it cannot do: a session that starts while a bench encode is already
running shares the iGPU with it for the rest of that scene (seconds on the
iGPU). The gate only looks before each step.

### How long it takes

Per (scene, arm) on the NAS expect a few seconds of iGPU encode plus 15 to 30
seconds of scoring on two threads. With the defaults (6 scenes, 26 arms for
`vaapi`) that is roughly an hour per title; `--arms 'baseline-*'` is about
five minutes per title. Pick the titles and arms to fit the window; the
journal carries the rest to the next evening.

## Sealed set

The tuning work reads `summary.*` for the titles in `--titles-file` and can
overfit to them. A second list, the sealed set, is only ever run by `grade`:

```sh
... "$BENCH_IMAGE" grade \
  --sealed-titles-file /bench/sealed.tsv --round r3 \
  --out-dir /bench/out --tmp-dir /bench/tmp --until 23:30
```

Its per-title results go to `out/private/sealed-<round>.jsonl`; the only
output is `grade-<round>.json` / `.md`: per content class, the baseline's
kbps and VMAF, each family's BD-rate, and old-versus-new bits at the
baseline's VMAF. A round is graded once (`--force` to redo). If the window
ends first, the same command resumes and the grade is written only when the
whole sealed set is done.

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

`baseline-software/` holds the summary of one such run. It is a bug-finding
run on synthetic clips with libx264/libx265/libsvtav1: it says nothing about
the iGPU or about real films.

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
cargo test -p transcoder print_args
```
