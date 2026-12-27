# softtuner

A software tuner for development and tests. It answers the published
HDHomeRun HTTP interface (plus a minimal Xtream live path), replays recorded
MPEG-TS files as endless real-time broadcasts, and injects scripted faults, so
antenna-TV support can be exercised without hardware.

It is a test tool. It is never deployed, it tunes nothing real, and the
broadcasts `scripts/make-broadcasts.sh` makes are made-up test patterns: they
are for finding bugs, never a quality score.

## Quick start

Run from the repository root on Unix with [Rust 1.96](../../rust-toolchain.toml).
For the broadcasts, install Python 3 and FFmpeg with `drawtext`, `libx264`,
MPEG-2 video and AC-3 support. The script also uses Bash and `awk`.

```sh
# 1. Make the test broadcasts (ffmpeg 6.1 + python3; ~1.5 min, ~365 MB). Do not commit them.
crates/softtuner/scripts/make-broadcasts.sh /tmp/broadcasts

# 2. Run the tuner.
cargo run --release -p softtuner -- --tuners 2 --http-port 18080 --stream-port 15004 \
  --channel "5.1=TEST-5.1=/tmp/broadcasts/ch5.1-1080i-mpeg2.ts=MPEG2=AC3=hd" \
  --channel "7.1=TEST-7.1=/tmp/broadcasts/ch7.1-720p-mpeg2.ts=MPEG2=AC3=hd" \
  --channel "9.2=TEST-9.2=/tmp/broadcasts/ch9.2-480i-mpeg2.ts=MPEG2=AC3=sd" \
  --channel "11.1=TEST-11.1=/tmp/broadcasts/ch11.1-1080i-h264.ts=H264=AC3=hd" \
  --log /tmp/softtuner-truth.jsonl
```

Leave the tuner running. In a second terminal, check discovery, the lineup
and the stream for channel 5.1. The last command requests a 10-second stream.

```sh
curl http://127.0.0.1:18080/discover.json
curl http://127.0.0.1:18080/lineup.json
ffprobe 'http://127.0.0.1:15004/auto/v5.1?duration=10'
```

Run `cargo run -p softtuner -- --help` to list the flags. The CLI needs at
least one channel. It loads `--config tuner.json` first. Each `--channel`
adds an entry, `--faults` replaces the fault plan and other flags override
the corresponding settings ([CLI parser](src/main.rs)).

For a quick check without generating broadcasts, run
`cargo test -p softtuner --test tuner the_readme_examples_are_valid`.
[This test](tests/tuner.rs) reads the config, plan and log below.

In another crate's async test, pass the path of your transport stream as `path_to_ts`.

```rust
let handle = softtuner::Tuner::start(softtuner::Config {
    channels: vec![softtuner::Channel::new("5.1", "TEST-HD", path_to_ts)],
    discovery_port: None,
    ..Default::default()                      // ports 0 = any free port
}).await?;
let lineup = format!("{}/lineup.json", handle.http_base());
let stream = handle.stream_url("5.1");        // http://127.0.0.1:<port>/auto/v5.1
// ... run the code under test ...
let carried_ms = handle.ground_truth().millis("5.1", softtuner::State::Carried);
handle.shutdown().await;
```

`softtuner::synth::build(&softtuner::synth::Spec::default())` returns a tiny
transport stream for tests that run without FFmpeg or a media file. Each frame
carries its frame number in place of decodable video.

## What it serves

HTTP port (`http_port`; a real device uses 80):

| Request | Answer |
| --- | --- |
| `GET /discover.json` | `FriendlyName`, `ModelNumber`, `FirmwareName`, `FirmwareVersion`, `DeviceID`, `DeviceAuth`, `BaseURL`, `LineupURL`, `TunerCount` |
| `GET /lineup.json` | one entry per channel: `GuideNumber`, `GuideName`, `VideoCodec`, `AudioCodec`, `URL`, `HD: 1` when HD, `DRM: 1` when protected |
| `GET /lineup_status.json` | idle: `ScanInProgress: 0`, `ScanPossible`, `Source`, `SourceList`; scanning: `ScanInProgress: 1`, `Progress`, `Found` |
| `POST /lineup.post?scan=start` / `scan=abort` | starts or stops a simulated scan lasting `scan_seconds` (the lineup itself does not change) |
| `GET /status.json` | One object per tuner with `Resource`. A busy tuner adds `Frequency`, `SignalStrengthPercent`, `SignalQualityPercent`, `SymbolQualityPercent` and `TargetIP`. Only a channel tune adds `VctNumber` and `VctName`. |
| `GET /player_api.php?username=&password=[&action=]` | Xtream: `user_info` + `server_info`; `get_live_categories`; `get_live_streams` (DRM entries left out); any other action `[]`; wrong credentials `{"user_info":{"auth":0}}` |
| `GET /live/<user>/<pass>/<id>.ts` | Xtream live stream of channel `<id>` (1-based position in the channel list). Same replay and fault engine, no tuner limit. 401 wrong credentials, 403 DRM entry, 404 unknown id |

