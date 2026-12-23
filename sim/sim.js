#!/usr/bin/env node
'use strict'
const fs = require('fs')
const path = require('path')
const { spawn } = require('child_process')
const { plan: plan1 } = require('./lib/scenario')
const { plan2, cellsOf, UP2, LIVE_W, PHASES } = require('./lib/scenario2')
const { ensureFixtures } = require('./lib/fixtures')
// Scenario version. Generator 1 stays the default for seeds below 1000, so every seed quoted in FINDINGS.md (24, 42, 69, ...)
// still gives the plan and canonical trace it always gave. Seeds from 1000 up default to generator 2; `--gen 2` (or SIM_GEN=2)
// selects it for any seed, `--gen 1` forces the old one.
const NEW_RANGE = 1000
const genOf = (seed, o = {}) => o.gen || Number(process.env.SIM_GEN) || (seed >= NEW_RANGE ? 2 : 1)
const makePlan = (seed, o = {}) => (genOf(seed, o) === 2 ? plan2(seed, o) : plan1(seed, o))
/** file stem of a seed's saved trace: generator 2 forced onto an old-range seed must not overwrite the generator-1 trace */
const stem = (seed, o = {}) => (genOf(seed, o) === 2 && seed < NEW_RANGE ? `seed-g2-${seed}` : `seed-${seed}`) + (o.long ? '-long' : '')
const { runPlan } = require('./lib/run')

const SIM = __dirname
const REPO = process.env.SIM_REPO || path.resolve(SIM, '..')
const OUT = process.env.SIM_OUT || path.join(SIM, 'out')
const TR = path.join(OUT, 'traces')

function args() {
  const a = process.argv.slice(2); const o = { jobs: 2, tries: 2 }
  for (let i = 0; i < a.length; i++) {
    const k = a[i]
    if (k === '--seed') o.seed = Number(a[++i])
    else if (k === '--seeds') { const [x, y] = a[++i].split('..').map(Number); o.from = x; o.to = y }
    else if (k === '--jobs') o.jobs = Number(a[++i])
    else if (k === '--replay') o.replay = Number(a[++i])
    else if (k === '--minimize') o.minimize = Number(a[++i])
    else if (k === '--plan') o.planFile = a[++i]
    else if (k === '--kind') o.kind = a[++i]
    else if (k === '--tries') o.tries = Number(a[++i])
    else if (k === '--twice') o.twice = true
    else if (k === '--keep') o.keep = true
    else if (k === '--json') o.json = true
    else if (k === '--no-save') o.noSave = true
    else if (k === '--print-plan') o.printPlan = true
    else if (k === '--gen') o.gen = Number(a[++i])
    else if (k === '--long') { o.long = true; if (!o.gen) o.gen = 2 }
    else if (k === '--coverage') o.coverage = true
    else { console.error('unknown argument ' + k); process.exit(2) }
  }
  return o
}

let browserInfo = null
async function browserFor(plan) {
  if (plan.kind !== 'browser_live') return null
  if (!browserInfo) browserInfo = await require('./lib/browser').ensureSpa({ repo: REPO, outDir: OUT })
  return browserInfo
}
async function runOne(plan, o) {
  return runPlan(plan, { repo: REPO, outDir: OUT, keep: o.keep, browser: await browserFor(plan) })
}
let OPTS = {}
const tracePath = (seed, tag = '') => path.join(TR, `${stem(seed, OPTS)}${tag}.trace`)
function save(seed, r, tag = '') {
  fs.mkdirSync(TR, { recursive: true })
  fs.writeFileSync(tracePath(seed, tag), r.trace.join('\n') + '\n')
  fs.writeFileSync(path.join(TR, `${stem(seed, OPTS)}${tag}.json`), JSON.stringify({ ...r, trace: undefined, metrics: undefined }, null, 1))
  // measured numbers (startup, stall, recovery times) live next to the trace, never in it: they differ run to run
  if (r.metrics) fs.writeFileSync(path.join(TR, `${stem(seed, OPTS)}${tag}.metrics.json`), JSON.stringify(r.metrics, null, 1))
}
const exitCode = (r) => (r.verdict === 'pass' ? 0 : r.verdict === 'violation' ? 1 : 2)
function line(r) {
  return `seed ${r.seed} [${r.kind}] ${r.verdict.toUpperCase()}` + (r.violated && r.violated.length ? ` violated=${r.violated.join(',')}` : '') +
    (r.error ? ` error=${r.error.split('\n')[0]}` : '') + ` wall=${(r.durationMs / 1000).toFixed(1)}s sim=${r.simSecs}s`
}

