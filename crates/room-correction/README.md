<div align="center">

# Room correction

<em>A bass note can fill one seat and disappear at the next. Measure both.</em>

</div>

Room correction uses phone recordings to design one bass correction for all the seats
in a room. The TV plays the test sounds. You choose whether to use the resulting profile
for a film. The original sound stays the default.

**In development.** Measurements so far cover simulated rooms only. Run
`cargo test -p room-correction` from the repository root with [Rust 1.96](../../rust-toolchain.toml)
to check the solver locally. This page describes the measurement and playback contract.

To enable it, set `USE_MEDIA_CORE=1` and `ROOM_CORRECTION_ENABLED=1` on the
[gateway](../gateway/src/config.rs). The latter also accepts `true`. Check for
`"roomCorrection": true` in `GET /api/limits`.

## Measuring

1. The TV plays one *test programme* through the same player it uses for films. The programme
   is one *period* repeated for five minutes. A period plays one logarithmic sweep per speaker
   in channel order, then the first speaker's sweep again to cancel clock drift between the TV
   and the phone. The gaps between sweeps all differ, so a recording that starts anywhere shows
   which sweep belongs to which speaker. Nothing has to be synchronised.
2. Hold the phone still at each spot and record 48 kHz mono with voice processing off.
   Use the session's [`record_seconds`](src/signal.rs) (1.25 periods plus one second,
   rounded up). Label each spot with a seat. You need at least three accepted spots in total.
3. The server finds the sweeps, extracts one impulse response per speaker and spot on a common
   clock, and refuses a recording that is clipped, too noisy or missing a speaker.

<details>
<summary>How does a phone recording become a playback choice?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  tv["Test programme on the TV"] --> phone["Record spots at each seat"]
  phone --> quality{"All speakers usable?"}
  quality -->|"No"| redo["Record that spot again"]
  quality -->|"Yes"| enough{"Three accepted spots?"}
  enough -->|"No"| more["Collect another spot"]
  enough -->|"Yes"| solver{{"Solve one correction for the room"}}
  solver --> limits["Check the filter limits"]
  limits -->|"Pass"| profile[("Room profile")]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class tv,phone request
  class quality,enough decision
  class solver,profile gateway
  class limits,redo,more service
