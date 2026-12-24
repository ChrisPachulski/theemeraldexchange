#!/usr/bin/env node
// Build the self-contained TV demo: dist-tv plus an in-page mock server.
//
//   npm run build:tv && node scripts/build-tv-demo.mjs [outDir]
//
// outDir defaults to dist-tv-demo/. The result is static files only: open
// index.html over http(s), directly or in an iframe. It starts on the pairing
// screen, pairs by itself after about four seconds, and then runs the whole
// TV UI against sample data (scripts/tv-demo/data.json: invented titles
// only). See scripts/tv-demo/mock.js for how requests are answered and for
// the postMessage remote ({ type: 'eex-key', key: 'ArrowUp' | ... | 'Back' }).
//
// What it changes relative to dist-tv/, so the page works under a strict
// content security policy and never leaves its own directory:
//   - demo/mock.js is the first script; config.js is dropped;
//   - the web-font <link>s (another host) are removed: system fonts;
//   - the inline SystemJS boot snippet becomes demo/boot.js;
//   - the stylesheet the bundle would inject as <style> elements is also
//     linked as a file (compat/styles.css), so a policy without
//     'unsafe-inline' styles still gets the full styling;
//   - demo/art/*.svg posters and demo/media/* (fMP4 HLS with .mp4 segment
//     names, WebVTT) are generated here with ffmpeg from synthetic sources;
//   - chunk files lose their content hashes (stable names between builds)
//     and the deployment's own service hosts become example.com.
//
// Needs ffmpeg with libx264 and aac on PATH.

import { execFileSync } from 'node:child_process'
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs'
import path from 'node:path'

const root = path.resolve(import.meta.dirname, '..')
const dist = path.join(root, 'dist-tv')
const out = path.resolve(process.argv[2] ?? path.join(root, 'dist-tv-demo'))
const src = path.join(root, 'scripts/tv-demo')

if (!existsSync(path.join(dist, 'index.html'))) {
  console.error('build-tv-demo: dist-tv/ is missing. Run `npm run build:tv` first.')
  process.exit(2)
}

const data = JSON.parse(readFileSync(path.join(src, 'data.json'), 'utf-8'))
const slug = (s) => s.toLowerCase().replace(/[^a-z0-9]+/g, '')

rmSync(out, { recursive: true, force: true })
mkdirSync(out, { recursive: true })
cpSync(dist, out, { recursive: true })
for (const extra of ['config.js', 'tv-css-report.json', 'privacy.html', 'support.html', 'legal.css', '.well-known']) {
  rmSync(path.join(out, extra), { recursive: true, force: true })
}
mkdirSync(path.join(out, 'demo/art'), { recursive: true })
mkdirSync(path.join(out, 'demo/media'), { recursive: true })