Stream port (`stream_port`; a real device uses 5004):

| Request | Answer |
| --- | --- |
| `GET /auto/v<GuideNumber>[?duration=<secs>]` | `video/mpeg` on the lowest free tuner, endless unless `duration` is positive |
| `GET /tuner<N>/v<GuideNumber>` | the same on tuner N |
| `GET /auto/ch<Hz>` | One tuner carries the clear programmes on that frequency. The default multiplex separates PIDs and includes a PAT, a PMT per programme and a virtual channel table. Returns 404 if there is no clear programme or `whole_frequency` is `refuse`. |
| all tuners (or tuner N) busy | 503 with `X-HDHomeRun-Error: 805 All Tuners In Use` |
| a `drm` channel | 403 with `X-HDHomeRun-Error: 811 Content Protection Required`; it never takes a tuner and never streams |
| unknown channel, tuner or path | 404 |

A tuner is freed when its client disconnects (noticed during silence too).

UDP (`discovery_port`, default 65001): a discover request (type 2, device type
tuner or wildcard, device id ours or wildcard, valid CRC) gets a discover reply
(type 3) with device type, device id, tuner count, base URL and lineup URL.
If the port cannot be bound the tuner logs it and runs without discovery.

## How replay works

- Each channel's file is indexed once. Packet due times come from its PCR.
  The [indexer](src/media.rs) needs at least two PCRs on one PID. It uses
  video PTS for a whole-frame loop when it can determine the frame spacing,
  the PCR clock is continuous and the durations differ by **less than 100 ms**.
  Otherwise it uses the PCR duration.
- It is a broadcast, not a file download. A viewer joins at "now": position =
  (wall clock − `epoch_unix_ms`) modulo the loop length, at whatever packet is
  on air, not at the start of the file and not at a keyframe. Two viewers of
  one channel get the same packets with the same timestamps.
- Timestamps keep rising for ever: PCR, PTS and DTS get a running offset of
  one loop length per loop (wrapping at 2^33 like any broadcast), and each
  PID's continuity counter runs on across the seam.
- The server uses `TCP_NODELAY`. A [single programme](src/replay.rs) sends at
  most 7 packets (1316 bytes) per write. A [whole frequency](src/whole.rs)
  can send more when it prepends tables. A client more than one second behind
  skips the missed packets. The log records this as `overrun`.
- If a file's mux runs a little past its last frame's worth of time (ffmpeg's
  does, by tens of milliseconds), the packet schedule and the PCR are squeezed
  by that much so that no packet is cut and the PCR never steps back.
  Startup prints the figure per channel.

`"join": "file_start"` makes every viewer start at the file's first packet.
It exists so a test can compare bytes between runs; it is not how a tuner behaves.

<details>
<summary>Why two viewers join the same broadcast at the same instant</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  ts[("Looping transport stream")] --> pcr["Index the PCR clock"]
  pcr --> pts{"Usable video frame timing?"}
  pts -->|"Yes"| frames["Use the whole-frame loop"]
  pts -->|"No"| fallback["Use the PCR duration"]
  frames --> at{{"Map wall time to a packet"}}
  fallback --> at
  epoch["epoch_unix_ms"] --> at
  at --> shift["Advance timestamps across loops"]
  shift --> viewers["Viewers tuned to this channel"]
  classDef source fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  class ts,epoch source
  class pts decision
  class pcr,frames,fallback service
  class at,shift,viewers gateway
