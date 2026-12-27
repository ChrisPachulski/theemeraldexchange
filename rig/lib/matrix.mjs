// The file matrix. Every entry has a STABLE id (never renumber or reuse one),
// a category, the container extension, and a recipe that synthesises the clip
// with local ffmpeg. Optional fields:
//   audio:    false when the source deliberately has no audio (default true)
//   request:  { start_secs, force_hls, caps } — how playback is asked for
//             (default: exactly what the SPA sends: probed caps, no offset)
//   subs:     { expect: [{ kind, language, forced, cues, optional }], autoShow }
//             — the subtitle tracks a viewer must be offered (known text at
//             known title times) and whether one must show by itself.
//             (legacy: 'text' = at least one cue arrives)
//   fresh:    true — the file enters the library only when its case starts
//   firstSec: [min, max] — which SOURCE second the first decoded frame may
//             show (default [0, 1]; seek cases default to the offset window)
//   reach:    N — keep playing until a frame shows SOURCE second N (cases
//             whose trouble sits mid-file must be played through it)
//   film:     { from, to, lost: [..], maxRepeat } — continuity by the clock
//             strip: every SOURCE second from..to must be shown except the
//             `lost` ones (a damaged stretch may be unreadable), and the
//             picture may step BACK at most maxRepeat seconds (a repair may
//             show up to one GOP again, never more). Clips up to 16 s only.
//   warm:     true — ask the transcoder to cache the file's keyframes first
//             (POST /api/transcode/warm, what media-core and the boot warmer
//             do). A settled library is warm; a just-added file is cold. A
//             copy-remux RESUME is planned differently in the two states.
//   request.caps: 'wide' | 'wide-dv' | 'native' — see the sections below
//   switchAudio: N — once playing, pick audio track N in the player's Audio
//             menu (hls.audioTrack) and require playback and audio to go on
//   expectMap: '0:a:1' — the audio stream the transcoder must pick (read from
//             the ffmpeg command line)
//   titleSuffix: extra text in the library file name (awkward paths)
//   same:     'other-id' — play that case's clip (expensive fixtures are made once)
//   blocked:  a fixed reason — the entry is listed but not run
//   note:     shown in the report
//
// Clips are 8 s, 640x360@24, 2 s GOP unless the case is about something else.

import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { buildPgsFromBitmaps, buildPgsSup, clockFilter, renderSubtitleBitmap, SRT_TEXT } from './fixtures.mjs'

const cases = []
const add = (id, category, ext, make, extra = {}) => cases.push({ id, category, ext, make, ...extra })

// ── video codecs ────────────────────────────────────────────────────────────
add('v-h264-baseline-mp4', 'video', 'mp4', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libx264', '-preset', 'veryfast', '-profile:v', 'baseline', '-pix_fmt', 'yuv420p', '-g', '48', ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-h264-high-mp4', 'video', 'mp4', (h) => h.baseAv(h.out, { vextra: ['-profile:v', 'high'], fmt: ['-movflags', '+faststart'] }))
add('v-h264-high-mkv', 'video', 'mkv', (h) => h.baseAv(h.out, { vextra: ['-profile:v', 'high'] }))
add('v-h264-hi10p-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libx264', '-preset', 'veryfast', '-profile:v', 'high10', '-pix_fmt', 'yuv420p10le', '-g', '48', ...h.aac(2), ...h.DET, h.out]))
add('v-h264-hi10p-mp4', 'video', 'mp4', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libx264', '-preset', 'veryfast', '-profile:v', 'high10', '-pix_fmt', 'yuv420p10le', '-g', '48', ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-h264-yuv444-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libx264', '-preset', 'veryfast', '-profile:v', 'high444', '-pix_fmt', 'yuv444p', '-g', '48', ...h.aac(2), ...h.DET, h.out]))
add('v-h264-yuv422-mp4', 'video', 'mp4', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libx264', '-preset', 'veryfast', '-profile:v', 'high422', '-pix_fmt', 'yuv422p', '-g', '48', ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))

const x265 = (h, { pix = 'yuv420p', params = '', tag = null, extra = [] } = {}) => [
  '-c:v', 'libx265', '-preset', 'ultrafast', '-pix_fmt', pix,
  '-x265-params', `log-level=error:keyint=48:min-keyint=48:pools=2${params ? `:${params}` : ''}`,
  ...(tag ? ['-tag:v', tag] : []), ...extra,
]
const HDR10 = 'colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400:hdr10=1:repeat-headers=1'
// The source is SDR BT.709; convert it properly (SDR white at 203 nits) so the
// HDR fixtures hold plausible PQ/HLG code values, then tag and signal them.
const HDR10_TAGS = ['-vf', 'zscale=tin=bt709:pin=bt709:min=bt709:rin=tv:t=smpte2084:p=bt2020:m=bt2020nc:r=tv:npl=203,format=yuv420p10le', '-color_primaries', 'bt2020', '-color_trc', 'smpte2084', '-colorspace', 'bt2020nc']
const HLG = 'colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc:repeat-headers=1'
const HLG_TAGS = ['-vf', 'zscale=tin=bt709:pin=bt709:min=bt709:rin=tv:t=arib-std-b67:p=bt2020:m=bt2020nc:r=tv:npl=203,format=yuv420p10le', '-color_primaries', 'bt2020', '-color_trc', 'arib-std-b67', '-colorspace', 'bt2020nc']

add('v-hevc-8bit-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h), ...h.aac(2), ...h.DET, h.out]))
add('v-hevc-8bit-mp4-hvc1', 'video', 'mp4', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { tag: 'hvc1' }), ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-hevc-8bit-mp4-hev1', 'video', 'mp4', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { tag: 'hev1' }), ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-hevc-10bit-sdr-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le' }), ...h.aac(2), ...h.DET, h.out]))
add('v-hevc-hdr10-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]))
add('v-hevc-hdr10-mp4', 'video', 'mp4', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: HDR10, tag: 'hvc1', extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-hevc-hlg-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: HLG, extra: HLG_TAGS }), ...h.aac(2), ...h.DET, h.out]))
add('v-hevc-hdr10-eac3-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), '-c:a', 'eac3', '-b:a', '384k', '-ac', '6', ...h.DET, h.out]),
  { note: 'the typical UHD rip: HDR10 video + E-AC-3 5.1' })

add('v-hevc-pq-no-mastering-metadata-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: 'colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:repeat-headers=1', extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]),
  { note: 'PQ/BT.2020 with NO mastering-display or content-light metadata' })
add('v-av1-hdr10-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...HDR10_TAGS, '-c:v', 'libsvtav1', '-preset', '10', '-g', '48', '-pix_fmt', 'yuv420p10le', '-svtav1-params', 'lp=2:color-primaries=9:transfer-characteristics=16:matrix-coefficients=9', ...h.aac(2), ...h.DET, h.out]), { note: 'AV1 10-bit PQ/BT.2020' })
add('v-vp9-hdr10-webm', 'video', 'webm', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...HDR10_TAGS, '-c:v', 'libvpx-vp9', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '1M', '-g', '48', '-pix_fmt', 'yuv420p10le', '-profile:v', '2', '-c:a', 'libopus', '-b:a', '96k', '-ac', '2', ...h.DET, h.out]), { note: 'VP9 profile 2 PQ/BT.2020' })
add('v-dolby-vision-p81-mkv', 'video', 'mkv', async (h) => { await dolbyVision(h, 'mkv') }, { note: 'Dolby Vision profile 8.1 (HDR10-compatible base layer)' })
add('v-dolby-vision-p81-mp4', 'video', 'mp4', async (h) => { await dolbyVision(h, 'mp4') }, { note: 'Dolby Vision profile 8.1 in mp4 (dvh1/hvc1 + dvvC)' })
add('v-dolby-vision-p5-mkv', 'video', 'mkv', async (h) => { await dolbyVision(h, 'mkv', 5) }, { note: 'Dolby Vision profile 5 (IPT-PQ-C2, no HDR10 fallback layer)' })

