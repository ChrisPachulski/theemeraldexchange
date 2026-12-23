# Findings on main

A dated record, not the state of today's main: several of these (F1, F2 and F4
among them) were fixed after the runs below. Replay the seed before acting on one.

Commit `dc01203d`, debug binaries, ffmpeg 6.1.1, 4 cores shared with other
builds (load average 10-29 during the runs). Seeds 1..200; 1..40 were run
twice. No server code was changed. Each finding was replayed three more times
with `sim/confirm.sh` and minimized with `sim/run.sh --minimize`.

| # | invariant | seeds | reproduces on replay |
| --- | --- | --- | --- |
| F1 | `dvr-complete-is-playable` | 24 | 3/3 |
| F2 | `temp-dirs-cleaned` (iptv remux dir) | 42, and 39 48 71 77 111 115 135 161 174 | 3/3 (seed 42) |
| F3 | `temp-dirs-cleaned` (transcoder scratch) | 103 | 0/3 |
| F4 | `player-recovers`, `self-heal` (live codec switch) | 69, 141 | 3/3 (69), 1/3 (141) |
| F5 | `self-heal` (VOD session never starts) | 121, 175 | 1/3 (121), 1/3 (175) |
| F6 | `dvr-resumes` (ffmpeg death is terminal) | 131 | 3/3 |

"Reproduces 3/3": F1, F2, F4 (seed 69) and F6: four findings. F3 and F5 are races that the seed's
schedule hits only sometimes; they are listed because the log evidence of the
occurrence is unambiguous, not because the seed is a reliable reproducer.

Paths under `<run>` are `sim/out/runs/seed-N-*/` (gitignored; re-create with
`sim/run.sh --seed N --keep`).

## F1 — DVR: a recording whose ffmpeg never wrote a byte is marked `completed`

- **Seed**: 24 (`dvr`). Reproduces **3/3**. Both batch runs gave the same trace.
- **Invariant**: `dvr-complete-is-playable` (a `completed` row has a file that decodes).
- **Schedule from the seed**: `eof ch=101 @step1 hold=2`, `ff_hang @step3 hold=3`.
- **Minimizer result**: both faults kept. The `eof` matters only for timing: with
  a fault active the `dvr_expect_recording` step does not wait for the row to
  reach `recording`, so `ff_hang` is already in place when the scheduler's tick
  first spawns ffmpeg. Hand-reduced to one fault and confirmed:
  `sim/out/minimal/seed-24.hand.plan.json` = `ff_hang @step1 hold=7` -> same violation.
- **What happens**: the recorder's ffmpeg starts and hangs for the whole window
  (the wrapper stands in for an ffmpeg stuck before its first write). At
  `stop_utc` the service SIGTERMs it and finalizes the row as `completed`.
- **Evidence**:
  - `GET /api/dvr/recordings` after the window: `"status":"completed","error":null,"file_path":"<run>/state/recordings/01MAG29H6HTK0S1A5B9GYR6ZPS.ts"`, `updated_at` 2.5 s after `stop_utc`.
  - `<run>/state/recordings/` is empty: the file in `file_path` does not exist.
  - `<run>/ffctl/spawns`: one spawn for the whole window (`23666 hang`); it was never restarted.
  - `<run>/logs/iptv.log` has no line about the recording at all between boot and shutdown: no stall warning, no retry.
- **Code path** (current source, read only): `crates/iptv/src/dvr.rs` `finalize()` maps "exited on our SIGTERM at or after `stop_utc`" to `completed` without looking at the file.

## F2 — iptv: remux session directories of a killed process are never removed

