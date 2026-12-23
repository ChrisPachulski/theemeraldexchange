// Fixture generation: every matrix entry is synthesised with the local ffmpeg
// into rig/.cache/fixtures/ (never committed). A recipe is an async function
// that receives a small helper; its source text + the ffmpeg version form the
// cache key, so editing a recipe regenerates only that clip.

import { spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, renameSync, rmSync, readFileSync, writeFileSync, statSync } from 'node:fs'
import { join } from 'node:path'

export const FFMPEG = process.env.RIG_FFMPEG || 'ffmpeg'
export const FFPROBE = process.env.RIG_FFPROBE || 'ffprobe'

export function run(cmd, args, { timeoutMs = 300_000, input } = {}) {
  return new Promise((resolve) => {
    const child = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'pipe'] })
    const out = []
    const err = []
    child.stdout.on('data', (d) => out.push(d))
    child.stderr.on('data', (d) => err.push(d))
    const timer = setTimeout(() => child.kill('SIGKILL'), timeoutMs)
    child.on('error', (e) => {
      clearTimeout(timer)
      resolve({ code: -1, stdout: Buffer.alloc(0), stderr: String(e) })
    })
    child.on('close', (code) => {
      clearTimeout(timer)
      resolve({ code, stdout: Buffer.concat(out), stderr: Buffer.concat(err).toString('utf8') })
    })
    if (input) child.stdin.write(input)
    child.stdin.end()
  })
}

let ffmpegVersionCache = null
export async function ffmpegVersion() {
  if (ffmpegVersionCache) return ffmpegVersionCache
  const r = await run(FFMPEG, ['-version'])
  ffmpegVersionCache = r.code === 0 ? r.stdout.toString().split('\n')[0].trim() : 'unknown'
  return ffmpegVersionCache
}

class RecipeError extends Error {}

/** The clock strip burned into every fixture: a black band across the top
 *  centre holding six slots. Slots 0-3 are the bits (LSB first) of
 *  floor(source seconds) mod 16, slot 4 is always white, slot 5 always black
 *  (the readability references). Coordinates are fractions of the frame so
 *  they survive scaling and anamorphic display. */
export const CLOCK = { x0: 0.305, pitch: 0.065, w: 0.05, y: 0.012, h: 0.07, band: [0.29, 0.0, 0.42, 0.095] }

export function clockFilter() {
  const [bx, by, bw, bh] = CLOCK.band
  const f = [`drawbox=x=iw*${bx}:y=ih*${by}:w=iw*${bw}:h=ih*${bh}:color=black:t=fill`]
  for (let b = 0; b < 5; b++) {
    const en = b < 4 ? `:enable='eq(mod(floor(t/${2 ** b})\\,2)\\,1)'` : ''
    f.push(`drawbox=x=iw*${(CLOCK.x0 + CLOCK.pitch * b).toFixed(4)}:y=ih*${CLOCK.y}:w=iw*${CLOCK.w}:h=ih*${CLOCK.h}:color=white:t=fill${en}`)
  }
  return f.join(',')
}

/** Deterministic encodes: fixed thread count, bitexact muxing, no metadata. */
const BASE = ['-hide_banner', '-loglevel', 'error', '-nostdin', '-y']
const DET = ['-map_metadata', '-1', '-fflags', '+bitexact', '-flags:v', '+bitexact', '-flags:a', '+bitexact']

