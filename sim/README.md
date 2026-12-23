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
```

Output, all under `sim/out/` (gitignored):

- `traces/seed-N.trace` — canonical trace; `traces/seed-N.json` — verdict and violation details.
- `runs/seed-N-*/` — `notes.log` (timed, human detail), `logs/<service>.log`, `plan.json`; state dirs are kept for non-passing runs.
- `summary.json` — per seed: verdict, violated invariants, scenario kind, wall duration, simulated seconds.
- `minimal/seed-N.json` — original and minimal fault schedule.

Needs: `node` >= 20, `ffmpeg`/`ffprobe`, `python3` (sqlite `integrity_check`),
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
- `lib/scenario.js` — seed -> plan (pure).
- `lib/run.js` — executor and invariants.
- `lib/stack.js` — process management, env, cookie, `/proc` scan for ffmpeg by run marker.
- `lib/era.js` — which stack a checkout has and which kinds it can run; `lib/bootclock.cjs`, `lib/spafront.js` — helpers for the TypeScript-server eras.
- `lib/provider.js` — fake provider and TS restamper.
- `lib/ffwrap.sh` — ffmpeg fault wrapper.
- `lib/fixtures.js` — clips and a two-movie library generated with real ffmpeg.
- `lib/browser.js` — SPA build and the Chromium viewer.
- `confirm.sh` — replay a seed N times and count reproductions.
- `FINDINGS.md` — violations found on main, with seeds and evidence.
