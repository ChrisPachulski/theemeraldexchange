#!/usr/bin/env node
// One table from several zap result.json files:
//   node scripts/antenna-bench/report.mjs a/result.json b/result.json ...
// Beside the headline (every scored sample) it splits out what could explain
// it: whether the tuner was already sending the channel, and the samples taken
// while other programs used under 1.5 cores.
import fs from 'node:fs'
import { percentile, scoreOf, summarize } from './lib/stats.mjs'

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
console.log('| build | channels / tuners | lock ms | pattern | n | p50 | p95 | max | failed / timed out / wrong / unrecognised / stale | median grant / manifest / segment / frame / moving | already tuned: n, p50, p95 | not tuned: n, p50, p95 | quiet machine: n, p50, p95 | changes with a freeze, frozen s / watched s | first picture age s p50 / p95 / max | other cores p50 / max |')
console.log(`|${'---|'.repeat(16)}`)
for (const r of rows) {
  const m = summarize(r.samples, r.timeout)
  const t = m.median_parts_ms
  // A picture a moment ahead of our own reckoning is a new one.
  const ages = r.samples.filter((s) => s.behind_live_s != null).map((s) => (s.behind_live_s > (s.loop_s ?? 64) - 1 ? 0 : s.behind_live_s))
  const cut = (keep, ...ps) => {
    const v = r.samples.filter(keep).map((s) => scoreOf(s, r.timeout))
    return [v.length, ...ps.map((p) => percentile(v, p) ?? '-')].join(', ')
  }
  console.log(`| ${[
    r.label, `${r.channels} / ${r.tuners}`, r.lock_ms, r.pattern, m.n, m.p50_ms, m.p95_ms, m.max_ms,
    ['failed', 'timeout', 'wrong', 'unrecognised', 'stale'].map((k) => m.faults[k] ?? 0).join(' / '),
    `${t.grant} / ${t.manifest} / ${t.first_segment} / ${t.first_frame} / ${t.moving}`,
    cut((s) => s.already_tuned, 0.5, 0.95), cut((s) => !s.already_tuned, 0.5, 0.95),
    cut((s) => s.other_cpu_cores < QUIET, 0.5, 0.95),
    `${r.samples.filter((s) => s.frozen_ms > 0).length}, ${(m.frozen_ms_total / 1000).toFixed(1)} / ${Math.round(r.samples.reduce((a, s) => a + (s.outcome === 'ok' ? s.dwell_ms : 0), 0) / 1000)}`,
    [0.5, 0.95, 1].map((p) => percentile(ages, p) ?? '-').join(' / '),
    `${m.other_cpu_cores_p50} / ${m.other_cpu_cores_max}`,
  ].join(' | ')} |`)
}