/** the few numbers of a run worth comparing between commits */
function digest(m) {
  if (!m) return {}
  const vs = m.viewers || []
  const max = (xs) => (xs.length ? Math.max(...xs) : null)
  return {
    startupMsMax: max((m.startups || []).filter((x) => !x.underFault).map((x) => x.ms)), zapMsMax: max((m.zaps || []).filter((x) => !x.underFault).map((x) => x.ms)),
    strictStallMs: vs.reduce((a, v) => a + (v.strictStallMs || 0), 0), stallMs: vs.reduce((a, v) => a + (v.stallMs || 0), 0),
    recoveredMsMax: max(vs.flatMap((v) => (v.recoveries || []).map((x) => x.recoveredAfterMs))), regrants: vs.reduce((a, v) => a + (v.regrants || 0), 0),
  }
}

/** --coverage: which (fault type x workload x phase) cells a seed range reaches. Runs nothing. */
function coverage(o) {
  const from = o.from !== undefined ? o.from : 1; const to = o.to !== undefined ? o.to : 200
  const hit = new Map(); const kinds = {}; let longFaults = 0; let nFaults = 0; const longTypes = new Set()
  for (let s = from; s <= to; s++) {
    const p = makePlan(s, o)
    kinds[p.kind] = (kinds[p.kind] || 0) + 1
    nFaults += p.faults.length
    for (const c of cellsOf(p)) { const k = `${c.fault}|${c.workload}|${c.phase}`; hit.set(k, (hit.get(k) || 0) + 1) }
    for (const [id, c] of new Map(cellsOf(p).filter((c) => c.long).map((c) => [c.id, c]))) { longFaults++; longTypes.add(c.fault) }
  }
  const letter = { startup: 'S', steady: 'T', zap: 'Z', recovery: 'R', second_viewer: '2', after_restart: 'A' }
  const W = LIVE_W
  let cells = 0; const perPhase = {}; const missing = []
  const rows = []
  for (const f of UP2) {
    let line = f.padEnd(15)
    for (const w of W) {
      let cell = ''
      for (const ph of PHASES) { const n = hit.get(`${f}|${w}|${ph}`) || 0; if (n) { cells++; perPhase[ph] = (perPhase[ph] || 0) + 1 } else missing.push(`${f}|${w}|${ph}`); cell += n ? letter[ph] : '.' }
      line += ' ' + cell.padEnd(13)
    }
    rows.push(line)
  }
  const total = UP2.length * W.length * PHASES.length
  const other = [...hit.keys()].filter((k) => !UP2.includes(k.split('|')[0]))
  if (o.json) { console.log(JSON.stringify({ seeds: `${from}..${to}`, gen: genOf(from, o), upstreamCells: { hit: cells, total }, perPhase, otherCells: other.length, kinds, faults: nFaults, missing: missing.slice(0, 2000) })); return 0 }
  console.log(`coverage of seeds ${from}..${to}, generator ${genOf(from, o)}${o.long ? ', long profile' : ''}: ${to - from + 1} scenarios, ${nFaults} faults`)
  console.log(`phases: S startup  T steady  Z during a channel change  R during recovery from a previous fault  2 second viewer attached  A right after a service restart\n`)
  console.log('upstream fault'.padEnd(15) + ' ' + W.map((w) => w.padEnd(13)).join(' '))
  for (const r of rows) console.log(r)
  console.log(`\nupstream fault x live workload x phase: ${cells} of ${total} cells hit` + ` (${PHASES.map((ph) => `${ph} ${perPhase[ph] || 0}/${UP2.length * W.length}`).join(', ')})`)
  console.log(`fault instances held 20 s or longer: ${longFaults} (${longTypes.size} fault types)`)
  console.log(`other fault cells (service kill/stop, ffmpeg, provider panel/EPG; any workload): ${other.length}`)
  for (const k of other.sort()) console.log('  ' + k.replace(/\|/g, ' x ') + `  (${hit.get(k)})`)
  console.log('scenarios by workload: ' + JSON.stringify(kinds))
  return 0
}

