#!/usr/bin/env node
// Prints a Markdown evidence block for every failing case of a results.json:
// source (ffprobe), request, plan and ffmpeg command, what the browser saw,
// and the server log excerpt. Used to write rig/FINDINGS.md.
//
//   node rig/tools/evidence.mjs rig/out/results.json [id-glob …]

import { readFileSync } from 'node:fs'
import { globToRegExp } from '../lib/matrix.mjs'

const [file, ...globs] = process.argv.slice(2)
if (!file) {
  console.error('usage: evidence.mjs results.json [id-glob …]')
  process.exit(2)
}
const data = JSON.parse(readFileSync(file, 'utf8'))
const res = globs.map(globToRegExp)
const pick = (c) => (res.length ? res.some((r) => r.test(c.id)) : c.status === 'fail')
const short = (s, n = 900) => (s.length > n ? `${s.slice(0, n)} …` : s)
const tidy = (s) => String(s).replace(/\/[^ "']*\/work\/run-\d+/g, '<work>').replace(/\u001b\[[0-9;]*m/g, '')

for (const c of data.cases.filter(pick)) {
  const o = c.observations || {}
  const lines = []
  lines.push(`### \`${c.id}\` — ${c.status}${c.stability ? `, ${c.stability}` : ''}`)
  if (c.note) lines.push(`*${c.note}*`)
  lines.push('')
  lines.push(`- **Reason:** ${c.reason}`)
  lines.push(`- **Source (ffprobe):** ${c.source ? `${c.source.text}; duration ${c.source.duration ?? 'none'}, start_time ${c.source.start_time ?? 'n/a'}` : 'n/a'}`)
  lines.push(`- **Request:** ${JSON.stringify(c.request || {})}${o.warmed ? `; keyframe prewarm: ${o.warmed.detail}` : ''}; caps ${JSON.stringify(o.caps ?? null)}`)
  lines.push(`- **Grant:** ${o.grant ? `${o.grant.delivery}, durationSecs ${o.grant.durationSecs}, subtitle ${o.grant.subtitle ? 'yes' : 'no'}` : `HTTP ${o.grant_status ?? '?'} ${o.grant_body ?? ''}`}`)
  lines.push(`- **Plan:** ${c.plan || 'n/a'}`)
  const cmds = (c.plan_detail?.commands || []).filter((k) => k.role === 'hls')
  if (cmds.length) {
    lines.push('- **ffmpeg:**')
    lines.push('  ```')
    for (const k of cmds.slice(0, 3)) lines.push(`  ffmpeg ${short(tidy(k.argv.join(' ')), 700)}`)
    if (cmds.length > 3) lines.push(`  … ${cmds.length - 3} more`)
    lines.push('  ```')
  }
  const v = o.video
  if (v) {
    lines.push(`- **Browser:** first frame ${o.first ? `after ${o.first.ttff_ms} ms (${o.first.width}x${o.first.height})` : 'never'}; currentTime ${v.currentTime} of ${v.duration}; buffered ${JSON.stringify(v.buffered)}; frames presented ${v.frames_presented}; audio decoded ${v.audio_decoded_bytes} B; source seconds seen ${JSON.stringify(o.clock_seen)}; finished: ${o.finished}`)
    if (v.error) lines.push(`- **MediaError:** code ${v.error.code}: ${v.error.message}`)
  }
  if (o.hls?.level) lines.push(`- **Playlist:** ${o.hls.level.type || 'no type'}, ${o.hls.level.fragments} fragments, ${o.hls.level.totalduration} s, endlist ${o.hls.level.endlist}, first ${o.hls.level.first_frag}, discontinuity ${o.hls.level.has_discontinuity}; fragments loaded ${o.hls.frags_loaded}; buffer codecs ${JSON.stringify(o.hls.buffer_codecs)}`)
  if ((o.hls_errors || []).length) {
    lines.push('- **hls.js errors:**')
    for (const e of o.hls_errors.slice(0, 4)) lines.push(`  - ${e.at_ms} ms ${e.type}/${e.details}${e.fatal ? ' FATAL' : ''}${e.http ? ` HTTP ${e.http}` : ''}: ${short(String(e.reason ?? ''), 160)}`)
  }
  if (o.subs && (c.id.startsWith('s-') || /subtitle/.test(c.reason || ''))) lines.push(`- **Subtitles:** ${JSON.stringify(o.subs)}`)
  if (o.audio_switch) lines.push(`- **Audio switch:** ${JSON.stringify(o.audio_switch)}`)
  if (o.http?.errors?.length) lines.push(`- **HTTP errors:** ${o.http.errors.slice(0, 4).map((r) => `${r.status} ${r.path.split('?')[0].split('/').slice(-1)[0]}`).join(', ')}`)
  const log = c.server_log || {}
  const ll = [...(log.transcoder || []).map((l) => `transcoder | ${l}`), ...(log.media_core || []).map((l) => `media-core | ${l}`), ...(log.gateway || []).map((l) => `gateway    | ${l}`)]
  if (ll.length) {
    lines.push('- **Server log:**')
    lines.push('  ```')
    for (const l of ll.slice(0, 10)) lines.push(`  ${short(tidy(l), 330)}`)
    if (ll.length > 10) lines.push(`  … ${ll.length - 10} more lines`)
    lines.push('  ```')
  }
  if (c.attempts) lines.push(`- **Attempts:** ${c.attempts.map((a) => `${a.status}${a.ttff_ms != null ? ` (${a.ttff_ms} ms)` : ''}`).join(', ')}`)
  console.log(lines.join('\n'))
  console.log('')
}
