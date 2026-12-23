# sim — seed-driven fault simulator

Runs the **real built server binaries** (gateway, iptv, transcoder, media-core)
as black-box processes with throwaway state, the **real ffmpeg**, a fake live
provider written here, and, for one scenario kind, the **real web player** (the
repo's own SPA build) in headless Chromium. One integer seed picks a workload
and a fault schedule; invariants are checked during and after the run.

Nothing here imports server code. The simulator knows only binary names, env
vars, HTTP routes and the session-cookie format the e2e tier already documents
(`tests/e2e/helpers/session.ts`).

## Commands

```sh
export CARGO_TARGET_DIR=...            # wherever the binaries were built (or SIM_BIN_DIR=<dir with the 4 binaries>)
cargo build -p gateway -p iptv -p transcoder -p media-core --bins

sim/run.sh --seed 42                   # one scenario: verdict, trace path; exit 0 pass / 1 violation / 2 harness-error
sim/run.sh --seeds 1..50 --jobs 3      # batch; writes sim/out/summary.json (batches accumulate in it)
sim/run.sh --seeds 1..20 --twice       # every seed twice; reports the share with identical canonical traces
sim/run.sh --replay 42                 # re-run and diff against sim/out/traces/seed-42.trace; exit 3 = nondeterministic
sim/run.sh --minimize 42               # drop faults one at a time while the violation persists
sim/run.sh --plan sim/out/minimal/seed-42.plan.json   # run an explicit (e.g. minimized) schedule
sim/run.sh --seed 42 --print-plan      # show the plan without running anything
sim/run.sh --seed 42 --kind vod        # force a workload kind (changes the plan: not the same scenario as plain --seed 42)

# generator 2 (see "Generator 2" below)
sim/run.sh --gen 2 --seeds 1..300 --jobs 3      # the dense seed space; same as --seeds 1001..1300 without --gen
sim/run.sh --gen 2 --seed 17 --print-plan
sim/run.sh --coverage --gen 2 --seeds 1..200    # fault x workload x phase table of a seed range (runs nothing); add --json
sim/run.sh --coverage --seeds 1..200            # the same table for generator 1
sim/run.sh --long --seed 17                     # long profile of generator 2: faults held 20-90 s, 5-15 min scenarios
sim/run.sh --gen 2 --replay 17 | --minimize 17  # as before
```

**Scenario version.** Seeds below 1000 run generator 1 by default, so every seed quoted in FINDINGS.md F1-F6 (24, 42,
69, ...) gives the plan and canonical trace it always gave. Seeds from 1000 up run generator 2 by default. `--gen 2`
(or `SIM_GEN=2`) selects generator 2 for any seed, `--gen 1` forces the old one. Traces of generator 2 forced onto a
seed below 1000 are saved as `traces/seed-g2-N.*` and never overwrite `seed-N.*`.

Output, all under `sim/out/` (gitignored):

- `traces/seed-N.trace` — canonical trace; `traces/seed-N.json` — verdict and violation details.
- `traces/seed-N.metrics.json` (generator 2) — the measured numbers of that run: startup ms per viewer, channel-change ms,
  per fault how long each attached viewer took to play again and how many re-grants it needed, stall totals and the
  longest stall (whole session and fault-free part), media rate, largest A/V offset and timestamp gap, browser frame
  counts. Not part of the canonical trace: compare them between commits. `summary.json` carries a digest per seed.
- `runs/seed-N-*/` — `notes.log` (timed, human detail), `logs/<service>.log`, `plan.json`; state dirs are kept for non-passing runs.
- `summary.json` — per seed: verdict, violated invariants, scenario kind, wall duration, simulated seconds.
- `runs/seed-N-*/evidence/` (generator 2) — the segment bytes a segment-level verdict was about (`v<viewer>-<invariant>.bin`), to read with ffprobe.
- `minimal/seed-N.json` — original and minimal fault schedule.

Needs: Linux (a run finds and kills its ffmpegs through `/proc`; elsewhere only
`--print-plan` and `--coverage` work), `node` >= 20, `ffmpeg`/`ffprobe`, `python3` (sqlite `integrity_check`),
and for `browser_live` seeds `playwright` resolvable by node plus the repo's
`node_modules` (to build the SPA with vite). Root is needed only for the
full-disk tmpfs.

## Running on another commit

Copy `sim/` into that checkout, build what that commit has, and run the same
commands. `SIM_REPO` overrides the repo root (default: the parent of `sim/`),
`SIM_OUT` the output dir. `lib/era.js` reads the checkout (which crates and
which server entry point exist; no git history) and `lib/stack.js` boots the
stack of that era. Plans, steps, faults and invariants are the same in every
era; the logical services stay `gateway` / `iptv` / `transcoder` / `mediacore`.

| era (detected by) | commits | processes booted | kinds that end as `harness-error` |
| --- | --- | --- | --- |
| `rust` (no `server/index.ts`) | 2026-10-18 01:38 cutover -> today | `eex-gateway`, `iptv`, `transcoder`, `media-core` | none |
| `node+iptv` (`server/index.ts` + `crates/iptv`, no `server/services/iptvRemux.ts`) | 2026-10-17 17:34 -> 10-18 01:38 | Node server as gateway; Rust `iptv`, `transcoder`, `media-core` | none |
| `node` with DVR (`server/routes/dvr.ts`) | 2026-06-17 -> 10-17 | one Node process = gateway + live TV + DVR; Rust `transcoder`, `media-core` | none |
| `node`, playback, no DVR | 2026-06-07 -> 06-17 | one Node process = gateway + live TV; Rust `transcoder`, `media-core` | `dvr`: no DVR code |
| `node`, live only | 2026-05-25 -> 06-07 | one Node process = gateway + live TV (`transcoder`/`media-core` exist from 05-28, but no server route hands a title to the transcoder) | `dvr`; `vod`: no `POST /api/media/playback`, no `/api/transcode` |
| older | before 2026-05-25 | nothing | all: no live remux, no transcoder path |

Measured with commits picked by date (`git rev-list -1 --before=<date> origin/main`), `--seeds 1..20 --jobs 3`:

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
card after switching the Live tab to its "Channels" view; on main through the `Watch <name> live` control. The Live tab
opens on a guide that shows "No live categories chosen" to a fresh member, with no channel in it.

Smaller checks: `f322e3fc` (2026-10-17, `node+iptv`) seeds 2, 3, 10, 11, 18 (one of each of vod, browser_live, dvr,
zap, live_watch) all ran, 5 pass; `7743b79a` (2026-06-11, playback without DVR and without `force_hls`) seeds
2, 15, 18 ran (2 pass, 1 violation).

Violations on old commits are that commit's behaviour, not adapter noise; the recurring ones were read in the logs:
`kill -9` of the Node server leaves its remux ffmpeg running under pid 1 and its remux dir on disk (the Rust `iptv`
does not); on the May commit `DELETE /api/iptv/sessions/{id}` answers 200 and frees only the slot, the ffmpeg stays;
on the July commit one clean upstream EOF marks the channel `channel_offline_upstream` for longer than the 90 s heal bound.

What to build on a Node-era commit (node >= 22 was enough for every commit tried,
whatever `engines` says; the boot error carries a note when it is not):

```sh
npm ci                                  # also builds crates/emerald-contracts-napi/*.node (else: npm run build:napi)
cargo build -p transcoder -p media-core --bins
```

How the Node eras are driven:

- **Process**: `node --import <repo>/node_modules/tsx/dist/loader.mjs <repo>/server/index.ts`, one process, cwd
  = the throwaway state dir (so no `.env` of the checkout is read). Not the `tsx` CLI: that forks, and
  `kill -9` / `SIGSTOP` would hit the wrapper. A missing `node_modules` or native addon is a `harness-error` naming the command.
- **Faults**: a fault on `iptv` or on `gateway` hits the one Node process (the trace still names the logical
  service); restarts of the same process are serialized. `transcoder` / `mediacore` faults are unchanged.
- **ffmpeg**: the TS server had no ffmpeg override and spawns `ffmpeg` from `PATH`; the wrapper dir is first on
  `PATH` (it is in every era), so `ff_*` faults and the ffmpeg census work. `TRANSCODER_FFMPEG_BIN` exists since May.
- **Routes and cookie**: unchanged since May 2026 (the Rust services kept the TS routes), so the same requests are
  sent. Two differences are adapted: before `force_hls` (2026-06-11) a client gets HLS by advertising no directly playable
  container/codec; a VOD grant without `stopUrl` is judged by the idle-reaper bound, not the stop bound.
- **`no-panic`** on the Node process means: it died of an uncaught error (node's version banner in the log) or a V8 fatal.
- **Boot deadline**: commits from 2026-05-26 to 06-07 carry `if (Date.now() >= new Date('2026-06-25')) throw` in
  `server/index.ts` and cannot start today. `lib/bootclock.cjs` is preloaded for exactly those commits: `Date.now()`
  is held one day before the deadline until the HTTP listener opens, then it is the real clock again.
- **`browser_live`**: the SPA is built at that commit with its own vite. Before `SERVE_SPA` (2026-07-04) the server did
  not serve it, so `lib/spafront.js` serves `dist/` and pipes `/api` to the server (what vite dev did then). Old
  SPAs have no "Watch <name> live" control; the channel card is clicked instead. When that commit's playwright
  asks for a Chromium revision that is not installed, the newest installed build is used (`SIM_CHROMIUM` overrides).

What the simulator assumes about a commit, in any era:

- binaries named `eex-gateway`, `iptv`, `transcoder`, `media-core` (a few aliases are tried) under `CARGO_TARGET_DIR` or `SIM_BIN_DIR`;
- health on one of `/api/health`, `/health`, `/healthz` (probed, first 200 wins);
- config via the env names in `lib/stack.js` (unknown names are ignored by a binary that predates them);
- routes: `POST /api/iptv/stream/live/{id}/grant?client=avplayer`, the manifest URL that grant returns,
  `DELETE /api/iptv/sessions/{id}`, `GET /api/iptv/live`, `GET /api/media/movies`,
  `POST /api/media/playback/movie/{id}` (`force_hls`, `start_secs`) and the `url`/`stopUrl`/`heartbeatUrl` it returns,
  `GET|POST /api/dvr/recordings`;
- the `eex.session` cookie: JWE `dir`/`A256GCM` under HKDF-SHA256(`SESSION_SECRET`, info `eex/session/v1`), admin via `ADMIN_SUBS`.

When one of these does not hold (binary missing, service never healthy at
boot, catalog never appears, a route answers in an unknown shape, the SPA has
no channel tile) the run ends as **`harness-error`**, never as a violation. A
scenario kind whose feature does not exist at that commit ends as
`harness-error` with the reason (which file or route is missing), and only
that kind does.

## Workloads (chosen by the seed)

| kind | what the client does |
| --- | --- |
| `live_watch` | grant a live channel, poll manifest + newest segment; optional duplicate racing grants, reconnect storm, stop/restart |
| `live_disk` | the same with the remux dir on a 6 MB tmpfs that a fault fills |
| `zap` | one viewer hops 4-7 channels, some hops without waiting for the previous channel |
| `concurrent` | two members on two channels, a third pushes past the upstream cap |
| `vod` | media-core -> transcoder session through the gateway: start, fetch, seek, seek spam, duplicate starts, a second viewer |
| `dvr` | schedule a recording, check it mid-window and after the window |
| `browser_live` | the real SPA in Chromium clicks a channel in the Live tab |

Every scenario ends the same way: clear every fault, bring every service back,
then require the same channel/file to reach a decoded frame again, then stop
(or vanish without stopping) and check teardown.

## Faults

- **Service**: `kill -9` + restart (0 / 0.5 / 2 s down), `SIGSTOP` 2-6 s then `SIGCONT`; fired 0-1.5 s into the step they are bound to, so they land mid-operation.
- **ffmpeg** via `lib/ffwrap.sh`, installed as the service's ffmpeg (`IPTV_FFMPEG_BIN`, `TRANSCODER_FFMPEG_BIN`); it always `exec`s the real ffmpeg: start slowly, die immediately, hang (never start), die N s after starting; plus `kill -9` of every running ffmpeg.
- **Upstream feed** (`lib/provider.js`; a real ffmpeg-encoded H.264/AAC clip looped with PTS/DTS/PCR/continuity restamped in JS): HTTP 5xx, 404, connection reset mid-stream, stall (socket open, no bytes), slow trickle (8 % of realtime), PTS jump back 30 s, PTS jump forward 2 h, 33-bit timestamp wrap, discontinuity storm (40 alternating jumps with broken continuity counters), missing audio, codec + resolution change mid-stream (H.264 320x180 -> MPEG-2 640x360; the open connection stays MPEG-2 after the fault clears, only new connections get H.264 again), clean EOF (once per fault: two fast EOFs are a dead channel by the server's own rule), redirect, wrong content-type, redirect to an HLS playlist, HLS playlist that stops updating, account endpoint 5xx.
- **Client**: vanish without stop, reconnect storm, duplicate racing starts, seek spam with abandoned sessions.
- **Full disk**: a small tmpfs mounted over the remux / scratch dir, filled to ENOSPC by a fault and freed when it clears. If `mount` is refused the fault is skipped and `notes.log` says so.

Not implemented: **clock jump**. No service exposes a clock knob through env or
HTTP and libfaketime is not installed; the only time a client controls is the
DVR window it schedules. Upstream faults are bound to the live TS path because
that is what the server dials; the server's SSRF guard refuses loopback for
provider HLS VOD/catch-up, so those upstream paths are not exercised.

## Invariants

| name | meaning |
| --- | --- |
| `request-never-hangs` | every player HTTP request returns within 35 s, faults or not |
| `start-playable` | with no fault active, a start reaches a decoded frame within 50 s |
| `self-heal` | after faults clear, the same channel/file reaches a decoded frame within 90 s |
| `healthy-channel-unaffected` | channel 103, never faulted, plays for another member afterwards |
| `manifest-segments-exist` | the newest segment a manifest lists is fetchable; 4 consecutive misses with no fault active is a violation |
| `no-ffmpeg-outlives-session` | no ffmpeg of this run is alive 25 s after stop (125 s live / 60 s VOD after a vanish: the server's own idle reapers plus margin) |
| `no-ffmpeg-after-shutdown` | none alive after SIGTERM of the services |
| `zap-leaves-one-ffmpeg` | one zapping viewer ends with at most one tuner |
| `dir-growth-bounded`, `temp-dirs-cleaned` | remux <= 48 MB / scratch <= 256 MB at any sample; <= 512 KB left after all sessions ended |
| `sqlite-integrity` | `PRAGMA integrity_check` = ok on every `*.db` after shutdown |
| `no-panic` | no panic/backtrace line in any service log |
| `health:<svc>` | the service answers health after kill+restart and after faults clear |
| `dvr-starts`, `dvr-resumes`, `dvr-not-complete-while-partial`, `dvr-finalizes`, `dvr-complete-is-playable` | a recording starts, is running again inside its window after faults clear, is never `completed` before its window closes, leaves `recording` within 50 s after it, and a `completed` file decodes |
| `player-plays`, `player-recovers`, `player-no-page-error` | `<video>.currentTime` advances in the real player; resumes without a reload after faults clear; no uncaught page error |

"Decoded frame" means the real ffmpeg decoded one video frame from the segment
bytes the gateway returned (init segment prepended for fMP4).

## Generator 2

Generator 1 (above) binds a few faults to step indexes of a 1-2 minute script and checks that one frame decodes
afterwards. Generator 2 (`lib/scenario2.js`, `lib/run2.js`, `lib/viewer.js`) changes three things.

**Viewers stay attached and are measured the whole time.** An HTTP viewer polls the playlist it was granted, downloads
every new segment, reads the PTS/DTS of every PES header of both streams from the bytes it received (MPEG-TS, parsed
in-process; fMP4 goes through `ffprobe`), runs the real `ffprobe` and a first-frame `ffmpeg` decode on the first segment
after each grant and on every 4th after it (codec, size, decodability), and moves a playhead against the wall clock. The browser viewer is the real SPA player, sampled
twice a second: `currentTime`, `buffered`, `readyState`, `videoWidth/Height`, dropped/total frames, decoded audio bytes.
A viewer never leaves its channel; it asks for the same channel again only when the playlist answers 401/403/404/410
or fails three times in a row, as a player does, and every such re-grant is counted.

A viewer is **strict** when no fault touches its channel and its recovery from the last one is confirmed (10 s of
unbroken playing); a viewer that joins a channel faulted less than 8 s ago (`SETTLE`) is not strict yet. A fault on channel X never makes a viewer of channel Y lenient; provider panel/EPG faults make nobody
lenient; service and ffmpeg faults make everybody lenient. All bounds are in `VB` at the top of `lib/viewer.js`:

| invariant | asserted when | bound and why |
| --- | --- | --- |
| `start-playable` | a start or channel change with no fault on that channel | first decoded frame within 30 s. Healthy starts measure 9.5-12 s on main (the server waits for its start window) |
| `viewer-recovers` / `player-recovers` | after EVERY fault clears, for every attached viewer it touched | playing again within 60 s without leaving the channel; 90 s for the browser, whose player has its own retry ladder. "Playing again" is the start of the first 10 s of unbroken playing on segments received after the clear, so a buffer draining through a dead session does not count. 2-s segments, a 3-segment window, upstream re-dial and a 15 s manifest wait fit in ~25 s idle; measured medians on main are 0.3-16 s by fault type |
| `playback-stalls` / `player-stalls` | strict | no stall longer than 6 s (three missed segments) and total stall <= 12 % of strict time |
| `playback-rate` / `player-rate` | strict, >= 12 s of it | media seconds per wall second within 0.75..1.35: live is realtime |
| `timestamps-continuous` | strict, consecutive segments | next segment starts within 0.5 s of where the previous ended unless the playlist declares `EXT-X-DISCONTINUITY`; DTS never goes backwards inside a segment |
| `av-sync` | strict | audio start within 1.0 s of video start in every segment (healthy: 19 ms) |
| `audio-video-present` / `player-audio-video-present` | strict | both streams in every segment (the source has both); in the browser a picture and growing decoded-audio bytes |
| `segments-decodable` | strict | every segment a playlist lists and serves demuxes to video PES packets with timestamps; the first segment after each grant and every 4th after it is also decoded to a frame with the real `ffmpeg` |
| `segment-params-match` | strict | codec/size as the master playlist promised, and unchanged between consecutive segments without a discontinuity |
| `manifest-advances` | strict, live | media sequence never goes backwards on one URL; a new segment at least every 14 s |
| `manifest-segments-exist` | strict | a segment listed by 3 consecutive playlists downloads |
| `session-stable` | strict | the granted playlist is not refused (4xx) three times while nothing is wrong |
| `self-heal` | end of the run, after every recovery was confirmed or overdue plus 10 s | every attached viewer is receiving new decodable segments |
| `dead-mark-accurate`, `dead-mark-clears` | always / after settle | a grant is refused as offline/unavailable only for a channel that was faulted; a member who was not watching can start every faulted channel once its feed is back |
| `tuners-bounded` | after settle | at most one ffmpeg per watching (member, channel) pair plus a running recording |
| `provider-cap-respected` | whole run | the provider never saw more simultaneous connections than its account allows |
| `cap-refusal-clean` | `cap` scenario | a grant past the cap is granted or refused with a JSON 4xx/503, never 500/502/504 or a hang |
| `catalog-survives-provider-outage` | panel/EPG outage across a refresh | the channel list still has its channels |

The v1 end-of-run invariants (ffmpeg census, temp dirs, sqlite, panics, health, DVR) still run.
`healthy-channel-unaffected` became continuous: the bystander on channel 103 is attached from the first second and is
strict during every other channel's fault, under all the invariants above.

**The seed space is dense.** Every 200 consecutive seeds starting at 1 + 200k hold every cell of *upstream fault type
(24) x live workload (5) x phase (6)* by construction; the seed's RNG decides channels, hold lengths, extras.
`--coverage` prints the table. Seeds 1..200: generator 1 hits 85 of 720 cells, generator 2 hits 720 of 720 by plan
(628 were executed with a verdict in the run recorded in FINDINGS.md, where 178 of the 200 seeds ran).

- Fault types added: `pts_storm` (a jump back 20 s, forward 5 min or a 33-bit wrap every 1.5 s while held), `drift`
  (PTS 40 % fast against the wall clock), `dup_pkts` (every 7th TS packet twice), `reorder` (every 11th packet three
  late), `av_diverge` (audio PTS walks away from video, 0.5 s/s up to 8 s), `degrade` (delivery ramps from 100 % to 5 %
  of realtime over 12 s), `params_change` (the feed drops and comes back as H.264 High 640x360 @30 with mono audio, and
  stays that way), `slow_ok` (the provider answers a dial after 3-8 s, correctly). Any upstream fault can be `many`
  (101 and 102 at once). 6 % of holds last 20-30 s in the default profile; all of them 20-90 s with `--long`.
- Phases: `startup` (fault in place before the viewer starts), `steady`, `zap` (fault on the destination of a channel
  change), `recovery` (injected 1-2 s after the previous fault cleared), `second_viewer` (another member playing the
  faulted channel; in 20 % of those it leaves in the instant of the fault), `after_restart` (`kill -9` + restart of
  iptv immediately before).
- Workloads: `live_watch`, `zap`, `concurrent`, `dvr`, `browser_live` (34 seeds each per 200), `vod` (18: service and
  ffmpeg faults at start, steady, seek, recovery), `ops` (12, one each): gateway `kill -9` with live sessions attached,
  iptv/gateway `kill -9` while a recording and viewers are active, provider panel 5xx/hang/garbage/empty-list, EPG
  5xx/hang/garbage and a slow-but-correct panel across a catalog refresh (`IPTV_SYNC_CRON` set to every 15 s) while
  viewers are tuned and change channel, the session cap (third member past a 2-connection account, then a slot frees),
  three members starting one channel in the same instant, the same member opening one channel twice, ffmpeg
  kill/hang with two members attached, `SIGSTOP` of gateway/iptv, every channel failing at once.
- `--long`: the same table walked with 20-90 s holds, 25-60 s gaps and 2-3x the faults per scenario (5-15 min).

Generator 2 runs with the provider account at 4 connections and `IPTV_MAX_UPSTREAM_CONNECTIONS=4` (the `cap` scenario
uses 2), so a bystander and a second member fit next to the main viewer. On a commit that ignores those names, an
optional viewer that is refused by a cap is dropped with a note; that is not a violation.

**Fixtures and the SPA are built by the parent before any worker starts.**

**`--jobs` is a ceiling for generator 2.** A batch starts at min(jobs, 3) scenarios at a time, drops one whenever a
finished run reports that it was starved, adds one back after three runs that were not, and queues a run that ended as
"machine overloaded" again (twice at most).

**An overloaded machine voids timing verdicts instead of producing findings.** Every bound above is wall-clock. Each run
records in `metrics.json` (`machine`): the 1-minute load, how late the simulator's own 200 ms timer fired, and how long
each viewer's `ffprobe`+`ffmpeg` took per probed segment (~0.2 s on a healthy box). Starvation a viewer caused itself (tools
slower than 500 ms) is subtracted from its stalls and reported as `harnessLagMs`. When the timer was late on
more than 10 % of ticks (or once by 2 s), a viewer's tools averaged over 1.5 s, or the viewers lost more than 6 s that
way, the run is marked `starved`; if it then has timing violations its verdict is `harness-error` ("machine overloaded:
timing verdicts void: ...") and it should be repeated. Passes and non-timing violations of such a run stand.

## Determinism: what is and is not controlled

Deterministic, from the seed alone: workload kind, steps and their
parameters, the fault list, each fault's step index, hold length and nominal
delay. `--print-plan` shows all of it.

The **canonical trace** is the ordered list of steps, injected faults, fault
clears and invariant verdicts. It contains no wall-clock time, ids, ports or
HTTP statuses. Steps that run while a fault is active record only that they
were bounded, because whether a start wins or loses a race against a fault is
not something v1 controls. Two runs of a seed give byte-identical traces when
the server gives the same verdicts; `--replay` and `--twice` report any
difference as `nondeterministic` and keep both traces.

Not controlled in v1:

- OS scheduling of the real processes, ffmpeg and Chromium; a fault lands
  "0-1.5 s into step N", not at an instruction.
- Real time. Timeouts inside the servers (15 s manifest wait, 30/90 s reapers,
  20 s DVR tick) run on the wall clock, and so do the simulator's bounds. A
  loaded machine can turn a pass into a bound violation; that shows up as a
  nondeterministic seed, and FINDINGS.md only lists violations that reproduce.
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
- `FINDINGS.md` — violations found on main, with seeds and evidence.