add('v-av1-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libsvtav1', '-preset', '10', '-g', '48', '-pix_fmt', 'yuv420p', '-svtav1-params', 'lp=2', ...h.aac(2), ...h.DET, h.out]))
add('v-av1-mp4', 'video', 'mp4', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libsvtav1', '-preset', '10', '-g', '48', '-pix_fmt', 'yuv420p', '-svtav1-params', 'lp=2', ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-av1-10bit-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libsvtav1', '-preset', '10', '-g', '48', '-pix_fmt', 'yuv420p10le', '-svtav1-params', 'lp=2', ...h.aac(2), ...h.DET, h.out]))
add('v-vp9-webm', 'video', 'webm', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libvpx-vp9', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '1M', '-g', '48', '-pix_fmt', 'yuv420p', '-c:a', 'libopus', '-b:a', '96k', '-ac', '2', ...h.DET, h.out]))
add('v-vp9-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libvpx-vp9', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '1M', '-g', '48', '-pix_fmt', 'yuv420p', ...h.aac(2), ...h.DET, h.out]))
add('v-vp9-profile2-10bit-webm', 'video', 'webm', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libvpx-vp9', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '1M', '-g', '48', '-pix_fmt', 'yuv420p10le', '-profile:v', '2', '-c:a', 'libopus', '-b:a', '96k', '-ac', '2', ...h.DET, h.out]))
add('v-vp8-webm', 'video', 'webm', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libvpx', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '1M', '-g', '48', '-c:a', 'libvorbis', '-ac', '2', ...h.DET, h.out]))
add('v-mpeg2-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'mpeg2video', '-b:v', '3M', '-g', '12', '-pix_fmt', 'yuv420p', '-c:a', 'ac3', '-b:a', '192k', '-ac', '2', ...h.DET, h.out]))
add('v-mpeg2-ts', 'video', 'ts', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'mpeg2video', '-b:v', '3M', '-g', '12', '-pix_fmt', 'yuv420p', '-c:a', 'mp2', '-b:a', '192k', '-ac', '2', ...h.DET, h.out]))
add('v-mpeg4asp-avi', 'video', 'avi', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libxvid', '-b:v', '1500k', '-g', '48', '-bf', '2', '-c:a', 'libmp3lame', '-b:a', '128k', '-ac', '2', ...h.DET, h.out]),
  { note: 'Xvid with B-frames + MP3 in AVI (packed-bitstream era file)' })
add('v-mpeg4asp-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'mpeg4', '-b:v', '1500k', '-g', '48', '-c:a', 'libmp3lame', '-b:a', '128k', '-ac', '2', ...h.DET, h.out]))
add('v-msmpeg4v3-avi', 'video', 'avi', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'msmpeg4', '-b:v', '1500k', '-g', '48', '-c:a', 'libmp3lame', '-b:a', '128k', '-ac', '2', ...h.DET, h.out]), { note: 'DivX 3 (MS-MPEG4 v3)' })
add('v-mjpeg-mov', 'video', 'mov', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'mjpeg', '-q:v', '5', '-pix_fmt', 'yuvj420p', '-c:a', 'pcm_s16le', '-ac', '2', ...h.DET, h.out]), { note: 'camera-style MJPEG + PCM in MOV' })
add('v-prores-mov', 'video', 'mov', (h) => h.ff([...h.vsrc({ dur: 6 }), ...h.asrc({ dur: 6 }), '-c:v', 'prores_ks', '-profile:v', '1', '-pix_fmt', 'yuv422p10le', '-c:a', 'pcm_s24le', '-ac', '2', ...h.DET, h.out]))

// ── scan type, size, frame rate ─────────────────────────────────────────────
add('v-h264-interlaced-ts', 'video', 'ts', (h) =>
  h.ff([...h.vsrc({ size: '720x576', rate: '50' }), ...h.asrc(), '-vf', 'interlace=scan=tff', '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-flags', '+ilme+ildct', '-x264opts', 'tff=1', '-g', '50', ...h.aac(2), ...h.DET, h.out]),
  { note: '576i25 TFF H.264 (broadcast capture)' })
// The interlace filter sets the bottom field first in both 480i recipes.
// FFmpeg 9 rejects the old output option -top for MPEG-2.
add('v-mpeg2-interlaced-480i-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc({ size: '720x480', rate: '60000/1001' }), ...h.asrc(), '-vf', 'interlace=scan=bff,setsar=8/9', '-c:v', 'mpeg2video', '-b:v', '4M', '-flags', '+ilme+ildct', '-g', '15', '-pix_fmt', 'yuv420p', '-c:a', 'ac3', '-b:a', '192k', '-ac', '2', ...h.DET, h.out]),
  { note: 'DVD-style NTSC 480i BFF MPEG-2, SAR 8:9, AC-3' })
