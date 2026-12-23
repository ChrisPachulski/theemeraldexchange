#!/usr/bin/env node
// Judge saved zap runs again with the present rules:
//   node scripts/antenna-bench/rescore.mjs --streams DIR run-dir...
// The screenshots stay as they were taken (identify.in.json). The first result
// is kept beside the new one as result.first.json.
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { applyVerdicts, summarize } from './lib/stats.mjs'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const args = process.argv.slice(2)
const streams = args.splice(args.indexOf('--streams'), 2)[1]
for (const dir of args) {
  const file = path.join(dir, 'result.json')
  const first = path.join(dir, 'result.first.json')
  const r = JSON.parse(fs.readFileSync(fs.existsSync(first) ? first : file))
  const job = JSON.parse(fs.readFileSync(path.join(dir, 'identify.in.json')))
  if (r.cells.length !== 1) throw new Error(`${dir}: the screenshots of only its last cell were kept`)
  const [cell] = r.cells
  for (const h of job.shots) h.unix_ms ??= cell.samples.find((s) => s.i === h.sample).shots[h.k].unix_ms
  job.streams = job.streams.map((s) => path.join(streams, path.basename(s)))
  const input = path.join(dir, 'rescore.in.json')
  fs.writeFileSync(input, JSON.stringify(job))
  const verdicts = JSON.parse(execFileSync('python3', [path.join(HERE, 'identify.py'), input], { maxBuffer: 1 << 28 }))
  fs.rmSync(input)
  const before = summarize(cell.samples.filter((s) => !s.setup), r.timeout_ms)
  applyVerdicts(cell.samples, verdicts)
  cell.summary = summarize(cell.samples.filter((s) => !s.setup), r.timeout_ms)
  r.rescored = new Date().toISOString()
  if (!fs.existsSync(first)) fs.copyFileSync(file, first)
  fs.writeFileSync(file, JSON.stringify(r, null, 1))
  const of = (m) => `p50 ${m.p50_ms} p95 ${m.p95_ms} faults ${JSON.stringify(m.faults)}`
  console.log(`${path.basename(dir)}: ${of(before)} -> ${of(cell.summary)}`)
}