```

</details>

## Config file

```json
{
  "bind": "127.0.0.1",
  "http_port": 18080,
  "stream_port": 15004,
  "discovery_port": 65001,
  "tuner_count": 2,
  "device_id": "50F7C0DE",
  "scan_seconds": 10,
  "channels": [
    {"guide_number": "5.1", "guide_name": "TEST-5.1", "file": "ch5.1-1080i-mpeg2.ts",
     "video_codec": "MPEG2", "audio_codec": "AC3", "hd": true, "drm": false},
    {"guide_number": "9.2", "guide_name": "TEST-9.2", "file": "ch9.2-480i-mpeg2.ts",
     "video_codec": "MPEG2", "audio_codec": "AC3", "hd": false},
    {"guide_number": "13.1", "guide_name": "TEST-DRM", "drm": true}
  ],
  "xtream": {"username": "softtuner", "password": "softtuner"},
  "log": "/tmp/softtuner-truth.jsonl",
  "faults": {"seed": 42, "faults": []}
}
```

[Config validation](src/config.rs) rejects unknown keys. Top-level settings have defaults.

- **Channels.** Give each entry a unique `guide_number` (digits and dots),
  a `guide_name` and a `file` unless it has `drm: true`. Relative file paths
  in JSON resolve from the config file's folder. JSON defaults to SD, while
  `--channel` defaults to HD.
- **Xtream.** Omit `xtream` to use the test defaults shown above. If you supply
  it, include both `username` and `password`.
- **Device.** Set `tuner_count` from 1 to 16, `device_id` to eight hex digits
  and `scan_seconds` to zero or more. You can set `friendly_name` and `model_number`.
  Port 0 picks a free port. `discovery_port: null` disables UDP discovery.
  `advertise_host` overrides the request's Host in the URLs the tuner returns.
- **Time.** Set `join` to `live` or `file_start`. The broadcast starts at
  `epoch_unix_ms` (default 0). Use `timestamp_offset_seconds` to put the
  timestamps just below the 26.5 h wrap.
- **Frequency.** `frequency` sets the Hz reported in `status.json`. To include a
  channel in `/auto/ch<Hz>`, give it a `program` number from 1 to 100, unique on
  that frequency. In `whole_frequency: "all"` (default), protected programmes
  appear in the tables but carry no media. `first_only` sends the first clear
  programme like `/auto/v`. `refuse` returns 404. Real device behaviour and
  grouping are unknown, so report the grouping and mode with any results.

## Fault plan

A plan is `{"seed": <u64>, "faults": [ ... ]}`, given as `faults` in the
config or as its own file with `--faults plan.json`. It is deterministic:
nothing in it reads a random source, and the loss pattern is a pure function
of the seed, the fault's position in the list, the channel and the packet's
place in the broadcast.

Every entry has:

| Key | Meaning |
| --- | --- |
| `type` | `packet_loss`, `slow_lock`, `clock_jump`, `stall`, `network_pull`, `http_error`, `die` |
| `at` | Start time in seconds, zero or greater (default 0). `die` requires a value above zero. |
| `clock` | what `at` counts from: `tuner` (default; since the tuner started, so it hits every viewer at the same moment) or `stream` (since each stream connected) |
| `channel` | guide number it applies to; leave out for every channel |

[Fault validation](src/fault.rs) requires a positive `duration` in seconds for
`stall`, `network_pull` and `http_error`. Any supplied `duration` must be positive.

| Type | Keys | What a client sees |
| --- | --- | --- |
| `packet_loss` | `0 < fraction ≤ 1`, `burst` (1–10,000 packets in a row, default 1), optional `duration` (indefinite by default) | Missing TS packets break continuity counters and can corrupt pictures and sound. |
| `slow_lock` | `delay_ms`, `headers_first` (default false), optional `duration` on the tuner clock | Holds the tuner for `delay_ms` before the first byte. With `headers_first`, the 200 arrives immediately. Tuner time applies to connections from `at` until `at + duration` or indefinitely if omitted. Stream time applies to every connection and requires `at` zero or omitted and no `duration`. |
| `clock_jump` | nonzero `seconds` (negative jumps back) | PCR, PTS and DTS all step by `seconds` at `at` and stay shifted. The pictures are untouched and nothing signals the discontinuity. |
| `stall` | `duration`, `resume`: `skip` (default) or `continue` | no bytes for `duration`, socket open. `skip`: the broadcast went on, so the stream resumes at "now" and its clock has leapt. `continue`: it resumes where it stopped, now late |
| `network_pull` | `duration`, `mode`: `timeout` (default) or `reset` | every stream is reset (TCP RST) at `at`. Until it ends new connections are accepted and never answered (`timeout`) or reset at once (`reset`), on both ports; discovery is silent |
| `http_error` | `duration`, `status` (default 503) | every request (or, with `channel`, every tune of that channel) gets a plain `status` with no `X-HDHomeRun-Error` |
| `die` | library only: `restart_after` | the binary exits abruptly with code 86. In the library the tuner resets every connection and closes its ports; with `restart_after` it comes back on the same ports that many seconds later. `Handle::kill()` and `Handle::restart()` are the same hook by hand. It fires once |

`network_pull`, `http_error` and `die` run on the tuner clock only;
`network_pull` and `die` take no `channel`.

Example: a rough two minutes on 5.1, a dead network at one minute, and the
process gone at two.

```json
{
  "seed": 42,
  "faults": [
    {"type": "slow_lock",    "clock": "stream", "delay_ms": 4000, "channel": "5.1"},
    {"type": "packet_loss",  "at": 15, "duration": 10, "fraction": 0.02, "burst": 20, "channel": "5.1"},
    {"type": "stall",        "at": 30, "duration": 8, "channel": "5.1"},
    {"type": "clock_jump",   "at": 45, "seconds": -3600},
    {"type": "http_error",   "at": 50, "duration": 5},
    {"type": "network_pull", "at": 60, "duration": 20, "mode": "timeout"},
    {"type": "die",          "at": 120}
  ]
}
```

What the faults cannot do: a pulled network here still completes the TCP
handshake (the process cannot drop SYNs), and a `die` closes sockets the way a
killed process does (the peer sees a reset, not silence).

## Ground truth

The tuner records what it really put on each socket. In the library:
`handle.ground_truth()` gives `events()`, `intervals()` (open ones end now) and
`millis(channel, state)`; `truth::covered_millis` counts time during which at
least one connection had the channel in a state. The binary appends the same
events to `--log` as JSON lines:

```json
{"event":"tuner_start","unix_ms":1797982828622,"http_port":18080,"stream_port":15004,"tuner_count":2,"channels":["5.1","9.2"]}
{"event":"connect","unix_ms":1797982830027,"conn":1,"channel":"5.1","via":"hdhr","tuner":0,"peer":"127.0.0.1:44316"}
{"event":"interval","conn":1,"channel":"5.1","via":"hdhr","tuner":0,"state":"carried","start_unix_ms":1797982830027,"end_unix_ms":1797982845027,"packets_sent":179540,"packets_dropped":0}
{"event":"interval","conn":1,"channel":"5.1","via":"hdhr","tuner":0,"state":"degraded","fault":"packet_loss","start_unix_ms":1797982845027,"end_unix_ms":1797982855027,"packets_sent":117400,"packets_dropped":2290}
{"event":"disconnect","unix_ms":1797982890027,"conn":1,"reason":"client_closed"}
```

An `interval` covers a stretch of one connection in one state. The log above
shows selected events. In a full log the intervals cover the connection with
no gap or overlap. A whole-frequency connection uses `via: "whole"` and
`channel: "ch<Hz>"`. Its `packets_sent` includes the tables inserted into
the multiplex.

| `state` | Meaning |
| --- | --- |
| `carried` | Packets went out in real time without a packet-loss window. A `clock_jump` can still shift their timestamps. |
| `degraded` | packets were going out with a `packet_loss` window open (`packets_dropped` says how many were withheld) |
| `silent` | nothing was sent though the socket was open; `fault` is `slow_lock` or `stall` |
| `overrun` | the client read too slowly and what was due was discarded |

"Minutes the signal carried" on a channel is the sum of its `carried`
intervals. Other events: `rejected` (805, 811, http_error, with the status),
`fault` (a `clock_jump` on a connection with its `seconds`; `network_pull` and
`http_error` `start`/`end`; `die`), `tuner_stop`, `tuner_restart`.
`disconnect.reason` is `client_closed`, `duration_reached`, `network_pull`,
`tuner_killed`, `tuner_stopped` or `read_error`. Times are Unix milliseconds
on the tuner's clock. On `die` the binary closes the open intervals and writes
them before it exits.

## The made-up broadcasts

By default `scripts/make-broadcasts.sh <outdir>` writes four transport streams, 64.064 s
each (1920 frames at 29.97 fps or 3840 at 59.94 fps). This is the shortest
run near a minute with a whole number of AC-3 frames, so picture and sound
both loop without a gap. `FRAMES=1800` gives 60.06 s with a sound seam a few
milliseconds off. `SUBCHANNELS=1` adds 5.2 and 7.2 with 480i video and 64 kb/s
stereo sound.

| File | Picture | Sound |
| --- | --- | --- |
| `ch5.1-1080i-mpeg2.ts` | 1920x1080 interlaced 29.97 (top field first) MPEG-2, GOP 15, 18 Mb/s constant-rate mux | AC-3 5.1, 384 kb/s |
| `ch7.1-720p-mpeg2.ts` | 1280x720 progressive 59.94 MPEG-2, GOP 30, 13 Mb/s mux | AC-3 5.1, 384 kb/s |
| `ch9.2-480i-mpeg2.ts` | 704x480 interlaced 29.97, 4:3, MPEG-2, 4.5 Mb/s mux | AC-3 stereo, 192 kb/s |
| `ch11.1-1080i-h264.ts` | 1920x1080 interlaced 29.97 H.264 High, 10 Mb/s mux | AC-3 5.1, 384 kb/s |

The interlaced ones are true interlace: a 59.94 fps source whose whole picture
scrolls sideways every field, woven into frames and encoded field-aware. Each
has a burned-in label, frame number and timecode (and, when interlaced, a
per-field number drawn before weaving), a different steady tone in every
speaker, and CEA-608 captions as A/53 picture user data. The [script](scripts/make-broadcasts.sh)
starts a numbered CC1 roll-up line every 64 caption slots. That is 64 interlaced
frames or 128 progressive frames. FFmpeg 6.1 cannot originate A/53 captions,
so Python 3 writes that user data into the MPEG-2 pictures. The H.264 channel
inherits it through FFmpeg's MPEG-2 decoder and libx264's `-a53cc`.