add('v-h264-4k-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc({ size: '3840x2160', dur: 6 }), ...h.asrc({ dur: 6 }), '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-g', '48', ...h.aac(2), ...h.DET, h.out]))
add('v-hevc-4k-hdr10-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc({ size: '3840x2160', dur: 6 }), ...h.asrc({ dur: 6 }), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]))
add('v-h264-nonmod16-958x402-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc({ size: '958x402' }), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, h.out]), { note: 'scope crop, neither dimension a multiple of 16' })
add('v-h264-odd-853x479-yuv444-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc({ size: '854x480' }), ...h.asrc(), '-vf', 'format=yuv444p,crop=853:479:0:0:exact=1', '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv444p', '-g', '48', ...h.aac(2), ...h.DET, h.out]), { note: 'odd width AND height (only legal in 4:4:4)' })
add('v-mpeg4-nonmod4-638x358-avi', 'video', 'avi', (h) =>
  h.ff([...h.vsrc({ size: '638x358' }), ...h.asrc(), '-c:v', 'mpeg4', '-b:v', '1500k', '-g', '48', '-c:a', 'libmp3lame', '-b:a', '128k', '-ac', '2', ...h.DET, h.out]), { note: 'mod-2 but not mod-4 size in an old codec' })
add('v-h264-anamorphic-pal-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc({ size: '720x576', rate: '25' }), ...h.asrc(), '-vf', 'setsar=16/11', ...h.x264(['-g', '50']), ...h.aac(2), ...h.DET, h.out]), { note: '720x576 SAR 16:11 (16:9 anamorphic PAL)' })
add('v-h264-anamorphic-mp4', 'video', 'mp4', (h) =>
  h.ff([...h.vsrc({ size: '720x576', rate: '25' }), ...h.asrc(), '-vf', 'setsar=16/11', ...h.x264(['-g', '50']), ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-h264-vfr-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc({ rate: '60' }), ...h.asrc(), '-vf', "select='lt(mod(n\\,7)\\,3)+lt(n\\,90)'", '-fps_mode', 'vfr', ...h.x264(['-g', '60']), ...h.aac(2), ...h.DET, h.out]), { note: 'variable frame rate: 60 fps for 1.5 s, then irregular frame drops', reach: 6 })
add('v-h264-vfr-mp4', 'video', 'mp4', (h) =>
  h.ff([...h.vsrc({ rate: '60' }), ...h.asrc(), '-vf', "select='lt(mod(n\\,7)\\,3)+lt(n\\,90)'", '-fps_mode', 'vfr', ...h.x264(['-g', '60']), ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))
add('v-h264-60fps-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc({ rate: '60' }), ...h.asrc(), ...h.x264(['-g', '120']), ...h.aac(2), ...h.DET, h.out]))
add('v-h264-10fps-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc({ rate: '10' }), ...h.asrc(), ...h.x264(['-g', '20']), ...h.aac(2), ...h.DET, h.out]))
add('v-h264-23976-mkv', 'video', 'mkv', (h) => h.ff([...h.vsrc({ rate: '24000/1001' }), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, h.out]))
add('v-h264-long-gop-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-g', '9999', '-keyint_min', '9999', '-sc_threshold', '0', ...h.aac(2), ...h.DET, h.out]),
  { note: 'one keyframe for the whole clip (a copy-remux cannot cut a second segment)', reach: 6 })
add('v-h264-open-gop-mkv', 'video', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-g', '48', '-bf', '3', '-x264opts', 'open-gop=1:b-pyramid=normal', ...h.aac(2), ...h.DET, h.out]))
add('v-h264-rotated-90-mov', 'video', 'mov', async (h) => {
  const t = h.tmp('a.mov')
  await h.baseAv(t)
  await h.ff(['-display_rotation', '90', '-i', t, '-c', 'copy', ...h.DET, h.out])
}, { note: 'phone clip: display-matrix rotation 90 degrees' })
add('v-h264-portrait-mp4', 'video', 'mp4', (h) =>
  h.ff([...h.vsrc({ size: '360x640' }), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-movflags', '+faststart', h.out]))

// ── audio ───────────────────────────────────────────────────────────────────
const withAudio = (acodec, { ch = 2, ext = 'mkv', fmt = [], dur = 8 } = {}) => (h) =>
  h.ff([...h.vsrc({ dur }), ...h.asrc({ dur }), ...h.x264(), ...acodec, '-ac', String(ch), ...h.DET, ...fmt, h.out])
const FAST = ['-movflags', '+faststart']
add('a-aac-stereo-mkv', 'audio', 'mkv', withAudio(['-c:a', 'aac', '-b:a', '128k']))
add('a-aac-mono-mkv', 'audio', 'mkv', withAudio(['-c:a', 'aac', '-b:a', '64k'], { ch: 1 }))
add('a-aac-51-mkv', 'audio', 'mkv', withAudio(['-c:a', 'aac', '-b:a', '256k'], { ch: 6 }))
add('a-aac-51-mp4', 'audio', 'mp4', withAudio(['-c:a', 'aac', '-b:a', '256k'], { ch: 6, fmt: FAST }), { note: 'the direct-play candidate whose 6-channel AAC Chrome MSE rejects' })
add('a-aac-71-mkv', 'audio', 'mkv', withAudio(['-c:a', 'aac', '-b:a', '384k'], { ch: 8 }))
add('a-aac-71-mp4', 'audio', 'mp4', withAudio(['-c:a', 'aac', '-b:a', '384k'], { ch: 8, fmt: FAST }))
add('a-aac-44100-mp4', 'audio', 'mp4', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), '-c:a', 'aac', '-b:a', '128k', '-ac', '2', '-ar', '44100', ...h.DET, ...FAST, h.out]))
add('a-ac3-51-mkv', 'audio', 'mkv', withAudio(['-c:a', 'ac3', '-b:a', '448k'], { ch: 6 }))
add('a-ac3-51-mp4', 'audio', 'mp4', withAudio(['-c:a', 'ac3', '-b:a', '448k'], { ch: 6, fmt: FAST }))
add('a-ac3-stereo-mkv', 'audio', 'mkv', withAudio(['-c:a', 'ac3', '-b:a', '192k']))
add('a-eac3-51-mkv', 'audio', 'mkv', withAudio(['-c:a', 'eac3', '-b:a', '384k'], { ch: 6 }))
add('a-eac3-51-mp4', 'audio', 'mp4', withAudio(['-c:a', 'eac3', '-b:a', '384k'], { ch: 6, fmt: FAST }))
add('a-eac3-71-mkv', 'audio', 'mkv', withAudio(['-c:a', 'eac3', '-b:a', '768k'], { ch: 8 }), { blockedHint: 'needs a real E-AC-3 7.1 sample', note: 'needs an E-AC-3 encoder with dependent substreams' })
add('a-truehd-51-mkv', 'audio', 'mkv', withAudio(['-c:a', 'truehd', '-strict', '-2'], { ch: 6 }))
add('a-truehd-71-mkv', 'audio', 'mkv', withAudio(['-c:a', 'truehd', '-strict', '-2'], { ch: 8 }), { blockedHint: 'needs a real TrueHD 7.1 sample' })
add('a-dts-51-mkv', 'audio', 'mkv', withAudio(['-c:a', 'dca', '-strict', '-2', '-b:a', '1509k'], { ch: 6 }))
add('a-flac-stereo-mkv', 'audio', 'mkv', withAudio(['-c:a', 'flac']))
add('a-flac-51-mkv', 'audio', 'mkv', withAudio(['-c:a', 'flac'], { ch: 6 }))
add('a-opus-stereo-mkv', 'audio', 'mkv', withAudio(['-c:a', 'libopus', '-b:a', '96k']))
add('a-opus-51-mkv', 'audio', 'mkv', withAudio(['-c:a', 'libopus', '-b:a', '256k', '-mapping_family', '1'], { ch: 6 }))
add('a-opus-mp4', 'audio', 'mp4', withAudio(['-c:a', 'libopus', '-b:a', '96k'], { fmt: FAST }))
add('a-mp3-stereo-mkv', 'audio', 'mkv', withAudio(['-c:a', 'libmp3lame', '-b:a', '160k']))
add('a-mp3-mp4', 'audio', 'mp4', withAudio(['-c:a', 'libmp3lame', '-b:a', '160k'], { fmt: FAST }))
add('a-vorbis-mkv', 'audio', 'mkv', withAudio(['-c:a', 'libvorbis', '-q:a', '4']))
add('a-pcm-s16le-mkv', 'audio', 'mkv', withAudio(['-c:a', 'pcm_s16le']))
add('a-pcm-s24le-51-mov', 'audio', 'mov', withAudio(['-c:a', 'pcm_s24le'], { ch: 6 }))
add('a-mp2-ts', 'audio', 'ts', withAudio(['-c:a', 'mp2', '-b:a', '192k']))
add('a-none-mkv', 'audio', 'mkv', (h) => h.baseAv(h.out, { audio: false }), { audio: false })
add('a-none-mp4', 'audio', 'mp4', (h) => h.baseAv(h.out, { audio: false, fmt: FAST }), { audio: false })
add('a-none-hevc-mkv', 'audio', 'mkv', (h) => h.ff([...h.vsrc(), ...x265(h), '-an', ...h.DET, h.out]), { audio: false })
add('a-multi-aac-ac3-dts-mkv', 'audio', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.asrc({ freq: 660 }), ...h.asrc({ freq: 880 }), '-map', '0:v', '-map', '1:a', '-map', '2:a', '-map', '3:a', ...h.x264(),
    '-c:a:0', 'aac', '-ac:a:0', '2', '-c:a:1', 'ac3', '-ac:a:1', '6', '-c:a:2', 'dca', '-strict', '-2', '-ac:a:2', '6',
    ...h.DET, '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=fra', '-metadata:s:a:2', 'language=deu', h.out]),
  { note: 'three audio tracks: AAC 2.0 eng, AC-3 5.1 fra, DTS 5.1 deu' })
add('a-multi-foreign-default-mkv', 'audio', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc({ freq: 660 }), ...h.asrc(), '-map', '0:v', '-map', '1:a', '-map', '2:a', ...h.x264(),
    '-c:a:0', 'ac3', '-ac:a:0', '6', '-c:a:1', 'eac3', '-ac:a:1', '6',
    ...h.DET, '-metadata:s:a:0', 'language=ita', '-metadata:s:a:1', 'language=eng', '-disposition:a:0', 'default', '-disposition:a:1', '0', h.out]),
  { expectMap: '0:a:1', note: 'first/default track Italian AC-3, second English E-AC-3: the English one must play' })
add('a-multi-aac-mp4', 'audio', 'mp4', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.asrc({ freq: 660 }), '-map', '0:v', '-map', '1:a', '-map', '2:a', ...h.x264(), '-c:a', 'aac', '-ac', '2',
    ...h.DET, '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=spa', ...FAST, h.out]),
  { note: 'two AAC tracks in a direct-playable mp4' })
const MULTI3 = (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.asrc({ freq: 660 }), ...h.asrc({ freq: 880 }), '-map', '0:v', '-map', '1:a', '-map', '2:a', '-map', '3:a', ...h.x264(),
    '-c:a:0', 'aac', '-ac:a:0', '2', '-c:a:1', 'ac3', '-ac:a:1', '6', '-c:a:2', 'dca', '-strict', '-2', '-ac:a:2', '6',
    ...h.DET, '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=fra', '-metadata:s:a:2', 'language=deu', h.out])
add('a-multi-switch-to-ac3-mkv', 'audio', 'mkv', MULTI3, { switchAudio: 1, note: 'start on AAC eng, then pick the AC-3 fra track in the Audio menu' })
add('a-multi-switch-to-dts-mkv', 'audio', 'mkv', MULTI3, { switchAudio: 2, note: 'start on AAC eng, then pick the DTS deu track in the Audio menu' })
add('a-dtshd-ma-71-mkv', 'audio', 'mkv', () => {}, { blocked: 'needs a real DTS-HD MA sample (ffmpeg only encodes the DTS core)' })
add('a-truehd-atmos-mkv', 'audio', 'mkv', () => {}, { blocked: 'needs a real TrueHD Atmos sample (no open encoder writes the Atmos substream)' })
add('a-audio-starts-late-mkv', 'audio', 'mkv', async (h) => {
  const v = h.tmp('v.mkv')
  await h.baseAv(v, { audio: false })
  await h.ff(['-i', v, '-itsoffset', '3', ...h.asrc({ dur: 5 }), '-map', '0:v', '-map', '1:a', '-c:v', 'copy', '-c:a', 'ac3', '-ac', '6', ...h.DET, h.out])
}, { note: 'AC-3 5.1 that starts 3 s after the video (commentary/late-start track)', reach: 6 })
add('a-audio-shorter-mkv', 'audio', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc({ dur: 3 }), ...h.x264(), ...h.aac(2), ...h.DET, h.out]), { note: 'audio ends 5 s before the video', reach: 6 })