async function main() {
  const o = args()
  OPTS = o
  if (o.coverage) return coverage(o)
  if (o.printPlan) { console.log(JSON.stringify(makePlan(o.seed, o), null, 1)); return 0 }
  // The ffmpegs of a run are found, counted and killed through /proc. Without it they would outlive the run.
  if (process.platform !== 'linux') { console.error('sim: runs on Linux only (it needs /proc to find and kill the ffmpegs of a run); --print-plan and --coverage work anywhere'); return 2 }
  fs.mkdirSync(OUT, { recursive: true })

  // Fixture clips are generated here, in the parent, before any worker starts (a first run with --jobs N used to race on them).
  if (!o.printPlan) ensureFixtures(path.join(OUT, 'fixtures'))

  if (o.seed !== undefined || o.planFile) {
    const plan = o.planFile ? JSON.parse(fs.readFileSync(o.planFile, 'utf8')) : makePlan(o.seed, o)
    const r = await runOne(plan, o)
    if (!o.noSave && !o.planFile) save(plan.seed, r)
    if (o.json) console.log('SIMRESULT ' + JSON.stringify(r))
    else {
      console.log(line(r))
      for (const v of r.violations) console.log(`  violation ${v.invariant}: ${v.detail}`)
      console.log(`  trace: ${o.planFile || o.noSave ? path.join(r.runDir, 'trace.txt') : tracePath(plan.seed)}`)
      console.log(`  run dir (logs, notes): ${r.runDir}`)
    }
    return exitCode(r)
  }

  if (o.replay !== undefined) {
    const seed = o.replay
    if (!fs.existsSync(tracePath(seed))) { console.error(`no saved trace for seed ${seed}; run --seed ${seed} first`); return 2 }
    const saved = fs.readFileSync(tracePath(seed), 'utf8')
    const r = await runOne(makePlan(seed, o), o)
    const now = r.trace.join('\n') + '\n'
    if (now === saved) { console.log(`replay seed ${seed}: IDENTICAL canonical trace (${r.verdict})`); return exitCode(r) }
    save(seed, r, `.replay-${Date.now().toString(36)}`)
    const a = saved.split('\n'); const b = now.split('\n')
    console.log(`replay seed ${seed}: NONDETERMINISTIC (verdict now ${r.verdict}); both traces kept under ${TR}`)
    for (let i = 0; i < Math.max(a.length, b.length); i++) if (a[i] !== b[i]) console.log(`  line ${i + 1}: saved="${a[i] || ''}" now="${b[i] || ''}"`)
    return 3
  }

  if (o.minimize !== undefined) {
    const seed = o.minimize
    let plan = makePlan(seed, o)
    const tryPlan = async (p) => {
      for (let t = 0; t < o.tries; t++) { const r = await runOne(p, o); if (r.verdict === 'violation') return r }
      return null
    }
    const base = await tryPlan(plan)
    if (!base) { console.log(`seed ${seed}: no violation in ${o.tries} tries; nothing to minimize`); return 0 }
    const target = base.violated
    console.log(`seed ${seed}: violates ${target.join(',')} with ${plan.faults.length} fault(s); minimizing`)
    let faults = plan.faults.slice()
    for (let i = 0; i < faults.length;) {
      const cand = { ...plan, faults: faults.filter((_, k) => k !== i) }
      const r = await tryPlan(cand)
      const same = r && r.violated.some((x) => target.includes(x))
      console.log(`  drop fault #${faults[i].id} (${faults[i].type}@${faults[i].at}): ${same ? 'still violates -> dropped' : 'violation gone -> kept'}`)
      if (same) faults = cand.faults; else i++
    }
    const minimal = { ...plan, faults }
    const dir = path.join(OUT, 'minimal'); fs.mkdirSync(dir, { recursive: true })
    const file = path.join(dir, `seed-${seed}.json`)
    fs.writeFileSync(file, JSON.stringify({ seed, invariant: target, originalFaults: plan.faults, minimalFaults: faults, plan: minimal }, null, 1))
    console.log(`minimal schedule (${faults.length} fault(s)): ${JSON.stringify(faults)}\n  written to ${file} (re-run: sim/run.sh --plan <file with .plan>)`)
    fs.writeFileSync(path.join(dir, `seed-${seed}.plan.json`), JSON.stringify(minimal, null, 1))
    return 1
  }

  if (o.from !== undefined) {
    const seeds = []; for (let s = o.from; s <= o.to; s++) seeds.push(s)
    // build the SPA once, before the workers, if any scenario of the batch needs the browser
    if (seeds.some((s) => makePlan(s, o).kind === 'browser_live')) await browserFor({ kind: 'browser_live' })
    const results = []; const t0 = Date.now()
    let next = 0
    const child = (seed, tag) => new Promise((resolve) => {
      const c = spawn(process.execPath, [path.join(SIM, 'sim.js'), '--seed', String(seed), '--json', '--no-save', ...(o.keep ? ['--keep'] : []), ...(o.gen ? ['--gen', String(o.gen)] : []), ...(o.long ? ['--long'] : []), ...(o.kind ? ['--kind', o.kind] : [])], { stdio: ['ignore', 'pipe', 'pipe'] })
      let out = ''; let err = ''
      c.stdout.on('data', (d) => (out += d)); c.stderr.on('data', (d) => (err += d))
      c.on('exit', () => {
        const m = /SIMRESULT (.*)/.exec(out)
        let r
        try { r = JSON.parse(m[1]) } catch { r = { seed, kind: makePlan(seed, o).kind, verdict: 'harness-error', error: 'runner crashed: ' + err.slice(-500), violations: [], violated: [], trace: ['harness-error'], durationMs: 0, simSecs: 0 } }
        save(seed, r, tag); resolve(r)
      })
    })
    // A timing verdict needs a machine that is not starved, and this simulator is part of the load. `--jobs` is a ceiling:
    // the batch starts at min(jobs, 3) scenarios at a time, drops one whenever a finished run reports that it was starved
    // (metrics.machine.starved), and adds one back after three runs in a row that were not. A run that ends as
    // "machine overloaded" is put back at the end of the queue, twice at most.
    let limit = genOf(seeds[0], o) === 2 ? Math.min(Math.max(1, o.jobs), 3) : Math.max(1, o.jobs); let running = 0 // generator 1 runs --jobs at a time, as it always did
    let calmStreak = 0; let requeued = 0; let minLimit = limit
    const attempts = {}
    const worker = async () => {
      while (next < seeds.length || running > 0) {
        if (next >= seeds.length) { await new Promise((res) => setTimeout(res, 1000)); continue } // a running scenario may still be queued again
        if (running >= limit) { await new Promise((res) => setTimeout(res, 500)); continue }
        const seed = seeds[next++]
        running++
        const r = await child(seed, '')
        running--
        if (genOf(seed, o) === 2 && r.metrics && r.metrics.machine) {
          if (r.metrics.machine.starved) { limit = Math.max(1, limit - 1); minLimit = Math.min(minLimit, limit); calmStreak = 0 } else if (++calmStreak >= 3) { limit = Math.min(Math.max(1, o.jobs), limit + 1); calmStreak = 0 }
        }
        if (r.verdict === 'harness-error' && /^machine overloaded/.test(r.error || '') && (attempts[seed] = (attempts[seed] || 0) + 1) <= 2) { seeds.push(seed); requeued++; console.log(line(r).slice(0, 220) + ` -> queued again (now ${limit} at a time)`); continue }
        const row = { seed, gen: genOf(seed, o), kind: r.kind, verdict: r.verdict, violated: r.violated || [], durationSecs: +(r.durationMs / 1000).toFixed(1), simSecs: r.simSecs, error: r.error ? r.error.split('\n')[0] : undefined, ...digest(r.metrics) }
        if (o.twice) {
          const r2 = await child(seed, '.second')
          row.deterministic = r.trace.join('\n') === r2.trace.join('\n')
          row.verdict2 = r2.verdict
          if (row.deterministic) { for (const f of [tracePath(seed, '.second'), path.join(TR, `${stem(seed, o)}.second.json`), path.join(TR, `${stem(seed, o)}.second.metrics.json`)]) { try { fs.unlinkSync(f) } catch {} } }
        }
        results.push(row)
        console.log(line(r) + (o.twice ? ` deterministic=${row.deterministic}` : ''))
      }
    }
    await Promise.all(Array.from({ length: Math.max(1, o.jobs) }, worker))
    results.sort((a, b) => a.seed - b.seed)
    const wall = (Date.now() - t0) / 1000
    const by = {}
    for (const r of results) for (const v of r.violated) by[v] = (by[v] || 0) + 1
    const summary = {
      seeds: `${o.gen === 2 ? 'g2:' : ''}${o.from}..${o.to}${o.long ? ':long' : ''}`, count: results.length, jobs: o.jobs, wallSecs: +wall.toFixed(1),
      scenariosPerMinute: +((results.length * (o.twice ? 2 : 1)) / (wall / 60)).toFixed(2),
      pass: results.filter((r) => r.verdict === 'pass').length,
      violation: results.filter((r) => r.verdict === 'violation').length,
      harnessError: results.filter((r) => r.verdict === 'harness-error').length,
      violationsByInvariant: by,
      simulatedSecs: results.reduce((a, r) => a + (r.simSecs || 0), 0),
      ...(o.twice ? { deterministicShare: +(results.filter((r) => r.deterministic).length / results.length).toFixed(3), nondeterministicSeeds: results.filter((r) => !r.deterministic).map((r) => r.seed) } : {}),
      results,
    }
    // merge with an existing summary so batches accumulate
    const file = path.join(OUT, 'summary.json')
    let prev = null
    try { prev = JSON.parse(fs.readFileSync(file, 'utf8')) } catch {}
    const batches = prev && prev.batches ? prev.batches.filter((b) => b.seeds !== summary.seeds) : []
    batches.push(summary)
    const all = batches.flatMap((b) => b.results)
    const allBy = {}
    for (const r of all) for (const v of r.violated) allBy[v] = (allBy[v] || 0) + 1
    fs.writeFileSync(file, JSON.stringify({
      totalSeeds: all.length, pass: all.filter((r) => r.verdict === 'pass').length, violation: all.filter((r) => r.verdict === 'violation').length,
      harnessError: all.filter((r) => r.verdict === 'harness-error').length, violationsByInvariant: allBy,
      simulatedSecs: all.reduce((a, r) => a + (r.simSecs || 0), 0), batches,
    }, null, 1))
    if (genOf(seeds[0], o) === 2 && (requeued || minLimit < Math.min(o.jobs, 3))) console.log(`${requeued} overloaded run(s) repeated; concurrency went as low as ${minLimit}`)
    console.log(`\n${results.length} seeds in ${wall.toFixed(0)}s (${summary.scenariosPerMinute}/min): pass=${summary.pass} violation=${summary.violation} harness-error=${summary.harnessError}` + (o.twice ? ` deterministic=${summary.deterministicShare}` : ''))
    console.log('violations by invariant: ' + JSON.stringify(by)); console.log('summary: ' + file)
    return summary.violation ? 1 : summary.harnessError ? 2 : 0
  }
  console.error('usage: sim/run.sh --seed N | --seeds A..B [--jobs J] [--twice] | --replay N | --minimize N'); return 2
}
main().then((c) => process.exit(c), (e) => { console.error(e); process.exit(2) })
