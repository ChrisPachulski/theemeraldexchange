# Findings on `main`

A dated record, not the state of today's `main`: most of these were fixed
after the runs below. Run the case again before acting on one.

What `rig/run.sh` found on `main` at `dc01203d` (2026-12-22), on the build machine:
4 cores shared with other builds, no GPU, ffmpeg 6.1.1 (Ubuntu), Chromium
159.0.8154.112 from Playwright. Server code was not changed.

Two full runs of the final matrix (187 cases). The only code change between
them is in the rig's own handling of a progressive resume, which made
`seek-h264-mp4-direct-at-5` fail spuriously in run 1 (22 failures there, 21
real):

| run | pass | fail | blocked | median first frame | worst first frame (passing) | wall |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 152 | 22 | 13 | 771 ms | 3211 ms (`native-hevc-hdr10-mkv-at-5`) | 1522 s |
| 2 | 153 | 21 | 13 | 783 ms | 4246 ms (`v-av1-hdr10-mkv`) | 1627 s |

Every failing case is replayed three more times by the rig; `consistent` means
all four attempts failed. Evidence blocks at the end are generated from
`rig/out/results.json` by `node rig/tools/evidence.mjs`.

The same matrix was also run on the tree of 2026-09-01 (`b902baaa`, gateway
shim, an earlier matrix of 173 cases): 142 pass, 16 fail, 15 blocked. Findings
2–6 and 8–11 below were already present there, and so was the fatal half of
finding 1; that run predates the odd-size fixture (7) and the tighter resume
window that flags the early start.

## Summary

| # | What a viewer gets | Cases | Stability |
| --- | --- | --- | --- |
| 1 | Resuming a copy-remuxed title starts a whole GOP before the keyframe the server chose. When the audio is re-encoded (AC-3, E-AC-3, DTS, …) the first segment then has no audio and the player dies with a fatal error | `seek-ac3-51-mkv-at-5` (fatal), `seek-h264-mkv-at-5`, `seek-h264-mkv-at-7-offgrid`, `seek-vfr-mkv-at-5`, `seek-multi-audio-mkv-at-5` (start 3 s early) | consistent |
| 2 | A title whose audio track starts later than its video does not play: fatal error 50 ms after the first frame | `a-audio-starts-late-mkv` | consistent |
| 3 | A title whose audio ends before its video freezes where the audio ends | `a-audio-shorter-mkv` | consistent |
| 4 | Resume is ignored (playback restarts from 0:00) for an MPEG-TS whose timestamps do not start near zero, once its keyframes are cached | `seek-large-start-ts-at-5` | consistent |
| 5 | A Matroska file with timestamps before zero loses its first 2 s: ffmpeg exits on the first packets and the session restarts at `-ss 2` | `t-negative-audio-start-mkv` | consistent |
| 6 | One damaged packet ends the film: the copy-remux ffmpeg exits at it, the respawns skip ahead and overwrite the playlist, and the browser hits `MEDIA_ERR_DECODE` | `t-corrupt-packets-mkv`, `t-corrupt-keyframe-mkv` | consistent |
| 7 | A video with an odd width or height never plays: libx264 refuses the size, ffmpeg is respawned to the restart cap, the manifest 404s | `v-h264-odd-853x479-yuv444-mkv` | consistent |
| 8 | Image subtitles (PGS, VobSub, DVB) are never offered, forced ones included. Corrected 2026-12-23: the gap is real, but the first version of these cases could not have passed on any server (see 8) | `s-pgs-mkv`, `s-pgs-forced-mkv`, `s-vobsub-mkv`, `s-dvbsub-ts`, `s-pgs-hevc-hdr10-mkv`, `seek-pgs-mkv-at-5` | consistent (3/3) with the reworked fixtures |
| 9 | Embedded text subtitles of a direct-played mp4 are unreachable | `s-movtext-mp4` | consistent |
| 10 | `.m2ts` files are never indexed, so they cannot be played | `c-m2ts` | consistent |
| 11 | 4K HDR10 on a CPU-only box: the first segment arrives after the gateway's 12 s budget and after hls.js's manifest timeout; the SPA's retry gets a picture 20–40 s later | `v-hevc-4k-hdr10-mkv` | flaky: depends on machine load (see below) |

## 1. Resume starts one GOP early; re-encoded audio then goes missing

With the keyframe cache warm, the transcoder resumes a copy-remux on its
segment grid: for `start_secs=5` on a file with keyframes every 2 s it spawns
`ffmpeg -ss 4 … -c:v copy -start_number 2`, expecting the output to begin on
the keyframe at 4 s. It begins on the keyframe at **2 s**.

Outside the server, with the same ffmpeg and the same file
(`seek-ac3-51-mkv-at-5`, H.264 with B-frames in Matroska, keyframes at
0, 2, 4, 6, 8, 10 s, container `start_time` −0.005):

| `-ss` (video `-c copy`) | video packets copied | starts at |
| --- | --- | --- |
| 4 | 240 | 2 s |
| 4.12 | 240 | 2 s |
| 4.14 | 192 | 4 s |
| 5 | 192 | 4 s |

The step sits at 3/23 s (0.1304 s): for a stream with B-frames in a container
that seeks by DTS, ffmpeg's input seek deliberately aims that much before the
requested time, so `-ss <exact keyframe time>` selects the previous keyframe.
An `-ss` that is the ceiling of the keyframe time is "at the keyframe" for
every title whose keyframes fall on whole seconds.

Consequences seen by the rig:

- **Audio copied** (`seek-h264-mkv-at-5`, `-at-7-offgrid`, `seek-vfr-mkv-at-5`,
  `seek-multi-audio-mkv-at-5`): playback starts 3 s before the requested
  position — one GOP earlier than the keyframe the grid chose. The overshoot
  is one GOP of the title, whatever its length (2 s in these clips).
- **Audio re-encoded** (`seek-ac3-51-mkv-at-5`): the copied video starts at
  2 s but the encoded audio is cut exactly at `-ss 4`. The first HLS segment
  carries an audio PID with no packets:

  ```
  seg_00002.ts  h264  start 1.483  48 packets
                aac   no packets
  seg_00003.ts  h264  start 3.483
                aac   start 3.457  92 packets
  ```

  hls.js builds a video-only SourceBuffer from the first fragment and reports
  `bufferAppendError: Attempting to append to the audio SourceBuffer, but it
  does not exist` (fatal) when the second arrives.

