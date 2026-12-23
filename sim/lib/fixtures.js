'use strict'
// Real media, generated once with the real ffmpeg and cached under sim/out/fixtures.
const fs = require('fs')
const path = require('path')
const { spawnSync } = require('child_process')

const CLIP_SECS = 9.6 // 240 frames @25fps and 450 AAC frames @48k: both loop exactly

function ff(args) {
  const r = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-y', ...args], { encoding: 'utf8' })
  if (r.status !== 0) throw new Error('fixture ffmpeg failed: ' + args.join(' ') + '\n' + r.stderr)
}

function ensureFixtures(dir) {
  fs.mkdirSync(dir, { recursive: true })
  const done = path.join(dir, '.done-v4')
  const lib = path.join(dir, 'library')
  const out = {
    clipA: path.join(dir, 'clipA.ts'),
    clipB: path.join(dir, 'clipB.ts'),
    clipC: path.join(dir, 'clipC.ts'),
    hlsDir: path.join(dir, 'hls'),
    library: lib,
    movies: path.join(lib, 'Movies'),
    clipSecs: CLIP_SECS,
  }
  if (fs.existsSync(done)) return ensureClipC(dir, out)
  try { fs.rmSync(lib, { recursive: true, force: true }); fs.rmSync(out.hlsDir, { recursive: true, force: true }) } catch {}
  const lock = path.join(dir, '.lock')
  try { fs.mkdirSync(lock) } catch {
    // another job is generating: wait for it
    for (let i = 0; i < 600 && !fs.existsSync(done); i++) spawnSync('sleep', ['0.5'])
    if (!fs.existsSync(done)) throw new Error('fixture generation by another job timed out')
    return out
  }
  try {
    const ts = (o, size, vcodec, extra) => ff([
      '-f', 'lavfi', '-i', `testsrc2=size=${size}:rate=25`,
      '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000',
      '-t', String(CLIP_SECS), ...vcodec, '-g', '25', '-keyint_min', '25', '-sc_threshold', '0',
      '-pix_fmt', 'yuv420p', '-c:a', 'aac', '-b:a', '64k', '-ac', '2', ...extra,
      '-f', 'mpegts', o])
    ts(out.clipA, '320x180', ['-c:v', 'libx264', '-preset', 'ultrafast', '-profile:v', 'baseline', '-b:v', '300k', '-bf', '0'], [])
    ts(out.clipB, '640x360', ['-c:v', 'mpeg2video', '-b:v', '600k', '-bf', '0'], [])
    fs.mkdirSync(out.hlsDir, { recursive: true })
    ff(['-i', out.clipA, '-c', 'copy', '-f', 'hls', '-hls_time', '1.6', '-hls_list_size', '0',
      '-hls_segment_filename', path.join(out.hlsDir, 's%d.ts'), path.join(out.hlsDir, 'vod.m3u8')])
    const m1 = path.join(out.movies, 'Sim Movie (2020)')
    const m2 = path.join(out.movies, 'Other Feature (2021)')
    fs.mkdirSync(m1, { recursive: true }); fs.mkdirSync(m2, { recursive: true })
    ff(['-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=24', '-f', 'lavfi', '-i', 'sine=frequency=330:sample_rate=48000',
      '-t', '600', '-c:v', 'libx264', '-preset', 'ultrafast', '-g', '48', '-pix_fmt', 'yuv420p', '-b:v', '400k',
      '-c:a', 'aac', '-b:a', '64k', '-movflags', '+faststart', path.join(m1, 'Sim Movie (2020).mp4')])
    ff(['-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=24', '-f', 'lavfi', '-i', 'sine=frequency=550:sample_rate=44100',
      '-t', '900', '-c:v', 'mpeg4', '-b:v', '300k', '-g', '48', '-c:a', 'libmp3lame', '-b:a', '64k',
      path.join(m2, 'Other Feature (2021).mkv')])
    fs.writeFileSync(done, 'ok')
  } finally { try { fs.rmdirSync(lock) } catch {} }
  return ensureClipC(dir, out)
}

/** v2 clip: the same feed "come back with different parameters" (H.264 High 640x360 @30 fps, GOP 60, mono audio). Own marker so the v1 cache stays valid. */
function ensureClipC(dir, out) {
  const done = path.join(dir, '.done-c1')
  if (fs.existsSync(done)) return out
  const tmp = path.join(dir, `clipC.${process.pid}.ts`)
  ff(['-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30', '-f', 'lavfi', '-i', 'sine=frequency=660:sample_rate=48000',
    '-t', String(CLIP_SECS), '-c:v', 'libx264', '-preset', 'ultrafast', '-profile:v', 'high', '-b:v', '500k', '-bf', '0', '-g', '60', '-keyint_min', '60', '-sc_threshold', '0',
    '-pix_fmt', 'yuv420p', '-c:a', 'aac', '-b:a', '64k', '-ac', '1', '-f', 'mpegts', tmp])
  fs.renameSync(tmp, out.clipC)
  fs.writeFileSync(done, 'ok')
  return out
}
module.exports = { ensureFixtures, CLIP_SECS }