// ── subtitles ───────────────────────────────────────────────────────────────
const withSubs = (subCodec, { ext = 'mkv', fmt = [], forced = false } = {}) => async (h) => {
  const base = h.tmp('base.mkv')
  await h.baseAv(base)
  const srt = h.tmp('subs.srt')
  h.write(srt, SRT_TEXT)
  await h.ff(['-i', base, '-i', srt, '-map', '0', '-map', '1', '-c:v', 'copy', '-c:a', 'copy', '-c:s', subCodec, ...h.DET,
    '-metadata:s:s:0', 'language=eng', ...(forced ? ['-disposition:s:0', 'default+forced'] : ['-disposition:s:0', 'default']), ...fmt, h.out])
}
const pgsBase = async (h) => {
  const base = h.tmp('base.mkv')
  await h.baseAv(base)
  const sup = h.tmp('subs.sup')
  h.write(sup, buildPgsSup())
  const pgs = h.tmp('pgs.mkv')
  await h.ff(['-i', base, '-i', sup, '-map', '0', '-map', '1', '-c', 'copy', ...h.DET, '-metadata:s:s:0', 'language=eng', '-disposition:s:0', 'default', pgs])
  return pgs
}

// @subs-begin  (this block is keyed per subtitle case, not in the shared cache key)
// Subtitle fixtures say known sentences at known title times, as text or as
// pictures of that text, with English audio (a forced track is only shown by
// itself when it is in the audio's language).
const TEXT_CUES = [{ start: 0.5, end: 3, text: 'The harbor lights are green tonight' }, { start: 3.5, end: 7, text: 'Nobody answered the second bell' }]
const IMAGE_CUES = [{ start: 1, end: 3, text: 'The harbor lights are green tonight' }, { start: 4, end: 7, text: 'Nobody answered the second bell' }]
const RESUME_CUES = [{ start: 1, end: 3, text: 'The harbor lights are green tonight' }, { start: 4, end: 11, text: 'Nobody answered the second bell' }]
const FRENCH_CUES = [{ start: 1, end: 3, text: 'Le phare du port est vert ce soir' }, { start: 4, end: 7, text: 'Personne ne repond a la cloche' }]
const srtOf = (cues) => {
  const t = (x) => `${new Date(x * 1000).toISOString().slice(11, 23).replace('.', ',')}`
  return cues.map((c, i) => `${i + 1}\n${t(c.start)} --> ${t(c.end)}\n${c.text}\n`).join('\n')
}
const ENG_AUDIO = ['-metadata:s:a:0', 'language=eng']
const subBase = async (h, { dur = 8, hdr = false } = {}) => {
  const f = h.tmp('base.mkv')
  await h.ff([...h.vsrc({ dur }), ...h.asrc({ dur }), ...(hdr ? x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }) : h.x264()), ...h.aac(2), ...h.DET, ...ENG_AUDIO, f])
  return f
}
const textSubs = (codec, { forced = false, fmt = [] } = {}) => async (h) => {
  const base = await subBase(h)
  const srt = h.tmp('subs.srt')
  h.write(srt, srtOf(TEXT_CUES))
  await h.ff(['-i', base, '-i', srt, '-map', '0', '-map', '1', '-c:v', 'copy', '-c:a', 'copy', '-c:s', codec, ...h.DET, ...ENG_AUDIO,
    '-metadata:s:s:0', 'language=eng', '-disposition:s:0', forced ? 'default+forced' : 'default', ...fmt, h.out])
}
/** base + a PGS track drawn from `cues`; returns the muxed mkv. */
const withPgs = async (h, { cues = IMAGE_CUES, forced = false, language = 'eng', dur = 8, hdr = false } = {}) => {
  const base = await subBase(h, { dur, hdr })
  const drawn = []
  for (const c of cues) drawn.push({ start: c.start, end: c.end, bitmap: await renderSubtitleBitmap(c.text) })
  const sup = h.tmp('subs.sup')
  h.write(sup, buildPgsFromBitmaps({ cues: drawn }))
  const out = h.tmp('pgs.mkv')
  await h.ff(['-i', base, '-i', sup, '-map', '0', '-map', '1', '-c', 'copy', ...h.DET, ...ENG_AUDIO, '-metadata:s:s:0', `language=${language}`, '-disposition:s:0', forced ? 'default+forced' : 'default', out])
  return out
}
/** PGS -> DVD subtitles. -fix_sub_duration gives each picture its real end
 *  time; without it ffmpeg writes a first cue that never ends. */
const toVobsub = async (h, pgs, out) => h.ff(['-fix_sub_duration', '-i', pgs, '-map', '0', '-c:v', 'copy', '-c:a', 'copy', '-c:s', 'dvdsub', '-t', '8', ...h.DET, ...ENG_AUDIO, '-metadata:s:s:0', 'language=eng', out])
const EXPECT_TEXT = { kind: 'text', language: 'eng', cues: TEXT_CUES }
const EXPECT_IMAGE = { kind: 'image', language: 'eng', cues: IMAGE_CUES }

add('s-srt-mkv', 'subtitle', 'mkv', textSubs('srt'), { subs: { expect: [EXPECT_TEXT], autoShow: false } })
add('s-srt-forced-mkv', 'subtitle', 'mkv', textSubs('srt', { forced: true }), { subs: { expect: [{ ...EXPECT_TEXT, forced: true }], autoShow: true }, note: 'forced English track under English audio: shown without being asked' })
add('s-ass-mkv', 'subtitle', 'mkv', textSubs('ass'), { subs: { expect: [EXPECT_TEXT], autoShow: false } })
add('s-webvtt-mkv', 'subtitle', 'mkv', textSubs('webvtt'), { subs: { expect: [EXPECT_TEXT], autoShow: false } })
add('s-movtext-mp4', 'subtitle', 'mp4', textSubs('mov_text', { fmt: FAST }), { subs: { expect: [EXPECT_TEXT], autoShow: false }, note: 'text track inside a direct-played mp4' })
add('s-pgs-mkv', 'subtitle', 'mkv', async (h) => {
  const pgs = await withPgs(h)
  await h.ff(['-i', pgs, '-map', '0', '-c', 'copy', ...h.DET, ...ENG_AUDIO, '-metadata:s:s:0', 'language=eng', h.out])
}, { subs: { expect: [EXPECT_IMAGE], autoShow: false }, fresh: true, note: 'Blu-ray PGS; the file is added to the library seconds before it is played (nothing prepared it)' })
add('s-pgs-forced-mkv', 'subtitle', 'mkv', async (h) => {
  const pgs = await withPgs(h, { forced: true })
  await h.ff(['-i', pgs, '-map', '0', '-c', 'copy', ...h.DET, ...ENG_AUDIO, '-metadata:s:s:0', 'language=eng', '-disposition:s:0', 'default+forced', h.out])
}, { subs: { expect: [{ ...EXPECT_IMAGE, forced: true }], autoShow: true }, note: 'forced PGS under English audio: shown without being asked' })
add('s-vobsub-mkv', 'subtitle', 'mkv', async (h) => {
  await toVobsub(h, await withPgs(h), h.out)
}, { subs: { expect: [EXPECT_IMAGE], autoShow: false }, note: 'DVD VobSub (dvd_subtitle)' })
add('s-dvbsub-ts', 'subtitle', 'ts', async (h) => {
  const vob = h.tmp('vob.mkv')
  await toVobsub(h, await withPgs(h), vob)
  await h.ff(['-i', vob, '-map', '0', '-c:v', 'copy', '-c:a', 'copy', '-c:s', 'dvbsub', ...h.DET, '-metadata:s:s:0', 'language=eng', h.out])
}, { subs: { expect: [EXPECT_IMAGE], autoShow: false }, note: 'DVB bitmap subtitles in MPEG-TS, built from the DVD track' })
add('s-pgs-hevc-hdr10-mkv', 'subtitle', 'mkv', async (h) => {
  const pgs = await withPgs(h, { forced: true, hdr: true })
  await h.ff(['-i', pgs, '-map', '0', '-c', 'copy', ...h.DET, ...ENG_AUDIO, '-metadata:s:s:0', 'language=eng', '-disposition:s:0', 'default+forced', h.out])
}, { subs: { expect: [{ ...EXPECT_IMAGE, forced: true }], autoShow: true }, note: 'forced PGS over HDR10 HEVC (a tone-mapped re-encode session)' })
add('s-multi-srt-pgs-mkv', 'subtitle', 'mkv', async (h) => {
  const pgs = await withPgs(h, { cues: FRENCH_CUES, language: 'fra' })
  const srt = h.tmp('subs.srt')
  h.write(srt, srtOf(TEXT_CUES))
  await h.ff(['-i', pgs, '-i', srt, '-map', '0:v', '-map', '0:a', '-map', '0:s', '-map', '1', '-c:v', 'copy', '-c:a', 'copy', '-c:s:0', 'copy', '-c:s:1', 'srt', ...h.DET, ...ENG_AUDIO,
    '-metadata:s:s:0', 'language=fra', '-metadata:s:s:1', 'language=eng', '-disposition:s:0', '0', '-disposition:s:1', 'default', h.out])
}, { subs: { expect: [EXPECT_TEXT, { kind: 'image', language: 'fra', cues: FRENCH_CUES, optional: true }], autoShow: false }, note: 'PGS (fra) first, SRT (eng, default) second; the French track is optional (a server may prepare only its configured languages)' })
add('seek-pgs-mkv-at-5', 'seek', 'mkv', async (h) => {
  const pgs = await withPgs(h, { cues: RESUME_CUES, forced: true, dur: 12 })
  await h.ff(['-i', pgs, '-map', '0', '-c', 'copy', ...h.DET, ...ENG_AUDIO, '-metadata:s:s:0', 'language=eng', '-disposition:s:0', 'default+forced', h.out])
}, { request: { start_secs: 5 }, warm: true, firstSec: [2, 6], subs: { expect: [{ kind: 'image', language: 'eng', forced: true, cues: RESUME_CUES }], autoShow: true }, note: 'resume with a forced image subtitle due on screen: cue times against the start offset' })
// @subs-end

