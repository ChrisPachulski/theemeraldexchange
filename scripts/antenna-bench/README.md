# antenna-bench: the measuring stick for antenna TV

Runs the real `iptv` binary against the software tuner (`crates/softtuner`) and
measures what a viewer gets: how long a channel change takes, which seconds of
a recording are missing, and what the picture looks like. It changes no product
code. Everything binds 127.0.0.1 and dials nothing else; the secrets are random
per run and the bearers live 60 s.

Numbers taken from the made-up broadcasts are for finding bugs and comparing
builds. Label them "made-up broadcasts, software tuner".

Run from the repository root on a **Linux development machine**. The harness
reads process and CPU counters from `/proc`. Install Rust with Cargo, Node 26+
with npm, ffmpeg with `drawtext` and `libx264`, ffprobe and Python 3 with
NumPy. The web tests use React, hls.js, esbuild and Playwright. If you have a
global Playwright, the harness tries its Chromium installation first.

Start with one lock time, one pattern and four scored channel changes.
Use a fresh output directory. The harness removes old stack directories
there before each run.

```sh
npm ci --ignore-scripts
npx playwright install chromium
antenna_dir=$(mktemp -d /tmp/antenna-bench.XXXXXX)
crates/softtuner/scripts/make-broadcasts.sh "$antenna_dir/broadcasts"
cargo build --release --target-dir target -p iptv -p softtuner
antenna_bench() {
  node scripts/antenna-bench/bench.mjs "$@" \
    --iptv target/release/iptv --softtuner target/release/softtuner \
    --streams "$antenna_dir/broadcasts"
}
antenna_bench zap --patterns surf --lock-ms 0 --n 4 --out "$antenna_dir/zap-short"
```

For the full runs, use the same shell and separate output directories.

```sh
antenna_bench zap     --out "$antenna_dir/zap"
antenna_bench record  --out "$antenna_dir/record"
antenna_bench picture --out "$antenna_dir/picture"
```

Each run prints a table and writes `result.json` with measurements, run
settings, binary hash prefixes and machine facts. Stack logs sit beside it.
Use `--help` for options. `--target xtream` feeds the same streams through
softtuner's Xtream path for a build without tuner support. When comparing
builds, keep `--plan-seed`, input streams and plan settings fixed.

To compare two **zap** runs, pass their `result.json` files to
[report.mjs](report.mjs). It prints a Markdown table with separate results
for warm and cold channels and for samples taken under low background load.

```sh
node scripts/antenna-bench/report.mjs "$antenna_dir/zap-short/result.json" "$antenna_dir/zap/result.json"
```

<details>
<summary>Which part of the antenna path does each measure cover?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  clips[("Generated broadcasts")] --> soft["softtuner"]
  soft --> iptv["Real IPTV service"]
  iptv --> zap["Channel changes"]
  iptv --> record["Recording windows"]
  iptv --> picture["Picture checks"]
  zap --> timing["Measure when the new channel appears"]
  record --> missed["Find missing seconds"]
  classDef source fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class clips,soft source
  class iptv gateway
  class zap,record,picture request
  class timing,missed service
