# sim — seed-driven fault simulator

One integer seed picks a workload and a fault schedule. The simulator
starts the server processes in throwaway state, supplies a fake live feed
and checks what the viewers receive during and after each fault.

On the current Rust checkout, [each run](lib/run.js) starts `eex-gateway`
with `iptv` for live workloads or with `transcoder` and `media-core` for VOD.
Both paths use real FFmpeg. `browser_live` also runs the checkout's web
player in headless Chromium.

The simulator uses binary names, environment variables, HTTP routes and the
[e2e session-cookie format](../tests/e2e/helpers/session.ts). It reads source files
to identify older checkouts without importing server code.

## Commands

Inspect the plan first. These commands work without Linux, a browser or server
binaries. Run them from the repository root with Node.

```sh
sim/run.sh --seed 42 --print-plan
sim/run.sh --coverage --gen 2 --seeds 1..200 --json
```

With the default settings, seed 42 selects `concurrent` under generator 1.
The coverage command reports
720 of 720 planned upstream combinations, with 120 in each of six phases.

To run the scenarios, use Linux with `/proc` for process tracking,
[Rust 1.96](../rust-toolchain.toml), Node 20+ for the harness and
[Node 26+](../package.json) for this checkout's SPA. Put `ffmpeg` (including
libx264 and libmp3lame), `ffprobe` and Python 3 with SQLite on `PATH`.
Only the full-disk fault needs permission to mount a tmpfs.

```sh
# For browser_live, including batches with browser seeds
npm ci
npx playwright install chromium

# Build once for all workloads
cargo build -p gateway -p iptv -p transcoder -p media-core --bins
export SIM_BIN_DIR="$(cd "${CARGO_TARGET_DIR:-target}/debug" && pwd)"
sim/run.sh --seed 42
```

A single run exits `0` for a pass, `1` for a violation or `2` for a harness
error. It prints the trace path and run directory. Replay that same seed
before trying to shrink a failure.

```sh
sim/run.sh --seeds 1..50 --jobs 3      # batch; writes sim/out/summary.json (batches accumulate in it)
sim/run.sh --seeds 1..20 --twice       # every seed twice; reports the share with identical canonical traces
sim/run.sh --replay 42                 # re-run and diff against sim/out/traces/seed-42.trace; exit 3 = nondeterministic
sim/run.sh --minimize 42               # drop faults one at a time while the violation persists
sim/run.sh --plan sim/out/minimal/seed-42.plan.json   # only if minimization wrote this file
sim/run.sh --seed 42 --kind vod        # force a workload kind (changes the plan: not the same scenario as plain --seed 42)

# generator 2 (see "Generator 2" below)
sim/run.sh --gen 2 --seeds 1..300 --jobs 3      # force generator 2 for these exact seeds
sim/run.sh --gen 2 --seed 17 --print-plan
sim/run.sh --coverage --gen 2 --seeds 1..200    # fault x workload x phase table of a seed range (runs nothing); add --json
sim/run.sh --coverage --seeds 1..200            # the same table for generator 1
sim/run.sh --long --seed 17                     # longer generator 2 scenario
sim/run.sh --gen 2 --seed 17                    # save the default-profile trace first
sim/run.sh --gen 2 --replay 17
sim/run.sh --gen 2 --minimize 17
```

**Scenario version.** The [CLI](sim.js) uses generator 1 below seed 1000 (including
24, 42 and 69 from [F1–F6](FINDINGS.md)) and generator 2 from 1000 up. Choose a
version explicitly with `--gen 1`, `--gen 2` or `SIM_GEN`. `--long` selects generator 2
by default. Keep the seed, generator, profile and any `--kind` override the same
for replay. Adding 1000 changes the random seed and rotates the [fault assignments](lib/scenario2.js).
Generator 2 traces for seeds below 1000 use `traces/seed-g2-N.*`. Long-profile
traces add `-long` to the stem.

Output, all under `sim/out/` (gitignored):

- `traces/seed-N.trace` — canonical trace; `traces/seed-N.json` — verdict and violation details.
- `traces/seed-N.metrics.json` (generator 2) — the measured numbers of that run: startup ms per viewer, channel-change ms,
  per fault how long each attached viewer took to play again and how many re-grants it needed, stall totals and the
  longest stall (whole session and fault-free part), media rate, largest A/V offset and timestamp gap, browser frame
  counts. Not part of the canonical trace: compare them between commits. `summary.json` carries a digest per seed.
