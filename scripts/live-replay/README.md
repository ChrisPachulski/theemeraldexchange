# live-replay: a replay rig for bad live feeds

The live-TV engine (`crates/iptv`) carries many one-incident fixes, each for a
fault in some upstream feed. This folder lets a fault be kept as a file and
played back at will, so a change to channel start can be shown not to bring a
stall back. Nothing here changes the engine.

Use Python 3.9+ from the repository root. The scripts use the standard library.
`origin.py` and `record.py` need only Python. Put ffmpeg on `PATH` for the
engine probe and sweep, and ffprobe for segment checks. Synthetic video needs
both tools, with `libx264` for H.264 and `libx265` for HEVC.

First, compare a clean feed with a timestamp wrap. Use a fresh directory
outside any Git checkout. The sweep replaces each stream's work directory.

```sh
replay_dir=$(mktemp -d /tmp/live-replay.XXXXXX)
python3 scripts/live-replay/synth.py --set dev --seed A --only clean_gop1,pts_wrap --out "$replay_dir/dev"
python3 scripts/live-replay/sweep.py --set "$replay_dir/dev" --out "$replay_dir/sweep" --seconds 50
```

Look for `ok` from the generator for both captures. The sweep prints a row per
stream and saves `101.json` and `104.json` under `$replay_dir/sweep`. The
examples below reuse the same shell variable.

| file | what it does |
| --- | --- |
| `synth.py` | builds one capture per fault class from test video (`--set dev\|sealed --seed S --out DIR`) |
| `origin.py` | serves captures on 127.0.0.1 at the URL shape the engine dials |
| `record.py` | records a short window of one real feed into a capture |
| `score.py` | watches an HLS playlist like a simple player; reports start time, stalls, decode health |
| `engine_ffmpeg.py` | runs a single ffmpeg probe and classifies selected stderr messages |
| `sweep.py` | origin + `engine_ffmpeg.py` + `score.py` over a whole set, one line per capture |
| `tslib.py`, `capture.py` | MPEG-TS surgery and the capture format |

<details>
<summary>How does one saved fault become a repeatable test?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  synthetic["synth.py"] --> capture[("Capture and timing data")]
  real["Authorized feed"] -.->|"record.py"| capture
  capture --> origin["origin.py"]
  origin --> ffmpeg["Run the FFmpeg probe"]
  ffmpeg --> client["HLS media playlist"]
  client --> watch["Model starts and stalls with score.py"]
  classDef source fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class synthetic,real,capture source
  class origin,client gateway
  class ffmpeg,watch service