The cold path (`seekcold-*`, no keyframe cache: `-ss 5`, free numbering) and
containers that seek by PTS (`seek-h264-mp4-forcehls-at-5`) land where
expected and pass. Not checked against the production ffmpeg build; the
3/23 s rule is long-standing ffmpeg behaviour, not a 6.1 quirk, but that is
an inference.

## 2. Audio that starts after the video

`a-audio-starts-late-mkv`: H.264 + AC-3 5.1 whose first audio packet is at
3 s. The session is `-c:v copy -c:a aac`; segment 0 holds only video. Same
player failure as in 1: fatal `bufferAppendError` within 0.1 s of the first
frame.

## 3. Audio that ends before the video

`a-audio-shorter-mkv`: 8 s of video, 3 s of AAC. Both are copied. The browser's
buffered range ends at 3.09 s (the intersection of the two tracks), playback
stalls at 3.04 s and never resumes; hls.js reports only non-fatal
`bufferStalledError`. The remaining 5 s of picture are in the playlist and
were loaded.

## 4. Resume ignored for a transport stream with a large first PTS

`seek-large-start-ts-at-5` (first PTS 86400 s, keyframe cache warm): the
grant is asked for `start_secs=5` and ffmpeg is spawned with **no `-ss`**;
the first frame shows source second 0. The same file cold
(`seekcold-large-start-ts-at-5`) gets `-ss 5` and resumes correctly, and from
the start (`t-large-start-ts`) it plays. So the miss is in mapping the offset
onto cached keyframe times that are absolute (86400 s and up).

## 5. Timestamps before zero

`t-negative-audio-start-mkv`: the first ffmpeg (`-c copy` to HLS) exits with
`first pts and dts value must be set` / `Error submitting a packet to the
muxer` (exit 183). The supervisor respawns it at `-ss 2`; the playlist then
holds 5.97 s of a 7 s title, flagged with a discontinuity, and the first frame
shown is source second 2.

## 6. Damaged packets

`t-corrupt-packets-mkv` (noise over 3–4 s) and `t-corrupt-keyframe-mkv` (the
2 s keyframe damaged). ffmpeg in copy mode exits at the first packet the
bitstream filter rejects (`Error applying bitstream filters to an output
packet`, exit 183); it is respawned at `-ss 4`, then `-ss 6`, each respawn
rewriting the playlist. What the browser receives contains the damaged
packets that did get through: `MEDIA_ERR_DECODE` (`PIPELINE_ERROR_DECODE:
Failed to send audio packet for decoding`), playback over at 2.8 s of 8.
`t-dropped-packets-mkv` (the same span missing instead of damaged) plays
through.

## 7. Odd picture sizes

`v-h264-odd-853x479-yuv444-mkv`: the plan is a re-encode with
`-vf format=yuv420p`, no scale. libx264: `width not divisible by 2
(853x479)`; ffmpeg exits 187, is respawned three times, and the session is
torn down. The grant still answers 200 (after the 12 s readiness wait) and
every manifest request is a 404. Even-but-unusual sizes (`958x402`, `638x358`)
pass.

## 8–10. Gaps rather than regressions

- **Image subtitles — what is a gap on `main`, and what was the rig's own
  mistake.**

  *Real on `main` (`ba5d742a`, re-run 2026-12-23 with readable fixtures,
  3 of 3 attempts each):* a title whose only subtitles are pictures is offered
  no subtitle at all. The grant carries no `subtitle`, the plan logs `dropping
  image-only subtitles (burn-in not yet supported)` at debug level, nothing is
  burned in. All six cases fail with `no track offered (route none)`. A forced
  PGS track (foreign-language dialogue) simply does not appear.

  *Wrong in the first version of these cases (and so in the earlier wording
  "image subtitles never shown"):*
  1. **The pictures held no text.** `buildPgsSup` drew an empty white box. A
     server that delivers image subtitles as text read by OCR had nothing to
     read; the fixture could only ever pass by burn-in.
  2. **The check demanded burn-in.** It looked for the white box in the
     picture and reported anything else as "not on screen", so a correct
     sidecar delivery would have failed. It is now: a track is offered, its
     cues say the expected words at the expected title times, a forced track
     opens by itself, and the cue is on screen at the right moment of the
     session. The pixel check is kept only for a plan that burns in.
  3. **Cue times were one second off.** ffmpeg rebased the `.sup` to its first
     cue, so the cues sat at 0–2 s and 3–6 s, not the 1–3 s and 4–7 s the rig
     assumed. The stream now opens with an empty display set at 0.
  4. **The VobSub cue never ended.** PGS → `dvdsub` without
     `-fix_sub_duration` wrote a duration of 4294967 s on each cue.
  5. **The DVB file was malformed.** Written from PGS, only the first picture
     was at its time; the other three packets sat at 8.66 s, the end of the
     file. It is now written from the DVD track.
  6. **Tags.** Subtitle language was lost (`und`) on several files and the
     audio carried no language, which is what a forced track is matched
     against.

  None of this changes the verdict on `main`; it changes what the cases can
  tell apart. On the open subtitles branch (`claude/bets-07-subtitles` at
  `1363f634`, tesseract 5.3.4 with the English pack installed) the same twelve
  cases pass: image tracks arrive as `ocr-*` WebVTT tracks with the drawn
  sentences word for word at 1–3 s and 4–7 s.
- **`mov_text` in a direct-played mp4.** Real on `main` (3 of 3): the grant is
  `progressive` with no subtitle and no list to ask; the browser exposes no
  text track for `mov_text`. The same
  subtitles in Matroska arrive as a sidecar WebVTT (`s-srt-mkv`, `s-ass-mkv`,
  `s-webvtt-mkv` pass).
- **`.m2ts`.** Not in media-core's scanned extensions; the same bytes named
  `.ts` (`c-m2ts-as-ts`) index and play.

## 11. 4K HDR10 without a GPU

`v-hevc-4k-hdr10-mkv` is a software HEVC decode, zscale tone-map and libx264
encode at 11 Mb/s. On this machine the first 2 s segment takes 20–40 s. The
gateway logs `manifest_not_ready` at 12 s and answers the grant anyway;
hls.js then times out loading the manifest (fatal `manifestLoadTimeOut`), and
the SPA-style retry gets a first frame later. Across four full runs the
first attempt passed once (first frame at 19.9 s, no fatal error) and failed
three times; of the replays in the two runs tabled above, 3 of 6 passed. The
other builds sharing this machine decide which. This is a statement about a
CPU-only host, not about production, which encodes on a GPU.

## Not judged here