// ── posters ──────────────────────────────────────────────────────────────
const hash = (s) => [...s].reduce((h, c) => (h * 31 + c.charCodeAt(0)) >>> 0, 7)
const esc = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/'/g, '&#39;')
/** Break a title into lines of at most ~12 characters. */
function lines(title) {
  const words = title.split(' ')
  const rows = []
  for (const w of words) {
    const last = rows[rows.length - 1]
    if (last !== undefined && (last + ' ' + w).length <= 12) rows[rows.length - 1] = last + ' ' + w
    else rows.push(w)
  }
  return rows
}
function posterSvg(title, kind) {
  const h = hash(title)
  // Hues stay in the sea-green to deep-blue band so the wall reads as one set.
  const hue = 130 + (h % 110)
  const hue2 = (hue + 40 + ((h >> 8) % 50)) % 360
  const cx = 60 + ((h >> 4) % 180)
  const cy = 110 + ((h >> 12) % 140)
  const r = 70 + ((h >> 16) % 70)
  const rows = lines(title)
  const size = rows.some((row) => row.length > 10) ? 34 : 40
  const text = rows
    .map((row, i) => `<text x="24" y="${404 - (rows.length - 1 - i) * (size + 6)}" font-size="${size}">${esc(row)}</text>`)
    .join('')
  const square = kind === 'album'
  const H = square ? 300 : 450
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 300 ${H}" width="300" height="${H}">
<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="hsl(${hue},45%,22%)"/><stop offset="1" stop-color="hsl(${hue2},50%,8%)"/></linearGradient></defs>
<rect width="300" height="${H}" fill="url(#g)"/>
<circle cx="${cx}" cy="${square ? cy * 0.6 : cy}" r="${r}" fill="hsl(${hue2},60%,45%)" opacity="0.35"/>
<circle cx="${300 - cx * 0.6}" cy="${(square ? 0.5 : 1) * (cy + 90)}" r="${r * 0.55}" fill="hsl(${hue},70%,60%)" opacity="0.28"/>
<path d="M0 ${H - 150} Q 80 ${H - 190 - (h % 40)} 160 ${H - 150} T 300 ${H - 160} V ${H} H 0 Z" fill="#06100c" opacity="0.72"/>
<g transform="translate(0 ${H - 450})" font-family="system-ui,-apple-system,Segoe UI,Roboto,sans-serif" font-weight="700" fill="#eef4f0">${text}</g>
<text x="24" y="38" font-family="ui-monospace,Menlo,monospace" font-size="13" letter-spacing="3" fill="#39c98a">${kind.toUpperCase()}</text>
</svg>
`
}
const art = []
const writeArt = (name, title, kind) => {
  writeFileSync(path.join(out, 'demo/art', `${name}.svg`), posterSvg(title, kind))
  art.push(name)
}
for (const t of data.movies) writeArt(slug(t), t, 'film')
for (const t of data.shows) writeArt(slug(t), t, 'series')
let albumId = 0
for (const artist of data.artists) for (const album of artist.albums) writeArt(`album${++albumId}`, album.title, 'album')
writeFileSync(path.join(out, 'demo/art/fallback.svg'), posterSvg('Emerald Exchange', 'demo'))

// ── media ────────────────────────────────────────────────────────────────
const media = path.join(out, 'demo/media')
const ff = (args) => execFileSync('ffmpeg', ['-y', '-loglevel', 'error', ...args], { cwd: media, stdio: ['ignore', 'inherit', 'inherit'] })
const VOD_SECS = 24
const LIVE_SECS = 24
const SEG = 2
const video = (c0, c1, c2, secs) =>
  `gradients=s=960x540:r=24:d=${secs}:c0=${c0}:c1=${c1}:c2=${c2}:n=3:speed=0.02`
const x264 = ['-c:v', 'libx264', '-profile:v', 'main', '-pix_fmt', 'yuv420p', '-g', '48', '-keyint_min', '48', '-sc_threshold', '0', '-b:v', '320k', '-maxrate', '420k', '-bufsize', '640k']
const aac = ['-c:a', 'aac', '-b:a', '48k', '-ac', '2', '-ar', '44100']
// On demand: one video rendition and two audio renditions behind a master.
ff([
  '-f', 'lavfi', '-i', video('0x0b3d2a', '0x0e1612', '0x1fbf7a', VOD_SECS),
  '-f', 'lavfi', '-i', `sine=frequency=220:sample_rate=44100:duration=${VOD_SECS},volume=0.15`,
  '-f', 'lavfi', '-i', `sine=frequency=330:sample_rate=44100:duration=${VOD_SECS},volume=0.15`,
  '-map', '0:v', '-map', '1:a', '-map', '2:a', ...x264, ...aac,
  '-f', 'hls', '-hls_time', String(SEG), '-hls_list_size', '0', '-hls_playlist_type', 'vod', '-hls_segment_type', 'fmp4',
  '-hls_fmp4_init_filename', 'vod_%v_init.mp4',
  '-var_stream_map', 'v:0,agroup:aud,name:video a:0,agroup:aud,language:eng,name:english,default:yes a:1,agroup:aud,language:fra,name:french',
  '-master_pl_name', 'master.m3u8', '-hls_segment_filename', 'vod_%v_%03d.mp4', 'vod_%v.m3u8',
])
// ffmpeg writes NAME="audio_1"/"audio_2": give the menu real labels.
const master = path.join(media, 'master.m3u8')
writeFileSync(master, readFileSync(master, 'utf-8').replace(/NAME="[^"]*"(,DEFAULT=YES,LANGUAGE="eng")/, 'NAME="English"$1').replace(/NAME="[^"]*"(,DEFAULT=NO,LANGUAGE="fra")/, 'NAME="Français"$1'))
// Live: one muxed rendition; mock.js serves a sliding playlist over it.
ff([
  '-f', 'lavfi', '-i', video('0x0e1a33', '0x0e1612', '0x2f7fd0', LIVE_SECS),
  '-f', 'lavfi', '-i', `sine=frequency=262:sample_rate=44100:duration=${LIVE_SECS},volume=0.12`,
  '-map', '0:v', '-map', '1:a', ...x264, ...aac,
  '-f', 'hls', '-hls_time', String(SEG), '-hls_list_size', '0', '-hls_playlist_type', 'vod', '-hls_segment_type', 'fmp4',
  '-hls_fmp4_init_filename', 'live_init.mp4', '-hls_segment_filename', 'live_%03d.mp4', 'live_vod.m3u8',
])
const liveSegments = readdirSync(media).filter((f) => /^live_\d+\.mp4$/.test(f)).length
const stamp = (s) => `00:${String(Math.floor(s / 60)).padStart(2, '0')}:${String(s % 60).padStart(2, '0')}.000`
const cues = ['Subtitles are on.', 'This is the demo library.', 'Every title here is invented.', 'Switch the audio track from the Audio menu.', 'Press Back to return.', 'The Emerald Exchange']
writeFileSync(
  path.join(media, 'subs.vtt'),
  'WEBVTT\n\n' + cues.map((text, i) => `${stamp(i * 4)} --> ${stamp(i * 4 + 4)}\n${text}\n`).join('\n'),
)

// ── stable names, neutral hosts ──────────────────────────────────────────
// The build names its chunks by content hash; a published demo is easier to
// keep in sync when a file keeps its name from one build to the next (only
// changed files need uploading again). Two chunks that share a base name
// are told apart by a counter, larger file first.
const assets = path.join(out, 'assets')
const renames = new Map()
const taken = new Map()
const hashed = readdirSync(assets)
  .map((name) => ({ name, m: /^(.*)-[A-Za-z0-9_-]{8}(\.[a-z0-9]+)$/.exec(name), size: statSync(path.join(assets, name)).size }))
  .filter((f) => f.m)
  .sort((a, b) => (a.m[1] + a.m[2]).localeCompare(b.m[1] + b.m[2]) || b.size - a.size || a.name.localeCompare(b.name))
for (const f of hashed) {
  const base = f.m[1] + f.m[2]
  const n = taken.get(base) ?? 0
  taken.set(base, n + 1)
  renames.set(f.name, n === 0 ? base : `${f.m[1]}.${n + 1}${f.m[2]}`)
}
for (const [from, to] of renames) cpSync(path.join(assets, from), path.join(assets, to))
for (const from of renames.keys()) rmSync(path.join(assets, from))
/** Chunk references are plain file names inside strings. The deployment's
 *  own service links (admin shortcuts to the household's hosts) become
 *  example.com: the demo belongs to nobody's server. */
const neutral = (text) => {
  let outText = text
  for (const [from, to] of renames) outText = outText.split(from).join(to)
  return outText.replace(/(?:[a-z0-9-]+\.)*theemeraldexchange\.com/gi, 'example.com')
}
for (const name of readdirSync(assets)) {
  if (!/\.(js|css)$/.test(name)) continue
  const file = path.join(assets, name)
  writeFileSync(file, neutral(readFileSync(file, 'utf-8')))
}

// ── scripts and index.html ───────────────────────────────────────────────
const demoData = { ...data, art, vod: { durationSecs: VOD_SECS }, live: { segments: liveSegments, segmentSecs: SEG } }
writeFileSync(
  path.join(out, 'demo/mock.js'),
  `window.__EEX_DEMO_DATA__ = ${JSON.stringify(demoData)};\n` + readFileSync(path.join(src, 'mock.js'), 'utf-8'),
)
let html = neutral(readFileSync(path.join(out, 'index.html'), 'utf-8'))
const inline = /<script([^>]*)id="vite-legacy-entry"([^>]*)>([\s\S]*?)<\/script>/.exec(html)
if (!inline) throw new Error('build-tv-demo: the legacy entry snippet was not found in dist-tv/index.html')
writeFileSync(path.join(out, 'demo/boot.js'), inline[3] + '\n')
html = html
  .replace(inline[0], `<script${inline[1]}id="vite-legacy-entry"${inline[2]} src="./demo/boot.js"></script>`)
  .replace(/\s*<link[^>]*fonts\.(?:googleapis|gstatic)\.com[^>]*>/g, '')
  .replace(/\s*<script src="\.\/config\.js"><\/script>/, '')
  .replace('<meta charset="UTF-8" />', '<meta charset="UTF-8" />\n    <script src="./demo/mock.js"></script>\n    <link rel="stylesheet" href="./compat/styles.css" />')
  .replace('<title>The Emerald Exchange</title>', '<title>The Emerald Exchange: TV demo</title>')
writeFileSync(path.join(out, 'index.html'), html)

// ── report ───────────────────────────────────────────────────────────────
const files = []
const walk = (dir) => {
  for (const name of readdirSync(dir)) {
    const p = path.join(dir, name)
    if (statSync(p).isDirectory()) walk(p)
    else files.push(p)
  }
}
walk(out)
const bytes = files.reduce((n, f) => n + statSync(f).size, 0)
const types = [...new Set(files.map((f) => path.extname(f).toLowerCase()))].sort()
const outside = (html.match(/(?:src|href)="(?:https?:)?\/\/[^"]+"/g) ?? []).length
console.log(`tv demo: ${out}`)
console.log(`  ${files.length} files, ${(bytes / 1048576).toFixed(2)} MB, types: ${types.join(' ')}`)
console.log(`  index.html: ${outside} references to other hosts, ${(html.match(/<script(?![^>]*\bsrc=)[^>]*>/g) ?? []).length} inline scripts`)
if (bytes > 15 * 1048576) {
  console.error('build-tv-demo: over the 15 MB budget')
  process.exit(1)
}
