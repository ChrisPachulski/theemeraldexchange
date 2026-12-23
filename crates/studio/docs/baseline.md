# Baseline: play start on today's home server

Measured on a 4-core cloud container (no GPU, ffmpeg 6.1.1, libx264 on CPU),
on 2026-12-22, before any Studio code existed. These are not numbers from the
home NAS, which has a hardware encoder and slower disks.

## What was measured

"Time from play request to first playable segment": the clock starts when the
transcoder is asked to start a session and stops when the session's on-disk
playlist lists a segment and that segment file exists with bytes in it. That
is the moment a player polling the playlist could start.

It does not include the gateway and media-core hops in front of the
transcoder, the library probe, or the player's own poll interval, so real
play start on the home product is somewhat longer than these figures.

## Method

`crates/studio/examples/baseline.rs` drives the home product's real
`transcoder::session::SessionManager` the way the `grant` route in
`crates/transcoder/src/routes.rs` does: build the probe row, call
`plan_transcode(row, caps)` with a browser's capabilities (H.264 only, AAC),
fill `StartOpts`, call `start()`, then poll every 5 ms. The limiter uses the
production defaults from `crates/transcoder/src/concurrency.rs`: 4 sessions in
total, 1 CPU re-encode at a time. Each run uses a fresh manager and scratch
directory.

Source files, 60 s each, 1080p30:

```
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=30:duration=60 -f lavfi -i sine=frequency=440:duration=60 \
  -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 60 -b:v 6M -c:a aac -b:a 160k -shortest h264_1080p.mkv
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=30:duration=60 -f lavfi -i sine=frequency=440:duration=60 \
  -c:v libx265 -preset ultrafast -pix_fmt yuv420p -b:v 6M -c:a aac -b:a 160k -shortest hevc_1080p.mkv
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=30:duration=60 -f lavfi -i sine=frequency=440:duration=60 \
  -c:v mpeg2video -b:v 8M -pix_fmt yuv420p -c:a ac3 -b:a 192k -shortest mpeg2_1080p.mkv
```

Run it again:

```
export CARGO_TARGET_DIR=<your own target dir>
cargo run --release -p studio --features baseline --example baseline -- <dir with the three files>
```

## Results: one viewer, 5 runs each

| Source | What the planner chose | Median | Worst |
| --- | --- | --- | --- |
| H.264/AAC in MKV | copy video, copy audio (no conversion) | 0.058 s | 0.064 s |
| HEVC/AAC | re-encode video to H.264, copy audio | 1.540 s | 1.579 s |
| MPEG-2/AC-3 | re-encode video to H.264, audio to AAC | 1.431 s | 1.483 s |

All runs, seconds: H.264 0.058, 0.058, 0.058, 0.059, 0.064. HEVC 1.561,
1.579, 1.466, 1.494, 1.540. MPEG-2 1.483, 1.377, 1.366, 1.439, 1.431.

An H.264/AAC file in MP4 is not in the table: the planner sends it as it is
and the transcoder is not involved.

## Results: five viewers at once, five different titles

Viewers started 50 ms apart.

| Source | Viewers 1 to 4 | Viewer 5 |
| --- | --- | --- |
| H.264/AAC in MKV (copy) | first segment after 0.058 to 0.075 s | refused: `transcoder busy (cpu_cap=false)`, HTTP 503 from the route |
| HEVC (re-encode) | viewer 1 after 1.574 s; viewers 2, 3, 4 refused: `transcoder busy (cpu_cap=true)` | refused |
| MPEG-2 (re-encode) | viewer 1 after 1.485 s; viewers 2, 3, 4 refused: `transcoder busy (cpu_cap=true)` | refused |

So on a machine with no hardware encoder the limit for files that need
conversion is one viewer, not four: the second simultaneous viewer of a
different title is already turned away. The four-session limit is what stops
the fifth viewer of files that only need repackaging.

## What this means for Studio

A single viewer on an idle machine already starts in about 1.5 s, so Studio's
gain is not mainly a faster first play. It is that play start stops depending
on how many people are watching and on what the source file was, because the
conversion is done once at upload. The packaged play-start numbers are in
[playback.md](playback.md).