- **Dolby Vision** (5 cases, blocked). The fixtures are real (valid RPU,
  container configuration record). The transcoder's plan is
  `libplacebo=apply_dolbyvision=true` on Vulkan. With no Vulkan driver, ffmpeg
  exits 187 at `-init_hw_device vulkan`, four times, and the manifest 404s —
  there is no software fallback. With Mesa's software Vulkan installed, the
  device opens and every frame comes out as a flat green field, for plain
  HDR10 input too, so nothing rendered through it says anything about the
  server. The rig probes this and blocks the cases.
- **HEVC, AC-3 and E-AC-3 passthrough** (4 `wide-*` cases, blocked): this
  Chromium decodes none of them.
- **E-AC-3 7.1, TrueHD 7.1, DTS-HD MA, TrueHD Atmos** (4 cases, blocked):
  ffmpeg 6.1 cannot encode them.

## Differences from the production ffmpeg that mattered

- Ubuntu's ffmpeg 6.1 lists `h264_nvenc`, `h264_vaapi` and `h264_qsv`; all
  three fail the transcoder's boot smoke test here, so every re-encode is
  libx264. The hardware pipelines (and their tone-mapping) are untested.
- libplacebo is compiled in, but there is no usable Vulkan (see above).
- ffmpeg 6.1 cannot write a Dolby Vision configuration record from a raw HEVC
  stream; the fixtures are muxed with mkvmerge and MP4Box instead.
- Whether finding 1 reproduces byte-for-byte on the production ffmpeg version
  was not tested.

## Evidence

One representative case per finding, from the last full run. The other failing cases of that run:

- `s-pgs-mkv` — consistent (failed 4/4): image subtitle not on screen: 48 frames sampled inside the cue window, none show the subtitle box (plan subtitle: none)
- `s-vobsub-mkv` — consistent (failed 4/4): image subtitle not on screen: 48 frames sampled inside the cue window, none show the subtitle box (plan subtitle: none)
- `s-dvbsub-ts` — consistent (failed 4/4): image subtitle not on screen: 48 frames sampled inside the cue window, none show the subtitle box (plan subtitle: none)
- `s-pgs-hevc-hdr10-mkv` — consistent (failed 4/4): image subtitle not on screen: 48 frames sampled inside the cue window, none show the subtitle box (plan subtitle: none)
- `seek-h264-mkv-at-7-offgrid` — consistent (failed 4/4): first frame shows source second 4, expected 5–8 for start_secs=7
- `seek-pgs-mkv-at-5` — consistent (failed 4/4): image subtitle not on screen: 74 frames sampled inside the cue window, none show the subtitle box (plan subtitle: none)
- `seek-vfr-mkv-at-5` — consistent (failed 4/4): first frame shows source second 2, expected 3–6 for start_secs=5
- `seek-multi-audio-mkv-at-5` — consistent (failed 4/4): first frame shows source second 2, expected 3–6 for start_secs=5

### `v-hevc-4k-hdr10-mkv` — fail, flaky (failed 3/4, passed 1)

