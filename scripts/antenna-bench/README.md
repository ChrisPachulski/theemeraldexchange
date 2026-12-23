# antenna-bench: the measuring stick for antenna TV

Runs the real `iptv` binary against the software tuner (`crates/softtuner`) and
measures what a viewer gets: how long a channel change takes, which seconds of
a recording are missing, and what the picture looks like. It changes no product
code. Everything binds 127.0.0.1 and dials nothing else; the secrets are random
per run and the bearers live 60 s.

Numbers taken from the made-up broadcasts are for finding bugs and comparing
builds. Label them "made-up broadcasts, software tuner".

Needs: Node 22, `npm ci --ignore-scripts` in this checkout (React, hls.js and
esbuild), Playwright with Chromium (the global install is tried first),
ffmpeg/ffprobe, python3 with numpy, and release builds of `iptv` and
`softtuner`.

```sh
crates/softtuner/scripts/make-broadcasts.sh /tmp/broadcasts
cargo build --release -p iptv -p softtuner
B="node scripts/antenna-bench/bench.mjs"
A="--iptv target/release/iptv --softtuner target/release/softtuner --streams /tmp/broadcasts"
$B zap     $A --out /tmp/zap
$B record  $A --out /tmp/record
$B picture $A --out /tmp/picture
```

Each run prints a table and writes `result.json` (every raw sample, the plan,
binary hashes, machine facts) with the logs of each stack beside it. `--help`
lists the options. `--target xtream` feeds the same streams through
softtuner's Xtream path, for a build without tuner support. Same
`--plan-seed`, same plan: compare two builds on the same seed.

## zap

The page mounts the web app's own `LivePlayerModal` (so `IptvPlayer`, its
hls.js config, its recovery and its grant call are the shipped ones), bundled
from `--web-src`, and drives it as `LiveTab` does. `page/player.jsx` is the only
file that knows how a channel is played; `--player FILE` swaps it for another
transport with the same exports.

One sample is one channel change:

- **click**: just before the grant request. **first_frame**: the first frame of
  the new channel's `<video>`, from `requestVideoFrameCallback` (the later of
  its presentation and expected-display times). `grant`, `manifest` and
  `first_segment` are when each response had fully arrived.
- **steady**: the first moment after which the picture moves at normal speed for
  a whole second: no stop of 100 ms or more, and the playhead covers at least 90%
  of the time (the player may run at 0.93 on purpose). `lib/motion.mjs` is the
  rule. A stop is the playhead standing, or the picture standing while the
  playhead runs. A missing frame callback alone is not one: the browser's own
  count of shown pictures must have stood too. A change that never gets there
  within ten seconds counts as the timeout. Telling takes a second, so a viewer
  due to leave sooner is kept until it is known.
- `freezes`: stops of 250 ms or more after that, with when and how long.
  `before_steady` splits the wait before it. `timeline` keeps every sample both
  come from. `moving_ms` and `frozen_ms` are the older figures from callbacks
  alone; they overstate.
- **Failures count.** A failed grant, a timeout (`--timeout-ms`, default 30 s),
  another channel's picture, a first picture nobody can name (blank, torn) or one
  more than 5 s old enters the percentiles as the timeout value, and is counted
  in its own column. Percentiles interpolate linearly.
- `behind_live_s`: the first picture's age, from its place in the broadcast
  against the wall clock. The broadcast is a loop (64 s for the made-up ones),
  so an age is only known modulo the loop: 66 s old reads as 2 s. A test pattern
  nearly repeats itself; when two moments of a stream fit a picture alike,
  `or_behind_live_s` holds the other age and the older one is scored.
- A frame under a card laid over the video ("Reconnecting") is not a first
  frame. `frames_under_a_cover` counts them.
- **Whose picture it is** is decided from pixels: the first frame, and one
  about 0.7 s later, are matched against every frame of every stream on the air
  (`identify.py`). `right`, `wrong`, `unsure` (two streams fit alike) or
  `unknown` (nothing fits).

Patterns come from a seeded generator (`lib/plan.mjs`): `surf` (channel up or
down, runs of 2 to 6 presses), `flip` (back to the previous channel, a new pair
every 4 to 8 changes), `random` (a guide pick) and `mix`: 50% surf, 30% random,
20% flip. The mix is a judgement (a short antenna lineup is mostly surfed), not
taken from viewing data. The next click comes a dwell after the first frame
(`--dwell`; surf 1-3 s, flip 3-6 s, random 2-6 s). The first tune of a stack and
the tunes that set up a flip pair are recorded with `setup: true`, not scored.