// ── broken timestamps ───────────────────────────────────────────────────────
add('t-negative-start-mp4', 'timestamps', 'mp4', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '-1.5', '-avoid_negative_ts', 'disabled', '-movflags', '+faststart', h.out]),
  { note: 'both streams start 1.5 s before zero (the edit list trims them)', firstSec: [1, 2] })
add('t-negative-audio-start-mkv', 'timestamps', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '-1', '-avoid_negative_ts', 'disabled', h.out]),
  { note: 'matroska whose audio starts 1 s before zero' })
add('t-large-start-ts', 'timestamps', 'ts', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '86400', '-muxdelay', '0', h.out]), { note: 'broadcast-style TS whose first PTS is 24 h' })
add('t-large-start-mkv', 'timestamps', 'mkv', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '3600', h.out]), { note: 'matroska whose first timestamp is 1 h' })
add('t-large-start-mp4', 'timestamps', 'mp4', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '600', '-movflags', '+faststart', h.out]), { note: 'mp4 with a 10 min empty edit before the media' })
const tsPart = async (h, name, { ss, dur, offset }) => {
  const f = h.tmp(name)
  await h.ff(['-f', 'lavfi', '-i', `testsrc2=size=640x360:rate=24:duration=8,${clockFilter()},trim=start=${ss}:duration=${dur},setpts=PTS-STARTPTS`,
    '-f', 'lavfi', '-i', `sine=frequency=440:sample_rate=48000:duration=${dur}`,
    ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', String(offset), '-muxdelay', '0', '-f', 'mpegts', f])
  return f
}
add('t-pts-jump-forward-ts', 'timestamps', 'ts', async (h) => {
  const a = await tsPart(h, 'a.ts', { ss: 0, dur: 4, offset: 10 })
  const b = await tsPart(h, 'b.ts', { ss: 4, dur: 4, offset: 600 })
  h.write(h.out, Buffer.concat([h.read(a), h.read(b)]))
}, { note: 'PTS discontinuity: jumps +586 s at the 4 s mark', reach: 6 })
add('t-pts-jump-backward-ts', 'timestamps', 'ts', async (h) => {
  const a = await tsPart(h, 'a.ts', { ss: 0, dur: 4, offset: 600 })
  const b = await tsPart(h, 'b.ts', { ss: 4, dur: 4, offset: 10 })
  h.write(h.out, Buffer.concat([h.read(a), h.read(b)]))
}, { note: 'non-monotonic DTS: timestamps jump BACK 594 s at the 4 s mark', reach: 6 })
add('t-dts-overlap-ts', 'timestamps', 'ts', async (h) => {
  const a = await tsPart(h, 'a.ts', { ss: 0, dur: 4, offset: 10 })
  const b = await tsPart(h, 'b.ts', { ss: 4, dur: 4, offset: 13 })
  h.write(h.out, Buffer.concat([h.read(a), h.read(b)]))
}, { note: 'non-monotonic DTS: second half re-uses the last second of timestamps', reach: 6 })
add('t-pts-wrap-ts', 'timestamps', 'ts', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '95439', '-muxdelay', '0', h.out]), { note: '33-bit PTS rollover about 4 s into the clip', reach: 6 })
add('t-missing-duration-mkv', 'timestamps', 'mkv', async (h) => {
  await h.ffPipe([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-f', 'matroska'], h.out)
}, { note: 'matroska written to a pipe: no duration, no cues' })
add('t-missing-duration-webm-live', 'timestamps', 'webm', async (h) => {
  await h.ffPipe([...h.vsrc(), ...h.asrc(), '-c:v', 'libvpx-vp9', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '1M', '-g', '48', '-pix_fmt', 'yuv420p', '-c:a', 'libopus', ...h.DET, '-live', '1', '-f', 'webm'], h.out)
}, { note: 'live-muxed WebM: unknown-size clusters, no duration' })
add('t-truncated-tail-mkv', 'timestamps', 'mkv', async (h) => {
  const f = h.tmp('full.mkv')
  await h.baseAv(f)
  const b = h.read(f)
  h.write(h.out, b.subarray(0, Math.floor(b.length * 0.7)))
}, { note: 'download cut off at 70 % of the bytes (cues and tail missing)', reach: 4 })
add('t-truncated-tail-ts', 'timestamps', 'ts', async (h) => {
  const f = h.tmp('full.ts')
  await h.baseAv(f)
  const b = h.read(f)
  h.write(h.out, b.subarray(0, Math.floor(b.length * 0.7) + 77))
}, { note: 'TS cut mid-packet at 70 %', reach: 4 })
add('t-truncated-tail-mp4-frag', 'timestamps', 'mp4', async (h) => {
  const f = h.tmp('full.mp4')
  await h.baseAv(f, { fmt: ['-movflags', '+frag_keyframe+empty_moov+default_base_moof'] })
  const b = h.read(f)
  h.write(h.out, b.subarray(0, Math.floor(b.length * 0.7)))
}, { note: 'fragmented mp4 cut off inside a fragment' })
add('t-corrupt-packets-mkv', 'timestamps', 'mkv', async (h) => {
  const f = h.tmp('full.mkv')
  await h.baseAv(f)
  await h.ff(['-i', f, '-c', 'copy', '-bsf:v', "noise=amount='if(between(pts*tb\\,3\\,4)*not(key)\\,40\\,0)'", '-bsf:a', "noise=amount='if(between(pts*tb\\,3\\,4)\\,40\\,0)'", ...h.DET, h.out])
}, { note: 'noise bitstream filter over every packet between 3 s and 4 s', reach: 6 })
add('t-corrupt-keyframe-mkv', 'timestamps', 'mkv', async (h) => {
  const f = h.tmp('full.mkv')
  await h.baseAv(f)
  await h.ff(['-i', f, '-c', 'copy', '-bsf:v', "noise=amount='if(between(pts*tb\\,1.9\\,2.1)\\,20\\,0)'", ...h.DET, h.out])
}, { note: 'the 2 s keyframe itself is corrupted', reach: 6 })
// A damaged title must lose the damaged stretch only: nothing after it may be
// skipped and at most one GOP shown again. Resumed sessions are the hard case
// (a copy starts on the keyframe BEFORE the offset asked for), and so is a
// client that already holds a whole-title playlist (warm web grid, native).
const CORRUPT_LONG = async (h) => {
  const f = h.tmp('full.mkv')
  await h.baseAv(f, { dur: 14 })
  await h.ff(['-i', f, '-c', 'copy', '-bsf:v', "noise=amount='if(between(pts*tb\\,9\\,10)*not(key)\\,40\\,0)'", '-bsf:a', "noise=amount='if(between(pts*tb\\,9\\,10)\\,40\\,0)'", ...h.DET, h.out])
}
const FILM_RESUMED = { from: 5, to: 13, lost: [9, 10], maxRepeat: 2 }
const FILM_START = { from: 0, to: 6, lost: [3, 4], maxRepeat: 2 }
add('t-corrupt-resume-mkv-at-5', 'timestamps', 'mkv', CORRUPT_LONG,
  { request: { start_secs: 5 }, reach: 13, film: FILM_RESUMED, note: '14 s, noise over 9–10 s, resumed at 5 s between keyframes (cold)' })
add('t-corrupt-resume-warm-mkv-at-5', 'timestamps', 'mkv', null,
  { same: 't-corrupt-resume-mkv-at-5', request: { start_secs: 5 }, warm: true, reach: 13, film: FILM_RESUMED, note: 'the same resume with the keyframe cache warm (session on the keyframe grid)' })
add('t-corrupt-packets-warm-mkv', 'timestamps', 'mkv', null,
  { same: 't-corrupt-packets-mkv', warm: true, reach: 6, film: FILM_START, note: 'damaged packets with the keyframe cache warm' })
// The same with scene-cut GOPs: a re-encode cuts every 2 s, the copy it takes
// over from cut at the source's keyframes (0, 0.7, 3.1, 3.6, 6.9, 9.2 s), so a
// playlist announced on the keyframe grid no longer matches after the repair.
const CORRUPT_IRREGULAR_KEYS = '0,0.7,3.1,3.6,6.9,9.2'
const corruptIrregular = (extraKeys = '') => async (h) => {
  const f = h.tmp('full.mkv')
  const keys = extraKeys ? `${CORRUPT_IRREGULAR_KEYS},${extraKeys}` : CORRUPT_IRREGULAR_KEYS
  await h.ff([...h.vsrc({ dur: 14 }), ...h.asrc({ dur: 14 }), '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-g', '250', '-force_key_frames', keys, ...h.aac(2), ...h.DET, f])
  await h.ff(['-i', f, '-c', 'copy', '-bsf:v', "noise=amount='if(between(pts*tb\\,10\\,11)*not(key)\\,40\\,0)'", '-bsf:a', "noise=amount='if(between(pts*tb\\,10\\,11)\\,40\\,0)'", ...h.DET, h.out])
}
const CORRUPT_IRREGULAR = corruptIrregular()
const FILM_IRREGULAR = { from: 0, to: 13, lost: [10, 11], maxRepeat: 4 }
add('t-corrupt-irregular-gop-mkv', 'timestamps', 'mkv', CORRUPT_IRREGULAR,
  { reach: 13, film: FILM_IRREGULAR, note: '14 s, scene-cut GOPs, noise over 10–11 s (cold)' })
add('t-corrupt-irregular-gop-warm-mkv', 'timestamps', 'mkv', null,
  { same: 't-corrupt-irregular-gop-mkv', warm: true, reach: 13, film: FILM_IRREGULAR, note: 'the same with the keyframe cache warm' })
add('t-dropped-packets-mkv', 'timestamps', 'mkv', async (h) => {
  const f = h.tmp('full.mkv')
  await h.baseAv(f)
  await h.ff(['-i', f, '-c', 'copy', '-bsf:v', "noise=drop='between(pts*tb\\,3\\,4.5)'", '-bsf:a', "noise=drop='between(pts*tb\\,3\\,4.5)'", ...h.DET, h.out])
}, { note: '1.5 s of packets missing mid-file (timestamp gap in both streams)', reach: 6 })
add('t-starts-mid-gop-ts', 'timestamps', 'ts', async (h) => {
  const f = h.tmp('full.ts')
  await h.baseAv(f)
  const b = h.read(f)
  const cut = Math.floor((b.length * 0.12) / 188) * 188
  h.write(h.out, b.subarray(cut))
}, { note: 'recording that begins between keyframes, without PAT/PMT at byte 0', firstSec: [0, 4] })
add('t-video-starts-late-mkv', 'timestamps', 'mkv', async (h) => {
  const v = h.tmp('v.mkv')
  await h.baseAv(v, { audio: false, dur: 6 })
  await h.ff([...h.asrc({ dur: 8 }), '-itsoffset', '2', '-i', v, '-map', '1:v', '-map', '0:a', '-c:v', 'copy', ...h.aac(2), ...h.DET, h.out])
}, { note: 'audio from 0, first video frame at 2 s (source second 0 is shown at t=2)', reach: 4 })

// ── containers (H.264 High + AAC stereo unless the container cannot) ────────
add('c-mkv', 'container', 'mkv', (h) => h.baseAv(h.out), { reach: 7, note: 'played to the last second' })
add('c-mp4-faststart', 'container', 'mp4', (h) => h.baseAv(h.out, { fmt: FAST }), { reach: 7, note: 'played to the last second' })
add('c-mp4-moov-at-end', 'container', 'mp4', (h) => h.baseAv(h.out), { note: 'moov after mdat (no faststart)' })
add('c-mp4-fragmented', 'container', 'mp4', (h) => h.baseAv(h.out, { fmt: ['-movflags', '+frag_keyframe+empty_moov+default_base_moof'] }))
add('c-m4v', 'container', 'm4v', (h) => h.baseAv(h.out, { fmt: ['-f', 'mp4', ...FAST] }))
add('c-mov', 'container', 'mov', (h) => h.baseAv(h.out))
add('c-ts', 'container', 'ts', (h) => h.baseAv(h.out), { reach: 7, note: 'played to the last second' })
add('c-m2ts', 'container', 'm2ts', (h) => h.baseAv(h.out, { fmt: ['-f', 'mpegts', '-mpegts_m2ts_mode', '1'] }), { note: 'Blu-ray BDAV transport stream (192-byte packets)' })
add('c-m2ts-as-ts', 'container', 'ts', (h) => h.baseAv(h.out, { fmt: ['-f', 'mpegts', '-mpegts_m2ts_mode', '1'] }), { note: '192-byte BDAV packets under a .ts name' })
add('c-webm', 'container', 'webm', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libvpx-vp9', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '1M', '-g', '48', '-pix_fmt', 'yuv420p', '-c:a', 'libopus', '-b:a', '96k', '-ac', '2', ...h.DET, h.out]))
add('c-avi-h264-mp3', 'container', 'avi', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(['-bf', '0']), '-c:a', 'libmp3lame', '-b:a', '128k', '-ac', '2', ...h.DET, h.out]))
add('c-avi-h264-bframes-ac3', 'container', 'avi', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), '-c:a', 'ac3', '-b:a', '192k', '-ac', '2', ...h.DET, h.out]), { note: 'H.264 with B-frames in AVI (no PTS in the container)' })
add('c-mkv-hevc-opus', 'container', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h), '-c:a', 'libopus', '-b:a', '96k', '-ac', '2', ...h.DET, h.out]))