- **Reason:** fatal hls.js error networkError/manifestLoadTimeOut (A network timeout occurred while loading manifest) — an SPA-style retry then got a first frame at 32323 ms
- **Source (ffprobe):** matroska: hevc(Main 10) 3840x2160 yuv420p10le smpte2084 + aac 2ch; duration 6.021000, start_time -0.021000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 6, subtitle no
- **Plan:** video: encode libx264 [scale, tone-map] · audio: copy · subs: none · mpegts
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture abmq (1990)/Rigfixture abmq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v libx264 -preset fast -b:v 1544k -maxrate 2316k -bufsize 4632k -force_key_frames expr:gte(t,n_forced*2) -vf zscale=t=linear:npl=100,tonemap=hable,zscale=t=bt709:m=bt709:r=tv,format=yuv420p -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_81_local_01JR1G00000000000000000000_1797991832-34/seg_%05d.ts <work>/scratch/tx_movie_81_local_01JR1G00000000000000000000_1797991832-34/index.m3u8
  ```
- **Browser:** first frame after 32322 ms (3840x2160); currentTime 3.139 of 4.083; buffered [[0.083,4.009]]; frames presented 11; audio decoded 57922 B; source seconds seen [0,1,2]; finished: conditions-met
- **Playlist:** EVENT, 2 fragments, 4.064 s, endlist false, first seg_00000.ts, discontinuity false; fragments loaded 2; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.640033","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **hls.js errors:**
  - 23257 ms networkError/manifestLoadTimeOut FATAL: A network timeout occurred while loading manifest
  - 34162 ms mediaError/bufferStalledError: Playback stalling at @1.963513 due to low buffer ({"len":0.03981999999999997,"start":0.083333,"end":2.003333,"buffered":[{"start":0.083333,"end":2.003333}],"buf …
- **HTTP errors:** 503 index.m3u8, 503 index.m3u8, 503 index.m3u8, 503 index.m3u8
- **Server log:**
  ```
  transcoder | 2026-12-23T02:10:33.272250Z  WARN transcoder::session: trickplay ffmpeg: [vost#0:0/libx264 @ 0x56200dd26d40] No filtered frames for output stream, trying to initialize anyway. session=tx:movie:81:local_01JR1G00000000000000000000:1797991832-34
  transcoder | 2026-12-23T02:10:33.274969Z  WARN transcoder::session: trickplay ffmpeg: [out#0/hls @ 0x56200dcde580] Output file is empty, nothing was encoded(check -ss / -t / -frames parameters if used) session=tx:movie:81:local_01JR1G00000000000000000000:1797991832-34
  transcoder | 2026-12-23T02:10:33.447343Z DEBUG transcoder::session: trickplay thumbnails complete session=tx:movie:81:local_01JR1G00000000000000000000:1797991832-34
  media-core | 2026-12-23T02:10:32.363669Z  INFO media_core::routes::stream: transcode required; handing off to transcoder path=<work>/library/movies/Rigfixture abmq (1990)/Rigfixture abmq (1990).mkv reason=container matroska not supported by client
  gateway    | 2026-12-23T02:10:44.376717Z  WARN gateway::proxy::media: HLS startup deadline reached event="manifest_not_ready"
  ```
- **Attempts:** fail (32322 ms), fail (28467 ms), fail (25940 ms), pass (19758 ms)

### `v-h264-odd-853x479-yuv444-mkv` — fail, consistent (failed 4/4)
*odd width AND height (only legal in 4:4:4)*

- **Reason:** fatal hls.js error networkError/manifestLoadError HTTP 404 (A network error (status 404) occurred while loading manifest) (x5); no decoded video frame within 22 s (readyState 0, 0x0, buffered [], 0 fragments loaded, playlist never loaded, HTTP errors: 404 index.m3u8, 404 index.m3u8, 404 index.m3u8)
- **Source (ffprobe):** matroska: h264(High 4:4:4 Predictive) 853x479 yuv444p + aac 2ch; duration 8.021000, start_time -0.021000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 8, subtitle no
- **Plan:** video: encode libx264 · audio: copy · subs: none · mpegts · ffmpeg respawned x3 (-ss 0, 0, 0)
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aboq (1990)/Rigfixture aboq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v libx264 -preset fast -b:v 1015k -maxrate 1522k -bufsize 3045k -force_key_frames expr:gte(t,n_forced*2) -vf format=yuv420p -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_113_local_01JR1G00000000000000000000_1797992009-39/seg_%05d.ts <work>/scratch/tx_movie_113_local_01JR1G00000000000000000000_1797992009-39/index.m3u8
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aboq (1990)/Rigfixture aboq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v libx264 -preset fast -b:v 1015k -maxrate 1522k -bufsize 3045k -force_key_frames expr:gte(t,n_forced*2) -vf format=yuv420p -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_113_local_01JR1G00000000000000000000_1797992009-39/seg_%05d.ts <work>/scratch/tx_movie_113_local_01JR1G00000000000000000000_1797992009-39/index.m3u8
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aboq (1990)/Rigfixture aboq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v libx264 -preset fast -b:v 1015k -maxrate 1522k -bufsize 3045k -force_key_frames expr:gte(t,n_forced*2) -vf format=yuv420p -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_113_local_01JR1G00000000000000000000_1797992009-39/seg_%05d.ts <work>/scratch/tx_movie_113_local_01JR1G00000000000000000000_1797992009-39/index.m3u8
  … 1 more
  ```
- **Browser:** first frame never; currentTime 0 of NaN; buffered []; frames presented 0; audio decoded 0 B; source seconds seen []; finished: hls-fatal
- **hls.js errors:**
  - 12046 ms networkError/manifestLoadError FATAL HTTP 404: A network error (status 404) occurred while loading manifest
  - 13058 ms networkError/manifestLoadError FATAL HTTP 404: A network error (status 404) occurred while loading manifest
  - 15066 ms networkError/manifestLoadError FATAL HTTP 404: A network error (status 404) occurred while loading manifest
  - 18083 ms networkError/manifestLoadError FATAL HTTP 404: A network error (status 404) occurred while loading manifest
- **HTTP errors:** 404 index.m3u8, 404 index.m3u8, 404 index.m3u8, 404 index.m3u8
- **Server log:**
  ```
  transcoder | 2026-12-23T02:13:29.725010Z  WARN transcoder::session: ffmpeg: [libx264 @ 0x5641ba531a00] width not divisible by 2 (853x479) session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  transcoder | 2026-12-23T02:13:29.725126Z  WARN transcoder::session: ffmpeg: [vost#0:0/libx264 @ 0x5641ba55d040] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height. session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  transcoder | 2026-12-23T02:13:29.725209Z  WARN transcoder::session: ffmpeg: Error while filtering: Generic error in an external library session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  transcoder | 2026-12-23T02:13:29.754012Z  WARN transcoder::session: ffmpeg: [out#0/hls @ 0x5641ba4a2bc0] Nothing was written into output file, because at least one of its streams received no packets. session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  transcoder | 2026-12-23T02:13:29.776631Z  WARN transcoder::session: ffmpeg exited unexpectedly session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39 code=Some(187)
  transcoder | 2026-12-23T02:13:29.776777Z  WARN transcoder::session: restarting ffmpeg with backoff session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39 attempt=1 backoff=100ms
  transcoder | 2026-12-23T02:13:29.795454Z DEBUG transcoder::session: trickplay thumbnails complete session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  transcoder | 2026-12-23T02:13:29.998864Z  WARN transcoder::session: ffmpeg: [libx264 @ 0x55d57a25aa00] width not divisible by 2 (853x479) session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  transcoder | 2026-12-23T02:13:29.999003Z  WARN transcoder::session: ffmpeg: [vost#0:0/libx264 @ 0x55d57a286040] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height. session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  transcoder | 2026-12-23T02:13:29.999027Z  WARN transcoder::session: ffmpeg: Error while filtering: Generic error in an external library session=tx:movie:113:local_01JR1G00000000000000000000:1797992009-39
  … 17 more lines
  ```
- **Attempts:** fail, fail, fail, fail

### `a-audio-starts-late-mkv` — fail, consistent (failed 4/4)
*AC-3 5.1 that starts 3 s after the video (commentary/late-start track)*

- **Reason:** fatal hls.js error mediaError/bufferAppendError (Attempting to append to the audio SourceBuffer, but it does not exist); playback did not advance 3 s past the first frame (advanced 0.083 s to currentTime 0.166, finished: hls-fatal, buffered [[0.083,2.082]]); playback never reached source second 6: the picture got to second 0 (seen [0]), currentTime 0.166 of 7.968, finished: hls-fatal, buffered [[0.083,2.082]]; no audio decoded although the source has ac3 6ch
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + ac3 6ch; duration 8.000000, start_time 0.000000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 8, subtitle no
- **Plan:** video: copy · audio: encode aac 2ch · subs: none · mpegts
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture adiq (1990)/Rigfixture adiq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a aac -ac 2 -b:a 256k -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_4_local_01JR1G00000000000000000000_1797992273-79/seg_%05d.ts <work>/scratch/tx_movie_4_local_01JR1G00000000000000000000_1797992273-79/index.m3u8
  ```
- **Browser:** first frame after 831 ms (640x360); currentTime 0.166 of 7.968; buffered [[0.083,2.082]]; frames presented 3; audio decoded 0 B; source seconds seen [0]; finished: hls-fatal
- **Playlist:** EVENT, 4 fragments, 7.968 s, endlist true, first seg_00000.ts, discontinuity false; fragments loaded 2; buffer codecs {"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null},"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"}}
- **hls.js errors:**
  - 899 ms mediaError/bufferAppendError FATAL: Attempting to append to the audio SourceBuffer, but it does not exist
- **Server log:**
  ```
  transcoder | 2026-12-23T02:17:53.670395Z  INFO transcoder::session: ffmpeg completed (clean exit); keeping segments for drain session=tx:movie:4:local_01JR1G00000000000000000000:1797992273-79
  media-core | 2026-12-23T02:17:53.335693Z  INFO media_core::routes::stream: transcode required; handing off to transcoder path=<work>/library/movies/Rigfixture adiq (1990)/Rigfixture adiq (1990).mkv reason=container matroska not supported by client
  ```
- **Attempts:** fail (831 ms), fail (869 ms), fail (827 ms), fail (860 ms)

### `a-audio-shorter-mkv` — fail, consistent (failed 4/4)
*audio ends 5 s before the video*

- **Reason:** playback did not advance 3 s past the first frame (advanced 2.96 s to currentTime 3.043, finished: stalled-15s, buffered [[0.083,3.091]]); playback never reached source second 6: the picture got to second 2 (seen [0,1,2]), currentTime 3.043 of 7.968, finished: stalled-15s, buffered [[0.083,3.091]]
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + aac 2ch; duration 8.000000, start_time -0.021000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 8, subtitle no
- **Plan:** video: copy · audio: copy · subs: none · mpegts
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture adjq (1990)/Rigfixture adjq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_58_local_01JR1G00000000000000000000_1797992278-83/seg_%05d.ts <work>/scratch/tx_movie_58_local_01JR1G00000000000000000000_1797992278-83/index.m3u8
  ```
- **Browser:** first frame after 820 ms (640x360); currentTime 3.043 of 7.968; buffered [[0.083,3.091]]; frames presented 72; audio decoded 49523 B; source seconds seen [0,1,2]; finished: stalled-15s
- **Playlist:** EVENT, 4 fragments, 7.968 s, endlist true, first seg_00000.ts, discontinuity false; fragments loaded 3; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **hls.js errors:**
  - 3876 ms mediaError/bufferStalledError: Playback stalling at @3.043362 due to low buffer ({"len":0.047970999999999986,"start":0.083,"end":3.091333,"buffered":[{"start":0.083,"end":3.091333}],"buffered …
- **Server log:**
  ```
  transcoder | 2026-12-23T02:17:58.573947Z  INFO transcoder::session: ffmpeg completed (clean exit); keeping segments for drain session=tx:movie:58:local_01JR1G00000000000000000000:1797992278-83
  media-core | 2026-12-23T02:17:58.428707Z  INFO media_core::routes::stream: transcode required; handing off to transcoder path=<work>/library/movies/Rigfixture adjq (1990)/Rigfixture adjq (1990).mkv reason=container matroska not supported by client
  ```
- **Attempts:** fail (820 ms), fail (985 ms), fail (1034 ms), fail (761 ms)

### `t-negative-audio-start-mkv` — fail, consistent (failed 4/4)
*matroska whose audio starts 1 s before zero*

- **Reason:** first frame shows source second 2, expected 0–1
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + aac 2ch; duration 7.021000, start_time -1.022000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 7, subtitle no
- **Plan:** video: copy · audio: copy · subs: none · mpegts · ffmpeg respawned x1 (-ss 2)
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture adwq (1990)/Rigfixture adwq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_155_local_01JR1G00000000000000000000_1797992479-112/seg_%05d.ts <work>/scratch/tx_movie_155_local_01JR1G00000000000000000000_1797992479-112/index.m3u8
  ffmpeg -hide_banner -loglevel warning -nostdin -ss 2 -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture adwq (1990)/Rigfixture adwq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_155_local_01JR1G00000000000000000000_1797992479-112/seg_%05d.ts <work>/scratch/tx_movie_155_local_01JR1G00000000000000000000_1797992479-112/index.m3u8
  ```
- **Browser:** first frame after 726 ms (640x360); currentTime 3.18 of 6.083; buffered [[0.083,6.083]]; frames presented 75; audio decoded 56492 B; source seconds seen [2,3,4,5]; finished: conditions-met
- **Playlist:** EVENT, 4 fragments, 5.968 s, endlist true, first seg_00000.ts, discontinuity true; fragments loaded 3; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **Server log:**
  ```
  transcoder | 2026-12-23T02:21:19.856259Z  WARN transcoder::session: ffmpeg: [hls @ 0x558f82d77580] Timestamps are unset in a packet for stream 0. This is deprecated and will stop working in the future. Fix your code to set the timestamps properly session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  transcoder | 2026-12-23T02:21:19.856401Z  WARN transcoder::session: ffmpeg: [mpegts @ 0x558f82e12fc0] Timestamps are unset in a packet for stream 0. This is deprecated and will stop working in the future. Fix your code to set the timestamps properly session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  transcoder | 2026-12-23T02:21:19.856494Z  WARN transcoder::session: ffmpeg: [mpegts @ 0x558f82e12fc0] first pts and dts value must be set session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  transcoder | 2026-12-23T02:21:19.856527Z  WARN transcoder::session: ffmpeg: [aost#0:1/copy @ 0x558f82d2d300] Error submitting a packet to the muxer: Invalid data found when processing input session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  transcoder | 2026-12-23T02:21:19.856556Z  WARN transcoder::session: ffmpeg: [out#0/hls @ 0x558f82d2da40] Error muxing a packet session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  transcoder | 2026-12-23T02:21:19.856579Z  WARN transcoder::session: ffmpeg: [mpegts @ 0x558f82e12fc0] first pts and dts value must be set session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  transcoder | 2026-12-23T02:21:19.856661Z  WARN transcoder::session: ffmpeg: [out#0/hls @ 0x558f82d2da40] Error writing trailer: Invalid data found when processing input session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  transcoder | 2026-12-23T02:21:19.861006Z  WARN transcoder::session: ffmpeg exited unexpectedly session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112 code=Some(183)
  transcoder | 2026-12-23T02:21:19.861154Z  WARN transcoder::session: restarting ffmpeg with backoff session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112 attempt=1 backoff=100ms
  transcoder | 2026-12-23T02:21:20.059727Z  INFO transcoder::session: ffmpeg completed (clean exit); keeping segments for drain session=tx:movie:155:local_01JR1G00000000000000000000:1797992479-112
  … 1 more lines
  ```
- **Attempts:** fail (726 ms), fail (729 ms), fail (807 ms), fail (710 ms)

### `t-corrupt-packets-mkv` — fail, consistent (failed 4/4)
*noise bitstream filter over every packet between 3 s and 4 s*

- **Reason:** MediaError code 3: PipelineStatus::PIPELINE_ERROR_DECODE: Failed to send audio packet for decoding: {timestamp=3070000 duration=21333 size=343 is_key_frame=1 encrypted=0}; playback did not advance 3 s past the first frame (advanced 2.739 s to currentTime 2.824, finished: video-error, buffered [[0.083,4.495]]); playback never reached source second 6: the picture got to second 2 (seen [0,1,2]), currentTime 2.824 of 4.495, finished: video-error, buffered [[0.083,4.495]]
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + aac 2ch; duration 8.042000, start_time 0.000000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 8, subtitle no
- **Plan:** video: copy · audio: copy · subs: none · mpegts · ffmpeg respawned x2 (-ss 4, 6)
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aejq (1990)/Rigfixture aejq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_47_local_01JR1G00000000000000000000_1797992556-126/seg_%05d.ts <work>/scratch/tx_movie_47_local_01JR1G00000000000000000000_1797992556-126/index.m3u8
  ffmpeg -hide_banner -loglevel warning -nostdin -ss 4 -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aejq (1990)/Rigfixture aejq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_47_local_01JR1G00000000000000000000_1797992556-126/seg_%05d.ts <work>/scratch/tx_movie_47_local_01JR1G00000000000000000000_1797992556-126/index.m3u8
  ffmpeg -hide_banner -loglevel warning -nostdin -ss 6 -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aejq (1990)/Rigfixture aejq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_47_local_01JR1G00000000000000000000_1797992556-126/seg_%05d.ts <work>/scratch/tx_movie_47_local_01JR1G00000000000000000000_1797992556-126/index.m3u8
  ```
- **Browser:** first frame after 838 ms (640x360); currentTime 2.824 of 4.495; buffered [[0.083,4.495]]; frames presented 66; audio decoded 52336 B; source seconds seen [0,1,2]; finished: video-error
- **MediaError:** code 3: PipelineStatus::PIPELINE_ERROR_DECODE: Failed to send audio packet for decoding: {timestamp=3070000 duration=21333 size=343 is_key_frame=1 encrypted=0}
- **Playlist:** EVENT, 3 fragments, 4.214 s, endlist true, first seg_00000.ts, discontinuity true; fragments loaded 3; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **Server log:**
  ```
  transcoder | 2026-12-23T02:22:36.333561Z  WARN transcoder::session: ffmpeg: [mpegts @ 0x562d12395200] Error applying bitstream filters to an output packet for stream #0: Invalid data found when processing input session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126
  transcoder | 2026-12-23T02:22:36.334210Z  WARN transcoder::session: ffmpeg: [aost#0:1/copy @ 0x562d12386040] Error submitting a packet to the muxer: Invalid data found when processing input session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126
  transcoder | 2026-12-23T02:22:36.334291Z  WARN transcoder::session: ffmpeg: [out#0/hls @ 0x562d122af8c0] Error muxing a packet session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126
  transcoder | 2026-12-23T02:22:36.341297Z  WARN transcoder::session: ffmpeg exited unexpectedly session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126 code=Some(183)
  transcoder | 2026-12-23T02:22:36.341483Z  WARN transcoder::session: restarting ffmpeg with backoff session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126 attempt=1 backoff=100ms
  transcoder | 2026-12-23T02:22:36.523425Z  WARN transcoder::session: ffmpeg: [mpegts @ 0x55bad282e540] Error applying bitstream filters to an output packet for stream #0: Invalid data found when processing input session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126
  transcoder | 2026-12-23T02:22:36.523875Z  WARN transcoder::session: ffmpeg: [aost#0:1/copy @ 0x55bad282ddc0] Error submitting a packet to the muxer: Invalid data found when processing input session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126
  transcoder | 2026-12-23T02:22:36.523957Z  WARN transcoder::session: ffmpeg: [out#0/hls @ 0x55bad278e8c0] Error muxing a packet session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126
  transcoder | 2026-12-23T02:22:36.529612Z  WARN transcoder::session: ffmpeg exited unexpectedly session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126 code=Some(183)
  transcoder | 2026-12-23T02:22:36.529796Z  WARN transcoder::session: restarting ffmpeg with backoff session=tx:movie:47:local_01JR1G00000000000000000000:1797992556-126 attempt=2 backoff=200ms
  … 2 more lines
  ```
- **Attempts:** fail (838 ms), fail (897 ms), fail (829 ms), fail (790 ms)

### `t-corrupt-keyframe-mkv` — fail, consistent (failed 4/4)
*the 2 s keyframe itself is corrupted*

- **Reason:** MediaError code 3: PipelineStatus::PIPELINE_ERROR_DECODE: Failed to send video packet for decoding: {timestamp=1958000 duration=42000 size=2873 is_key_frame=0 encrypted=0}; playback did not advance 3 s past the first frame (advanced 1.645 s to currentTime 1.728, finished: video-error, buffered [[0.083,2.659]]); playback never reached source second 6: the picture got to second 1 (seen [0,1]), currentTime 1.728 of 2.659, finished: video-error, buffered [[0.083,2.659]]
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + aac 2ch; duration 8.042000, start_time 0.000000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 8, subtitle no
- **Plan:** video: copy · audio: copy · subs: none · mpegts · ffmpeg respawned x2 (-ss 4, 6)
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aekq (1990)/Rigfixture aekq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_18_local_01JR1G00000000000000000000_1797992572-130/seg_%05d.ts <work>/scratch/tx_movie_18_local_01JR1G00000000000000000000_1797992572-130/index.m3u8
  ffmpeg -hide_banner -loglevel warning -nostdin -ss 4 -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aekq (1990)/Rigfixture aekq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_18_local_01JR1G00000000000000000000_1797992572-130/seg_%05d.ts <work>/scratch/tx_movie_18_local_01JR1G00000000000000000000_1797992572-130/index.m3u8
  ffmpeg -hide_banner -loglevel warning -nostdin -ss 6 -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aekq (1990)/Rigfixture aekq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_18_local_01JR1G00000000000000000000_1797992572-130/seg_%05d.ts <work>/scratch/tx_movie_18_local_01JR1G00000000000000000000_1797992572-130/index.m3u8
  ```
- **Browser:** first frame after 811 ms (640x360); currentTime 1.728 of 2.659; buffered [[0.083,2.659]]; frames presented 40; audio decoded 35230 B; source seconds seen [0,1]; finished: video-error
- **MediaError:** code 3: PipelineStatus::PIPELINE_ERROR_DECODE: Failed to send video packet for decoding: {timestamp=1958000 duration=42000 size=2873 is_key_frame=0 encrypted=0}
- **Playlist:** EVENT, 3 fragments, 2.246 s, endlist true, first seg_00000.ts, discontinuity true; fragments loaded 3; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **Server log:**
  ```
  transcoder | 2026-12-23T02:22:52.202648Z  WARN transcoder::session: ffmpeg: [NULL @ 0x555a46b99880] Invalid NAL unit size (53265 > 2833). session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  transcoder | 2026-12-23T02:22:52.202750Z  WARN transcoder::session: ffmpeg: [NULL @ 0x555a46b99880] missing picture in access unit with size 2837 session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  transcoder | 2026-12-23T02:22:52.202833Z  WARN transcoder::session: ffmpeg: [mpegts @ 0x555a46c84200] Error applying bitstream filters to an output packet for stream #0: Invalid data found when processing input session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  transcoder | 2026-12-23T02:22:52.202872Z  WARN transcoder::session: ffmpeg: [aost#0:1/copy @ 0x555a46c75040] Error submitting a packet to the muxer: Invalid data found when processing input session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  transcoder | 2026-12-23T02:22:52.202898Z  WARN transcoder::session: ffmpeg: [out#0/hls @ 0x555a46b9e8c0] Error muxing a packet session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  transcoder | 2026-12-23T02:22:52.209127Z  WARN transcoder::session: ffmpeg exited unexpectedly session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130 code=Some(183)
  transcoder | 2026-12-23T02:22:52.209301Z  WARN transcoder::session: restarting ffmpeg with backoff session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130 attempt=1 backoff=100ms
  transcoder | 2026-12-23T02:22:52.412553Z  WARN transcoder::session: ffmpeg: [NULL @ 0x5645bed35880] Invalid NAL unit size (53265 > 2833). session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  transcoder | 2026-12-23T02:22:52.412743Z  WARN transcoder::session: ffmpeg: [NULL @ 0x5645bed35880] missing picture in access unit with size 2837 session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  transcoder | 2026-12-23T02:22:52.412924Z  WARN transcoder::session: ffmpeg: [mpegts @ 0x5645bedda540] Error applying bitstream filters to an output packet for stream #0: Invalid data found when processing input session=tx:movie:18:local_01JR1G00000000000000000000:1797992572-130
  … 6 more lines
  ```
- **Attempts:** fail (811 ms), fail (819 ms), fail (837 ms), fail (829 ms)

### `c-m2ts` — fail, consistent (failed 4/4)
*Blu-ray BDAV transport stream (192-byte packets)*

- **Reason:** the library scan did not index this file (Rigfixture aevq (1990).m2ts); it can never be played
- **Source (ffprobe):** mpegts: h264(High) 640x360 yuv420p + aac 2ch; duration 8.021333, start_time 1.462000
- **Request:** {}; caps null
- **Grant:** HTTP ? 
- **Plan:** n/a
- **Attempts:** fail, fail, fail, fail

### `seek-h264-mkv-at-5` — fail, consistent (failed 4/4)

- **Reason:** first frame shows source second 2, expected 3–6 for start_secs=5
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + aac 2ch; duration 12.021000, start_time -0.021000
- **Request:** {"start_secs":5}; keyframe prewarm: /api/transcode/warm -> 202; keyframe probe (ffprobe) finished; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 12, subtitle no
- **Plan:** video: copy · audio: copy · subs: none · mpegts · -ss 4
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -ss 4 -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture afbq (1990)/Rigfixture afbq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -start_number 2 -hls_segment_filename <work>/scratch/tx_movie_115_local_01JR1G00000000000000000000_1797992656-144/seg_%05d.ts <work>/scratch/tx_movie_115_local_01JR1G00000000000000000000_1797992656-144/index.m3u8
  ```
- **Browser:** first frame after 790 ms (640x360); currentTime 3.143 of 10.091; buffered [[0.083,10.091]]; frames presented 74; audio decoded 58946 B; source seconds seen [2,3,4,5]; finished: conditions-met
- **Playlist:** EVENT, 5 fragments, 9.968 s, endlist true, first seg_00002.ts, discontinuity false; fragments loaded 5; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **Server log:**
  ```
  transcoder | 2026-12-23T02:24:16.854646Z  INFO transcoder::session: ffmpeg completed (clean exit); keeping segments for drain session=tx:movie:115:local_01JR1G00000000000000000000:1797992656-144
  media-core | 2026-12-23T02:24:16.724825Z  INFO media_core::routes::stream: transcode required; handing off to transcoder path=<work>/library/movies/Rigfixture afbq (1990)/Rigfixture afbq (1990).mkv reason=container matroska not supported by client
  ```
- **Attempts:** fail (790 ms), fail (840 ms), fail (844 ms), fail (857 ms)

### `seek-ac3-51-mkv-at-5` — fail, consistent (failed 4/4)

- **Reason:** fatal hls.js error mediaError/bufferAppendError (Attempting to append to the audio SourceBuffer, but it does not exist); playback did not advance 3 s past the first frame (advanced 0.096 s to currentTime 0.179, finished: hls-fatal, buffered [[0.083,2.082]]); first frame shows source second 2, expected 3–6 for start_secs=5; no audio decoded although the source has ac3 6ch
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + ac3 6ch; duration 12.000000, start_time -0.005000
- **Request:** {"start_secs":5}; keyframe prewarm: /api/transcode/warm -> 202; keyframe probe (ffprobe) finished; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 12, subtitle no
- **Plan:** video: copy · audio: encode aac 2ch · subs: none · mpegts · -ss 4
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -ss 4 -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture afgq (1990)/Rigfixture afgq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a aac -ac 2 -b:a 256k -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -start_number 2 -hls_segment_filename <work>/scratch/tx_movie_177_local_01JR1G00000000000000000000_1797992732-154/seg_%05d.ts <work>/scratch/tx_movie_177_local_01JR1G00000000000000000000_1797992732-154/index.m3u8
  ```
- **Browser:** first frame after 911 ms (640x360); currentTime 0.179 of 4; buffered [[0.083,2.082]]; frames presented 3; audio decoded 0 B; source seconds seen [2]; finished: hls-fatal
- **Playlist:** EVENT, 2 fragments, 4 s, endlist false, first seg_00002.ts, discontinuity false; fragments loaded 2; buffer codecs {"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null},"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"}}
- **hls.js errors:**
  - 978 ms mediaError/bufferAppendError FATAL: Attempting to append to the audio SourceBuffer, but it does not exist
- **Server log:**
  ```
  media-core | 2026-12-23T02:25:32.123808Z  INFO media_core::routes::stream: transcode required; handing off to transcoder path=<work>/library/movies/Rigfixture afgq (1990)/Rigfixture afgq (1990).mkv reason=container matroska not supported by client
  ```
- **Attempts:** fail (911 ms), fail (906 ms), fail (846 ms), fail (802 ms)

### `seek-large-start-ts-at-5` — fail, consistent (failed 4/4)
*resume into a file whose PTS starts at 24 h*

- **Reason:** first frame shows source second 0, expected 3–6 for start_secs=5
- **Source (ffprobe):** mpegts: h264(High) 640x360 yuv420p + aac 2ch; duration 12.032000, start_time 86399.978667
- **Request:** {"start_secs":5}; keyframe prewarm: /api/transcode/warm -> 202; keyframe probe (ffprobe) finished; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 12, subtitle no
- **Plan:** video: copy · audio: copy · subs: none · mpegts
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture afiq (1990)/Rigfixture afiq (1990).ts -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_140_local_01JR1G00000000000000000000_1797992755-159/seg_%05d.ts <work>/scratch/tx_movie_140_local_01JR1G00000000000000000000_1797992755-159/index.m3u8
  ```
- **Browser:** first frame after 803 ms (640x360); currentTime 3.169 of 12.094; buffered [[0.083,12.094]]; frames presented 73; audio decoded 55893 B; source seconds seen [0,1,2,3]; finished: conditions-met
- **Playlist:** EVENT, 6 fragments, 12 s, endlist true, first seg_00000.ts, discontinuity false; fragments loaded 6; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **Server log:**
  ```
  transcoder | 2026-12-23T02:25:55.575856Z  INFO transcoder::session: ffmpeg completed (clean exit); keeping segments for drain session=tx:movie:140:local_01JR1G00000000000000000000:1797992755-159
  media-core | 2026-12-23T02:25:55.293664Z  INFO media_core::routes::stream: transcode required; handing off to transcoder path=<work>/library/movies/Rigfixture afiq (1990)/Rigfixture afiq (1990).ts reason=container mpegts not supported by client
  ```
- **Attempts:** fail (803 ms), fail (769 ms), fail (767 ms), fail (978 ms)

## Evidence for 8 and 9 (reworked subtitle cases, `main` at `ba5d742a`)

The subtitle lines in the list above are the first version's wording. The current evidence:

### `s-movtext-mp4` — fail, consistent (failed 3/3)
*text track inside a direct-played mp4*

- **Reason:** text subtitle (eng) not delivered: no track offered (route none, delivery progressive, plan subtitle: none)
- **Source (ffprobe):** mov: h264(High) 640x360 yuv420p + aac 2ch [eng] + subtitle:mov_text [eng]; duration 8.020833, start_time 0.000000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** progressive, durationSecs 8, subtitle no
- **Plan:** direct play (original file, no ffmpeg)
- **Browser:** first frame after 71 ms (640x360); currentTime 1.533 of 8.021; buffered [[0,8.021]]; frames presented 37; audio decoded 29046 B; source seconds seen [0,1]; finished: conditions-met
- **Subtitles:** {"route":"none","tracks":[],"polls":0,"pending":false,"list_status":null,"settled_ms":24,"selection":"single sidecar: <track default={forced}>","auto_key":null,"shown_key":null,"offset_secs":0,"start_secs":null,"on_screen":[],"mounted_ms":124,"track_cues_after_shift":null,"playing_audio_language":null,"settled":true,"text_tracks":0,"cue_count":0,"played":[0.01,1.53],"burn":{"frames_in_cue":0,"frames_outside":0,"bright_in":null,"bright_out":null}}
- **Attempts:** fail (71 ms), fail (32 ms), fail (26 ms)

### `s-pgs-forced-mkv` — fail, consistent (failed 3/3)
*forced PGS under English audio: shown without being asked*

- **Reason:** image subtitle (eng, forced) not delivered: no track offered (route none, delivery hls, plan subtitle: none)
- **Source (ffprobe):** matroska: h264(High) 640x360 yuv420p + aac 2ch [eng] + subtitle:hdmv_pgs_subtitle [eng]; duration 8.042000, start_time 0.000000
- **Request:** {}; caps {"containers":["mp4"],"video_codecs":["h264","av1"],"max_height":2160,"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":false,"alt_audio":true}
- **Grant:** hls, durationSecs 8, subtitle no
- **Plan:** video: copy · audio: copy · subs: none · mpegts
- **ffmpeg:**
  ```
  ffmpeg -hide_banner -loglevel warning -nostdin -fflags +genpts -protocol_whitelist file -i <work>/library/movies/Rigfixture aagq (1990)/Rigfixture aagq (1990).mkv -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list -hls_playlist_type event -hls_segment_filename <work>/scratch/tx_movie_3_local_01JR1G00000000000000000000_1797996968-7/seg_%05d.ts <work>/scratch/tx_movie_3_local_01JR1G00000000000000000000_1797996968-7/index.m3u8
  ```
- **Browser:** first frame after 628 ms (640x360); currentTime 3.152 of 8.083; buffered [[0.083,8.083]]; frames presented 74; audio decoded 55131 B; source seconds seen [0,1,2,3]; finished: conditions-met
- **Playlist:** EVENT, 4 fragments, 7.968 s, endlist true, first seg_00000.ts, discontinuity false; fragments loaded 4; buffer codecs {"audio":{"codec":"mp4a.40.2","levelCodec":"mp4a.40.2","container":"audio/mp4"},"video":{"codec":"avc1.64001e","levelCodec":null,"container":"video/mp4"},"tracks":{"codec":null,"levelCodec":null,"container":null}}
- **Subtitles:** {"route":"none","tracks":[],"polls":0,"pending":false,"list_status":null,"settled_ms":521,"selection":"single sidecar: <track default={forced}>","auto_key":null,"shown_key":null,"offset_secs":0,"start_secs":null,"on_screen":[],"mounted_ms":621,"track_cues_after_shift":null,"playing_audio_language":null,"settled":true,"text_tracks":0,"cue_count":0,"played":[0.09,3.15],"burn":{"frames_in_cue":48,"frames_outside":26,"bright_in":0.1568,"bright_out":0.1806}}
- **Server log:**
  ```
  transcoder | 2026-12-23T03:36:08.403723Z DEBUG transcoder::plan: dropping image-only subtitles (burn-in not yet supported) path=<work>/library/movies/Rigfixture aagq (1990)/Rigfixture aagq (1990).mkv
  transcoder | 2026-12-23T03:36:08.455591Z  INFO transcoder::session: ffmpeg completed (clean exit); keeping segments for drain session=tx:movie:3:local_01JR1G00000000000000000000:1797996968-7
  media-core | 2026-12-23T03:36:08.402392Z  INFO media_core::routes::stream: transcode required; handing off to transcoder path=<work>/library/movies/Rigfixture aagq (1990)/Rigfixture aagq (1990).mkv reason=container matroska not supported by client
  ```
- **Attempts:** fail (628 ms), fail (647 ms), fail (616 ms)

