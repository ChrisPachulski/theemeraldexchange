#!/usr/bin/env node
'use strict'
const fs = require('fs')
const path = require('path')
const { spawn } = require('child_process')
const { plan: makePlan } = require('./lib/scenario')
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
const tracePath = (seed, tag = '') => path.join(TR, `seed-${seed}${tag}.trace`)
function save(seed, r, tag = '') {
  fs.mkdirSync(TR, { recursive: true })
  fs.writeFileSync(tracePath(seed, tag), r.trace.join('\n') + '\n')
  fs.writeFileSync(path.join(TR, `seed-${seed}${tag}.json`), JSON.stringify({ ...r, trace: undefined }, null, 1))
}
const exitCode = (r) => (r.verdict === 'pass' ? 0 : r.verdict === 'violation' ? 1 : 2)
function line(r) {
  return `seed ${r.seed} [${r.kind}] ${r.verdict.toUpperCase()}` + (r.violated && r.violated.length ? ` violated=${r.violated.join(',')}` : '') +
    (r.error ? ` error=${r.error.split('\n')[0]}` : '') + ` wall=${(r.durationMs / 1000).toFixed(1)}s sim=${r.simSecs}s`
}

async function main() {
  const o = args()
  fs.mkdirSync(OUT, { recursive: true })
  if (o.printPlan) { console.log(JSON.stringify(makePlan(o.seed, o), null, 1)); return 0 }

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
    const results = []; const t0 = Date.now()
    let next = 0
    const child = (seed, tag) => new Promise((resolve) => {
      const c = spawn(process.execPath, [path.join(SIM, 'sim.js'), '--seed', String(seed), '--json', '--no-save', ...(o.keep ? ['--keep'] : [])], { stdio: ['ignore', 'pipe', 'pipe'] })
      let out = ''; let err = ''
      c.stdout.on('data', (d) => (out += d)); c.stderr.on('data', (d) => (err += d))
      c.on('exit', () => {
        const m = /SIMRESULT (.*)/.exec(out)
        let r
        try { r = JSON.parse(m[1]) } catch { r = { seed, kind: makePlan(seed).kind, verdict: 'harness-error', error: 'runner crashed: ' + err.slice(-500), violations: [], violated: [], trace: ['harness-error'], durationMs: 0, simSecs: 0 } }
        save(seed, r, tag); resolve(r)
      })
    })
    const worker = async () => {
      while (next < seeds.length) {
        const seed = seeds[next++]
        const r = await child(seed, '')
        const row = { seed, kind: r.kind, verdict: r.verdict, violated: r.violated || [], durationSecs: +(r.durationMs / 1000).toFixed(1), simSecs: r.simSecs, error: r.error ? r.error.split('\n')[0] : undefined }
        if (o.twice) {
          const r2 = await child(seed, '.second')
          row.deterministic = r.trace.join('\n') === r2.trace.join('\n')
          row.verdict2 = r2.verdict
          if (row.deterministic) { try { fs.unlinkSync(tracePath(seed, '.second')); fs.unlinkSync(path.join(TR, `seed-${seed}.second.json`)) } catch {} }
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
      seeds: `${o.from}..${o.to}`, count: results.length, jobs: o.jobs, wallSecs: +wall.toFixed(1),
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
    console.log(`\n${results.length} seeds in ${wall.toFixed(0)}s (${summary.scenariosPerMinute}/min): pass=${summary.pass} violation=${summary.violation} harness-error=${summary.harnessError}` + (o.twice ? ` deterministic=${summary.deterministicShare}` : ''))
    console.log('violations by invariant: ' + JSON.stringify(by)); console.log('summary: ' + file)
    return summary.violation ? 1 : summary.harnessError ? 2 : 0
  }
  console.error('usage: sim/run.sh --seed N | --seeds A..B [--jobs J] [--twice] | --replay N | --minimize N'); return 2
}
main().then((c) => process.exit(c), (e) => { console.error(e); process.exit(2) })
