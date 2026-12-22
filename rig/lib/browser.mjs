// Headless Chromium via the pre-installed Playwright, plus the decode
// self-test that says exactly which codecs this browser really decodes.

import { createRequire } from 'node:module'
import { join } from 'node:path'
import { ensureFixture } from './fixtures.mjs'
import { HarnessError } from './stack.mjs'

/** Every loadable Playwright (the checkout's, NODE_PATH's, the machine's).
 *  They can pin different browser revisions, so launchBrowser tries each. */
export function loadPlaywrights(repoRoot) {
  const tries = []
  for (const dir of (process.env.NODE_PATH || '').split(':').filter(Boolean)) tries.push(join(dir, 'x.js'))
  tries.push('/opt/node-tools/node_modules/x.js', join(repoRoot, 'package.json'), import.meta.url)
  const found = []
  for (const t of tries) {
    for (const name of ['playwright', 'playwright-core', '@playwright/test']) {
      try {
        const req = createRequire(t)
        const m = req(name)
        const at = req.resolve(name)
        if (m.chromium && !found.some((f) => f.at === at)) found.push({ mod: m, at })
      } catch { /* next */ }
    }
  }
  if (found.length === 0) throw new HarnessError('cannot load `playwright` (looked in NODE_PATH, /opt/node-tools and the checkout)')
  return found
}

export async function launchBrowser(repoRoot) {
  const mods = loadPlaywrights(repoRoot)
  const args = ['--autoplay-policy=no-user-gesture-required']
  const attempts = []
  if (process.env.RIG_CHROME_PATH) attempts.push({ executablePath: process.env.RIG_CHROME_PATH })
  if (process.env.RIG_BROWSER_CHANNEL) attempts.push({ channel: process.env.RIG_BROWSER_CHANNEL })
  // Full Chromium in new-headless mode first (closest to a real Chrome), then
  // Playwright's default headless shell.
  attempts.push({ channel: 'chromium' }, {})
  let lastErr = null
  for (const a of attempts) {
    for (const { mod, at } of mods) {
      try {
        const browser = await mod.chromium.launch({ ...a, args, headless: true })
        const how = a.executablePath ? `executablePath ${a.executablePath}` : a.channel ? `Playwright channel "${a.channel}" (new headless)` : 'Playwright default (headless shell)'
        return { browser, how: `${how}, playwright at ${at.replace(/\/node_modules\/.*/, '/node_modules')}` }
      } catch (e) {
        lastErr = e
      }
    }
  }
  throw new HarnessError(`could not launch Chromium: ${String(lastErr).slice(0, 400)}`)
}

const V = (size = '320x180') => ['-f', 'lavfi', '-i', `testsrc2=size=${size}:rate=24:duration=2`]
const A = ['-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000:duration=2']
const FRAG = ['-movflags', '+frag_keyframe+empty_moov+default_base_moof']
const vclip = (enc) => (h) => h.ff([...V(), ...enc, '-g', '24', '-an', ...h.DET, ...FRAG, h.out])
// delay_moov: ffmpeg cannot write an (E-)AC-3 sample entry before it has seen a packet.
const aclip = (enc, ch) => (h) => h.ff([...A, ...enc, '-ac', String(ch), '-vn', ...h.DET, '-movflags', '+frag_keyframe+delay_moov+default_base_moof', h.out])