- `runs/seed-N-*/` — `notes.log` (timed detail), `logs/<service>.log`, `plan.json`, `trace.txt` and `result.json`.
  A pass removes `state/` by default. Failures and `--keep` retain state except `state/scratch/`, which is always removed.
- `summary.json` — batch results by seed, including verdict, violated invariants, workload, wall duration and simulated seconds.
  A repeat of the same batch label replaces that batch.
- `runs/seed-N-*/evidence/` (generator 2) — up to six segment samples per attached HTTP viewer when bytes are available (`v<viewer>-<invariant>.bin`). Inspect them with ffprobe.
- `minimal/seed-N.json` — original and reduced schedules. Pass `minimal/seed-N.plan.json` to `--plan`.
  The minimizer tries each candidate up to twice by default (`--tries N`). It writes files only if a violation
  reproduces and exits `1` in that case. The minimal filenames omit the generator and profile.

`--plan` and single-seed `--no-save` leave the run's files in place and skip the copy to `traces/`.

## Running on another commit

Point `SIM_REPO` at the checkout or copy `sim/` into it. The default root is the
parent of `sim/`. Build the services present there and point `SIM_BIN_DIR` at those
binaries. Give each checkout its own `SIM_OUT` to keep the output separate.
[Era detection](lib/era.js) reads the checkout's entry point, crates and route strings
without consulting git history. The [stack adapter](lib/stack.js) maps logical services
`gateway`, `iptv`, `transcoder` and `mediacore` onto that checkout's processes.
The dates below describe historical checkouts. The workload determines which
processes actually start.

| era (detected by) | commits | processes by workload | known gaps (`harness-error`) |
| --- | --- | --- | --- |
| `rust` (no `server/index.ts`) | since 2026-10-18 01:38 | `eex-gateway` with `iptv` for live or `transcoder` + `media-core` for VOD | none flagged by the era detector |
| `node+iptv` (`server/index.ts` + `crates/iptv`, no `server/services/iptvRemux.ts`) | 2026-10-17 17:34 -> 10-18 01:38 | Node gateway with Rust `iptv` for live or `transcoder` + `media-core` for VOD | none |
| `node` with DVR (`server/routes/dvr.ts`) | 2026-06-17 -> 10-17 | one Node process for gateway, live TV and DVR. VOD adds Rust `transcoder` and `media-core` | none |
| `node`, playback, no DVR | 2026-06-07 -> 06-17 | one Node process for gateway and live TV. VOD adds Rust `transcoder` and `media-core` | `dvr`: no DVR code |
| `node`, live only | 2026-05-25 -> 06-07 | one Node process = gateway + live TV (`transcoder`/`media-core` exist from 05-28, but no server route hands a title to the transcoder) | `dvr`; `vod`: no `POST /api/media/playback`, no `/api/transcode` |
| older | before 2026-05-25 | nothing | all: no live remux, no transcoder path |

<details>
<summary>Historical runs and setup for Node checkouts</summary>

Earlier runs used commits picked by date (`git rev-list -1 --before=<date> origin/main`)
with `--seeds 1..20 --jobs 3`.

| commit (date) | era | pass | violation | harness-error |
| --- | --- | --- | --- | --- |
| `6bdbd589` (2026-10-09) | node with DVR | 18 | 2 | 0 |
| `e92805e3` (2026-07-29) | node with DVR | 14 | 6 | 0 |
| `6461af0f` (2026-05-31) | node, live only | 2 | 11 | 7 (5 `vod`, 2 `dvr`: the kinds that era lacks) |

Generator 2 on the same adapter: `9b0f1fea` (2026-10-08, node with DVR), `--gen 2 --seeds 1..20`: 9 pass, 10 violation, 1 harness-error (machine overloaded).
The violations are that commit's own: 8 of them are `kill -9` of the Node server leaving its remux ffmpeg and remux dirs
behind (`tuners-bounded`, `no-ffmpeg-outlives-session`, `no-ffmpeg-after-shutdown`, `temp-dirs-cleaned`), 6 also show the
orphans holding provider connections past the account's limit (`provider-cap-respected`).