// ── seek / resume (12 s clips; start mid-file) ──────────────────────────────
const L = { dur: 12 }
add('seek-h264-mkv-at-5', 'seek', 'mkv', (h) => h.baseAv(h.out, L), { request: { start_secs: 5 }, warm: true })
add('seek-h264-mkv-at-7-offgrid', 'seek', 'mkv', (h) => h.baseAv(h.out, L), { request: { start_secs: 7 }, warm: true, note: 'offset between keyframes (GOP 2 s)' })
add('seek-h264-mp4-direct-at-5', 'seek', 'mp4', (h) => h.baseAv(h.out, { ...L, fmt: FAST }), { request: { start_secs: 5 }, note: 'progressive file, client-side seek' })
add('seek-h264-mp4-forcehls-at-5', 'seek', 'mp4', (h) => h.baseAv(h.out, { ...L, fmt: FAST }), { request: { start_secs: 5, force_hls: true }, warm: true, note: 'the stall-escalation re-grant: HLS at the current position' })
add('seek-hevc-hdr10-mkv-at-5', 'seek', 'mkv', (h) => h.ff([...h.vsrc(L), ...h.asrc(L), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]), { request: { start_secs: 5 }, warm: true })
add('seek-ac3-51-mkv-at-5', 'seek', 'mkv', (h) => h.ff([...h.vsrc(L), ...h.asrc(L), ...h.x264(), '-c:a', 'ac3', '-b:a', '448k', '-ac', '6', ...h.DET, h.out]), { request: { start_secs: 5 }, warm: true })
add('seek-long-gop-mkv-at-6', 'seek', 'mkv', (h) =>
  h.ff([...h.vsrc(L), ...h.asrc(L), '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-g', '9999', '-keyint_min', '9999', '-sc_threshold', '0', ...h.aac(2), ...h.DET, h.out]),
  { request: { start_secs: 6 }, warm: true, firstSec: [0, 7], note: 'resume into a file with a single keyframe' })
add('seek-large-start-ts-at-5', 'seek', 'ts', (h) =>
  h.ff([...h.vsrc(L), ...h.asrc(L), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '86400', '-muxdelay', '0', h.out]), { request: { start_secs: 5 }, warm: true, note: 'resume into a file whose PTS starts at 24 h' })
add('seek-mpeg2-interlaced-mkv-at-5', 'seek', 'mkv', (h) =>
  h.ff([...h.vsrc({ size: '720x480', rate: '60000/1001', dur: 12 }), ...h.asrc(L), '-vf', 'interlace=scan=bff,setsar=8/9', '-c:v', 'mpeg2video', '-b:v', '4M', '-flags', '+ilme+ildct', '-g', '15', '-pix_fmt', 'yuv420p', '-c:a', 'ac3', '-b:a', '192k', '-ac', '2', ...h.DET, h.out]),
  { request: { start_secs: 5 }, warm: true })
add('seek-near-end-mkv-at-10', 'seek', 'mkv', (h) => h.baseAv(h.out, L), { request: { start_secs: 10 }, warm: true, note: 'resume 2 s before the end', needAdvance: 0.8 })

