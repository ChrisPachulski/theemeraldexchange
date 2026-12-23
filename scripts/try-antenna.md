# Try antenna TV on your own computer

No antenna and no tuner box needed. One command starts the app with a software
tuner that stands in for the box:

```sh
scripts/try-antenna.sh
```

It needs macOS or Linux with Docker running. The first build compiles the real
services, so it takes a while. When it prints `ready`, open
<http://localhost:8780/#/live>. You are signed in as an admin called Demo.

What to try:

- **Live TV**: six made-up channels (5.1, 5.2, 7.1, 7.2, 9.2, 11.1) with a
  made-up guide. 5.2 and 7.2 are small subchannels, with little sound data sent
  in long packets, as many real ones do.
- **Recording**: choose a later programme in the guide, then Record this or
  Record series. Five Shorts (5.2) has five-minute programmes, so a recording is
  finished soonest there. A recording runs three minutes past the end unless you
  change End late.
  Recordings do not play back in the browser yet: they are kept as broadcast
  (MPEG-2 picture, AC-3 sound), which browsers cannot play. The files are fine;
  see below for where they are.
- **Two tuners**: watch one channel, record another, and a third says who has
  the tuners.
- **Setup**: account menu, Antenna TV. One channel there is encrypted and left
  out on purpose.

## Stop and clean up

Ctrl-C stops everything; what you recorded is still there next time.
`scripts/try-antenna.sh --clean` removes the recordings, the broadcasts and the
Docker image. Docker's build cache is shared with your other builds, so it stays;
`docker builder prune` clears it.

Other options: `--port 9000`, and `--native` to run without Docker (Rust, Node
22 or newer, python3, and ffmpeg 6 or newer with the drawtext filter). Native
data is in `~/.cache/emerald-try-antenna`, with the recordings in
`data/recordings` as `.ts` files that VLC plays.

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

Only this computer can reach it: the port is on 127.0.0.1, and requests under
any other name are refused. It has its own data folder and makes new random
secrets on every start. The sign-in is not part of the product: a small program
in `scripts/try-antenna/` writes a session with this run's own secret, takes no
secret from outside, and is in no deployed image.