function helper(workDir, outPath) {
  const h = {
    out: outPath,
    tmp: (name) => join(workDir, name),
    /** Run ffmpeg; throws RecipeError with the stderr tail on failure. */
    ff: async (args, opts = {}) => {
      const full = [...BASE, '-threads', '2', ...args]
      const r = await run(FFMPEG, full, opts)
      if (r.code !== 0) {
        throw new RecipeError(`ffmpeg exited ${r.code}: ${r.stderr.trim().split('\n').slice(-4).join(' | ')}`)
      }
      return r
    },
    /** ffmpeg writing to stdout (a non-seekable output), captured to `file`. */
    ffPipe: async (args, file) => {
      const r = await run(FFMPEG, [...BASE, '-threads', '2', ...args, 'pipe:1'])
      if (r.code !== 0 || r.stdout.length === 0) {
        throw new RecipeError(`ffmpeg(pipe) exited ${r.code}: ${r.stderr.trim().split('\n').slice(-4).join(' | ')}`)
      }
      writeFileSync(file, r.stdout)
    },
    DET,
    /** lavfi video source: colourful, moving, plus a machine-readable clock
     *  strip (see CLOCK in this file) so a decoded frame says which second
     *  of the SOURCE it shows, whatever the container timestamps claim. */
    vsrc: ({ size = '640x360', rate = '24', dur = 8 } = {}) => [
      '-f', 'lavfi', '-i', `testsrc2=size=${size}:rate=${rate}:duration=${dur},${clockFilter()}`,
    ],
    /** lavfi audio source: a 440 Hz tone (so decoded audio is never silence). */
    asrc: ({ dur = 8, freq = 440 } = {}) => [
      '-f', 'lavfi', '-i', `sine=frequency=${freq}:sample_rate=48000:duration=${dur}`,
    ],
    x264: (extra = []) => ['-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-g', '48', '-bf', '2', ...extra],
    aac: (ch = 2) => ['-c:a', 'aac', '-b:a', ch > 2 ? '256k' : '128k', '-ac', String(ch)],
    fail: (msg) => {
      throw new RecipeError(msg)
    },
    read: (f) => readFileSync(f),
    write: (f, b) => writeFileSync(f, b),
  }
  /** The reference clip most audio/subtitle/timestamp cases start from:
   *  H.264 High 8-bit 640x360@24 + AAC stereo, 8 s, 2 s GOP. */
  h.baseAv = async (file, { dur = 8, audio = true, vextra = [], fmt = [] } = {}) => {
    await h.ff([
      ...h.vsrc({ dur }),
      ...(audio ? h.asrc({ dur }) : []),
      ...h.x264(vextra),
      ...(audio ? h.aac(2) : ['-an']),
      ...DET,
      ...fmt,
      file,
    ])
    return file
  }
  return h
}

export function recipeHash(c, version) {
  return createHash('sha256')
    .update(version)
    .update('\0')
    .update(c.ext)
    .update('\0')
    .update(c.src ?? c.make.toString())
    .update('\0')
    .update(c.shared ?? '')
    .update('\0')
    .update(helper.toString())
    .update(clockFilter())
    .digest('hex')
    .slice(0, 12)
}

/** Generate (or reuse) one fixture. Returns { path } or { blocked: reason }. */
const inFlight = new Map()
export async function ensureFixture(c, cacheDir, all = []) {
  // `same`: this case plays another case's clip.
  if (c.same) {
    const base = all.find((x) => x.id === c.same)
    if (!base) return { blocked: `matrix error: same: '${c.same}' names no case` }
    if (!inFlight.has(base.id)) inFlight.set(base.id, ensureFixture(base, cacheDir, all))
    return { ...(await inFlight.get(base.id)) }
  }
  if (inFlight.has(c.id)) return { ...(await inFlight.get(c.id)) }
  const p = generateFixture(c, cacheDir)
  inFlight.set(c.id, p)
  return { ...(await p) }
}

async function generateFixture(c, cacheDir) {
  const version = await ffmpegVersion()
  const hash = recipeHash(c, version)
  const dir = join(cacheDir, 'fixtures')
  mkdirSync(dir, { recursive: true })
  const out = join(dir, `${c.id}-${hash}.${c.ext}`)
  if (existsSync(out) && statSync(out).size > 0) return { path: out, cached: true }
  const work = join(dir, `.work-${c.id}-${process.pid}`)
  rmSync(work, { recursive: true, force: true })
  mkdirSync(work, { recursive: true })
  const tmpOut = join(work, `out.${c.ext}`)
  try {
    await c.make(helper(work, tmpOut))
    if (!existsSync(tmpOut) || statSync(tmpOut).size === 0) throw new RecipeError('recipe wrote no output')
    renameSync(tmpOut, out)
    return { path: out, cached: false }
  } catch (e) {
    if (!(e instanceof RecipeError)) throw e
    // Not cached: a missing tool may be installed before the next run.
    const reason = `cannot synthesize fixture with this ffmpeg (${version.split(' ').slice(0, 3).join(' ')}): ${e.message}`
    return { blocked: reason, cached: true }
  } finally {
    rmSync(work, { recursive: true, force: true })
  }
}