const IRREGULAR = (h, dur) => h.ff([...h.vsrc({ dur }), ...h.asrc({ dur }), '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-g', '250', '-force_key_frames', '0,0.7,3.1,3.6,6.9,9.2', ...h.aac(2), ...h.DET, h.out])
const VFR = (h, dur) => h.ff([...h.vsrc({ rate: '60', dur }), ...h.asrc({ dur }), '-vf', "select='lt(mod(n\\,7)\\,3)+lt(n\\,90)'", '-fps_mode', 'vfr', ...h.x264(['-g', '60']), ...h.aac(2), ...h.DET, h.out])
add('seek-irregular-gop-mkv-at-5', 'seek', 'mkv', (h) => IRREGULAR(h, 12), { request: { start_secs: 5 }, warm: true, firstSec: [3, 6], note: 'keyframes at 0, 0.7, 3.1, 3.6, 6.9, 9.2 s (scene-cut GOPs)' })
// After frame 90 VFR keeps 3 of every 7 frames at 60 fps. A 60-frame GOP
// then spans ~2.33 s. The keyframes bracketing 5 s are at 2.683 and 5.017 s,
// so a copy legitimately starts in clock second 2. It must still reach 5.
add('seek-vfr-mkv-at-5', 'seek', 'mkv', (h) => VFR(h, 12),
  { request: { start_secs: 5 }, warm: true, firstSec: [2, 6], reach: 5, note: 'VFR copy starts on the 2.683 s keyframe before 5 s' })
add('seek-ts-at-5', 'seek', 'ts', (h) => h.baseAv(h.out, L), { request: { start_secs: 5 }, warm: true, note: 'MPEG-TS whose timestamps start at 1.4 s' })
add('seek-h264-mkv-at-1', 'seek', 'mkv', (h) => h.baseAv(h.out, L), { request: { start_secs: 1 }, warm: true, firstSec: [0, 2], note: 'resume inside the first segment' })

add('seek-multi-audio-mkv-at-5', 'seek', 'mkv', (h) =>
  h.ff([...h.vsrc(L), ...h.asrc(L), ...h.asrc({ freq: 660, dur: 12 }), '-map', '0:v', '-map', '1:a', '-map', '2:a', ...h.x264(), '-c:a:0', 'aac', '-ac:a:0', '2', '-c:a:1', 'ac3', '-ac:a:1', '6',
    ...h.DET, '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=fra', h.out]), { request: { start_secs: 5 }, warm: true, note: 'resume of a two-audio-track title' })

// Cold start at an offset: the very first play of a file (no keyframe cache yet).
add('seekcold-irregular-gop-mkv-at-5', 'seek', 'mkv', (h) => IRREGULAR(h, 12), { request: { start_secs: 5 }, firstSec: [3, 6], note: 'first-ever play, mid-file, scene-cut GOPs' })
add('seekcold-h264-mkv-at-5', 'seek', 'mkv', (h) => h.baseAv(h.out, L), { request: { start_secs: 5 }, note: 'first-ever play, started mid-file' })
add('seekcold-large-start-ts-at-5', 'seek', 'ts', (h) =>
  h.ff([...h.vsrc(L), ...h.asrc(L), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '86400', '-muxdelay', '0', h.out]), { request: { start_secs: 5 }, note: 'first-ever play, mid-file, PTS starts at 24 h' })
add('seekcold-ac3-51-mkv-at-5', 'seek', 'mkv', (h) => h.ff([...h.vsrc(L), ...h.asrc(L), ...h.x264(), '-c:a', 'ac3', '-b:a', '448k', '-ac', '6', ...h.DET, h.out]), { request: { start_secs: 5 } })

add('v-h264-irregular-gop-mkv', 'video', 'mkv', (h) => IRREGULAR(h, 8), { reach: 7, note: 'keyframes at 0, 0.7, 3.1, 3.6, 6.9 s (scene-cut GOPs)' })

// ── feature length: two hours at 5 fps (offsets, grids and playlists that a
// 12 s clip never reaches). The clock strip counts mod 16, which still pins
// the position to the second within the checked window.
const LONG = { size: '320x180', rate: '5', dur: 7200 }
const longAv = (h, vcodec, fmt = []) => h.ff([...h.vsrc(LONG), ...h.asrc({ dur: 7200 }), ...vcodec, '-c:a', 'aac', '-b:a', '32k', '-ac', '2', ...h.DET, ...fmt, h.out], { timeoutMs: 900_000 })
const LONG_X264 = ['-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-g', '10', '-crf', '32']
add('long-2h-h264-mkv', 'long', 'mkv', (h) => longAv(h, LONG_X264), { note: 'from the start' })
add('long-2h-h264-mkv-resume-5400', 'long', 'mkv', null, { same: 'long-2h-h264-mkv', request: { start_secs: 5400 }, warm: true, note: 'resume at 1 h 30 (warm)' })
add('long-2h-h264-mkv-resume-5400-cold', 'long', 'mkv', null, { same: 'long-2h-h264-mkv', request: { start_secs: 5400 }, note: 'resume at 1 h 30 (cold)' })
add('long-2h-h264-mkv-resume-7190', 'long', 'mkv', null, { same: 'long-2h-h264-mkv', request: { start_secs: 7190 }, warm: true, note: 'resume 10 s before the end' })
add('long-2h-h264-mp4-direct-resume-5400', 'long', 'mp4', (h) => longAv(h, LONG_X264, FAST), { request: { start_secs: 5400 }, note: 'progressive file, client seek to 1 h 30' })
add('long-2h-hevc-mkv-resume-5400', 'long', 'mkv', (h) => longAv(h, ['-c:v', 'libx265', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-x265-params', 'log-level=error:keyint=10:min-keyint=10:pools=2']), { request: { start_secs: 5400 }, note: 're-encode session resumed at 1 h 30' })
add('long-2h-h264-ts-resume-5400', 'long', 'ts', (h) => longAv(h, LONG_X264), { request: { start_secs: 5400 }, warm: true, note: 'MPEG-TS, resume at 1 h 30 (warm)' })
add('native-long-2h-h264-mkv-resume-5400', 'native-manifest', 'mkv', null, { same: 'long-2h-h264-mkv', request: { caps: 'native', start_secs: 5400 }, warm: true, firstSec: [0, 5401], note: 'whole-title playlist (3600 segments) for a resumed session' })

// ── awkward paths ───────────────────────────────────────────────────────────
add('path-apostrophe-unicode-mkv', 'path', 'mkv', withSubs('srt'), { subs: 'text', titleSuffix: " l'été [x], it's", note: "apostrophes, comma, brackets and é in the file name" })
add('path-apostrophe-hevc-hdr10-mkv', 'path', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]), { titleSuffix: " l'été [x], it's", note: 'the same file name through a filter-graph (tone-map) session' })

// ── HLS forced for direct-playable files (the stall-escalation path) ────────
add('hls-h264-mp4-forced', 'force-hls', 'mp4', (h) => h.baseAv(h.out, { fmt: FAST }), { request: { force_hls: true } })
add('hls-aac-51-mp4-forced', 'force-hls', 'mp4', withAudio(['-c:a', 'aac', '-b:a', '256k'], { ch: 6, fmt: FAST }), { request: { force_hls: true } })
add('hls-mp4-moov-at-end-forced', 'force-hls', 'mp4', (h) => h.baseAv(h.out), { request: { force_hls: true } })
add('hls-vfr-mp4-forced', 'force-hls', 'mp4', (h) =>
  h.ff([...h.vsrc({ rate: '60' }), ...h.asrc(), '-vf', "select='lt(mod(n\\,7)\\,3)+lt(n\\,90)'", '-fps_mode', 'vfr', ...h.x264(['-g', '60']), ...h.aac(2), ...h.DET, ...FAST, h.out]), { request: { force_hls: true } })
add('hls-no-audio-mp4-forced', 'force-hls', 'mp4', (h) => h.baseAv(h.out, { audio: false, fmt: FAST }), { request: { force_hls: true }, audio: false })

// ── wide-caps profile: what a client that decodes everything is handed ─────
// These advertise HEVC/HDR/E-AC-3/AC-3/6-channel AAC/fMP4-HEVC whatever this
// browser really supports, to reach the server's copy-remux paths. When the
// browser cannot decode what was (correctly) passed through, the case reports
// `blocked: needs branded Chrome`; a server-side failure is still a fail.
const WIDE = { caps: 'wide' }
add('wide-hevc-hdr10-mkv', 'wide-caps', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]), { request: WIDE })
add('wide-hevc-8bit-mp4', 'wide-caps', 'mp4', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { tag: 'hvc1' }), ...h.aac(2), ...h.DET, ...FAST, h.out]), { request: WIDE })
add('wide-h264-eac3-51-mkv', 'wide-caps', 'mkv', withAudio(['-c:a', 'eac3', '-b:a', '384k'], { ch: 6 }), { request: WIDE })
add('wide-h264-ac3-51-mkv', 'wide-caps', 'mkv', withAudio(['-c:a', 'ac3', '-b:a', '448k'], { ch: 6 }), { request: WIDE })
add('wide-h264-aac-51-mkv', 'wide-caps', 'mkv', withAudio(['-c:a', 'aac', '-b:a', '256k'], { ch: 6 }), { request: WIDE })
add('wide-av1-mp4', 'wide-caps', 'mp4', (h) => h.ff([...h.vsrc(), ...h.asrc(), '-c:v', 'libsvtav1', '-preset', '10', '-g', '48', '-pix_fmt', 'yuv420p', '-svtav1-params', 'lp=2', ...h.aac(2), ...h.DET, ...FAST, h.out]), { request: WIDE })

