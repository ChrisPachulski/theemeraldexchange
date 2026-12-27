# Try antenna TV on your own computer

Try live TV, recording and playback with a software tuner. On macOS or Linux,
run this from the repository root. No antenna or tuner box is needed.

```sh
scripts/try-antenna.sh
```

The script uses Docker when it's running. Otherwise it selects native mode
if it finds Cargo and Node. To choose explicitly, pass `--docker` or `--native`.
Native mode needs Rust with Cargo, Node 26+ with npm, Python 3, ffprobe and
ffmpeg 6+ with `drawtext` and `libx264`. The script checks for Node 22+, but
the web app requires 26+.

The first run compiles the services and generates the broadcasts. When it
prints `ready`, open <http://localhost:8780/#/live>. The demo signs you in as
an admin called Demo. Pass `--port 9000` to use a different port.

- **Live TV**: six made-up channels (5.1, 5.2, 7.1, 7.2, 9.2, 11.1) with a
  made-up guide. 5.2 and 7.2 are small subchannels, with little sound data sent
  in long packets, as many real ones do.
- **Recording**: choose a later programme in the guide, then Record this or
  Record series. Five Shorts (5.2) has five-minute programmes, so a recording is
  finished soonest there. A recording runs three minutes past the end unless you
  change End late.
  Once it finishes, open **Recordings**, select the programme and choose
  **Play**. The server converts the broadcast to H.264 and AAC for browser
  playback over HLS on demand. It can encode two playbacks at once.
- **Two tuners**: watch one channel, record another, and a third says who has
  the tuners.
- **Setup**: account menu, Antenna TV. One channel there is encrypted and left
  out on purpose.

<details>
<summary>How can I try a recording without connecting a tuner?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  broadcasts[("Six synthetic channels")] --> tuner["Software tuner"]
  tuner --> iptv["IPTV service"]
  iptv -->|"Watch now"| live["Live channel"]
  iptv -->|"Record"| dvr[("Recording")]
  dvr -->|"Play later"| hls{{"Convert to H.264 and AAC for HLS"}}
  hls --> viewer["Browser"]
  live --> viewer
  classDef source fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class broadcasts,dvr source
  class tuner,iptv,viewer gateway
  class live,hls service
```

</details>

## Stop and clean up

Press Ctrl-C to stop. Recordings survive a restart in the same mode.

- **Docker** keeps recordings in `/data/run/recordings` and broadcasts in
  `/data/streams` in the `emerald-try-antenna` volume.
- **Native** keeps recordings under `data/recordings` in
  `${XDG_CACHE_HOME:-$HOME/.cache}/emerald-try-antenna`. Set `TRY_ANTENNA_HOME`
  to override that directory. VLC can play the original `.ts` parts, with
  MPEG-2 or H.264 video and AC-3 audio.

**Cleanup deletes recordings and broadcasts in both modes.** Stop the demo,
then run `scripts/try-antenna.sh --clean`. It removes the marked native folder
and, if Docker is running, attempts to remove the demo container, volume and
image. If Docker is down, start it and run cleanup again to remove those
resources. The shared Docker build cache stays. `docker builder prune` also
affects other builds.

The Docker way has not been run from start to finish yet. If its build or start
fails, `--native` is the other way in.

## What it cannot show

- **Real reception.** Nothing is received: no weak signal, no weather, no
  station that is hard to pick up. The signal figures are invented.
- **Real picture and sound.** The channels are looping test patterns with steady
  tones. They find bugs; they say nothing about quality.
- **A real tuner box**: how fast it locks, how it behaves on your network, and
  finding it there. The demo does not search your network.
- **Speed on the server.** Channel changes depend on this computer.

## Why it is safe to run

The demo publishes its port on loopback and accepts only `localhost` and
`127.0.0.1` as host names. It has its own data folder and makes new random
secrets on every start. The sign-in is not part of the product: a small program
in `scripts/try-antenna/` writes a session with this run's own secret, takes no
secret from outside, and is in no deployed image.