`--lock-ms` is how long the tuner takes to lock (softtuner's `slow_lock`: no
bytes, not even the status line). 1000 ms is a guess at a real tuner, not a
measurement. Settings are never blended.

`--hover-ms` rests the pointer on the channel before each scored click, as in a
guide, by the app's own hover handler. It goes straight to the right channel,
the best case for a service that prepares hovered channels, so publish it as its
own row next to the same pattern without it.

A service may keep channels tuned that nobody watches. `already_tuned` says, from
the tuner's log, whether the clicked channel was. That is why the lineup has 24
channels by default: with six channels and four tuners most random picks would
be ready by luck.

The files are spread over the channel numbers in turn, so some channels replay
the same file. No scored change goes between two of those, since their pictures
cannot be told apart.

`--viewers 2` runs members side by side, each on channels of their own.
`--recordings N` records through the whole session and `--record-now N` asks for
recordings that start at once halfway in, all on channels nobody visits.
`report.mjs` then says from the tuner's log whether every tuner was held when a
recording was asked for, how long it waited, whether it was ever cut off or
connected again, and from the file (as in `record`) what is missing.
`--stay-s 30` stays that long on every channel; `age_at_leaving_s` against
`behind_live_s` says whether the picture falls behind.

## record

Schedules through `POST /api/dvr/recordings` (`--pad 0`: no padding, so the
window is what must be caught; `--pad default` leaves padding to the service), breaks something, and judges what
`GET .../play` returns. One stack per recording; `--parallel` at a time.

| fault | what happens inside the window |
| --- | --- |
| `none` | nothing |
| `kill_service` | SIGKILL to the service and its children (as when a container dies); started again after `--restart-after-s` (5) |
| `kill_ffmpeg` | SIGKILL to the service's ffmpeg processes; `killed_ffmpegs: 0` means it had none and the fault did not happen |
| `network_pull` | the tuner's network is gone for `--fault-s` (10): resets, then silence |
| `stall` | the tuner sends nothing for `--fault-s`, sockets open |

`judge.py` never asks the service. It hashes the slice data of every coded
picture in the file and finds it in the source, which gives each picture its
broadcast time, because softtuner's replay is a pure function of the wall
clock. *Carried* is every picture whose last byte was broadcast inside the
scheduled window, less the scripted outage of `network_pull` and `stall`.
*Missing* is every carried picture that is not in the file, bit for bit. If the
service will not play the recording, all of it is missing, and
`missing_if_file_were_played_s` says what the file on disk held. A recorder that
re-encodes cannot be judged this way: every picture would count as missing.

## picture

For each distinct stream: frame rate sent and shown (the browser's own
count, `getVideoPlaybackQuality`, total less dropped, over the wall clock; the
frame-callback rate beside it reads low when the page is busy), how many pictures a
second differ from the one before, the comb metric (`picture.py` defines it)
of what the browser showed next to the same number for the source woven and for
the source deinterlaced, channels sent and speakers that carry sound in the
browser, and the caption cues that reached a text track.

## Sealed runs

`--plan-seed` and `--streams` are the whole test set. A grader keeps both to
itself: any `.ts` files with one program, PCR, and MPEG-2, H.264 or HEVC video
work. `N.M` in a file name becomes its channel number. For `record`, streams
should not repeat a picture exactly (long black or still passages can only be
placed by their neighbours).

## What to keep in mind

- The service, ffmpeg, Chromium and the tuner share one machine. Chromium
  decodes and paints in software. Each sample carries `other_cpu_cores` (CPU
  used by anything that is not the benchmark) and `load1`; rerun a cell that was
  disturbed. On a shared machine `--quiet-cores 1.5` ends the viewer's session
  when others use more than that, waits (`--quiet-wait-s` in all per cell), and
  walks the viewer back through the last two channels unscored (`resumed`), so
  that waiting never gives the service extra time to prepare the next channel.
- Not in the path: the real gateway (a small proxy stands in for it), TLS, the
  tunnel, a real network, a real tuner.
- softtuner sends in real time from the first byte. An Xtream provider usually
  sends a burst on connect, so `--target xtream` says how a build copes with a
  real-time source, not how it does with a provider.

`rescore.mjs` judges saved runs again after a change to `identify.py` or the
scoring, from the screenshots kept beside each result.

## Tests

    node --test scripts/antenna-bench/test.mjs scripts/antenna-bench/test_motion.mjs
    python3 scripts/antenna-bench/test_identify.py
    python3 scripts/antenna-bench/test_judge.py
