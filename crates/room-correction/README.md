# Room correction

Tunes every film's sound to one room, for all its seats together. Someone holds a phone at
several spots while the TV plays test sounds; the server works out the correction and applies
it to films on that TV. The original sound stays the default.

Status: in development, and off unless the server runs with `ROOM_CORRECTION_ENABLED=1`. It has
been measured in simulated rooms only. This page is the contract the parts are built against.

## Measuring

1. The TV plays one *test programme* through the same player it uses for films. The programme
   is one *period* repeated for five minutes. A period plays one logarithmic sweep per speaker
   in channel order, then the first speaker's sweep again to cancel clock drift between the TV
   and the phone. The gaps between sweeps all differ, so a recording that starts anywhere shows
   which sweep belongs to which speaker. Nothing has to be synchronised.
2. The phone records at least 1.25 periods at each spot, held still: 48 kHz mono, with the
   system's voice processing off. Each spot belongs to a seat. The minimum is three spots.
3. The server finds the sweeps, extracts one impulse response per speaker and spot on a common
   clock, and refuses a recording that is clipped, too noisy or missing a speaker.

## Correcting

The result is a matrix of finite impulse responses, `inputs x outputs`, at 48 kHz: an input
channel may use more than one speaker, below 150 Hz only. Rules that hold for every filter:

- No boost above +6 dB in any speaker at any frequency, even when all inputs carry the same sound,
  and none below a speaker's own measured roll-off, so small speakers are never driven past what
  they can do. A few spots share the same room modes, which hide a roll-off, so it is guessed high.
- Above 300 Hz only broad changes of at most +/-3 dB: phone microphones differ there.
- The average level from 30 to 120 Hz stays within 1 dB of the untouched room's at the measured
  spots, against 300 Hz to 2 kHz. The measure below cannot see a level, so evenness must not be
  bought with less bass.
- The correction must not ring. For bass that all channels share, energy at the measured spots after
  200 ms and after 400 ms may grow by at most 2 dB, unless it stays below -25 and -35 dB of the
  whole; energy more than 20 ms before the first arrival stays below -30 dB, unless the untouched
  sound has more. On average the same has to hold at spots left out of the design.
- Below 150 Hz the speakers share the bass. The design aims to keep one channel alone within 1 dB of
  its level, and sounds in opposite phase in a left and right pair within 3 dB above 80 Hz. Below 80
  Hz opposite-phase bass may lose more: there, bass is treated as mono.
- Overall level is lowered by the headroom a bass-heavy programme needs, at most 4 dB. Rarer peaks
  can still go past full scale, so a limiter must follow the filters; playback has one.
- The answer must beat the untouched sound at spots left out of the design, both on the measure
  below and within the part of 30 to 300 Hz the speakers can play. Otherwise the profile is
  "no correction".

Correction decodes the track, so Atmos height channels are lost while it is on. A receiver's
own room correction must be off.

## API (media-core, under `/api/media`)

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
- The household measures at most 8 rooms at a time, a session holds 24 spots and 32 profiles are kept;
  past that the answer is 400. Of a recording the first 80 s are used.
- Without the switch every call here is a 404 and a play request's `room_profile` is ignored.
- 503 `feature_disabled` for the test programme means the server has no ffmpeg.

Playback: add `"room_profile": id` to the body of the gateway's `POST /playback/{kind}/{id}`, or in
media-core `room_profile=<id>` to `GET /stream/{kind}/{id}` and `"room_profile": id` to the
`/play/{kind}/{id}/grant` body. Absent means the original sound, with a request and an answer
identical to today's. When a request names a profile, its answer says what plays, in
`"room_correction"`:

| Value | Meaning |
|---|---|
| `applied` | the sound plays through the profile |
| `unknown_profile` | no such profile; the original plays |
| `unsuitable_track` | the track that plays has no known channel count, or the client cannot play every speaker of the profile; the original plays |
| `unavailable` | the profile corrects nothing, or this server cannot apply it now; the original plays |

A 5.1 or 7.1 profile needs `native_hls`, or `aac_max_channels` of at least 6 or 8. A profile's
speakers are designed together, so its outputs are never folded down. Tracks with other layouts
than the profile's are mapped to it, with the fold-down gains playback has without correction.
Every language of the film that can be corrected is.

Servers with this switched on add `"roomCorrection": true` to `/api/limits`.

## The measure

*Bass unevenness* of a seat: the power response at that seat of bass that all channels share, as
most film bass is, 30 to 300 Hz, smoothed to 1/12 octave, on a logarithmic frequency grid; the standard deviation in dB
of its distance from a target that is flat with a gentle bass rise. A room's figure is the mean
over its seats. Improvement is judged only at positions that were not measured.