/** Compact ffprobe summary of a source file (what the server was handed). */
export async function probeSummary(path) {
  const r = await run(FFPROBE, [
    '-v', 'error', '-print_format', 'json', '-show_format', '-show_streams', path,
  ], { timeoutMs: 30_000 })
  let j = null
  try {
    j = JSON.parse(r.stdout.toString() || '{}')
  } catch {
    j = {}
  }
  const streams = (j.streams || []).map((s) => {
    const side = (s.side_data_list || []).map((d) => d.side_data_type).filter(Boolean)
    const base = { index: s.index, type: s.codec_type, codec: s.codec_name, start_time: s.start_time ?? null }
    if (s.codec_type === 'video') {
      return {
        ...base,
        profile: s.profile ?? null,
        pix_fmt: s.pix_fmt ?? null,
        width: s.width,
        height: s.height,
        sar: s.sample_aspect_ratio ?? null,
        dar: s.display_aspect_ratio ?? null,
        r_frame_rate: s.r_frame_rate,
        avg_frame_rate: s.avg_frame_rate,
        field_order: s.field_order ?? null,
        color_transfer: s.color_transfer ?? null,
        color_primaries: s.color_primaries ?? null,
        color_space: s.color_space ?? null,
        codec_tag: s.codec_tag_string ?? null,
        side_data: side,
        rotation: (s.side_data_list || []).map((d) => d.rotation).find((r) => r != null) ?? null,
        bits: s.bits_per_raw_sample ? Number(s.bits_per_raw_sample) : /10(le|be)?$/.test(s.pix_fmt || '') ? 10 : /12(le|be)?$/.test(s.pix_fmt || '') ? 12 : 8,
      }
    }
    if (s.codec_type === 'audio') {
      return {
        ...base,
        profile: s.profile ?? null,
        channels: s.channels,
        channel_layout: s.channel_layout ?? null,
        sample_rate: s.sample_rate,
        language: s.tags?.language ?? null,
        default: s.disposition?.default === 1,
      }
    }
    return { ...base, language: s.tags?.language ?? null, default: s.disposition?.default === 1, forced: s.disposition?.forced === 1 }
  })
  const one = (s) => {
    if (s.type === 'video') {
      return `${s.codec}${s.profile ? `(${s.profile})` : ''} ${s.width}x${s.height} ${s.pix_fmt ?? ''}${s.color_transfer && s.color_transfer !== 'unknown' ? ` ${s.color_transfer}` : ''}${s.field_order && s.field_order !== 'progressive' && s.field_order !== 'unknown' ? ` ${s.field_order}` : ''}`
    }
    if (s.type === 'audio') return `${s.codec} ${s.channels}ch${s.language ? ` [${s.language}]` : ''}`
    return `${s.type}:${s.codec}${s.language ? ` [${s.language}]` : ''}`
  }
  return {
    ok: r.code === 0 && streams.length > 0,
    error: r.code === 0 ? null : r.stderr.trim().split('\n').slice(-2).join(' | '),
    format: j.format?.format_name ?? null,
    duration: j.format?.duration ?? null,
    start_time: j.format?.start_time ?? null,
    size: j.format?.size ? Number(j.format.size) : null,
    streams,
    text: `${j.format?.format_name?.split(',')[0] ?? '?'}: ${streams.map(one).join(' + ')}`,
  }
}

/** Minimal Blu-ray PGS (.sup) writer: one white box with a dark border shown
 *  from `startSecs` to `endSecs`, repeated for each [start,end] pair. ffmpeg
 *  has no PGS encoder, so image-subtitle fixtures start from this stream
 *  (copied for PGS, transcoded by ffmpeg to dvdsub/dvbsub for the others). */