```

</details>

## Capture format (`live-replay-capture/1`)

A capture is a directory with three files.

- `feed.ts` holds the captured body bytes for a successful response. Error
  bodies are discarded. Real feeds can lack 188-byte packet alignment.
- `timing.jsonl`: one JSON object per socket read, in order:
  `{"t_ms": 1532.118, "off": 262144, "len": 4136}`. `t_ms` is the monotonic
  arrival time in milliseconds since the first body read began, `off` the byte
  offset in `feed.ts`, `len` the bytes that read returned. Offsets are
  contiguous and cover the file. Pauses and bursts are simply gaps and big
  reads. The last line has `"len": 0` and marks when the recording ended (the
  close, the moment silence was declared half-open, or the cut).
- `meta.json`:

  | key | meaning |
  | --- | --- |
  | `format` | `live-replay-capture/1` |
  | `label` | free text typed by whoever made it; never a URL or a login |
  | `source` | `synthetic` or `recorded` |
  | `duration_s`, `end_ms`, `bytes` | length of the recording |
  | `faults` | fault tags, e.g. `["pts-wrap"]`; empty for a clean feed |
  | `response` | `{"status": 200, "headers": {...}}`; headers limited to `capture.KEPT_HEADERS` |
  | `end` | `closed` (upstream closed the socket), `half-open` (bytes stopped, socket stayed open), `cut` (we stopped while it was still flowing) |
  | `stream_id` | suggested id at the origin (synthetic sets) |
  | `synth`, `verification`, `ts` | synthetic only: the parameters used and the evidence that the fault is really in the bytes |
  | `source_hash`, `feed_sha256`, `recorded_at`, `redirects`, `error` | recorded only; `source_hash` is a keyed hash of the URL, `error` an exception class name |

A set (what `synth.py` writes) is a directory of captures plus
`manifest.json`: `{"streams": {"104": {"dir": "pts_wrap", "label": ..., "faults": [...]}}}`.

## Make captures

```sh
python3 scripts/live-replay/synth.py --set dev --seed A --out "$replay_dir/dev"
python3 scripts/live-replay/synth.py --set sealed --seed B --out "$replay_dir/sealed"
python3 scripts/live-replay/synth.py --list
```

Both sets use the same 26 class names and stream IDs. Without `libx265`, the
generator skips IDs 111 and 112. Each class seeds its own generator from the
set name, seed and class name. This fixes the random choices (fault timing
and size, GOP, picture size, frame rate, audio codec and length). Some values
are fixed by the class, so both sets can share them. Use
`--only clean_gop1,pts_wrap` to rebuild selected classes by name. A failed
self-check gives a nonzero exit. Captures must stay outside a Git checkout.

| id | class | fault | made by |
| --- | --- | --- | --- |
| 101, 102 | `clean_gop1`, `clean_gop2` | none; 1 s and 2 s GOP | ffmpeg |
| 103 | `irregular_gop` | keyframes 0.5 to 3.7 s apart | ffmpeg `-force_key_frames` |
| 104 | `pts_wrap` | PCR/PTS/DTS pass 2^33 mid-stream | timestamp shift |
| 105 to 108 | `jump_forward`, `jump_backward`, `..._hours` | clock steps by seconds to minutes, or by more than an hour | timestamp shift from one packet on |
| 109 | `clock_storm` | clock flips back and forth several times a second | timestamp shifts |
| 110, 111 | `late_params_h264`, `late_params_hevc` | no SPS/PPS (and VPS) for the first N s | parameter-set NALs retyped as filler |
| 112 | `hevc_clean` | HEVC that declares itself at once | libx265 |
| 113 | `late_pat_pmt` | no PAT/PMT/SDT for the first N s | packets nulled |
| 114, 115 | `audio_dropout`, `audio_late_start` | audio packets missing for N s, mid-stream or from the start | audio PID nulled |
| 116 | `half_open` | bytes stop, socket stays open | truncation + `end: half-open` |
| 117 | `upstream_close` | upstream closes after N s | truncation + `end: closed` |
| 118 | `pause_burst` | N s of silence, then everything missed at once | timing only |
| 119 | `no_keyframe_start` | joins mid-GOP; first keyframe N s in | long first GOP, cut after its keyframe |
| 120 | `corrupt_packets` | dropped packets (continuity errors), flipped bits, transport-error flags | packet surgery |
| 121 | `http_error` | 4xx/5xx with no body | status only |
| 122 | `empty_close` | 200, no bytes, close | timing only |
| 123 | `burst_then_stall` | a whole window in one burst, then half-open | timing + `end: half-open` |
| 124 | `keepalive_no_media` | tables and null packets, never a frame, socket open | A/V PIDs nulled |
| 125 | `frozen_no_audio` | picture freezes and audio stops while video packets keep coming | ffmpeg `tpad` + audio PID nulled |
| 126 | `film_padded_30` | 24 fps film padded to 30 fps (every fifth frame repeated) | ffmpeg `fps` |

## Serve them

Serve a set, or use the second command to assign IDs to individual captures.
Run one command at a time. Press Ctrl-C to stop the origin.

```sh
python3 scripts/live-replay/origin.py --set "$replay_dir/dev"
python3 scripts/live-replay/origin.py --map "101=$replay_dir/dev/clean_gop1" --map "7=$replay_dir/dev/pts_wrap" --port 18080
```

The origin prints `LIVESTART_ORIGIN=http://127.0.0.1:PORT` with the actual
port. Copy that assignment into a second shell at the repository root to run
the [single-feed probe](#check-a-fault-at-the-ffmpeg-level).

- `GET /live/<user>/<pass>/<id>.ts` replays capture `<id>`; user and pass are
  accepted and ignored. The response status and content type come from the
  capture; the body is close-delimited (no length, no chunking).
- `GET /__captures` returns `{"<id>": {"label", "faults", "end", "status", "duration_s", "bytes", "source"}}`.
- By default each connection starts at the first byte and replays the same
  fault on every redial.
- `closed` closes at the scheduled end. `half-open` sends nothing more and
  keeps the socket open for `--hold` seconds (default 900) or until the client
  leaves. `cut` closes unless you pass `--loop`.
- `--loop` repeats nonempty `cut` captures. PCR/PTS/DTS advance each lap
  only for packet-aligned TS with at least two PCR samples and a nonzero
  computed clock span. Other captures repeat their original timestamps.
  Continuity counters stay unchanged and faults recur each lap.
- `--live-clock` joins at the elapsed time since the origin started. Past the
  end of a capture that is not looping, a connection gets only the ending.
- `--pace recorded` (default) uses `timing.jsonl`. `--pace realtime` uses the
  stream's PCR clock on aligned TS with at least two PCR samples and falls
  back to an even bitrate otherwise. `--pace burstN` sends the first N seconds
  at once and the rest at the recorded pace.
- One JSON line per connection open/close goes to stderr (`--quiet` stops it).

Most synthetic captures start at real-time pace. Timing faults such as
`burst_then_stall` change that schedule. Use `--pace burst8` to model a
provider sending an initial buffer. Without that burst, probing waits for
media to arrive. The fast probe uses `-analyzeduration 1M` (one second of
media). The engine’s patient probe uses `10M` (ten seconds).

## Record a real feed (owner only)

Only record a feed you are entitled to watch. Keep the URL out of shell
history. Supply it on stdin or through an existing `LIVE_REPLAY_URL` variable.

```sh
python3 scripts/live-replay/record.py --label 'news one freeze' --out ~/live-captures
```

The script connects directly with the engine's User-Agent, bypassing the
engine's egress proxy. It follows up to five redirects. The default capture
is 90 seconds (`--seconds` is clamped to 1–300). It checks a 512 MiB limit
before each read. After 15 seconds of body silence it marks the feed
`half-open` if the capture window is still open.

Keep the whole output private and outside Git. New capture directories use
mode 0700 and files use 0600. A pre-existing parent keeps its permissions.
Each capture holds the original broadcast bytes in `feed.ts`, including any
embedded service names, plus `timing.jsonl` and `meta.json`. A shared
`.hashkey` beside the captures lets `source_hash` match feeds by URL HMAC.

The recorder omits the raw URL, redirect targets and error bodies. It keeps
only headers in `capture.KEPT_HEADERS`. Keep hosts and logins out of labels
and `--fault` tags. The label check rejects URLs and selected host, path and
query fragments of at least four characters. It cannot detect every secret.

To delete one capture, verify the directory in the printed `rm -rf` command
before running it. `rm -rf ~/live-captures` deletes **all captures and the
key** at the example location.

## Score a watch

Point the scorer at a media playlist URL or the path ffmpeg is writing. Set
`PLAYLIST_URL` for the first example. The second uses the output directory
from the [single-feed probe](#check-a-fault-at-the-ffmpeg-level).

```sh
python3 scripts/live-replay/score.py "${PLAYLIST_URL:?Set PLAYLIST_URL to the media playlist URL}" --duration 60
python3 scripts/live-replay/score.py "${probe_dir:?Run the single-feed probe first}/index.m3u8" --start-buffer 4
```

The JSON reports `time_to_first_playlist_ms`, `time_to_first_segment_ms`,
`time_to_start_ms`, `stalls`, `stalled_s`, `stall_events`, `discontinuities`
(declared after the first fetched segment), `segments_fetched`,
`segments_skipped` (the window moved past the player) and `media_played_s`.

`decode` uses ffprobe packet data from fetched segments. `decode.ok` requires
at least one probed segment, readable audio and video, nondecreasing DTS and
no undeclared timeline breaks. Across adjacent segments, gaps over 1 s and
overlaps over 0.1 s count as breaks. A skipped segment resets that comparison.
Non-keyframe starts and maximum A/V offset are reported separately and do
not fail the verdict. Without ffprobe, zero segments are probed and `ok` is
false. Pass `--no-probe` to return `decode: null`.

Playback starts after `--start-segments N` (default 3) or `--start-buffer
SECONDS`. Use `--resume-buffer` to set the amount needed to leave a stall and
`--live-edge` to choose how far behind the newest segment to join. `--header`
and `--header-env Name=ENVVAR` add request headers.

## Check a fault at the ffmpeg level

For a set, use the sweep above. For a single feed, keep the first
`origin.py --set` example running and use its printed `LIVESTART_ORIGIN`
assignment in a second shell.

```sh
probe_dir=$(mktemp -d /tmp/live-probe.XXXXXX)
python3 scripts/live-replay/engine_ffmpeg.py --origin "${LIVESTART_ORIGIN:?Set LIVESTART_ORIGIN from origin.py}" --id 104 --dir "$probe_dir" --seconds 45
```

`engine_ffmpeg.py` models selected parts of `Remux::args` and `Probe::line`
in `crates/iptv/src/remux.rs`. It runs one fast probe without the proxy,
reports the first segment opening and flags re-encode and clock events.
It reports a startup timeout only if no segment opened in a run lasting at
least 18 s. It flags gaps over 12 s after a segment opens. These checks
do not restart ffmpeg. At the time limit it terminates ffmpeg and kills it
if it has not exited after another five seconds.

The Rust engine also tracks audio PIDs, retries incomplete probes in patient
mode and watches copied H.264 for repeated parser errors. To check picture,
cadence, failover, dead feeds or redial behaviour, run the real engine. That
includes `frozen_no_audio` and `film_padded_30`. `test_engine_args.py` checks
selected flags, order, constants, the clock filter and stderr patterns.

## Tests

    python3 -m unittest discover scripts/live-replay

No ffmpeg needed. They are not part of CI: the workflow's
`unittest discover -s scripts` does not descend into this folder.