/** key -> { ext, make, mime, kind }. Keys match judge.mjs videoKey/audioKey. */
export const SELFTEST = {
  'h264-8': { kind: 'video', label: 'H.264 8-bit (High)', mime: 'video/mp4; codecs="avc1.64000d"', make: vclip(['-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p']) },
  'h264-10': { kind: 'video', label: 'H.264 10-bit (Hi10P)', mime: 'video/mp4; codecs="avc1.6e000d"', make: vclip(['-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p10le']) },
  'hevc-8': { kind: 'video', label: 'HEVC 8-bit (Main)', mime: 'video/mp4; codecs="hvc1.1.6.L60.90"', make: vclip(['-c:v', 'libx265', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-x265-params', 'log-level=error', '-tag:v', 'hvc1']) },
  'hevc-10': { kind: 'video', label: 'HEVC 10-bit (Main 10)', mime: 'video/mp4; codecs="hvc1.2.4.L60.90"', make: vclip(['-c:v', 'libx265', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p10le', '-x265-params', 'log-level=error', '-tag:v', 'hvc1']) },
  'av1-8': { kind: 'video', label: 'AV1 8-bit', mime: 'video/mp4; codecs="av01.0.00M.08"', make: vclip(['-c:v', 'libsvtav1', '-preset', '10', '-pix_fmt', 'yuv420p', '-svtav1-params', 'lp=2']) },
  'av1-10': { kind: 'video', label: 'AV1 10-bit', mime: 'video/mp4; codecs="av01.0.00M.10"', make: vclip(['-c:v', 'libsvtav1', '-preset', '10', '-pix_fmt', 'yuv420p10le', '-svtav1-params', 'lp=2']) },
  'vp9-8': { kind: 'video', label: 'VP9 8-bit', ext: 'webm', mime: 'video/webm; codecs="vp09.00.10.08"', make: (h) => h.ff([...V(), '-c:v', 'libvpx-vp9', '-deadline', 'realtime', '-cpu-used', '8', '-b:v', '500k', '-g', '24', '-pix_fmt', 'yuv420p', '-an', ...h.DET, '-dash', '1', h.out]) },
  mpeg2video: { kind: 'video', label: 'MPEG-2', mime: 'video/mp4; codecs="mp4v.61"', make: vclip(['-c:v', 'mpeg2video', '-b:v', '1M', '-pix_fmt', 'yuv420p']) },
  mpeg4: { kind: 'video', label: 'MPEG-4 ASP', mime: 'video/mp4; codecs="mp4v.20.9"', make: vclip(['-c:v', 'mpeg4', '-b:v', '1M']) },
  'aac-2': { kind: 'audio', label: 'AAC-LC stereo', mime: 'audio/mp4; codecs="mp4a.40.2"', make: aclip(['-c:a', 'aac'], 2) },
  'aac-6': { kind: 'audio', label: 'AAC-LC 5.1', mime: 'audio/mp4; codecs="mp4a.40.2"', make: aclip(['-c:a', 'aac'], 6) },
  'aac-8': { kind: 'audio', label: 'AAC-LC 7.1', mime: 'audio/mp4; codecs="mp4a.40.2"', make: aclip(['-c:a', 'aac'], 8) },
  ac3: { kind: 'audio', label: 'AC-3 5.1', mime: 'audio/mp4; codecs="ac-3"', make: aclip(['-c:a', 'ac3'], 6) },
  eac3: { kind: 'audio', label: 'E-AC-3 5.1', mime: 'audio/mp4; codecs="ec-3"', make: aclip(['-c:a', 'eac3'], 6) },
  opus: { kind: 'audio', label: 'Opus', mime: 'audio/mp4; codecs="opus"', make: aclip(['-c:a', 'libopus'], 2) },
  flac: { kind: 'audio', label: 'FLAC', mime: 'audio/mp4; codecs="flac"', make: aclip(['-c:a', 'flac', '-strict', '-2'], 2) },
  mp3: { kind: 'audio', label: 'MP3', mime: 'audio/mp4; codecs="mp3"', make: aclip(['-c:a', 'libmp3lame'], 2) },
}

/** Generate the self-test clips; returns { key: {file}|{blocked} }. */
export async function ensureSelfTestClips(cacheDir) {
  const out = {}
  for (const [key, t] of Object.entries(SELFTEST)) {
    const r = await ensureFixture({ id: `selftest-${key}`, ext: t.ext || 'mp4', make: t.make }, cacheDir)
    out[key] = r
  }
  return out
}

/** Really decode each clip, as a file and through MSE. */
export async function runSelfTest(page, origin, clips) {
  const result = {}
  for (const [key, t] of Object.entries(SELFTEST)) {
    const clip = clips[key]
    if (!clip || clip.blocked) {
      result[key] = { label: t.label, kind: t.kind, file: { ok: null, error: clip?.blocked || 'no clip' }, mse: { ok: null, error: clip?.blocked || 'no clip' } }
      continue
    }
    const url = `${origin}/rig/selftest/${encodeURIComponent(clip.path.split('/').pop())}`
    const entry = { label: t.label, kind: t.kind }
    for (const mode of ['file', 'mse']) {
      const r = await page.evaluate((o) => window.rigSelfTest(o), { url, mode, mime: t.mime, wantVideo: t.kind === 'video', wantAudio: t.kind === 'audio' })
      entry[mode] = { ok: t.kind === 'video' ? r.video : r.audio, error: r.error, type_supported: r.type_supported }
    }
    result[key] = entry
  }
  return result
}