Browser seeds on commits picked by date across the Rust era (generator-1 seed 3, generator-2 seeds 5 and 10; binaries
and SPA built at each commit): `bdc88448` (2026-10-19), `33e998cb` (2026-11-09), `ec8b67dd` (2026-12-01), `93198219`
(2026-12-13) and `c1e8828d` (main, 2026-12-23): the player started in 15 of 15 runs, 0 harness-errors (seed 10 violates
`temp-dirs-cleaned`, FINDINGS F2, on all five). On the four older commits the channel was started through the channel
card after switching the Live tab to its "Channels" view. At `c1e8828d` the test used
`Watch <name> live`. The guide opened with "No live categories chosen" and no channel for a fresh member.

Smaller checks: `f322e3fc` (2026-10-17, `node+iptv`) seeds 2, 3, 10, 11, 18 (one of each of vod, browser_live, dvr,
zap, live_watch) all ran, 5 pass; `7743b79a` (2026-06-11, playback without DVR and without `force_hls`) seeds
2, 15, 18 ran (2 pass, 1 violation).

Logs from those checkouts showed three recurring failures.

- After `kill -9`, the Node server left a remux FFmpeg under PID 1 and its directory on disk.
  The Rust process and directory checks are separate. [F2](FINDINGS.md) records a Rust run
  that left directories behind.
- On the May commit `DELETE /api/iptv/sessions/{id}` returned 200 and freed only the slot.
  FFmpeg kept running.
- On the July commit one clean upstream EOF marked the channel `channel_offline_upstream`
  longer than the 90 s recovery bound.

**Historical Node checkouts only.** Use the Node version that checkout requests.
Node 22 or later worked in the recorded runs. The adapter adds a note on boot
failure if the local major version is too old. Build only the components present.

```sh
npm ci
npm run build:napi                      # only for an unbuilt emerald-contracts-napi addon
cargo build -p iptv --bins              # live on node+iptv only
cargo build -p transcoder -p media-core --bins   # VOD where supported
```

How the Node eras are driven:

- **Process.** `node --import file://<repo>/node_modules/tsx/dist/loader.mjs <repo>/server/index.ts`
  loads TypeScript in the server process so signals reach it directly. The gateway starts in the
  SPA build directory for browser scenarios and the throwaway state directory otherwise.
  A missing `node_modules` or required native addon produces a `harness-error` with the build command.
- **Faults.** Only the `node` era maps `iptv` and `gateway` to the same Node process.
  The `node+iptv` era targets the separate Rust IPTV process. Traces retain the logical
  service names. Restarts of one Node-era process are serialised. `transcoder` and `mediacore`
  faults work as on the Rust stack.
- **ffmpeg**: the TS server had no ffmpeg override and spawns `ffmpeg` from `PATH`; the wrapper dir is first on
  `PATH` (it is in every era), so `ff_*` faults and the ffmpeg census work. `TRANSCODER_FFMPEG_BIN` exists since May.
- **Routes and cookie.** The adapter uses the same session format and routes on
  checkouts that support them. Before `force_hls` (2026-06-11) a client gets HLS
  by advertising no directly playable container or codec. A VOD grant without
  `stopUrl` uses the idle-reaper bound.
- **`no-panic`.** For the Node process, the log check looks for Node's version banner
  after an uncaught error, a fatal error or a segmentation fault.
- **Boot deadline.** Some 2026-05-26 to 06-07 checkouts had a 2026-06-25 guard in
  `server/index.ts`. When the adapter detects an expired guard, it preloads
  [the boot clock](lib/bootclock.cjs). `Date.now()` starts a day before the deadline
  and returns to real time when the HTTP listener opens.
- **`browser_live`.** The adapter builds the checkout's SPA with its own Vite. Before
  `SERVE_SPA` (2026-07-04), [the front proxy](lib/spafront.js) serves `dist/` and pipes
  `/api` to the server. For old SPAs without `Watch <name> live`, the simulator clicks
  the channel card. If Playwright cannot launch its Chromium revision, the fallback
  tries `SIM_CHROMIUM` or searches the browser stores, checking the newest headless
  shell before full Chromium.

</details>

The simulator makes these assumptions across checkouts.

- For each required Rust service, it tries `eex-gateway`, `iptv`, `transcoder` or `media-core`
  and aliases. It looks in `SIM_BIN_DIR` first, then `release/` before `debug/` under
  `CARGO_TARGET_DIR` and finally under the checkout's `target/`.
