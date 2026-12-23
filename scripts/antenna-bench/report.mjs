#!/usr/bin/env node
// One table from several zap result.json files:
//   node scripts/antenna-bench/report.mjs a/result.json b/result.json ...
// Beside the headline (every scored sample) it splits out what could explain
// it: whether the tuner was already sending the channel, and the samples taken
// while other programs used under 1.5 cores. Then what the wait for steady
// motion was made of, when freezes came, and what became of the recordings.
import fs from 'node:fs'
import { percentile, scoreOf, steadyScoreOf, summarize } from './lib/stats.mjs'

const QUIET = 1.5
const rows = process.argv.slice(2).flatMap((f) => {
  const r = JSON.parse(fs.readFileSync(f))
  return r.cells.map((c) => ({
    ...c, label: r.label, timeout: r.timeout_ms, tuners: r.tuners, channels: r.channels.length,
    pattern: c.hover_ms ? `${c.pattern}, hover ${c.hover_ms} ms` : c.pattern,
    samples: c.samples.filter((s) => !s.setup),
  }))
})
rows.sort((a, b) => a.label.localeCompare(b.label) || a.tuners - b.tuners || a.lock_ms - b.lock_ms || a.pattern.localeCompare(b.pattern))
const has = (r, k) => r.samples.some((s) => s[k] !== undefined)
console.log('| build | channels / tuners / viewer / recording | lock ms | pattern | n | first frame p50 / p95 / max | steady p50 / p95 | failed / timed out / wrong / unrecognised / stale / never steady | warm: n, first p50 / p95, steady p50 / p95 | cold: n, first p50 / p95, steady p50 / p95 | quiet machine: n, first p50 | freezes: changes, number, s stopped / s watched | first picture age s p50 / p95 / max | age at leaving s p50 / p95 / max | other cores p50 / max |')
console.log(`|${'---|'.repeat(15)}`)
for (const r of rows) {
  const m = summarize(r.samples, r.timeout)
  const steady = has(r, 'steady_ms')
  // A picture a moment ahead of our own reckoning is a new one.
  const ages = (k) => {
    const v = r.samples.filter((s) => s[k] != null).map((s) => (s[k] > (s.loop_s ?? 64) - 1 ? 0 : s[k]))
    return [0.5, 0.95, 1].map((p) => percentile(v, p) ?? '-').join(' / ')
  }
  const of = (list, score) => [0.5, 0.95].map((p) => percentile(list.map((s) => score(s, r.timeout)), p) ?? '-').join(' / ')
  const cut = (keep) => {
    const list = r.samples.filter(keep)
    return `${list.length}, ${of(list, scoreOf)}, ${steady ? of(list, steadyScoreOf) : '-'}`
  }
  const ok = r.samples.filter((s) => s.outcome === 'ok')
  const watched = Math.round(ok.reduce((a, s) => a + (s.stay_ms ?? s.dwell_ms), 0) / 1000)
  const stops = ok.flatMap((s) => s.freezes ?? [])
  const quietly = r.samples.filter((s) => s.other_cpu_cores < QUIET)
  console.log(`| ${[
    r.label, `${r.channels} / ${r.tuners} / ${r.viewer ?? 1} of ${r.viewers ?? 1} / ${r.samples.filter((s) => s.while_recording).length} of ${m.n} changes`, r.lock_ms, r.pattern, m.n,
    `${m.p50_ms} / ${m.p95_ms} / ${m.max_ms}`, steady ? `${m.steady_p50_ms} / ${m.steady_p95_ms}` : '-',
    [...['failed', 'timeout', 'wrong', 'unrecognised', 'stale'].map((k) => m.faults[k] ?? 0), steady ? m.never_steady : '-'].join(' / '),
    cut((s) => s.already_tuned), cut((s) => !s.already_tuned),
    `${quietly.length}, ${percentile(quietly.map((s) => scoreOf(s, r.timeout)), 0.5) ?? '-'}`,
    has(r, 'freezes') ? `${ok.filter((s) => s.freezes.length).length}, ${stops.length}, ${(stops.reduce((a, f) => a + f.ms, 0) / 1000).toFixed(1)} / ${watched}`
      : `${ok.filter((s) => s.frozen_ms > 0).length}, by callbacks, ${(m.frozen_ms_total / 1000).toFixed(1)} / ${watched}`,
    ages('behind_live_s'), ages('age_at_leaving_s'), `${m.other_cpu_cores_p50} / ${m.other_cpu_cores_max}`,
  ].join(' | ')} |`)
}

const EDGES = [0, 2, 5, 10, 20, Infinity]
for (const r of rows.filter((x) => has(x, 'before_steady'))) {
  const ok = r.samples.filter((s) => s.before_steady)
  const mid = (list) => percentile(list, 0.5) ?? '-'
  const wait = ok.filter((s) => s.steady_ms != null)
  const part = (k) => mid(wait.map((s) => s.before_steady[k]))
  const stops = ok.flatMap((s) => s.freezes)
  const drift = ok.filter((s) => s.age_at_leaving_s != null && s.behind_live_s != null).map((s) => s.age_at_leaving_s - s.behind_live_s)
  console.log(`\n${r.label}, ${r.pattern}, lock ${r.lock_ms}, ${r.tuners} tuners, viewer ${r.viewer} of ${r.viewers}`)
  console.log(`  first frame to steady: median ${mid(wait.map((s) => s.steady_ms - s.first_frame_ms))} ms; of it playhead stood ${part('playhead_stood_ms')}, picture stood ${part('picture_stood_ms')}, only callbacks skipped ${part('callbacks_skipped_ms')}`)
  console.log(`  freezes: ${stops.length}, median ${mid(stops.map((f) => f.ms))} ms, longest ${Math.max(0, ...stops.map((f) => f.ms))} ms; by seconds after the first frame: ${EDGES.slice(1).map((e, i) => `${EDGES[i]}-${e === Infinity ? '' : e}: ${stops.filter((f) => f.after_first_ms >= EDGES[i] * 1000 && f.after_first_ms < e * 1000).length}`).join(', ')}`)
  console.log(`  age gained between the first frame and leaving, s: p50 ${mid(drift)}, p95 ${percentile(drift, 0.95) ?? '-'}, max ${percentile(drift, 1) ?? '-'}`)
}

const taped = rows.flatMap((r) => (r.recordings ?? []).map((w) => ({ r, w })))
if (taped.length) {
  console.log('\n| build | row | recording | channel | service says | tuners held by others when asked (all?) | already tuned | connected after ms | reconnects | s without a tuner | refused by the device | carried s | missing s | gaps (s from start) |')
  console.log(`|${'---|'.repeat(14)}`)
  for (const { r, w } of taped) {
    const t = w.tuner
    const pairs = (list) => list.map(([a, b]) => `${a}-${b}`).join(', ') || 'none'
    console.log(`| ${[
      r.label, `${r.pattern}, ${r.viewers} viewer, ${r.tuners} tuners`, w.when, w.channel, w.error ?? w.claimed?.status,
      `${t.held_by_others_at_start.length} of ${t.tuners} (${t.all_held_at_start ? 'yes' : 'no'})`, t.already_tuned_at_start ? 'yes' : 'no', t.first_connect_after_ms,
      t.reconnects, pairs(t.without_a_tuner_s), t.refused.length, w.judged?.carried_s, w.judged?.missing_s, pairs(w.judged?.gaps ?? []),
    ].join(' | ')} |`)
  }
}