export function buildPgsSup({ width = 640, height = 360, cues = [[1, 3], [4, 7]] } = {}) {
  const bw = 320
  const bh = 48
  const x = (width - bw) >> 1
  const y = height - bh - 24
  const seg = (pts, type, payload) => {
    const hd = Buffer.alloc(13)
    hd.write('PG', 0, 'ascii')
    hd.writeUInt32BE(pts >>> 0, 2)
    hd.writeUInt32BE(0, 6)
    hd.writeUInt8(type, 10)
    hd.writeUInt16BE(payload.length, 11)
    return Buffer.concat([hd, payload])
  }
  // RLE bitmap: colour 2 border (4 px), colour 1 fill.
  const run = (len, colour) => {
    const o = []
    while (len > 0) {
      const n = Math.min(len, 16383)
      if (n < 3 && colour !== 0) for (let i = 0; i < n; i++) o.push(colour)
      else if (n < 64) o.push(0x00, 0x80 | n, colour)
      else o.push(0x00, 0xc0 | (n >> 8), n & 0xff, colour)
      len -= n
    }
    return o
  }
  const rle = []
  for (let row = 0; row < bh; row++) {
    if (row < 4 || row >= bh - 4) rle.push(...run(bw, 2))
    else rle.push(...run(4, 2), ...run(bw - 8, 1), ...run(4, 2))
    rle.push(0x00, 0x00)
  }
  const rleBuf = Buffer.from(rle)
  const parts = []
  let comp = 0
  for (const [s, e] of cues) {
    const pts = Math.round(s * 90000)
    const pcs = (state, objects) => {
      const b = Buffer.alloc(11 + (objects ? 8 : 0))
      b.writeUInt16BE(width, 0)
      b.writeUInt16BE(height, 2)
      b.writeUInt8(0x10, 4)
      b.writeUInt16BE(comp++, 5)
      b.writeUInt8(state, 7)
      b.writeUInt8(0, 8)
      b.writeUInt8(0, 9)
      b.writeUInt8(objects ? 1 : 0, 10)
      if (objects) {
        b.writeUInt16BE(0, 11)
        b.writeUInt8(0, 13)
        b.writeUInt8(0, 14)
        b.writeUInt16BE(x, 15)
        b.writeUInt16BE(y, 17)
      }
      return b
    }
    const wds = Buffer.alloc(10)
    wds.writeUInt8(1, 0)
    wds.writeUInt8(0, 1)
    wds.writeUInt16BE(x, 2)
    wds.writeUInt16BE(y, 4)
    wds.writeUInt16BE(bw, 6)
    wds.writeUInt16BE(bh, 8)
    // palette: id, Y, Cr, Cb, alpha
    const pds = Buffer.from([0, 0, 1, 235, 128, 128, 255, 2, 16, 128, 128, 255])
    const odsHead = Buffer.alloc(11)
    odsHead.writeUInt16BE(0, 0)
    odsHead.writeUInt8(0, 2)
    odsHead.writeUInt8(0xc0, 3)
    odsHead.writeUIntBE(rleBuf.length + 4, 4, 3)
    odsHead.writeUInt16BE(bw, 7)
    odsHead.writeUInt16BE(bh, 9)
    parts.push(
      seg(pts, 0x16, pcs(0x80, true)),
      seg(pts, 0x17, wds),
      seg(pts, 0x14, pds),
      seg(pts, 0x15, Buffer.concat([odsHead, rleBuf])),
      seg(pts, 0x80, Buffer.alloc(0)),
    )
    const end = Math.round(e * 90000)
    parts.push(seg(end, 0x16, pcs(0x00, false)), seg(end, 0x17, wds), seg(end, 0x80, Buffer.alloc(0)))
  }
  return Buffer.concat(parts)
}

export const SRT_TEXT = `1
00:00:00,500 --> 00:00:03,000
RIG SUBTITLE ONE

2
00:00:03,500 --> 00:00:07,000
RIG SUBTITLE TWO
`

// ── image subtitles with real text ──────────────────────────────────────────
// A subtitle a reader (human or OCR) can read: each cue's text is drawn by
// ffmpeg's drawtext (white fill, dark outline, the look of a disc subtitle),
// quantised to a three-entry palette and written as a genuine PGS stream.

const SUB_FONTS = [
  '/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf',
  '/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf',
  '/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf',
]