- Health probes use a service-specific list drawn from `/api/health`, `/health`, `/healthz`
  and `/api/media/health`. The first HTTP 200 wins.
- config via the env names in `lib/stack.js` (unknown names are ignored by a binary that predates them);
- routes: `POST /api/iptv/stream/live/{id}/grant?client=avplayer`, the manifest URL that grant returns,
  `DELETE /api/iptv/sessions/{id}`, `GET /api/iptv/live`, `GET /api/media/movies`,
  `POST /api/media/playback/movie/{id}` (`force_hls`, `start_secs`) and the `url`/`stopUrl`/`heartbeatUrl` it returns,
  `GET|POST /api/dvr/recordings`;
- the `eex.session` cookie: JWE `dir`/`A256GCM` under HKDF-SHA256(`SESSION_SECRET`, info `eex/session/v1`), admin via `ADMIN_SUBS`.

A missing binary, failed boot, absent fixture catalog, unsupported workload or
unrecognised channel control produces a **`harness-error`** with the reason.
Once the scenario is running, a malformed grant or playlist can instead cause a
playback violation.

<details>
<summary>Which services run behind a simulated viewer on this checkout?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  seed["Seed plus generator"] --> plan["Workload and fault schedule"]
  plan --> gw["eex-gateway"]
  gw -->|"Live"| live["iptv"]
  gw -->|"VOD"| media["media-core"]
  live --> mock["Synthetic provider"]
  media --> video["transcoder"]
  video --> files[("Generated library")]
  classDef source fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class seed,mock,files source
  class plan,gw gateway
  class live,media,video service
