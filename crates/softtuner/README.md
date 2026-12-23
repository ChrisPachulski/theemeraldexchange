# softtuner

A software tuner for development and tests. It answers the published
HDHomeRun HTTP interface (plus a minimal Xtream live path), replays recorded
MPEG-TS files as endless real-time broadcasts, and injects scripted faults, so
antenna-TV support can be exercised without hardware.

It is a test tool. It is never deployed, it tunes nothing real, and the
broadcasts `scripts/make-broadcasts.sh` makes are made-up test patterns: they
are for finding bugs, never a quality score.

## Quick start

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

# 3. Use it like the device.
curl http://127.0.0.1:18080/discover.json
curl http://127.0.0.1:18080/lineup.json
ffprobe http://127.0.0.1:15004/auto/v5.1
```

`softtuner --help` lists the flags. `--config tuner.json` takes everything
from a file instead; flags override it.

From another crate's tests:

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

`softtuner::synth::build(&Spec::default())` returns a tiny valid transport
stream (not decodable video: each frame carries its frame number) for tests
that must not need ffmpeg or a media file.

## What it serves

HTTP port (`http_port`; a real device uses 80):

| Request | Answer |
| --- | --- |
| `GET /discover.json` | `FriendlyName`, `ModelNumber`, `FirmwareName`, `FirmwareVersion`, `DeviceID`, `DeviceAuth`, `BaseURL`, `LineupURL`, `TunerCount` |
| `GET /lineup.json` | one entry per channel: `GuideNumber`, `GuideName`, `VideoCodec`, `AudioCodec`, `URL`, `HD: 1` when HD, `DRM: 1` when protected |
| `GET /lineup_status.json` | idle: `ScanInProgress: 0`, `ScanPossible`, `Source`, `SourceList`; scanning: `ScanInProgress: 1`, `Progress`, `Found` |
| `POST /lineup.post?scan=start` / `scan=abort` | starts or stops a simulated scan lasting `scan_seconds` (the lineup itself does not change) |
| `GET /status.json` | one object per tuner; a busy one adds `VctNumber`, `VctName`, `Frequency`, signal percentages, `TargetIP` |
| `GET /player_api.php?username=&password=[&action=]` | Xtream: `user_info` + `server_info`; `get_live_categories`; `get_live_streams` (DRM entries left out); any other action `[]`; wrong credentials `{"user_info":{"auth":0}}` |
| `GET /live/<user>/<pass>/<id>.ts` | Xtream live stream of channel `<id>` (1-based position in the channel list). Same replay and fault engine, no tuner limit. 401 wrong credentials, 403 DRM entry, 404 unknown id |

Stream port (`stream_port`; a real device uses 5004):

| Request | Answer |
| --- | --- |
| `GET /auto/v<GuideNumber>[?duration=<secs>]` | endless `video/mpeg` on the lowest free tuner |
| `GET /tuner<N>/v<GuideNumber>` | the same on tuner N |
| `GET /auto/ch<Hz>` | everything on one frequency, on one tuner: each channel with that `frequency` and a `program`, PIDs moved apart, with a PAT, a PMT each and a virtual channel table. 404 when there is none. See `whole_frequency` |
| all tuners (or tuner N) busy | 503 with `X-HDHomeRun-Error: 805 All Tuners In Use` |
| a `drm` channel | 403 with `X-HDHomeRun-Error: 811 Content Protection Required`; it never takes a tuner and never streams |
| unknown channel, tuner or path | 404 |

A tuner is freed when its client disconnects (noticed during silence too).

UDP (`discovery_port`, default 65001): a discover request (type 2, device type
tuner or wildcard, device id ours or wildcard, valid CRC) gets a discover reply
(type 3) with device type, device id, tuner count, base URL and lineup URL.
If the port cannot be bound the tuner logs it and runs without discovery.

## How replay works

- Each channel's file is indexed once: packet due times come from its PCR, and
  one loop lasts a whole number of video frames (from the video PTS), so
  pictures stay evenly spaced across the loop point.
- It is a broadcast, not a file download. A viewer joins at "now": position =
  (wall clock − `epoch_unix_ms`) modulo the loop length, at whatever packet is
  on air, not at the start of the file and not at a keyframe. Two viewers of
  one channel get the same packets with the same timestamps.
- Timestamps keep rising for ever: PCR, PTS and DTS get a running offset of
  one loop length per loop (wrapping at 2^33 like any broadcast), and each
  PID's continuity counter runs on across the seam.
- Packets go out in real time in writes of at most 7 packets (1316 bytes) with
  `TCP_NODELAY`. A client more than a second behind has what it missed thrown
  away, as a tuner would, and that is logged as `overrun`.
- If a file's mux runs a little past its last frame's worth of time (ffmpeg's
  does, by tens of milliseconds), the packet schedule and the PCR are squeezed
  by that much so that no packet is cut and the PCR never steps back.
  Startup prints the figure per channel. A file whose mux and pictures
  disagree by more than 100 ms loops on its PCR instead.

`"join": "file_start"` makes every viewer start at the file's first packet.
It exists so a test can compare bytes between runs; it is not how a tuner behaves.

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

Every key is optional except that a channel needs `guide_number`,
`guide_name` and (unless `drm`) `file`. Relative `file` paths resolve against
the config file's folder. Unknown keys are refused. Other keys:
`advertise_host` (host put in handed-out URLs; default is the request's Host),
`friendly_name`, `model_number`, `join` (`live` | `file_start`),
`epoch_unix_ms` (the broadcast's time zero, default 0), `timestamp_offset_seconds`
(added to every timestamp, e.g. to sit just below the 26.5 h wrap), and per
channel `frequency` (what status.json reports). Channels of one `frequency`
that each have a `program` (their programme number, 1 to 100) are one broadcast
for `/auto/ch<Hz>`; a `drm` channel among them is announced there as protected
and none of it is sent. `whole_frequency` says what that request does: `all`
(default), `first_only` (one programme, like `/auto/v`) or `refuse` (404). What
a real device does is not known, nor how real channels are grouped: name the
grouping with any result. Ports of 0 mean "any free
port"; `discovery_port: null` turns discovery off.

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
| `at` | when it starts, seconds (default 0) |
| `clock` | what `at` counts from: `tuner` (default; since the tuner started, so it hits every viewer at the same moment) or `stream` (since each stream connected) |
| `channel` | guide number it applies to; leave out for every channel |

and its own keys:

| Type | Keys | What a client sees |
| --- | --- | --- |
| `packet_loss` | `fraction` (0–1], `burst` (packets lost in a row, default 1), `duration` (default: for good) | whole TS packets missing: continuity-counter breaks, corrupt pictures and sound |
| `slow_lock` | `delay_ms`, `headers_first` (default false), on the tuner clock `duration` | nothing at all, not even the status line, for `delay_ms` after connecting (with `headers_first` the 200 comes at once and only the stream waits). The tuner is held meanwhile. On the tuner clock it applies to connects inside `at`..`at+duration`; on the stream clock to every connect |
| `clock_jump` | `seconds` (negative jumps back) | PCR, PTS and DTS all step by `seconds` at `at` and stay shifted; the pictures are untouched and nothing signals the discontinuity |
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

An `interval` covers a stretch of one connection in one state; a connection's
intervals tile its life with no hole and no overlap.

| `state` | Meaning |
| --- | --- |
| `carried` | the channel's packets were going out in real time, untouched |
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

`scripts/make-broadcasts.sh <outdir>` writes four transport streams, 64.064 s
each (1920 frames at 29.97: the shortest run near a minute that is also a
whole number of AC-3 frames, so picture and sound both loop without a gap;
`FRAMES=1800` gives 60.06 s with a sound seam a few milliseconds off):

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
speaker, and CEA-608 captions (CC1, a numbered roll-up line every 64 frames)
as A/53 picture user data. ffmpeg 6.1 cannot originate A/53 captions, so the
script writes that user data into the MPEG-2 pictures with python3; the H.264
channel inherits it through ffmpeg's MPEG-2 decoder and libx264's `-a53cc`.