add('wide-dolby-vision-p81-mkv', 'wide-caps', 'mkv', async (h) => { await dolbyVision(h, 'mkv') }, { request: { caps: 'wide-dv' }, note: 'client that advertises dolby_vision: the DV copy path' })
add('wide-dolby-vision-p5-mkv', 'wide-caps', 'mkv', async (h) => { await dolbyVision(h, 'mkv', 5) }, { request: { caps: 'wide-dv' } })

// ── native-HLS manifest profile (what the Apple apps are served) ───────────
// `native_hls: true` makes the transcoder answer with its SYNTHESISED finite
// VOD playlist (the whole title on an absolute segment grid) instead of the
// growing EVENT playlist the web player gets. hls.js stands in for AVPlayer
// here: it proves the synthesised playlist and the segments on disk agree and
// decode, NOT that AVPlayer accepts them. Codecs stay within what this browser
// decodes, so a failure is the server's.
const NATIVE = { caps: 'native' }
add('native-h264-mkv', 'native-manifest', 'mkv', (h) => h.baseAv(h.out), { request: NATIVE, warm: true, reach: 7 })
add('native-h264-mkv-cold', 'native-manifest', 'mkv', (h) => h.baseAv(h.out), { request: NATIVE, reach: 7, note: 'no keyframe cache yet: falls back to the on-disk playlist' })
add('native-h264-mkv-at-5', 'native-manifest', 'mkv', (h) => h.baseAv(h.out, L), { request: { ...NATIVE, start_secs: 5 }, warm: true, firstSec: [0, 6], note: 'the synthesised list covers the whole title; the session encodes from the offset' })
add('native-irregular-gop-mkv', 'native-manifest', 'mkv', (h) => IRREGULAR(h, 8), { request: NATIVE, warm: true, reach: 7 })
add('native-large-start-ts', 'native-manifest', 'ts', (h) =>
  h.ff([...h.vsrc(), ...h.asrc(), ...h.x264(), ...h.aac(2), ...h.DET, '-output_ts_offset', '86400', '-muxdelay', '0', h.out]), { request: NATIVE, warm: true, reach: 7 })
add('native-hevc-hdr10-mkv', 'native-manifest', 'mkv', (h) => h.ff([...h.vsrc(), ...h.asrc(), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]), { request: NATIVE, reach: 7, note: 're-encode session: uniform 2 s grid' })
add('native-hevc-hdr10-mkv-at-5', 'native-manifest', 'mkv', (h) => h.ff([...h.vsrc(L), ...h.asrc(L), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), ...h.aac(2), ...h.DET, h.out]), { request: { ...NATIVE, start_secs: 5 }, firstSec: [0, 6] })
add('native-corrupt-packets-mkv', 'native-manifest', 'mkv', null,
  { same: 't-corrupt-packets-mkv', request: NATIVE, warm: true, reach: 6, film: FILM_START, note: 'damage under a whole-title playlist built from the keyframe map' })
add('native-corrupt-packets-mkv-cold', 'native-manifest', 'mkv', null,
  { same: 't-corrupt-packets-mkv', request: NATIVE, reach: 6, film: FILM_START, note: 'damage, native client, no keyframe cache (on-disk playlist)' })
add('native-corrupt-resume-mkv-at-5', 'native-manifest', 'mkv', null,
  { same: 't-corrupt-resume-mkv-at-5', request: { ...NATIVE, start_secs: 5 }, warm: true, firstSec: [0, 6], reach: 13, film: { ...FILM_RESUMED, from: 6 }, note: 'damage after a resume, whole-title playlist' })
add('native-corrupt-irregular-gop-mkv', 'native-manifest', 'mkv', null,
  { same: 't-corrupt-irregular-gop-mkv', request: NATIVE, warm: true, reach: 13, film: FILM_IRREGULAR, note: 'damage under a whole-title playlist on the keyframe grid; the repair cuts every 2 s' })
add('native-ac3-51-mkv', 'native-manifest', 'mkv', withAudio(['-c:a', 'ac3', '-b:a', '448k'], { ch: 6 }), { request: NATIVE, warm: true, reach: 7 })

/** Dolby Vision needs an RPU generator ffmpeg does not have: dovi_tool
 *  (see lib/dovi.mjs for the toolchain). */
async function dolbyVision(h, container, profile = 81) {
  const { doviToolPath, muxDolbyVision } = await import('./dovi.mjs')
  const tool = doviToolPath()
  if (!tool) h.fail('needs a real Dolby Vision sample (no dovi_tool on this machine to synthesise an RPU; set RIG_DOVI_TOOL)')
  await muxDolbyVision(h, { tool, container, profile, x265, HDR10, HDR10_TAGS })
}

// Cache keys. A recipe's key is the text of its own add(...) statement plus
// everything in this file that is NOT an add statement (the shared helpers and
// constants), so editing one case regenerates one clip and editing a helper
// regenerates them all.
{
  const text = readFileSync(fileURLToPath(import.meta.url), 'utf8')
  const starts = [...text.matchAll(/^add\('([^']+)'/gm)]
  // The subtitle block, the fixtures import and the header comment are keyed
  // per case instead (`region`), so reworking them does not regenerate the
  // other 170 clips.
  const r0 = text.indexOf('// @subs-begin')
  const r1 = text.indexOf('// @subs-end', r0 + 1)
  const region = r0 >= 0 && r1 > r0 ? text.slice(r0, r1 + '// @subs-end'.length) : ''
  let shared = (region ? text.replace(region, '') : text)
    .replace(/^import \{[^}]*\} from '\.\/fixtures\.mjs'$/m, "import { buildPgsSup, clockFilter, SRT_TEXT } from './fixtures.mjs'")
    .replace(/^\/\/ {3}subs: {5}\{ expect[\s\S]*?^\/\/ {3}fresh:[^\n]*$/m, "//   subs:     'text' | 'image' — the clip carries a subtitle the rig checks")
  for (const m of starts) {
    const from = m.index
    const ends = [text.indexOf('\nadd(', from + 1), text.indexOf('\n\n', from + 1)].filter((i) => i > 0)
    const src = text.slice(from, ends.length ? Math.min(...ends) : text.length)
    const c = cases.find((x) => x.id === m[1])
    if (c) c.src = src
    shared = shared.replace(src, '')
  }
  // Blank lines are not content: adding a case must not move the shared key.
  shared = shared.split('\n').map((l) => l.trimEnd()).filter(Boolean).join('\n')
  for (const c of cases) c.shared = c.subs && typeof c.subs === 'object' ? `${shared}\n${region.split('\nadd(')[0]}` : shared
}

export const MATRIX = cases

/** Non-matrix variant for interactive recovery: reuses the irregular-GOP
 *  corrupt recipe (0..9.2 s keyframes and 10–11 s noise) with one recovery
 *  keyframe at 11.5 s so post-damage seconds 12–13 stay decodable across
 *  libx264 thread counts, while MATRIX keeps the harsh no-anchor clip. */
export function repairIrregularFixture() {
  const base = MATRIX.find((c) => c.id === 't-corrupt-irregular-gop-mkv')
  const extraKeys = '11.5'
  return {
    ...base,
    id: 't-corrupt-irregular-gop-repair-mkv',
    make: corruptIrregular(extraKeys),
    src: `${base.src}\n// repair-recovery-keys:${extraKeys}`,
    shared: base.shared,
    note: '14 s, scene-cut GOPs with 11.5 s recovery keyframe, noise over 10–11 s (repair only)',
  }
}

{
  const seen = new Set()
  for (const c of cases) {
    if (seen.has(c.id)) throw new Error(`duplicate case id ${c.id}`)
    seen.add(c.id)
  }
}

export function globToRegExp(glob) {
  return new RegExp(`^${glob.split('*').map((s) => s.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('.*')}$`)
}

export function selectCases(only) {
  if (!only || only.length === 0) return MATRIX
  const res = only.flatMap((g) => g.split(',')).filter(Boolean).map(globToRegExp)
  return MATRIX.filter((c) => res.some((r) => r.test(c.id)))
}