```

</details>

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
  count of shown pictures must have stood too. The page waits out the dwell,
  then extends a short stay up to ten seconds from the first frame to check
  motion. If the stay ends without steady motion, only the steady score takes
  the timeout penalty.
- `freezes`: stops of 250 ms or more after that, with when and how long.
  `before_steady` splits the wait before it. `timeline` keeps every sample both
  come from. `moving_ms` and `frozen_ms` are the older figures from callbacks
  alone; they overstate.
- **Failures count.** A failed grant, a timeout (`--timeout-ms`, default 30 s),
  another channel's picture, an unrecognisable first picture (blank, torn or
  ambiguous) or a stale first picture costs the timeout for both first-frame
  and steady scores. The report counts each fault. Percentiles interpolate
  linearly.
- `behind_live_s` gives the first picture's age against the wall clock, modulo
  the broadcast loop (about 64 s for the made-up streams). A picture 66 s old
  reads as about 2 s old. When two moments fit alike, `or_behind_live_s` holds
  the other age. Either reading over 5 s counts as stale, except one within
  the final second of a known loop, which can mean just ahead of live.
- A frame under a card laid over the video ("Reconnecting") is not a first
  frame. `frames_under_a_cover` counts them.
- **Whose picture it is.** `identify.py` matches pixels against every frame
  of every stream on the air. It checks the first visible frame, the next
  callback more than 700 ms later if available, and the picture on leaving
  if the video is still connected. Any `wrong` match fails the change.
  Otherwise the first match decides between `right`, `unsure` (two streams
  fit alike) and `unknown` (nothing fits).

Patterns come from a seeded generator (`lib/plan.mjs`): `surf` (channel up or
down, runs of 2 to 6 presses), `flip` (back to the previous channel, a new pair
every 4 to 8 changes), `random` (a guide pick) and `mix`: 50% surf, 30% random,
20% flip. The mix is a judgement (a short antenna lineup is mostly surfed), not
taken from viewing data. The dwell starts at the first frame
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
the tuner's log, whether the clicked channel was. The default lineup has at
least 24 channels. With six channels and four tuners most random picks would
be ready by luck.

The files are spread over the channel numbers in turn, so some channels replay
the same file. Each viewer needs at least four channels. Give each viewer
at least two distinct files so the plan can avoid changes between pictures
that cannot be told apart.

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
*Missing* is every carried picture that is absent from the file, bit for bit.
If `/play` fails, `missing_s` counts the whole carried window as missing.
The diagnostic `missing_if_file_were_played_s` can then check only a single
`recordings/<id>.ts` file. It misses `recordings/<id>/part-0001.ts` and
other numbered parts, so a full loss there does not prove the parts are
empty. A recorder that re-encodes cannot be judged this way. Every picture
would count as missing.

## picture

For each distinct stream: frame rate sent and shown (the browser's own
count, `getVideoPlaybackQuality`, total less dropped, over the wall clock; the
frame-callback rate beside it reads low when the page is busy), how many pictures a
second differ from the one before, the comb metric (`picture.py` defines it)
of what the browser showed next to the same number for the source woven and for
the source deinterlaced, channels sent and speakers that carry sound in the
browser, and the caption cues that reached a text track.

## Sealed runs

A grader can withhold `--plan-seed` and `--streams` before a run. Supply
single-program `.ts` files with PCR and MPEG-2, H.264 or HEVC video.
`picture` also requires an audio stream in each source. `N.M` in a file
name supplies its initial channel number. For `record`, avoid exact repeats
of a picture. Long black or still passages can only be placed by their
neighbours.

## What to keep in mind

- The service, ffmpeg, Chromium and the tuner share one machine. Chromium
  decodes and paints in software. Zap samples and completed benchmark jobs in
  `record` carry `own_cpu_cores` (the harness and its children),
  `other_cpu_cores` (other processes) and `load1` (one-minute load average).
  Picture rows omit them. Rerun a cell disturbed by other processes.
- Quiet pauses are off by default. For one zap viewer without recordings,
  `--quiet-cores 1.5` stops playback after a scored change if other programs
  used more than 1.5 cores and at least two samples exist. The harness waits
  for two quiet readings within the remaining `--quiet-wait-s` budget (600 s
  per cell by default). It replays the last two channels unscored (`resumed`)
  to avoid giving the service extra preparation time on the next change.
- Not in the path: the real gateway (a small proxy stands in for it), TLS, the
  tunnel, a real network, a real tuner.
- softtuner sends in real time from the first byte. An Xtream provider usually
  sends a burst on connect, so `--target xtream` says how a build copes with a
  real-time source, not how it does with a provider.

Use `rescore.mjs` after changing `identify.py` or the scoring rules. It needs
a **single-cell zap run** (one viewer, one pattern, one lock time), its
`identify.in.json` screenshots and the original streams. It preserves the first
result in `result.first.json` and updates `result.json`. The short run above fits.

```sh
node scripts/antenna-bench/rescore.mjs --streams "$antenna_dir/broadcasts" "$antenna_dir/zap-short"
```

## Tests

The 480i test writes frame numbers onto a synthetic broadcast. Check the
FFmpeg build on `PATH` first. If the first command prints no `drawtext` row,
select a build with that filter before running the identification test.

```sh
ffmpeg -hide_banner -filters | grep drawtext
node --test scripts/antenna-bench/test.mjs scripts/antenna-bench/test_motion.mjs
python3 scripts/antenna-bench/test_identify.py
python3 scripts/antenna-bench/test_judge.py
```