- **Seeds**: 42 (`concurrent`) reproduces **3/3**; the same violation with the same cause on seeds 39, 48, 71, 77 (all contain `kill_restart svc=iptv` while a viewer is tuned).
- **Invariant**: `temp-dirs-cleaned` (<= 512 KB left in the remux dir after every session ended, checked for up to 25 s after stop).
- **Schedule from the seed**: `kill_restart iptv @step1 downMs=2000`, `sigstop gateway 5 s @step5`, `kill_restart gateway @step6`.
- **Minimal schedule** (minimizer dropped the two gateway faults): `kill_restart iptv @step1 delayMs=884 downMs=2000`, one fault.
- **What happens**: `kill -9` of iptv leaves each live session's `remux_<channel>_<sub>_<ts>/` directory (playlist + segments) in `IPTV_REMUX_TMP_DIR`. The restarted process creates new directories for new sessions and removes those when they end, but nothing ever removes the old ones.
- **Evidence** (seed 42): after all viewers stopped and ffmpeg exited, `<run>/state/remux/` still holds
  `remux_101_local_…_1797983520731/` (index.m3u8 + seg_00000..5.ts, 744 KB) and `remux_102_local_…_1797983530399/` (178 KB), both written before the kill; `iptv.log` shows the second `iptv listening` line and no sweep.
  922,764 bytes here with a 300 kbit/s test feed and a few seconds of viewing; the size scales with feed bitrate and the server's own sliding window, per session, per crash.
- **Code path**: `crates/iptv/src/remux.rs` removes a session dir only from the owning session's own teardown (`remove_dir_all` at two sites); `main.rs` has no boot sweep of the remux dir. The transcoder has one (`scratch boot-sweep`), iptv does not.

## F3 — transcoder: boot sweep loses the race with the ffmpeg its own kill orphaned

- **Seed**: 103 (`vod`). Seen once in the batch; **0/3** on replay, so `--minimize` had nothing to work on. The race needs the title's ffmpeg to still be running at the kill and at the restart; the fixture title transcodes in seconds.
- **Invariants**: `temp-dirs-cleaned`; the orphan itself is visible in `notes.log` (`ffmpeg children at kill: 1`).
- **Schedule from the seed**: `ff_dieafter 3 s @step3`, `kill_restart transcoder @step3 downMs=500`, `kill_restart transcoder @step6 downMs=2000`.
- **What happens**: `kill -9` of the transcoder does not take its ffmpeg child with it (`kill_on_drop` cannot run on SIGKILL). The restarted transcoder's boot sweep tries to delete the stale session dir while the orphaned ffmpeg is still writing segments into it, fails, logs a warning and never tries again. The dir stays until the next restart. In this run the orphan finished the (small) title by itself within seconds; nothing in the service would have stopped it on a long title.
- **Evidence**: `<run>/logs/transcoder.log`:
  `WARN transcoder::session: scratch boot-sweep: failed to remove stale session dir path=<run>/state/scratch/tx_movie_2_local_…_1797984316-0 error=Directory not empty (os error 39)`;
  23,655,888 bytes still in that directory 24 s after every viewer had stopped, service healthy and idle.

## F4 — live: a mid-stream codec switch is stream-copied forever; the web player dies and stays dead

- **Seeds**: 69 (`browser_live`, `player-recovers`) reproduces **3/3**; 141 (`live_watch`, `self-heal`) reproduces **1/3** (2 of 4 runs).
- **Schedule / minimal**: one fault each: `codec_change ch=102 @step3 hold=3` (69), `codec_change ch=102 @step5 hold=2` (141). Minimizer on 69: dropping it removes the violation.
- **The fault, stated plainly**: the provider's open connection switches from H.264 320x180 to MPEG-2 640x360 and stays MPEG-2; when the fault "clears" only *new* upstream connections get H.264 again. So this is "the provider changed codec mid-stream", not a transient glitch.
- **What happens, server**: the remux was started as an H.264 stream copy and keeps copying. It logs a timestamp-discontinuity storm about every 10 s for the rest of the session and never relaunches, because segments keep appearing and that satisfies its progress watchdog. Re-granting the same channel for the same member reuses that session, so in seed 141 the HTTP viewer got 200 manifests and 200 segments that the real ffmpeg cannot decode for the full 90 s (when the replay passed, the session had been replaced before the heal check).
- **What happens, player**: the SPA's player stops at the first bad segment and never requests the manifest again.
- **Evidence** (seed 69):
  - `<run>/logs/iptv.log`: `WARN iptv::remux: timestamp-discontinuity storm (lines=30); watching segment progress session_id="remux:102:…"` ten times, 23:57:50 .. 23:59:22, then `remux session stopped … reason="idle-sweep" age_ms=113609 since_seen_ms=91984`.
  - `<run>/logs/gateway.log`: every manifest request for channel 102 answers 200; the last is at 23:57:51.096, 0.15 s after the first storm line; none in the next 92 s.
  - `notes.log`: before the fault `{"t":1.08,"rs":4,"paused":false,"w":320}`; 90 s after it cleared `{"t":0,"rs":0,"paused":true,"err":null,"w":0}`; no page error.
