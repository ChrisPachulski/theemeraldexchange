# live-replay: a replay rig for bad live feeds

The live-TV engine (`crates/iptv`) carries many one-incident fixes, each for a
fault in some upstream feed. This folder lets a fault be kept as a file and
played back at will, so a change to channel start can be shown not to bring a
stall back. Nothing here changes the engine.

Plain Python 3 (3.9 or newer), standard library only. `synth.py`, `score.py`'s
decode check, `engine_ffmpeg.py` and `sweep.py` also need `ffmpeg`/`ffprobe`
on the PATH; `origin.py` and `record.py` need nothing else.

| file | what it does |
| --- | --- |
| `synth.py` | builds one capture per fault class from test video (`--set dev\|sealed --seed S --out DIR`) |
| `origin.py` | serves captures on 127.0.0.1 at the URL shape the engine dials |
| `record.py` | records a short window of one real feed into a capture |
| `score.py` | watches an HLS playlist like a simple player; reports start time, stalls, decode health |
| `engine_ffmpeg.py` | runs the engine's ffmpeg arguments against a feed and reads stderr as the supervisor does |
| `sweep.py` | origin + `engine_ffmpeg.py` + `score.py` over a whole set, one line per capture |
| `tslib.py`, `capture.py` | MPEG-TS surgery and the capture format |

## Capture format (`live-replay-capture/1`)

A capture is a directory with three files.

- `feed.ts`: the response body, byte for byte as it arrived. Not necessarily
  aligned to 188-byte packets when recorded from a real feed.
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

    python3 scripts/live-replay/synth.py --set dev --seed A --out /somewhere/outside/the/repo/dev
    python3 scripts/live-replay/synth.py --set sealed --seed B --out /somewhere/else/sealed
    python3 scripts/live-replay/synth.py --list

Both sets contain the same classes under the same stream ids. The set name and
seed choose every parameter (when the fault hits, its size, GOP, picture size,
frame rate, audio codec, length), so the sealed set tests the same faults at
different moments. The same `--set`/`--seed` always gives the same parameters.
`--only a,b` rebuilds some classes. It exits non-zero if any capture fails
its own check, and refuses to write inside a git checkout.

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

    python3 scripts/live-replay/origin.py --set /path/to/dev            # prints LIVESTART_ORIGIN=http://127.0.0.1:PORT
    python3 scripts/live-replay/origin.py --map 101=/path/a --map 7=/path/b --port 18080

- `GET /live/<user>/<pass>/<id>.ts` replays capture `<id>`; user and pass are
  accepted and ignored. The response status and content type come from the
  capture; the body is close-delimited (no length, no chunking).
- `GET /__captures` returns `{"<id>": {"label", "faults", "end", "status", "duration_s", "bytes", "source"}}`.
- Every connection starts at the capture's first byte and gets each read at
  its recorded time, so a redial meets the same fault again.
- At the end: `closed` closes the socket at the recorded moment; `half-open`
  sends nothing more and keeps the socket open (`--hold` seconds, default 900,
  or until the client leaves); `cut` closes, or with `--loop` starts over.
- `--loop`: `cut` captures repeat forever. Each lap's PCR/PTS/DTS are moved on
  by the lap's length, so the clock is continuous at the seam (continuity
  counters are not rewritten, and a fault inside the capture recurs each lap).
- `--live-clock`: the position follows wall time since the origin started; a
  reconnect lands where a live feed would now be, not at the start. Past the
  end of a capture that is not looping, a connection gets only the ending.
- `--pace recorded` (default) uses `timing.jsonl`. `--pace realtime` ignores
  it and paces by the stream's own PCR clock. `--pace burstN` sends the first
  N seconds of the recording at once and the rest at the recorded pace, which
  is how a provider that hands over its buffer on connect behaves.
- One JSON line per connection open/close goes to stderr (`--quiet` stops it).

Synthetic captures are paced in real time from their first byte. Real
providers usually burst a few seconds on connect; use `--pace burst8` to model
that. It matters: with nothing buffered, ffmpeg's probe alone waits for about
ten seconds of media to arrive.

## Record a real feed (owner only)

    LIVE_REPLAY_URL='<the feed URL>' python3 scripts/live-replay/record.py \
        --label 'news one freeze' --out ~/live-captures

A diagnostic for a feed you are already entitled to watch. It opens one
connection with the engine's User-Agent, records 90 seconds (`--seconds`, hard
cap 300) and stops. Silence for 15 s is recorded as `half-open`.

What is stored, all under `--out` with owner-only permissions: `feed.ts` (the
broadcast bytes, which carry whatever service name the broadcaster put in the
stream), `timing.jsonl`, `meta.json`, and one `.hashkey` file beside the
captures. What is never stored: the URL, host, login, redirect targets, error
bodies, or any response header outside a fixed list. The URL is read from
`$LIVE_REPLAY_URL` or stdin, never from the command line. `source_hash` is an
HMAC of the URL under `.hashkey`, so two captures of one feed can be matched
without either revealing it. It refuses a label that repeats part of the URL
and refuses to write inside a git checkout. It does not go through the
engine's egress proxy.

Delete one capture with `rm -rf ~/live-captures/<its directory>`, or
everything, key included, with `rm -rf ~/live-captures`.

## Score a watch

    python3 scripts/live-replay/score.py http://host/path/index.m3u8 --duration 60
    python3 scripts/live-replay/score.py /dir/ffmpeg/writes/index.m3u8 --start-buffer 4

Prints JSON: `time_to_first_playlist_ms`, `time_to_first_segment_ms`,
`time_to_start_ms`, `stalls`, `stalled_s`, `stall_events`, `discontinuities`
(declared, after the first fetched segment), `segments_fetched`,
`segments_skipped` (the window moved past the player), `media_played_s`,
and `decode` (ffprobe on every fetched segment: video and audio present,
starts on a keyframe, DTS in order, and each segment's timestamps continuing
from the one before unless a discontinuity was declared; `decode.ok` sums it
up). The start rule is `--start-segments N` (default 3) or `--start-buffer
SECONDS`; `--resume-buffer` sets how much must be fetched to leave a stall;
`--live-edge` how far back from the newest segment to join. `--header` and
`--header-env Name=ENVVAR` add request headers.

## Check a fault at the ffmpeg level

    python3 scripts/live-replay/sweep.py --set /path/to/dev --out /tmp/sweep --seconds 50
    python3 scripts/live-replay/engine_ffmpeg.py --origin http://127.0.0.1:PORT --id 104 --dir /tmp/x --seconds 45

`engine_ffmpeg.py` holds a copy of the argument list from `Remux::args` and of
the `Probe::line` stderr classifier in `crates/iptv/src/remux.rs`. It runs one
ffmpeg and reports what the supervisor would have seen: first-segment time,
re-encode and clock verdicts, the 18 s start and 12 s stall deadlines. It
never kills or relaunches, and it has none of the engine's picture, cadence,
failover or dead-feed logic, so `frozen_no_audio`, `film_padded_30` and the
redial behaviour of every class still need the real engine.
`test_engine_args.py` fails when the copy and the Rust source disagree.

## Tests

    python3 -m unittest discover scripts/live-replay

No ffmpeg needed. They are not part of CI: the workflow's
`unittest discover -s scripts` does not descend into this folder.