```

</details>

## Workloads (chosen by the seed)

[Generator 1](lib/scenario.js) chooses one workload. [Generator 2](#generator-2)
adds `ops` and uses a different schedule.

| kind | what the client does |
| --- | --- |
| `live_watch` | grant a live channel, poll manifest + newest segment; optional duplicate racing grants, reconnect storm, stop/restart |
| `live_disk` | the same with the remux directory on a 6 MiB tmpfs that `disk_fill` can fill |
| `zap` | one viewer hops 4-7 channels, some hops without waiting for the previous channel |
| `concurrent` | two members on two channels, a third pushes past the upstream cap |
| `vod` | media-core -> transcoder session through the gateway: start, fetch, seek, seek spam, duplicate starts, a second viewer |
| `dvr` | schedule a recording, check it mid-window and after the window |
| `browser_live` | the real SPA in Chromium clicks a channel in the Live tab |

After the scripted steps, [generator 1](lib/run.js) clears faults, resumes
or restarts the required services and checks health. If healthy, live and
VOD viewers try the target channel or title again. Browser scenarios watch
for the open player to recover. DVR checks the recording window and the
completed files. Teardown checks follow an explicit stop or a simulated
viewer departure without a stop request. DVR always stops explicitly.

## Faults

<details>
<summary>See how the simulator applies and clears each fault</summary>

- **Service.** Generator 1 schedules `kill -9` and a restart (0, 0.5 or 2 s delay),
  or `SIGSTOP` for 2–6 s followed by `SIGCONT`. The signal lands 0–1.5 s into
  its assigned step. Generator 2 injects faults at explicit steps.
- **FFmpeg.** The [wrapper](lib/ffwrap.sh) sits at `IPTV_FFMPEG_BIN` and
  `TRANSCODER_FFMPEG_BIN`. `ff_slow` delays execution and `ff_dieafter` kills
  FFmpeg after it starts. `ff_die` exits immediately and `ff_hang` runs
  `sleep 3600` in place of FFmpeg. `ff_kill` targets running FFmpeg processes
  and wrappers belonging to this run.
- **Upstream feed.** The [fake provider](lib/provider.js) loops an FFmpeg-encoded
  H.264/AAC clip and rewrites PTS, DTS, PCR and continuity counters in JavaScript.
  - HTTP faults include 5xx, 404, account endpoint 5xx, redirects, wrong content
    type, redirection to HLS and a playlist that stops updating.
  - Connections can reset mid-stream, stall with the socket open, trickle at 8%
    of real time or end cleanly once per fault. Repeated fast EOFs model a dead channel.
  - Timestamps can jump back 30 s, forward 2 h, cross the 33-bit wrap or jump
    40 times in alternating directions with broken continuity counters.
  - Audio can disappear. A codec switch changes H.264 320×180 to MPEG-2 640×360.
    That connection stays MPEG-2 when the fault clears. New connections get H.264.
- **Client.** Vanish without stopping, reconnect repeatedly, race duplicate starts
  or seek in bursts. Duplicate VOD starts can leave earlier sessions to the idle reaper.
- **Full disk.** `disk_fill` fills a tmpfs over remux (6 MiB) or VOD scratch
  (24 MiB) until ENOSPC and frees it when the fault clears. A refused `mount`
  skips the fault and leaves a note in `notes.log`.

**Clock jumps.** The harness changes stream timestamps and schedules DVR windows.
It does not jump service clocks. The original runs had no `libfaketime` or
service clock control. Feed faults target the live TS path. The server's request
filter blocks loopback for provider HLS VOD and catch-up, so those paths are
outside this test.

</details>

## Invariants

These are the [generator 1 checks](lib/run.js). [Generator 2](#generator-2)
uses different viewer thresholds and shares the teardown checks.

| name | meaning |
| --- | --- |
| `request-never-hangs` | Simulator HTTP requests have a 35 s default timeout even during faults. VOD stop and heartbeat use 15 s. |
| `start-playable` | with no fault active, a start reaches a decoded frame within 50 s |
| `self-heal` | After faults clear, retry the live target (last zap or concurrent channel 101) or the VOD title at 5 s with a 90 s budget. |
| `healthy-channel-unaffected` | channel 103, never faulted, plays for another member afterwards |
| `manifest-segments-exist` | Poll the newest listed segment, or the first during VOD start. A fourth miss for one URL with no fault active triggers a violation. Successful downloads clear the counts. |
| `no-ffmpeg-outlives-session` | No FFmpeg process from this run remains 25 s after stop. For vanished viewers or abandoned sessions, allow 125 s live or 60 s VOD for idle cleanup. |
| `no-ffmpeg-after-shutdown` | none alive after SIGTERM of the services |
| `zap-leaves-one-ffmpeg` | Within 20 s of stopping the bystander, the zapping viewer has at most one tuner. |
| `dir-growth-bounded`, `temp-dirs-cleaned` | Samples may reach 48 MiB for remux and 256 MiB for scratch. Each may retain at most 512 KiB after teardown, excluding the disk filler. |
| `sqlite-integrity` | `PRAGMA integrity_check` = ok on every `*.db` after shutdown |
| `no-panic` | no panic/backtrace line in any service log |
| `health:<svc>` | the service answers health after kill+restart and after faults clear |
| `dvr-starts`, `dvr-resumes` | A fault-free start check allows 30 s. With over 12 s left after recovery, look for `recording` and an IPTV FFmpeg process for up to 45 s or until 1 s before the window closes. |
| `dvr-not-complete-while-partial`, `dvr-finalizes`, `dvr-complete-is-playable` | Flag `completed` more than 1.5 s early. Starting at least 1 s after the window, allow 50 s to leave `scheduled` or `recording`. A completed recording needs at least 5 s total duration and a successful decode check on the first 4 MiB of every part. |
| `player-plays`, `player-recovers`, `player-no-page-error` | Chromium must show positive video width and at least 1 s of `currentTime` progress within 50 s on a healthy start and 90 s after faults clear without a reload. Uncaught page errors fail. |

The HTTP viewer asks FFmpeg to decode one video frame from the gateway's segment
bytes, prepending the fMP4 init segment when available. Generator 1 uses the
command's exit status for this check.

## Generator 2

Generator 1 binds faults to the steps of a short script (roughly 1–2 minutes).
Generator 2 tracks viewers throughout playback. The [executor](lib/run2.js)
uses explicit fault, clear, recover and settle steps.

<details>
<summary>Inspect viewer behavior, playback checks, end checks, profiles and timing</summary>

### What the viewers see

- The [HTTP viewer](lib/viewer.js) polls its playlist and fetches up to three new
  segments per poll. It joins live feeds up to three segments behind the edge
  and pauses VOD downloads when more than 12 s are buffered. It advances a
  simulated playhead against wall time.
- For MPEG-TS it reads PTS and DTS from PES headers in process. It runs
  `ffprobe` and asks FFmpeg to decode the first frame on segments 1, 5, 9 and
  so on after each grant. For fMP4 it runs both tools on every segment.
- The viewer requests the same channel or title again after a 401, 403, 404
  or 410 on the granted playlist, or three successive non-200 responses.
  Successful re-grants count toward `regrants`.
- The [browser viewer](lib/browser.js) samples the SPA player every 500 ms.
  It records `currentTime`, buffered ranges, `readyState`, video dimensions,
  dropped and total frames, and decoded audio bytes.

A viewer is **strict** more than 3 s after its first frame, with no relevant
fault or pending recovery and at least 8 s since the last relevant fault
cleared. A feed fault affects only the targeted channels. Panel and EPG faults
leave viewers strict. Service and FFmpeg faults affect everyone.

### Playback checks

[HTTP bounds](lib/viewer.js), [browser samples](lib/browser.js) and the
[executor](lib/run2.js) determine the checks below. A new relevant fault may
replace a pending recovery. Retuning clears it.

| Invariant | When | Check |
| --- | --- | --- |
| `start-playable` | healthy HTTP start, zap or seek | No first frame within 30 s for live or 50 s for VOD. |
| `player-plays` | healthy browser tune | No picture with positive width and at least 0.3 s of progress within 30 s of tuning. |
| `viewer-recovers` | affected HTTP viewer after a clear | A 10 s stretch of uninterrupted playback must start within 60 s. Confirmation requires a segment after the clear and one received less than 8 s ago. |
| `player-recovers` | affected browser viewer after a clear | A 10 s stretch with a picture and advancing playhead must start within 90 s, without reloading. |
| `playback-stalls` / `player-stalls` | strict | A stall exceeds 6 s. After more than 20 s of strict time, total stalls also fail above the greater of 6 s and 12% of strict time. |
| `playback-rate` | live HTTP, at least 12 s of strict edge measurements | The live edge advances outside 0.75–1.35 media seconds per wall second, allowing two segment durations on either side of the total. |
| `player-rate` | browser, more than 12 s strict | The measured `currentTime` rate is outside 0.75–1.35. |
| `timestamps-continuous` | strict | Video DTS goes backwards by more than 1 ms inside a segment, or adjacent strict segments differ by more than 0.5 s at the video boundary without `EXT-X-DISCONTINUITY`. |
| `av-sync` | strict | Audio starts more than 1 s before or after video in a segment. |
| `audio-video-present` / `player-audio-video-present` | strict | An HTTP video segment lacks expected audio. In Chromium, video width stays zero over 4 s or decoded audio bytes fail to grow for over 6 s of picture progress. |
| `segments-decodable` | strict | A downloaded segment lacks timestamped video or fails its scheduled decode check. |
| `segment-params-match` | strict | Video codec or known dimensions disagree with the master or change between consecutive strict segments without a discontinuity. |
| `manifest-advances` | strict, live | The media sequence goes backwards or no new usable segment arrives for over 14 s when checked after polling. |
| `manifest-segments-exist` | strict | Download attempts for the same segment reach 3 misses live or 12 for VOD. |
| `session-stable` | strict or a quiet start before the first frame | Three granted-playlist refusals with HTTP 401, 403, 404 or 410. |

The [recorded run at `c1e8828d`](FINDINGS.md) measured median healthy startup at
11.502 s, channel change at 11.909 s and fault-specific median recovery times
from 0 to 28.334 s. Healthy segments showed about 19 ms of A/V offset. The 60 s
recovery budget allows for a three-segment start window, 2 s segments, upstream
reconnection and a 15 s manifest wait (roughly 25 s on an idle host).

### End checks

The executor clears faults, checks service health, waits for pending recoveries
to finish or time out and collects any background start checks. It then watches
for another 10 s (60 s with `--long`).

| Invariant | Check |
| --- | --- |
| `self-heal` | Each still-attached HTTP viewer has a first frame and a usable segment less than 10 s old for live or 60 s old for VOD. Browser recovery is checked separately. |
| `dead-mark-accurate` | During live grants, flag offline, dead or unavailable responses for channels never hit by a feed fault. |
| `dead-mark-clears` | An uninvolved member requests a grant for each faulted live channel and stops successful grants. Cap refusals are exempt. This probe does not decode a frame. |
| `tuners-bounded` | Allow 20 s for the IPTV FFmpeg count to fall to at most one per watching member/channel pair, plus one for an active recording window. |
| `provider-cap-respected` | Compare the peak number of simultaneous live feed connections seen by the provider with its account limit. |
| `cap-refusal-clean` | During `cap`, accept a grant or a refusal with status ≥400 except 500, 502 and 504, and a body containing `{` or `"`. The check does not parse the body as JSON. |
| `catalog-survives-provider-outage` | After a refresh fault, the live list returns HTTP 200 with at least three entries. |

The shared teardown still checks FFmpeg processes, temporary directories, SQLite,
panics and any recording. Browser checks include `player-no-page-error`. Most live
workloads request an optional bystander on channel 103 from the start. It stays
subject to the same strict checks during unrelated feed faults. `concurrent` uses
a neighbour on 102 and lets the main viewer switch between 101 and 103.
The `many_fail` operation targets all channels at once.

### Seed coverage and profiles

Each [200-seed cycle](lib/scenario2.js) starting at 1 + 200k schedules all
24 upstream fault types across five live workloads and six phase tags.
The cycle rotates fault assignments. The seed picks channels, hold lengths
and extras. `--coverage` counts planned combinations. For seeds 1..200,
generator 1 plans 85 of 720 combinations and generator 2 plans all 720.
[The historical report](FINDINGS.md) records 178 seeds in that range and 628
combinations with a verdict.

- **Additional faults.** `pts_storm` (a jump back 20 s, forward 5 min or a 33-bit wrap every 1.5 s while held), `drift`
  (PTS 40 % fast against the wall clock), `dup_pkts` (every 7th TS packet twice), `reorder` (every 11th packet three
  late), `av_diverge` (audio PTS walks away from video, 0.5 s/s up to 8 s), `degrade` (delivery ramps from 100 % to 5 %
  of realtime over 12 s), `params_change` (the feed drops and comes back as H.264 High 640x360 @30 with mono audio, and
  stays that way), `slow_ok` (the provider answers a dial after 3-8 s, correctly).
- **Multiple channels.** Each regular upstream slot has a 10% chance of
  targeting 101 and 102 together (`many`) in `live_watch`, `zap` and
  `browser_live`. The generator skips this choice for `dvr` and `concurrent`.
- **Phases.** Each live fault has a moment of `startup` (already active at
  start), `steady`, `zap` (on the destination) or `recovery` (a 1–2 s hold
  after a clear, sometimes followed by other scripted steps). It may also
  have `second_viewer` for another member on the affected channel or
  `after_restart` for an IPTV restart immediately beforehand. When a second
  viewer is present or requested, it has a 20% chance to leave at injection.
- **Workloads.** In each cycle, `live_watch`, `zap`, `concurrent`, `dvr` and
  `browser_live` get 34 seeds each. The 18 `vod` seeds put service or FFmpeg
  faults at startup, during steady playback, on a seek or during recovery.
  The other 12 seeds each select a different `ops` scenario.
  - Kill the gateway during live playback or kill IPTV or the gateway during a recording.
  - Across a catalog refresh, try panel 5xx, hang, garbage, empty list or a slow
    correct response, or EPG 5xx, hang or garbage. Viewers change channels while
    `IPTV_SYNC_CRON` requests a refresh every 15 s.
  - Try a third member against a two-connection account before and after a slot
    frees, race three members on one channel or open two tabs as the same member.
  - Kill, hang or fail FFmpeg with viewers attached, pause the gateway or IPTV
    with `SIGSTOP`, or disrupt every channel at once.
- **Default profile.** Each regular live or VOD fault hold lasts 2–5 s,
  with a 6% chance of a 20–30 s hold instead. Other steps have their own
  durations. A service restart or pause can finish before its hold ends.
- **`--long`.** Regular live and VOD holds become 20–90 s with 25–60 s gaps.
  Live plans add non-startup slots from two other groups. VOD takes three
  fault slots instead of two. The earlier 5–15 minute estimate is a guide
  for longer scenarios. `ops` has its own timings, including short restarts,
  and all long plans end with 60 s of settling.

The provider advertises four connections and the stack sets
`IPTV_MAX_UPSTREAM_CONNECTIONS=4` (two for `cap`) and
`IPTV_MAX_CONCURRENT_STREAMS=8`. This leaves room for the bystander and a
second member. For an optional live viewer, a recognised cap refusal during
startup gets a note instead of a start violation. A blocking start also
detaches that viewer.

### Batch timing

The parent prepares fixtures before workers start and builds the SPA only
if a seed needs `browser_live`. The default is two jobs. A generator 2 batch
starts with up to three workers, capped by `--jobs`. A starved run lowers
concurrency by one, down to one worker. Three consecutive runs without
starvation raise it by one up to the requested ceiling. The batch requeues
a run that ends with `machine overloaded` at most twice.

The [executor](lib/run2.js) samples the one-minute load and its own 200 ms
timer in `metrics.json`. HTTP viewers track `ffprobe` and FFmpeg time per
probed segment (roughly 0.2 s on the earlier healthy host). Time beyond
500 ms can offset a viewer's own stalls, reported as `harnessLagMs`.
The [verdict logic](lib/run.js) marks the machine `starved` when any of these holds.

- A timer tick is more than 2 s late.
- After more than 20 ticks, over 10% were more than 250 ms late.
- A viewer's average probe time exceeds 1.5 s.
- The viewers' combined `harnessLagMs` exceeds 6 s.

A starved run with any timing violation becomes a `harness-error`
(`machine overloaded`). Repeat it before drawing conclusions. A pass or
a run with only non-timing violations keeps its verdict.

</details>

## Determinism: what is and is not controlled

With the same generator, profile and workload override, the seed fixes the
steps and their parameters, the faults and their scheduled positions, hold
lengths and nominal delays. Inspect them with `--print-plan`.

The **canonical trace** lists the steps, injected faults, clears and invariant
verdicts. It keeps script identifiers and nominal durations, and excludes
measured wall times, process and session IDs, ports and HTTP statuses.
Generator 1 records a start under an active fault as bounded because the race
can go either way. `--replay` reports a difference as `NONDETERMINISTIC`
and exits 3. A `--twice` batch records `deterministic: false` for that seed.
Both keep the differing traces.

Not controlled in v1:

- OS scheduling of the real processes, ffmpeg and Chromium; a fault lands
  "0-1.5 s into step N", not at an instruction.
- Real time. Timeouts inside the servers (15 s manifest wait, 30/90 s reapers,
  20 s DVR tick) run on the wall clock, and so do the simulator's bounds. A
  loaded machine can turn a pass into a bound violation. [FINDINGS.md](FINDINGS.md)
  records replay counts, including races that did not recur.
- Ports, pids, tokens and session ids (excluded from the trace).
- "Simulated time" in the summary is the sum of nominal step durations, a
  measure of scripted viewing time, not a virtual clock.

## Known limits of v1

- The fixture titles are small, so a VOD ffmpeg finishes in seconds; faults
  aimed at a running transcoder ffmpeg often miss it. The races that did hit
  (FINDINGS F3, F5) reproduce on only some replays for that reason.
- Minimization is greedy, one fault at a time, against the step semantics: a
  fault can survive only because it changes how long a step waits (FINDINGS F1).
- One Chromium per `browser_live` seed; no Safari/AVPlayer, no native clients.
- No recommender, no auth flows, no provider VOD/series/catch-up, no EPG.

## Layout

<details>
<summary>Find the generator, executor, fixtures and fault wrappers</summary>

- `run.sh`, `sim.js` — CLI: single seed, batch, replay, minimize.
- `lib/scenario.js` — generator 1: seed -> plan (pure). `lib/scenario2.js` — generator 2 and the coverage cells.
- `lib/run.js` — executor and invariants; `lib/run2.js` — generator-2 steps; `lib/viewer.js` — the attached HTTP viewer and its bounds.
- `lib/stack.js` — process management, env, cookie, `/proc` scan for ffmpeg by run marker.
- `lib/era.js` — which stack a checkout has and which kinds it can run; `lib/bootclock.cjs`, `lib/spafront.js` — helpers for the TypeScript-server eras.
- `lib/provider.js` — fake provider and TS restamper.
- `lib/ffwrap.sh` — ffmpeg fault wrapper.
- `lib/fixtures.js` — clips and a two-movie library generated with real ffmpeg.
- `lib/browser.js` — SPA build and the Chromium viewer.
- `confirm.sh` — replay a seed N times and count reproductions.
- [FINDINGS.md](FINDINGS.md) — dated results on `main`, with seeds and evidence.

</details>