```

</details>

## Correcting

The result is a matrix of finite impulse responses, `inputs x outputs`, at 48 kHz.
The [filter checks](src/limits.rs) run before the final adjustment to overall level.

- **Gain.** The sum of input gains into one speaker must stay within +6 dB at every
  frequency checked, even with the same sound on all inputs. Below the speaker's estimated
  roll-off, the limit is +0.1 dB. Room modes can hide a roll-off, so the estimate errs high.
- **Separation.** Speakers share bass below 150 Hz. From 150 Hz up, each other input
  may leak into a speaker at no more than −45 dB. From 300 Hz up, the speaker's own
  channel must stay within ±3 dB. Phone microphones differ in that range.
- **Bass level.** Compare 30–120 Hz against 300 Hz–2 kHz. The 1 dB allowance leaves
  room for nearby seats. The [final design](src/solve.rs) holds the mean change at
  measured spots to 0.3 dB either way. The unevenness measure alone cannot detect
  a loss of bass.
- **Ringing.** The [energy checks](src/design.rs) start a little before the 20 ms
  pre-arrival and 200/400 ms decay targets. Energy earlier than 17 ms before the first
  arrival must stay at or below −30 dB of the total, unless the original has more.
  After 100, 185 and 385 ms, energy may grow by at most 2 dB or stay below −13, −25
  and −35 dB respectively. These checks cover bass shared by all channels. They apply
  at each spot in the final design and on average across spots left out during validation.
- **Single channels and pairs.** The design aims to keep one channel alone within 1 dB of
  its level, and sounds in opposite phase in a left and right pair within 3 dB above 80 Hz. Below 80
  Hz opposite-phase bass may lose more: there, bass is treated as mono.
- **Headroom.** The filters lower overall level by at most 4 dB for a bass-heavy programme.
  Rarer peaks can still go past full scale, so playback follows the filters with a limiter.
- **Validation.** The result must beat the original at spots left out of the design, both on the measure
  below and within the part of 30 to 300 Hz the speakers can play. Otherwise the profile is
  "no correction".

Correction decodes the track, so Atmos height channels are lost while it is on. A receiver's
own room correction must be off.

## API (media-core, under `/api/media`)

Start with `POST /api/media/room/sessions` and a body such as
`{"name":"Living room","layout":"5.1"}`. The trimmed name must contain
1–100 characters. For verification, include `verify_profile` as a string ID
and use the profile's original [speaker layout](src/layout.rs).

| Call | Body | Answer |
|---|---|---|
| `POST /room/sessions` | `{"name", "layout": "2.0"\|"5.1"\|"7.1", "verify_profile"?: id}` | a session |
| `GET /room/sessions` | | `{"sessions": [session]}`, newest first, unexpired only |
| `DELETE /room/sessions/{id}` | | 204 |
| `GET /room/sessions/{id}/signal.m4a` | | the test programme, with byte ranges; run through the profile when `verify_profile` was given |
| `POST /room/sessions/{id}/captures?seat=1&spot=1` | `audio/wav`, 48 kHz mono, up to 24 MiB | `{"seat", "spot", "accepted", "problem"?: "clipped"\|"too_quiet"\|"too_short"\|"no_test_sound"\|"missing_speaker", "speakers": [{"channel", "snr_db", "low_hz": number\|null}], "little_to_gain": bool}` |
| `POST /room/sessions/{id}/solve` | | a profile (or, for a verify session, the profile with `measured_after_db` filled in) |
| `GET /room/profiles` | | `{"profiles": [profile]}`, newest first |
| `DELETE /room/profiles/{id}` | | 204 |

A session: `{"id", "name", "layout", "period_seconds", "record_seconds", "signal_url",
"verify_profile": id|null}`. It ends, with its captures, a day after it was made.

A profile: `{"id", "name", "layout", "created_at", "corrects": bool, "seats": [{"seat",
"before_db", "predicted_after_db", "measured_after_db": number|null}], "curve": {"hz": [],
"before_db": [], "predicted_after_db": []}}`. `*_db` for a seat is bass unevenness as defined below.

- Ids are JSON strings. `speakers[].channel` is a name: FL, FR, FC, LFE, SL, SR, BL, BR.
- Every signed-in member sees all sessions and profiles and can play the test programme. Only the
  maker or an admin adds captures, solves, verifies or deletes.
- `low_hz` is the lowest frequency a speaker plays, judged from that one recording, or null when noise
  may hide it or the recording was refused. `little_to_gain` is true when no speaker of the layout, LFE included, plays below
  50 Hz: the bass measure will then hardly change. It is false on any doubt and for a refused
  recording.
- `seat` and `spot` go from 1 to 64. An accepted recording replaces the earlier one for its seat and
  spot; a refused one leaves it.
- A solve can take longer than a proxy waits. It goes on regardless: ask again for the result. More
  captures and another solve update the session's profile.
- The household can have 8 active sessions and 32 saved profiles. Each session holds
  24 spots. Requests to exceed those limits return 400. At the profile limit you can
  still verify an existing profile. The server analyses the first 80 s of each recording.
- The [gateway](../gateway/src/proxy/media.rs) checks access first. With media-core enabled
  and room correction off, authorised `/room` calls return 404 and the gateway drops
  `room_profile` from playback requests. Without media-core it does not mount these routes.
- For the [test programme](../media-core/src/routes/room.rs), 503 `feature_disabled` can
  mean FFmpeg is missing. When verifying a correction, it can also mean media-core
  could not measure a usable gain for FFmpeg's `afir` filter.

For playback, add `"room_profile": id` to the gateway's `POST /playback/{kind}/{id}` body.
In [media-core](../media-core/src/routes/stream.rs), use `room_profile=<id>` on
`GET /stream/{kind}/{id}` and `"room_profile": id` in the `/play/{kind}/{id}/grant` body.
Omit it for the original sound. The grant reports the plan. When playback goes through
[the transcoder](../transcoder/src/routes.rs), the gateway uses the handoff result for
`room_correction`.

| Value | Meaning |
|---|---|
| `applied` | The sound plays through the profile. |
| `unknown_profile` | The profile ID is invalid or missing from the database. The original plays. |
| `unsuitable_track` | Music and audiobooks play directly. Video keeps its original sound if the preferred track is missing, has no known channel count in 1–8 or the client cannot play every speaker. |
| `unavailable` | The profile corrects nothing or the server cannot apply it. Check the transcoder, the stored filters and FFmpeg's `afir` support. The original plays. |

For a 5.1 profile, advertise `native_hls` or `aac_max_channels` of at least 6. For 7.1,
use `native_hls` or at least 8 channels. A profile's speakers are designed together, so
its outputs are never folded down. The server maps differing input layouts to the profile
using the original fold-down gains. The [transcoder](../transcoder/src/plan.rs) applies
correction to every compatible language track in the playback plan.

The [gateway's limits response](../gateway/src/app/tests.rs) omits `roomCorrection` unless
both switches are on. It reports configuration. Playback still depends on the
[track and client checks](../media-core/src/room.rs) and usable filters.

## The measure

At each spot, [bass unevenness](src/measure.rs) measures the sound when all channels play
the same bass. The solver smooths the 30–300 Hz power response to 1/12 octave on a
logarithmic grid. It reports the standard deviation in dB of the difference from a
target that rises 3 dB from 300 to 30 Hz. A seat's score is the mean of its spots.
The room figure averages the seats.

[Validation](src/solve.rs) leaves each measured spot out in turn and predicts its
response from the others. Lower unevenness is better.

- Across spots, the mean after/before ratio must be below 1 for the whole band
  and at most 0.97 for the part the speakers can play.
- In each band, every seat's predicted mean must be below 105% of its original mean.
- With at least three seats and more spots than seats, the solver also leaves out
  whole seats in turn. The mean playable-band ratio across those spots must be below 1.05.

The final design uses all spots. A separate verification session fills in
`measured_after_db` for matching seats and leaves the others null.
