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
console.log('| build | channels / tuners | lock ms | pattern | n | p50 | p95 | max | failed / timed out / wrong picture | not identified | median grant / manifest / segment / frame / moving | already tuned: n, p50 | not tuned: n, p50, p95 | quiet machine: n, p50, p95 | frozen ms total | behind live s p50 | other cores p50 / max |')
console.log(`|${'---|'.repeat(17)}`)
for (const r of rows) {
  const m = summarize(r.samples, r.timeout)
  const t = m.median_parts_ms
  const cut = (keep, ...ps) => {
    const v = r.samples.filter(keep).map((s) => scoreOf(s, r.timeout))
    return [v.length, ...ps.map((p) => percentile(v, p) ?? '-')].join(', ')
  }
  console.log(`| ${[
    r.label, `${r.channels} / ${r.tuners}`, r.lock_ms, r.pattern, m.n, m.p50_ms, m.p95_ms, m.max_ms,
    `${m.failures} / ${m.timeouts} / ${m.pictures.wrong ?? 0}`,
    (m.pictures.unsure ?? 0) + (m.pictures.unknown ?? 0),
    `${t.grant} / ${t.manifest} / ${t.first_segment} / ${t.first_frame} / ${t.moving}`,
    cut((s) => s.already_tuned, 0.5), cut((s) => !s.already_tuned, 0.5, 0.95),
    cut((s) => s.other_cpu_cores < QUIET, 0.5, 0.95),
    m.frozen_ms_total, percentile(r.samples.map((s) => s.behind_live_s).filter((v) => v != null), 0.5) ?? '-',
    `${m.other_cpu_cores_p50} / ${m.other_cpu_cores_max}`,
  ].join(' | ')} |`)
}
