# Room correction

Tunes every film's sound to one room, for all its seats together. Someone holds a phone at
several spots while the TV plays test sounds; the server works out the correction and applies
it to films on that TV. The original sound stays the default.

Status: in development. This page is the contract the parts are built against.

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

- No boost above +6 dB in any speaker at any frequency, and none below a speaker's own
  measured roll-off, so small speakers are never driven past what they can do.
- Above 300 Hz only broad changes of at most +/-3 dB: phone microphones differ there.
- Overall level is lowered as needed so the corrected mix cannot clip.
- The answer must beat the untouched sound at spots left out of the design. Otherwise the
  profile is "no correction".

Correction decodes the track, so Atmos height channels are lost while it is on. A receiver's
own room correction must be off.

## API (media-core, under `/api/media`)

| Call | Body | Answer |
|---|---|---|
| `POST /room/sessions` | `{"name", "layout": "2.0"\|"5.1"\|"7.1", "verify_profile"?: id}` | `{"id", "layout", "period_seconds", "record_seconds", "signal_url"}` |
| `GET /room/sessions/{id}/signal.m4a` | | the test programme; run through the profile when `verify_profile` was given |
| `POST /room/sessions/{id}/captures?seat=1&spot=1` | `audio/wav` | `{"seat", "spot", "accepted", "problem"?: "clipped"\|"too_quiet"\|"too_short"\|"no_test_sound"\|"missing_speaker", "speakers": [{"channel", "snr_db"}]}`; the same seat and spot replaces the earlier one |
| `POST /room/sessions/{id}/solve` | | a profile (or, for a verify session, the profile with `measured_after_db` filled in) |
| `GET /room/profiles` | | `{"profiles": [profile]}` |
| `DELETE /room/profiles/{id}` | | 204 |

A profile: `{"id", "name", "layout", "created_at", "corrects": bool, "seats": [{"seat",
"before_db", "predicted_after_db", "measured_after_db": number|null}], "curve": {"hz": [],
"before_db": [], "predicted_after_db": []}}`. `*_db` for a seat is bass unevenness as defined below.

Playback: add `room_profile=<id>` to `GET /stream/{kind}/{id}` or `"room_profile": id` to the
`/play/{kind}/{id}/grant` body. Absent means the original sound, with a request identical to
today's. An unknown profile, or a track the profile does not fit, plays the original sound.
Servers that support this add `"room_correction": true` to `/api/limits`.

## The measure

*Bass unevenness* of a seat: the power response of the played programme at that seat, 30 to
300 Hz, smoothed to 1/12 octave, on a logarithmic frequency grid; the standard deviation in dB
of its distance from a target that is flat with a gentle bass rise. A room's figure is the mean
over its seats. Improvement is judged only at positions that were not measured.
