# Play start for a packaged video

Measured on a 4-core cloud container (no GPU, ffmpeg 6.1.1), on 2026-12-23,
release build. Client and server were on the same machine over loopback, so
these figures contain no network time. They are server time only.

## What was measured

"Time from play request to first segment bytes": the clock starts when the
client sends `POST /api/videos/{id}/play` (signed in as a subscriber) and
stops when the first byte of the first media segment's body arrives. In
between the client does what a player does: fetch the master playlist, the
top-quality variant playlist and its init segment, then the first segment.
That is five HTTP requests, each on a new TCP connection.

It stops at bytes received, not at a decoded frame. A real browser was also
driven against the demo (Chrome, headless, through hls.js under the page's
Content-Security-Policy) and reached `currentTime` 5.7 s at 1280x720 six
seconds after pressing Play; that was a works-or-not check, not a timing.

## Method

`crates/studio/examples/playstart.rs`. It makes a 60 s 1080p30 HEVC/AAC
source (the kind the baseline had to convert for every viewer), sends it
through the normal ingest path, waits for the one conversion, then plays it.

```
export CARGO_TARGET_DIR=<your own target dir>
cargo run --release -p studio --example playstart
```

## Results

One-time cost at upload: 36.1 s to convert the 60 s source into four
qualities (1080p, 720p, 480p, 360p), 125.6 MB stored including the source.

One viewer at a time, 20 runs:

| | Median | Worst |
| --- | --- | --- |
| Play request to first segment byte | 4.6 ms | 5.9 ms |
| Play request to the whole first segment (2.6 MB, top quality) | 27.2 ms | 30.5 ms |

All 20 runs, ms: 5.9, 5.2, 4.8, 4.8, 4.1, 5.5, 5.0, 4.9, 3.9, 4.3, 4.2, 4.4,
4.6, 5.0, 5.8, 4.0, 4.3, 4.4, 4.5, 4.3.

Many viewers starting at the same instant (the load generator shares the
same four cores as the server):

| Viewers at once | Refused | Median to first segment byte | Worst |
| --- | --- | --- | --- |
| 5 | 0 | 8.4 ms | 10.6 ms |
| 50 | 0 | 69.2 ms | 89.3 ms |
| 200 | 0 | 205.6 ms | 1572.5 ms |

## Beside the baseline

| | Today (home server, converts per viewer) | Studio (converted once at upload) |
| --- | --- | --- |
| Play start, source needs conversion (HEVC), one viewer | median 1.540 s, worst 1.579 s | median 0.0046 s, worst 0.0059 s |
| Play start, H.264 source in MKV, one viewer | median 0.058 s, worst 0.064 s | same as above: the source format no longer matters |
| 5th simultaneous viewer | refused (503) | served, worst 10.6 ms |
| 2nd simultaneous viewer of a file that needs conversion | refused (503) | served |
| Cost paid at upload | none | 36.1 s for a 60 s 1080p file on 4 CPU cores |

The two columns do not measure the same thing end to end: the baseline stops
when the first segment exists on disk inside the transcoder, the Studio
figure includes the HTTP requests a player makes. The Studio figure is the
larger scope and is still about 300 times shorter. Target was under 2 s.

What is not in either number: the viewer's network, a CDN, and the browser's
decode time.
