// What the transcoder decided, read from outside: the exact ffmpeg command
// lines it spawned for this case's file.
//
// TRANSCODER_FFMPEG_BIN (and PATH) point at a tiny exec wrapper that writes
// its argv to a file and then exec()s the real ffmpeg — same process, same
// signals, real encode. A /proc scan is the fallback on a commit that does
// not honour either.

import { chmodSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

export function installFfmpegWrapper(workDir, realFfmpeg, realFfprobe) {
  const bin = join(workDir, 'bin')
  const log = join(workDir, 'ffmpeg-argv')
  mkdirSync(bin, { recursive: true })
  mkdirSync(log, { recursive: true })
  const script = (real, tag) => `#!/bin/sh
# rig: record argv, then become the real ${tag}. Nothing is stubbed.
f="${log}/$(date +%s%N)-$$.${tag}"
{ for a in "$@"; do printf '%s\\n' "$a"; done; } > "$f.tmp" 2>/dev/null && mv "$f.tmp" "$f" 2>/dev/null
exec "${real}" "$@"
`
  writeFileSync(join(bin, 'ffmpeg'), script(realFfmpeg, 'ffmpeg'))
  writeFileSync(join(bin, 'ffprobe'), script(realFfprobe, 'ffprobe'))
  chmodSync(join(bin, 'ffmpeg'), 0o755)
  chmodSync(join(bin, 'ffprobe'), 0o755)
  return { binDir: bin, logDir: log, ffmpeg: join(bin, 'ffmpeg'), ffprobe: join(bin, 'ffprobe') }
}

/** ffmpeg invocations recorded for a file since `sinceName` (a cursor). */
export function recordedCommands(logDir, needle, seen) {
  const out = []
  let names = []
  try {
    names = readdirSync(logDir).filter((n) => n.endsWith('.ffmpeg')).sort()
  } catch {
    return out
  }
  for (const n of names) {
    if (seen.has(n)) continue
    let argv
    try {
      argv = readFileSync(join(logDir, n), 'utf8').split('\n').slice(0, -1)
    } catch {
      continue
    }
    if (!argv.some((a) => a.includes(needle))) continue
    seen.add(n)
    out.push(argv)
  }
  return out
}

/** Recorded invocations (ffmpeg AND ffprobe) naming `needle`, newest last,
 *  with the pid the wrapper exec()ed into. Does not consume the cursor. */
export function recordedInvocations(logDir, needle) {
  const out = []
  let names = []
  try {
    names = readdirSync(logDir).filter((n) => /\.(ffmpeg|ffprobe)$/.test(n)).sort()
  } catch {
    return out
  }
  for (const n of names) {
    try {
      const argv = readFileSync(join(logDir, n), 'utf8').split('\n').slice(0, -1)
      if (argv.some((a) => a.includes(needle))) out.push({ name: n, pid: Number(n.split('-')[1]?.split('.')[0]), tool: n.split('.').pop(), argv })
    } catch { /* raced */ }
  }
  return out
}

const valueAfter = (argv, re) => {
  const out = []
  for (let i = 0; i < argv.length - 1; i++) if (re.test(argv[i])) out.push(argv[i + 1])
  return out
}

/** Classify one ffmpeg argv. */
export function classifyCommand(argv) {
  const joined = argv.join(' ')
  const output = argv[argv.length - 1] || ''
  const isHls = argv.includes('hls') || /\.m3u8$/.test(output) || argv.some((a) => /hls_segment/.test(a))
  let role = 'other'
  if (/thumb|trick|iframe|\.jpe?g$|\.bif$/i.test(output) || /tile=|fps=1\//.test(joined) || (argv.includes('-skip_frame') && argv.includes('nokey'))) role = 'trickplay'
  else if (/\.vtt(\.partial)?$/.test(output) || argv.includes('webvtt')) role = 'subtitle-sidecar'
  else if (isHls) role = /audio|alt/i.test(output.split('/').pop()) && argv.includes('-vn') ? 'hls-audio' : 'hls'
  else if (argv.includes('null') || output === '-' || /showinfo/.test(joined)) role = 'probe'
  return role
}

/** The plan as far as an argv reveals it. */
export function parsePlan(commands, obs) {
  if (obs?.grant?.delivery === 'progressive') {
    return { summary: 'direct play (original file, no ffmpeg)', delivery: 'progressive', video: 'direct', audio: 'direct', subtitle: 'none', commands: [] }
  }
  const classified = commands.map((argv) => ({ role: classifyCommand(argv), argv }))
  // The FIRST hls command is the plan the grant resolved to; later ones are
  // respawns of the same session (after an ffmpeg exit) and are counted.
  const hlsCmds = classified.filter((c) => c.role === 'hls')
  const main = hlsCmds[0]
  const plan = {
    summary: null, delivery: obs?.grant?.delivery ?? null, video: null, audio: null, subtitle: 'none', segment: null,
    seek: null, filters: null, maps: null, hls_spawns: hlsCmds.length,
    aux: classified.filter((c) => c.role !== 'hls').map((c) => c.role),
    commands: classified.map((c) => ({ role: c.role, argv: c.argv.map((a) => a.replace(/([?&]t=)[^&\s]+/g, '$1<token>')) })),
  }
  if (!main) {
    plan.summary = obs?.grant?.delivery === 'hls' ? 'hls (ffmpeg command line not captured)' : 'none'
    return plan
  }
  const a = main.argv
  const vcodec = valueAfter(a, /^-(c:v(:\d+)?|codec:v(:\d+)?|vcodec)$/)
  const acodec = valueAfter(a, /^-(c:a(:\d+)?|codec:a(:\d+)?|acodec)$/)
  const generic = valueAfter(a, /^-(c|codec)$/)
  const filters = [...valueAfter(a, /^-(vf|filter:v(:\d+)?|filter_complex|lavfi)$/)]
  const afilters = valueAfter(a, /^-(af|filter:a(:\d+)?)$/)
  const ss = valueAfter(a, /^-ss$/)
  const ac = valueAfter(a, /^-ac(:a(:\d+)?)?$/)
  const fgraph = filters.join(';')
  const v = a.includes('-vn') ? 'none' : (vcodec[0] ?? generic[0] ?? '?')
  plan.video = v === 'copy' ? 'copy' : v === 'none' ? 'none' : `encode ${v}`
  const flags = []
  if (/scale/.test(fgraph)) flags.push('scale')
  if (/tonemap|zscale|libplacebo/.test(fgraph)) flags.push('tone-map')
  if (/yadif|bwdif|w3fdif|deinterlace/.test(fgraph)) flags.push('deinterlace')
  if (/subtitles=|overlay/.test(fgraph)) flags.push('burn-subtitle')
  if (/fps=|-r\b/.test(fgraph)) flags.push('fps')
  if (flags.length && plan.video !== 'copy') plan.video += ` [${flags.join(', ')}]`
  const au = a.includes('-an') ? 'none' : (acodec[0] ?? generic[0] ?? '?')
  plan.audio = au === 'copy' ? 'copy' : au === 'none' ? 'none' : `encode ${au}${ac[0] ? ` ${ac[0]}ch` : ''}`
  if (acodec.length > 1) plan.audio += ` (+${acodec.length - 1} more audio output${acodec.length > 2 ? 's' : ''})`
  const seg = valueAfter(a, /^-hls_segment_type$/)[0]
  plan.segment = seg === 'fmp4' ? 'fmp4' : 'mpegts'
  plan.seek = ss.length ? ss.join(',') : null
  plan.filters = [fgraph, afilters.join(';')].filter(Boolean).join(' | ') || null
  plan.maps = valueAfter(a, /^-map$/).join(' ')
  if (flags.includes('burn-subtitle')) plan.subtitle = 'burn-in'
  else if (plan.aux.includes('subtitle-sidecar') || obs?.grant?.subtitle) plan.subtitle = 'sidecar webvtt'
  else if (valueAfter(a, /^-c:s(:\d+)?$/).length) plan.subtitle = `in-stream ${valueAfter(a, /^-c:s(:\d+)?$/)[0]}`
  if (hlsCmds.length > 1) plan.respawn_seeks = hlsCmds.slice(1).map((c) => valueAfter(c.argv, /^-ss$/)[0] ?? '0').join(', ')
  plan.summary = `video: ${plan.video} · audio: ${plan.audio} · subs: ${plan.subtitle} · ${plan.segment}${plan.seek ? ` · -ss ${plan.seek}` : ''}${hlsCmds.length > 1 ? ` · ffmpeg respawned x${hlsCmds.length - 1} (-ss ${plan.respawn_seeks})` : ''}`
  return plan
}