- **Evidence** (seed 141): `self-heal … last=manifest ok` (segments listed and fetched, not decodable); `iptv.log`: `remux session stopped session_id="remux:102:…1797984860212" reason="forget" age_ms=142250`: one session for the whole run, through the switch and the re-grant.

## F5 — VOD: a session granted right after an ffmpeg fault never becomes playable and never errors

- **Seeds**: 121 (`ff_kill @step5`, `sigstop transcoder 3 s @step6`) reproduces **1/3** (2 of 9 runs counting the minimizer's); 175 (`ff_hang @step0 hold=3`, one fault) reproduces **1/3** as a verdict (2 of 4 runs). `--minimize 121 --tries 4` saw no violation in 4 tries, so there is no minimized schedule; 175 is already a single fault.
- **Invariant**: `self-heal` (same title reaches a decoded frame within 90 s after faults clear).
- **What happens**: after the faults have cleared and all three services answer health, the viewer stops their session and starts the same title again. The gateway holds the grant for its full 12 s manifest budget and returns 200 with a new session. That session answers `index.m3u8` with 200 for the next 80-90 s but is never playable: an empty playlist in one run, a first segment that does not decode in the others. No ffmpeg of the run is alive, and the transcoder log has no line about the session: no exit, no restart, no reap. The other member's session on the other title, started in between, plays.
- **Evidence** (seed 121, batch run):
  - `gateway.log`: `POST /api/transcode/session/tx:movie:1:…4556-1/stop 200 1062ms` at 00:09:34.8, then `POST /api/media/playback/movie/1 200 12069ms` at 00:09:46.9, then `GET …/tx:movie:1:…4574-3/index.m3u8 200` about every 0.7 s until the run ends at 00:11:04.
  - `transcoder.log` in that window, complete: `ffmpeg exited unexpectedly session=…4561-2 code=None`, `restarting ffmpeg with backoff … attempt=1 backoff=100ms` (same pair for `…4556-1`), `ffmpeg completed (clean exit) … session=…4561-2`, `reaping idle transcode session session=…4561-2`. Nothing for `…4574-3`.
- **Evidence** (seed 175): `transcoder.log`: `superseding stale same-title session at a new resume offset session=tx:movie:1:…5345-1` at 00:22:47.6; `gateway.log`: `POST /api/media/playback/movie/1 200 12046ms` at 00:22:59.6; session `…5367-3` then polled until 00:24:18 without a decodable segment; no transcoder line for it.
- **Seed 175's passing replays are not clean passes.** The one inspected (128.6 s wall) shows the same stuck session: `superseding stale same-title session …5846-1` at 00:31:08.5, grant `200 12018ms`, then `reaping idle transcode session session=…5868-3` at 00:32:35.8, 87 s after it was created. Only then did the client's next grant get a new session (`POST /api/media/playback/movie/1 200 1045ms`), which played at once, 2 s inside the 90 s bound. `ffctl/spawns` shows a real ffmpeg was spawned for the stuck session (`27639 ok`); the transcoder logged neither its exit nor a restart. So the verdict depends on whether reap + re-grant lands before or after 90 s; the stuck session was there in every run looked at.
- Cause not established. Common to both: the new session replaces a same-title session of the same member whose ffmpeg had been killed or had hung earlier in the run.

## F6 — DVR: a recording whose ffmpeg dies mid-window is abandoned for the rest of the window

- **Seed**: 131 (`dvr`). Reproduces **3/3**. Minimizer: the single fault is needed. One fault: `ff_kill @step3` (`kill -9` of the recorder's ffmpeg 20 s into a 50 s window).
- **Invariant**: `dvr-resumes` (inside its window, with faults cleared, the recording is running again within two scheduler ticks).
- **What happens**: the row goes to `failed` with `error="ffmpeg exited code=null signal=SIGKILL"` and stays there; the remaining ~30 s of the window are not recorded. Evidence: `notes.log` `dvr mid: status=failed error=ffmpeg exited code=null signal=SIGKILL` at both mid checks and at the end; one line in `ffctl/spawns` for the whole window.
- **Is the invariant right?** The code does this on purpose: `dvr.rs` `finalize()` maps every exit that is not our SIGTERM or code 0 to terminal `failed`, and the error is visible to the client. It is kept as a finding rather than relaxed because the task's invariant is that an interrupted recording resumes, and the live remux path does relaunch its ffmpeg in place after the same kind of death. If terminal `failed` is the intended product behaviour, relax `dvr-resumes` to accept `failed` with a non-empty error.

## Invariant and harness adjustments made while building

All four were made before the counted batches started; none was made to turn a violation on main green.

1. `temp-dirs-cleaned` first sampled the directories 1.5 s after the last ffmpeg exited. For a viewer who vanished, the transcoder keeps the session directory until its 30 s idle reaper runs, which is intended ("idle sessions are reaped 30s after the last heartbeat", ARCHITECTURE.md). The check now polls until the same bound the process check uses (25 s after stop, 60 s VOD / 125 s live after a vanish). Seen on seed 8 in a discarded early batch.
2. `eof` originally ended every new connection while the fault was held. Two fast clean EOFs are the server's own definition of a dead channel (tagged for 10 minutes, `crates/iptv/src/streams.rs`), so `self-heal` on that channel would have contradicted intended behaviour. `eof` now fires once per fault and a plan carries at most one.
3. `browser_live` teardown: closing Chromium is a vanish, so the stop bound was wrong for it. When the plan ends with `stop` the page now leaves the Live tab inside the SPA first (the player unmounts and releases its session); with `vanish` the browser is just closed and the vanish bound applies.
4. The player check first looked at the first `<video>` on the page, which is a decorative background loop. It now picks the MSE (`blob:`) element.

## What the batches measured

From `sim/out/summary.json`:

200 seeds, 0 harness errors. 183 pass, 17 violations:

| invariant | seeds | finding |
| --- | --- | --- |
| `temp-dirs-cleaned` | 11 | F2 (10 seeds), F3 (1) |
| `self-heal` | 3 | F5 (121, 175), F4 (141) |
| `player-recovers` | 1 | F4 |
| `dvr-complete-is-playable` | 1 | F1 |
| `dvr-resumes` | 1 | F6 |

By kind: live_watch 64, vod 49, zap 28, concurrent 25, browser_live 15, dvr 14, live_disk 5.
Batch 1..40 (`--twice`, 5 jobs): 80 runs in 1440 s, 3.33 runs/min. Batch 41..200 (5 jobs): 160 runs in 2238 s, 4.29 runs/min.
Scripted ("simulated") viewing time covered: 13,804 s.
Replay determinism: 40 of 40 seeds run twice gave byte-identical canonical traces (two of them violations, identical both times).
Outside that sample, replays of violating seeds changed verdict on 103, 121 and 141 (the races above), which `--replay` reports as nondeterministic.

# Findings of generator 2 (continuously attached viewers)

Commit `c1e8828d` (origin/main, 2026-12-23), debug binaries, ffmpeg 6.1.1, 4 shared cores. Generator 2, seeds 1..300
(`sim/run.sh --gen 2 --seeds ...`). No server code was changed. Paths under `<run>` are `$SIM_OUT/runs/seed-N-*/`;
numbers quoted come from `metrics.json` / `notes.log` of the named run.

Seeds run: 1..99, 106..142, 144, 151..201 = **188 scenarios** (live_watch 33, zap 32, concurrent 31, dvr 32, browser_live 30, vod 18, ops 12), 272 min of scenario wall time, 13146 s scripted.
**96 pass, 83 violation, 9 harness-error** (every harness-error is "machine overloaded: timing verdicts void", after two repeats). 49 of the 188 runs were marked starved.
Upstream fault x live workload x phase cells actually executed with a verdict: 628 of 720 (628 in seeds 1..200, of which 178 ran).

| class | seeds | which |
| --- | --- | --- |
| F10 audio behind video after an audio dropout | 1 | 161 |
| F2 temp-dirs-cleaned after kill -9 of iptv | 70 | 1 2 4 7 10 16 17 18 19 22 23 24 25 30 31 34 37 39 40 42 46 47 48 49 54 55 58 61 63 64 66 70 72 75 76 78 84 85 87 91 94 96 99 108 111 115 117 118 120 121 123 124 126 127 129 132 133 135 138 139 140 141 153 156 162 163 164 165 169 190 |
| F4 codec switch (audio-video-present) | 5 | 20 66 68 138 166 |
| F4 codec switch (av-sync) | 5 | 20 66 68 138 166 |
| F4 codec switch (playback-rate) | 2 | 20 166 |
| F4 codec switch (player-no-page-error) | 1 | 90 |
| F4 codec switch (player-recovers) | 1 | 90 |
| F4 codec switch (segments-decodable) | 5 | 20 66 68 138 166 |
| F4 codec switch (self-heal) | 1 | 118 |
| F4 codec switch (timestamps-continuous) | 5 | 20 66 68 138 166 |
| F7 two players of one member (self-heal) | 2 | 67 153 |
| F7 two players of one member (session-stable) | 5 | 17 21 118 132 199 |
| F8 started without audio, stays silent | 5 | 13 41 65 89 133 |
| harness-error: machine overloaded | 9 | 52 79 93 109 112 113 114 128 200 |
| other: dvr-complete-is-playable | 1 | 59 |
| other: player-audio-video-present | 1 | 65 |

Measured on runs that were not starved: start with no fault on the channel, first decoded frame: median 11502 ms, p90 17536 ms, max 30127 ms (n=282); channel change: median 11909 ms, p90 21579 ms, max 30081 ms (n=70).
Playing again after a fault cleared (ms, attached viewer, start of the first 10 s of unbroken playing; 0 = never interrupted):

| fault | n | median | max |
| --- | --- | --- | --- |
| av_diverge | 9 | 0 | 5770 |
| codec_change | 6 | 15498 | 32026 |
| degrade | 8 | 8673 | 22381 |
| discontinuity | 6 | 0 | 1128 |
| drift | 6 | 0 | 7934 |
| dup_pkts | 4 | 14163 | 22727 |
| eof | 10 | 4069 | 9352 |
| ff_die | 1 | 12559 | 12559 |
| ff_dieafter | 1 | 0 | 0 |
| ff_hang | 2 | 6298 | 6298 |
| ff_kill | 1 | 0 | 0 |
| hls_upstream | 5 | 0 | 4012 |
| http404 | 10 | 15229 | 22007 |
| http5xx | 4 | 13795 | 20756 |
| kill_restart:gateway | 5 | 0 | 0 |
| kill_restart:iptv | 2 | 0 | 0 |
| kill_restart:mediacore | 2 | 0 | 0 |
| kill_restart:transcoder | 2 | 4054 | 4054 |
| no_audio | 5 | 0 | 20275 |
| params_change | 7 | 14714 | 30166 |
| playlist_stale | 6 | 4614 | 11952 |
| pts_back | 7 | 0 | 855 |
| pts_fwd | 10 | 7198 | 20553 |
| pts_storm | 4 | 0 | 0 |
| redirect | 8 | 0 | 4346 |
| reorder | 8 | 0 | 27249 |
| reset | 2 | 28334 | 28334 |
| restart:iptv | 85 | 11283 | 19146 |
| sigstop:gateway | 3 | 0 | 0 |
| sigstop:iptv | 3 | 0 | 0 |
| sigstop:transcoder | 3 | 0 | 12 |
| slow_ok | 8 | 0 | 3256 |
| stall | 6 | 7582 | 10439 |
| trickle | 7 | 0 | 12461 |
| ts_wrap | 5 | 0 | 1159 |
| wrong_ct | 11 | 0 | 16325 |

Not reached: 300 seeds. The batch was restarted five times for the harness mistakes listed at the end, and for about an
hour of the session another job held the 4 cores with 16-17 busy loops; seeds 100..105, 143, 145..150 and 202..300 were
not run with the final code. Seeds 1..200 of generator 2 hold all 720 cells by plan (`--coverage`); generator 1 holds 85.

Determinism: seeds 1..16 were run a second time into a separate output dir: **16 of 16** canonical traces byte-identical
(7 of them violations). Outside that sample, seed 161 changed verdict in 1 of 6 runs (F10) and seed 30's page error
appeared in 1 of 4 (F9). Generator 1 is untouched: seeds 24, 42 and 69 run from the previous tree and from this tree
against the same binaries gave byte-identical canonical traces (violations F1, F2, F4 as before).

Replays and minimization (`confirm.sh N 3 --gen 2`, `--minimize N --gen 2`):

| finding | seed | replays | minimal schedule |
| --- | --- | --- | --- |
| F7 | 199 | 3/3 | no fault in the plan |
| F8 | 41 | 5/5 | `no_audio @startup` alone |
| F9 | 30 | 1/4 | not minimized (race) |
| F10 | 161 | 4/5 (+ batch) | `no_audio @steady` held 30 s alone |


## F7 — live: one member, two players on one channel: closing one kills the other, and two starting at once evict each other in a loop

- **Seeds**: 199 (`ops`, sub `twin_tabs`) reproduces **3/3**; the same violation on 17, 21, 118 and 132 (`session-stable`) and 67, 153 (`self-heal`; in 153 the main viewer's playlist answered 410 when its twin closed and it had no new segment 12.7 s later, a full channel start)) (plans that contain a `twin` step).
- **Invariant**: `session-stable` (a granted playlist is not refused three times while nothing is wrong).
- **Schedule**: no fault at all. `--minimize` has nothing to drop: the plan is `attach v0 ch=102`, `twin v0 ch=102 secs=8`, `hold 4`, `twin v0 ch=102 secs=6`.
  "twin" = the same member (same session cookie) asks for the same channel from a second player, watches, and closes it
  with `DELETE /api/iptv/sessions/{id}`: a second tab, or a phone next to the TV.
- **What happens** (seed 199, first confirm run):
  1. The second player's grant joins the running session (first frame after 379 ms instead of 10 s).
  2. The second player closes. The first player's playlist answers **410** from then on (`[24.1s] v0/main: manifest 410`): the
     close of one player tore down the session both were watching. The first player has to grant again and start over.
  3. The second player opens again 3 s later, while the first player's new session is still starting. Each grant now
     replaces the other's: 410 for one, re-grant, 410 for the other. Measured: **13 re-grants by the first player and 11 by
     the second within 2.5 s** (`[27.5s]`..`[29.8s]`), the second player's first frame after 8.4 s, the first player
     rebuffering 5.3 s in total in a run with no fault.
- **Is the invariant right?** One session per (member, channel) looks deliberate, and the server cannot tell two tabs from a
  re-grant. What a viewer gets is still wrong twice: closing tab B stops tab A, and two players that start together never
  settle by themselves (the loop ended here only because the simulator's second player is slower to retry after its first frame).
  If one-player-per-member is the intended rule, the second grant should be refused or the first told why it stopped.

## F8 — live: a channel started while the feed has no audio stays silent for the rest of the session

- **Seeds**: 41 (`live_watch`) reproduces **5/5** (two batch runs, minimizer base run, two replays); also `--long --seed 6` and 13 (`no_audio @zap`: the viewer changed TO a channel whose audio was missing), 89 (`dvr`), 133, and 65 (`browser_live`), where the real web player shows it too: `player-audio-video-present: picture advances but no audio has been decoded for 6.0 s (audio bytes decoded: 0)`.
- **Invariant**: `audio-video-present` (strict: every segment has both streams; the source has both).
- **Schedule from the seed**: `no_audio ch=102 @startup +second_viewer` held 30 s, `dup_pkts @steady`, `pts_back @recovery`.
- **Minimal schedule** (`--minimize 41 --gen 2`): `no_audio ch=102 @startup`, one fault. Dropping it removes the violation; the other two were dropped.
- **What happens**: the viewer starts while the provider's audio packets are missing. The remux maps video only. The audio
  comes back on the same upstream connection after 30 s; 21 s later (segment #31) the segments still carry video only and
  nothing in the server restarts or re-maps the session. Both members attached to the channel get the same. A viewer who
  tunes away and back gets audio.
- **Evidence** (`<run>/logs/iptv.log`): at session start `Could not find codec parameters for stream 1 (Audio: aac, 0 channels)`,
  then `Stream mapping: Stream #0:0 -> #0:0 (copy)`: one stream. No later mapping line, no relaunch line for that session.
  `notes.log`: `first decoded frame after 8327 ms (h264 320x180, no audio)`; `VIOLATION audio-video-present: v0/main: segment #31 has video but no audio`.
- The opposite order (audio present at start, missing later, back again) recovers: `no_audio @steady` clears with a
  median recovery of 0 (largest A/V offset afterwards 16-19 ms for holds of 4-5 s; see F10 for 30 s) ms in the batch.

## F9 — web player: every failed segment request throws an uncaught exception in the page

- **Seeds**: 30 (`browser_live`): the page error appeared in **1 of 4** runs of the seed (the other three ran the same schedule without a failed segment request); also seed 90 (`browser_live` with `codec_change`) in the batch, same message, not replayed.
- **Invariant**: `player-no-page-error`.
- **Schedule from the seed**: `reset @startup`, `hls_upstream @steady`, restart of iptv, `degrade @recovery`. What matters is
  the `kill -9` + restart of iptv with the player open: the player's segment requests then answer 4xx/5xx for a while.
- **What happens**: Chromium reports, once per failed segment request, `Failed to read the 'responseText' property from
  'XMLHttpRequest': The value is only accessible if the object's 'responseType' is '' or 'text' (was 'arraybuffer')`.
- **Code path** (current source, read only): `src/components/player/IptvPlayer.tsx:996-1001`. The `xhrSetup` hook adds a
  `readystatechange` listener to every hls.js request that reads `xhr.responseText` when `xhr.status >= 400`. Playlist
  requests are text; segment requests are `arraybuffer`, where that read throws. The listener exists to keep the server's
  error reason (`channel_offline_upstream`); for a failed segment it throws instead, in an event handler, so nothing catches it.
- Playback itself resumed in the run inspected (23.3 s after the last fault cleared; the bound for the browser is 90 s).

## F10 — live: after a 30 s audio dropout on the feed the output audio stays 26-28 s behind the video

- **Seed**: 161 (`live_watch`). `av-sync` in the batch and in 4 of 5 replays (**3/3** in `confirm.sh`, then 1 of 2 more).
- **Invariant**: `av-sync` (strict: audio starts within 1.0 s of video in every segment; healthy segments measure 19 ms).
- **Schedule from the seed**: `no_audio @steady` on channels 101 and 102 at once (`many`), held 30 s; then `dup_pkts ch=101 @zap +second_viewer` held 11 s.
- **Minimal schedule** (`--minimize 161 --gen 2 --tries 2`): the `no_audio` fault alone. Dropping it removed the violation in
  2 of 2 tries; `dup_pkts` was dropped and the violation stayed.
- **What happens**: a member is watching 101. The feed's audio packets stop for 30 s and come back on the same connection;
  video never stops. 30-45 s after the audio returned, with the viewer playing and no fault anywhere, the segments it
  receives carry audio stamped 26.6-28.4 s earlier than their video (-28.416, -26.685, -26.595 s in three runs): the audio
  track resumed where it had stopped instead of where the video is.
- **Evidence**: the segment itself, kept by the run as `<run>/evidence/v2-av-sync.bin` (106,596 bytes) and read with the real
  ffprobe: `h264,video,start_time=67.442656,duration=2.0` and `aac,audio,start_time=40.781333,duration=1.92`; first video
  packets 67.44, 67.48, 67.52; first audio packets 40.78, 40.80, 40.82; 96 audio packets from 40.78 to 42.81. The remux
  copies video and re-encodes audio (`Stream #0:1 -> #0:1 (aac (native) -> aac (native))`). Nothing in `iptv.log` marks the
  session as unhealthy and it is not relaunched.
- **Short dropouts are fine**: `no_audio @steady` held 4 s (seed 39) and 5 s (seed 37) left the largest A/V offset of the
  attached viewer at 16-19 ms. Where between 5 s and 30 s it breaks was not measured.
- F8 is the same fault at session start (no audio track at all); this is the mid-session form.

## Known findings seen again by generator 2

- **F1 family** (DVR `completed` without the content): seed 59 (`dvr`: `stall @startup`, `redirect @steady`, `params_change @recovery`),
  `dvr-complete-is-playable`: the row is `completed` with a file of 2.62 s for a 42 s window. Seen once, not replayed.

- **F2** (`temp-dirs-cleaned` after `kill -9` of iptv): 70 seeds (see the table above). Every plan with the `after_restart` phase or an iptv
  kill leaves the killed process's `remux_*` directories behind (2-5 MB each here).
- **F4** (codec switch is stream-copied forever): seeds 20, 66, 68, 138, 166 (HTTP viewer), 90 (`browser_live`: `player-recovers`, the open player at `readyState 0` 90 s after the clear) and 118. The attached viewer now shows what that session serves after the
  switch, with no fault active (seed 20 / seed 166): the playlist advances 1362.8 s of media in 71.1 s (rate 19.2) /
  586.6 s in 30.1 s (rate 19.5) in segments of 8-11 KB; a listed segment that does not decode; audio 414.2 s / 360.7 s
  away from video; video-only segments; 0.5 s timestamp jumps with no `EXT-X-DISCONTINUITY`
  (`playback-rate`, `segments-decodable`, `av-sync`, `audio-video-present`, `timestamps-continuous`).

## Invariant and harness mistakes fixed while running (generator 2)

Each was found on a violation, read in the logs, fixed, and the affected seeds were run again. None was relaxed to make a real failure pass.

1. `session-stable` counted playlist 5xx during a recovery (seed 11: three 503 while the channel was still coming back
   from `params_change`). It now counts only 401/403/404/410 and only when no fault is active, none is being recovered from
   and none cleared in the last 8 s.
2. A channel change raced the viewer's own in-flight download: a segment of the OLD channel that arrived after the change
   was taken for the first frame of the NEW one (seed 17: "first decoded frame after 202 ms" right after an iptv restart).
   Every await in the viewer loop is now checked against a channel-change epoch.
3. `playback-rate` measured the viewer's downloads, so catching up after a re-grant looked like a channel running at
   1.45x (seed 23). It now measures how fast the playlist's live edge moves, and allows two segments of slack because the
   edge moves in whole segments (seed 37: 9.0 s in 12.7 s).
4. "Recovered" was the first segment that arrived after the clear. A player draining its buffer through a dead session
   passed that and then failed `playback-stalls` 8 s later, inside what should have been its 60/90 s recovery allowance
   (seed 30, browser after an iptv restart). Recovery is now the start of the first 10 s of unbroken playing on segments
   received after the clear, and the strict regime starts when that is confirmed.
5. `tuners-bounded` assumed one ffmpeg per channel; the server runs one per (member, channel). The bound is now the
   number of watching (member, channel) pairs plus a running recording.
6. The dead-mark probe used a second cookie of the main viewer's own member, so its stop closed the viewer's session
   (the F7 mechanism, self-inflicted). The probe is now a fourth member who never watches.
7. Wall-clock verdicts on an overloaded machine. From 05:36 another job on the same 4 cores ran 16 busy loops
   (`timeout 2400 sh -c 'while :; do :; done'`; 1-minute load 40-63). A never-faulted bystander then "rebuffered" for a
   third of a run and "started" in 20 s (seed 3, seed 5) because the viewer's own `ffprobe`/`ffmpeg` could not keep up.
   Changes: segment timestamps are read in-process (MPEG-TS PES headers) and the real `ffprobe` + `ffmpeg` decode runs
   on the first segment after each grant and every 4th after it, instead of two process starts per segment per viewer;
   time a viewer still loses in its own tools is subtracted from its stalls (`harnessLagMs`); and a run in which the
   simulator's timer or a viewer's tools were starved (tools averaging over 1.5 s; they took 2-4.7 s then) ends as
   `harness-error` ("machine overloaded: timing verdicts void") when it has timing violations. `nice -n -10` did not
   help (the load is in other sessions' share of the CPU), so the counted batch was run after the busy loops ended.
8. `request-never-hangs` on a request sent to a process the simulator itself had frozen (seeds 176, 177: `SIGSTOP` of the
   transcoder / the gateway held for the whole fault, 20-30 s in a long-hold seed, with a 15 s stop request inside it).
   `SIGSTOP` now lasts the fault's own 3-8 s as in generator 1, whatever the hold.