/** Render one line of text to palette indices: 0 clear, 1 fill, 2 outline. */
export async function renderSubtitleBitmap(text, { width = 600, height = 56, fontsize = 30 } = {}) {
  const font = process.env.RIG_SUB_FONT || SUB_FONTS.find((f) => existsSync(f))
  if (!font) throw new RecipeError('no TrueType font found to draw subtitle text (set RIG_SUB_FONT)')
  const safe = text.replace(/[\\':%,]/g, '')
  const r = await run(FFMPEG, ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', `color=c=black:s=${width}x${height}:d=1`, '-vf',
    `drawtext=fontfile=${font}:text='${safe}':fontcolor=white:fontsize=${fontsize}:borderw=3:bordercolor=0x707070:x=(w-tw)/2:y=(h-th)/2`,
    '-frames:v', '1', '-pix_fmt', 'gray', '-f', 'rawvideo', '-'])
  if (r.code !== 0 || r.stdout.length !== width * height) throw new RecipeError(`could not draw subtitle text: ${r.stderr.trim().split('\n').slice(-2).join(' | ')}`)
  const pix = new Uint8Array(width * height)
  for (let i = 0; i < pix.length; i++) pix[i] = r.stdout[i] > 190 ? 1 : r.stdout[i] > 50 ? 2 : 0
  return { w: width, h: height, pix }
}

/** A PGS (.sup) stream from drawn cues: [{ start, end, bitmap }]. */
export function buildPgsFromBitmaps({ width = 640, height = 360, cues }) {
  const seg = (pts, type, payload) => {
    const hd = Buffer.alloc(13)
    hd.write('PG', 0, 'ascii')
    hd.writeUInt32BE(pts >>> 0, 2)
    hd.writeUInt32BE(0, 6)
    hd.writeUInt8(type, 10)
    hd.writeUInt16BE(payload.length, 11)
    return Buffer.concat([hd, payload])
  }
  const rleOf = ({ w, h, pix }) => {
    const o = []
    for (let y = 0; y < h; y++) {
      let x = 0
      while (x < w) {
        const c = pix[y * w + x]
        let n = 1
        while (x + n < w && pix[y * w + x + n] === c && n < 16383) n++
        if (c !== 0 && n < 3) for (let i = 0; i < n; i++) o.push(c)
        else if (c === 0) n < 64 ? o.push(0x00, n) : o.push(0x00, 0x40 | (n >> 8), n & 0xff)
        else n < 64 ? o.push(0x00, 0x80 | n, c) : o.push(0x00, 0xc0 | (n >> 8), n & 0xff, c)
        x += n
      }
      o.push(0x00, 0x00)
    }
    return Buffer.from(o)
  }
  const parts = []
  let comp = 0
  // An empty display set at 0: without it ffmpeg treats the first cue's time
  // as the stream's start and shifts every cue earlier by that much.
  {
    const b = Buffer.alloc(11)
    b.writeUInt16BE(width, 0)
    b.writeUInt16BE(height, 2)
    b.writeUInt8(0x10, 4)
    b.writeUInt16BE(comp++, 5)
    b.writeUInt8(0x80, 7)
    parts.push(seg(0, 0x16, b), seg(0, 0x80, Buffer.alloc(0)))
  }
  for (const { start, end, bitmap } of cues) {
    const bw = bitmap.w
    const bh = bitmap.h
    const x = (width - bw) >> 1
    const y = height - bh - 20
    const rle = rleOf(bitmap)
    if (rle.length + 4 > 0xffef) throw new RecipeError('subtitle bitmap too large for one PGS object segment')
    const pcs = (state, withObject) => {
      const b = Buffer.alloc(11 + (withObject ? 8 : 0))
      b.writeUInt16BE(width, 0)
      b.writeUInt16BE(height, 2)
      b.writeUInt8(0x10, 4)
      b.writeUInt16BE(comp++, 5)
      b.writeUInt8(state, 7)
      b.writeUInt8(withObject ? 1 : 0, 10)
      if (withObject) {
        b.writeUInt16BE(x, 15)
        b.writeUInt16BE(y, 17)
      }
      return b
    }
    const wds = Buffer.alloc(10)
    wds.writeUInt8(1, 0)
    wds.writeUInt16BE(x, 2)
    wds.writeUInt16BE(y, 4)
    wds.writeUInt16BE(bw, 6)
    wds.writeUInt16BE(bh, 8)
    // palette id, version, then entries: index, Y, Cr, Cb, alpha
    const pds = Buffer.from([0, 0, 1, 235, 128, 128, 255, 2, 16, 128, 128, 255])
    const ods = Buffer.alloc(11)
    ods.writeUInt8(0xc0, 3)
    ods.writeUIntBE(rle.length + 4, 4, 3)
    ods.writeUInt16BE(bw, 7)
    ods.writeUInt16BE(bh, 9)
    const p0 = Math.round(start * 90000)
    const p1 = Math.round(end * 90000)
    parts.push(seg(p0, 0x16, pcs(0x80, true)), seg(p0, 0x17, wds), seg(p0, 0x14, pds), seg(p0, 0x15, Buffer.concat([ods, rle])), seg(p0, 0x80, Buffer.alloc(0)))
    parts.push(seg(p1, 0x16, pcs(0x00, false)), seg(p1, 0x17, wds), seg(p1, 0x80, Buffer.alloc(0)))
  }
  return Buffer.concat(parts)
}
