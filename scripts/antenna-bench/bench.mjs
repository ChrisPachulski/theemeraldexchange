#!/usr/bin/env node
// Antenna-TV benchmark. See README.md.
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import { createRequire } from 'node:module'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { DWELL, MIX, RECORD_FAULTS, recordPlan, shareLineup, zapPlan } from './lib/plan.mjs'
import { Stack, cpuMeter, lineup, machine, sleep } from './lib/stack.mjs'
import { applyVerdicts, summarize } from './lib/stats.mjs'
import { holds, tunerStory } from './lib/truth.mjs'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const REPO = path.resolve(HERE, '../..')

const USAGE = `node scripts/antenna-bench/bench.mjs <zap|record|picture> [options]
  --target tuner|xtream   how the channels reach the service (default tuner)
  --iptv FILE             the iptv binary under test
  --softtuner FILE        the softtuner binary
  --streams DIR           .ts files to broadcast
  --plan-seed S           seeds every random choice (default "dev")
  --out DIR               results and logs (default a temp dir)
  --label TEXT            written into the result
  --web-src DIR           repo whose src/ holds the web player (default this one)
  --player FILE           page module that plays a channel (default page/player.jsx)
  --channels N            at least this many channels (default 24, a city's antenna lineup)
  --tuners N              tuners in the device (default 4)
  --per-frequency N       every N channels in number order share a broadcast
                          frequency (default 0: nothing is known to share one)
  --whole 0|1             the service may tune a whole frequency (default 0);
                          it is given time to find out where that works
  zap:     --n 40  --patterns surf,flip,random,mix  --lock-ms 0,1000  --timeout-ms 30000
           --dwell surf=1-3,flip=3-6,random=2-6
           --viewers 1        members watching at once, each on channels of their own
           --recordings 0     recordings that run through the whole session
           --record-now 0     recordings asked for, starting at once, in mid-session
           --stay-s N         stay this long on every channel (in place of --dwell)
           --hover-ms 0       the pointer rests on the channel this long before the click
           --quiet-cores 1.5  pause the session while other programs use more cores
           --quiet-wait-s 600 ... for at most this long in all, per cell
  record:  --reps 3  --window-s 60  --faults ${RECORD_FAULTS.join(',')}  --fault-s 10  --restart-after-s 5  --parallel 3
           --pad 0  seconds of padding asked for, or "default" to ask for none in particular
  picture: --watch-s 12`

const { values: opt, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    ...Object.fromEntries(
      ['iptv', 'softtuner', 'streams', 'out', 'label', 'player', 'dwell'].map((k) => [k, { type: 'string' }]),
    ),
    target: { type: 'string', default: 'tuner' },
    'plan-seed': { type: 'string', default: 'dev' },
    'web-src': { type: 'string', default: REPO },
    channels: { type: 'string', default: '24' },
    tuners: { type: 'string', default: '4' },
    'per-frequency': { type: 'string', default: '0' },
    whole: { type: 'string', default: '0' },
    n: { type: 'string', default: '40' },
    patterns: { type: 'string', default: 'surf,flip,random,mix' },
    'lock-ms': { type: 'string', default: '0,1000' },
    'timeout-ms': { type: 'string', default: '30000' },
    reps: { type: 'string', default: '3' },
    'window-s': { type: 'string', default: '60' },
    faults: { type: 'string', default: RECORD_FAULTS.join(',') },
    'fault-s': { type: 'string', default: '10' },
    'restart-after-s': { type: 'string', default: '5' },
    parallel: { type: 'string', default: '3' },
    'watch-s': { type: 'string', default: '12' },
    'quiet-cores': { type: 'string', default: '0' },
    'quiet-wait-s': { type: 'string', default: '600' },
    'hover-ms': { type: 'string', default: '0' },
    pad: { type: 'string', default: '0' },
    viewers: { type: 'string', default: '1' },
    recordings: { type: 'string', default: '0' },
    'record-now': { type: 'string', default: '0' },
    'stay-s': { type: 'string' },
    help: { type: 'boolean', short: 'h' },
  },
})
const mode = positionals[0]
if (opt.help || !['zap', 'record', 'picture'].includes(mode) || !opt.iptv || !opt.softtuner || !opt.streams) {
  console.log(USAGE)
  process.exit(opt.help ? 0 : 2)
}
if (!['tuner', 'xtream'].includes(opt.target)) throw new Error(`--target ${opt.target}`)

const out = path.resolve(opt.out ?? fs.mkdtempSync(path.join(os.tmpdir(), 'antenna-bench-')))
fs.mkdirSync(out, { recursive: true })
const cache = path.join(os.tmpdir(), `antenna-bench-cache-${process.getuid()}`)
fs.mkdirSync(cache, { recursive: true })
const channels = lineup(opt.streams, Number(opt.channels))
const perFrequency = Number(opt['per-frequency'])
if (perFrequency) channels.forEach((c, i) => Object.assign(c, {
  frequency: 473_000_000 + 6_000_000 * Math.floor(i / perFrequency), program: (i % perFrequency) + 1,
}))
const files = channels.map((c) => c.file)
const dwell = { ...DWELL }
for (const part of (opt.dwell ?? '').split(',').filter(Boolean)) {
  const [k, v] = part.split('=')
  dwell[k] = v.split('-').map(Number)
}
if (opt['stay-s']) for (const k of Object.keys(dwell)) dwell[k] = [Number(opt['stay-s']), Number(opt['stay-s'])]
const sha = (f) => createHash('sha256').update(fs.readFileSync(f)).digest('hex').slice(0, 16)
const result = {
  bench: mode, label: opt.label ?? '', target: opt.target, plan_seed: opt['plan-seed'],
  command: ['node', ...process.argv.slice(1)].join(' '),
  started: new Date().toISOString(),
  binaries: { iptv: { path: opt.iptv, sha256: sha(opt.iptv) }, softtuner: { path: opt.softtuner, sha256: sha(opt.softtuner) } },
  machine: machine(),
  channels: channels.map(({ path: _p, ...c }) => c),
  tuners: Number(opt.tuners),
  per_frequency: perFrequency,
  whole: opt.whole === '1',
}
const python = (script, input) => {
  const f = path.join(out, `${script}.in.json`)
  fs.writeFileSync(f, JSON.stringify(input))
  return JSON.parse(execFileSync('python3', [path.join(HERE, `${script}.py`), f], { maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'inherit'] }))
}
const stacks = new Set()
const stack = async (name, extra = {}) => {
  const s = new Stack({
    target: opt.target, iptv: path.resolve(opt.iptv), softtuner: path.resolve(opt.softtuner),
    channels: channels.map((c) => ({ ...c })), dir: path.join(out, name), tuners: Number(opt.tuners),
    whole: opt.whole === '1', ...extra,
  })
  stacks.add(s)
  return s.start()
}
for (const sig of ['SIGINT', 'SIGTERM']) {
  process.on(sig, async () => {
    await Promise.all([...stacks].map((s) => s.stop()))
    process.exit(130)
  })
}
const save = () => {
  const f = path.join(out, 'result.json')
  fs.writeFileSync(f, JSON.stringify(result, null, 1))
  return f
}

async function buildPage() {
  const esbuild = await import('esbuild')
  const web = path.resolve(opt['web-src'])
  const dir = path.join(out, 'page')
  const own = path.join(web, 'src/components/iptv/warmChannel.ts')
  const warm = fs.existsSync(own) ? own : path.join(HERE, 'page/no-warm.js')
  await esbuild.build({
    entryPoints: { main: path.join(HERE, 'page/main.jsx') },
    outdir: dir, bundle: true, splitting: true, format: 'esm', platform: 'browser', target: 'es2022', jsx: 'automatic',
    alias: { '@web': path.join(web, 'src'), 'bench-player': path.resolve(opt.player ?? path.join(HERE, 'page/player.jsx')), 'web-warm': warm },
    nodePaths: [path.join(REPO, 'node_modules')],
    define: { 'process.env.NODE_ENV': '"production"', 'import.meta.env': '{}' },
    loader: { '.svg': 'dataurl', '.png': 'dataurl', '.woff2': 'dataurl' },
    logLevel: 'warning',
  })
  fs.copyFileSync(path.join(HERE, 'page/index.html'), path.join(dir, 'index.html'))
  const version = (p) => JSON.parse(fs.readFileSync(path.join(REPO, 'node_modules', p, 'package.json'))).version
  result.web = { src: web, player: opt.player ?? 'page/player.jsx', 'hls.js': version('hls.js') }
  return dir
}

async function browserPage(url) {
  // The global playwright first: its browser is the one this machine has.
  const from = (dir) => createRequire(path.join(dir, 'x.js'))('playwright')
  let chromium
  try {
    ({ chromium } = from(execFileSync('npm', ['root', '-g']).toString().trim()))
  } catch {
    ({ chromium } = from(REPO))
  }
  const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required'] })
  result.browser = `chromium ${browser.version()}`
  const page = await browser.newPage({ viewport: { width: 1280, height: 720 } })
  page.on('pageerror', (e) => console.error('page error:', e.message))
  await page.goto(url)
  await page.waitForFunction(() => window.bench)
  await sleep(500)
  return { browser, page }
}

/** Wait, at most `budget` ms, until other programs leave the machine alone. */
async function quiet(budget) {
  const from = Date.now()
  const probe = cpuMeter()
  let calm = 0
  while (Date.now() - from < budget && calm < 2) {
    await sleep(Math.min(1500, budget))
    calm = probe().other_cpu_cores < Number(opt['quiet-cores']) ? calm + 1 : 0
  }
  return Date.now() - from
}

/** Ask for a recording; returns the row the judge and the report work on. */
async function schedule(s, c, start, stop, title) {
  const post = await s.api('POST', '/api/dvr/recordings', {
    channel_stream_id: c.id, channel_name: c.name, title,
    start_utc: new Date(start).toISOString(), stop_utc: new Date(stop).toISOString(),
    ...(opt.pad !== 'default' && { pad_start_secs: Number(opt.pad), pad_stop_secs: Number(opt.pad), extend_secs: 0 }),
  })
  const row = { channel: c.number, file: c.file, source: c.path, start_unix_ms: start, stop_unix_ms: stop, uncarried: [], margin_s: opt.pad === 'default' ? 4000 : Number(opt.pad) + 10 }
  if (post.status === 201) row.id = post.body.recording.id
  else row.error = `schedule ${post.status} ${post.text}`
  return row
}

/** Wait until the service calls a recording over, and fetch what it plays. */
async function collect(s, row, name = 'served') {
  if (!row.id) return
  const url = `/api/dvr/recordings/${row.id}`
  let rec = null
  while (Date.now() < row.stop_unix_ms + (opt.pad === 'default' ? 300000 : 90000 + Number(opt.pad) * 1000)) {
    rec = (await s.api('GET', url).catch(() => null))?.body?.recording ?? rec
    if (rec && !['scheduled', 'recording'].includes(rec.status)) break
    await sleep(1000)
  }
  row.claimed = rec && { status: rec.status, error: rec.error }
  const served = path.join(s.dir, `${name}.ts`)
  const play = await s.raw('GET', `${url}/play`, { sink: served })
  row.play_status = play.status
  row.served = play.status === 200 ? served : null
  // Not a score: what is on disk when the service will not play it.
  const left = path.join(s.dir, 'recordings', `${row.id}.ts`)
  row.on_disk = !row.served && fs.existsSync(left) ? left : null
}

/** When the tuner really sent a channel. */
const sent = (truth, channel) => truth
  .filter((e) => e.event === 'interval' && e.channel === channel && e.state !== 'silent')
  .map((e) => [e.start_unix_ms, e.end_unix_ms])

/** One viewer's whole session. `mine`: the channels this viewer uses. */
async function watch({ s, url, steps, mine, lockMs, pattern, who, alone, session }) {
  const timeoutMs = Number(opt['timeout-ms'])
  const hoverMs = Number(opt['hover-ms'])
  const b = await browserPage(url)
  await session.ready()
  const meter = cpuMeter()
  const samples = []
  let budget = alone ? Number(opt['quiet-wait-s']) * 1000 : 0
  const queue = [...steps]
  for (let i = 0; queue.length; i += 1) {
    // Something else has the machine: end the session, wait, and walk the
    // viewer back through the last two channels, unscored. Waiting while
    // the channel plays would only give the service longer to get ready.
    if (budget > 0 && samples.length > 1 && !samples.at(-1).setup && samples.at(-1).other_cpu_cores > (Number(opt['quiet-cores']) || Infinity)) {
      await b.page.evaluate(() => window.bench.stop())
      budget -= await quiet(budget)
      queue.unshift(...samples.slice(-2).map(({ to, pattern: p, dwell_ms }) => ({ to, pattern: p, dwell_ms, setup: true, resumed: true })))
    }
    if (queue.length <= steps.length / 2) await session.half()
    const step = queue.shift()
    const c = s.channels[mine[step.to]]
    const r = await b.page.evaluate((a) => window.bench.zap(a), {
      channel: { id: c.id, name: c.name }, timeoutMs, dwellMs: step.dwell_ms, hoverMs: step.setup ? 0 : hoverMs, lastShot: true,
    })
    samples.push({ i, ...step, channel: c.number, file: c.file, ...r, ...meter() })
    const x = samples.at(-1)
    // Nobody clicks again in the same instant: a refusal is read for as long as
    // the channel would have been watched. Otherwise one short refusal fails a
    // whole run of changes.
    if (r.outcome !== 'ok') await sleep(step.dwell_ms)
    console.error(`${opt.label ?? ''} lock${lockMs} ${pattern}${who} ${i + 1}, ${queue.length} left ${step.setup ? '(setup) ' : ''}-> ${c.number} ${x.outcome} ${x.first_frame_ms ?? '-'} ms, steady ${x.steady_ms ?? '-'}${x.error ? ` ${x.error}` : ''} other=${x.other_cpu_cores}`)
  }
  // Closing the page now would hand its tuner to a recording still running.
  await session.done()
  await b.browser.close()
  return samples
}

async function zap() {
  const timeoutMs = Number(opt['timeout-ms'])
  const [viewers, early, late] = ['viewers', 'recordings', 'record-now'].map((k) => Number(opt[k]))
  const share = shareLineup(channels.length, viewers, early + late)
  const page = await buildPage()
  const hoverMs = Number(opt['hover-ms'])
  Object.assign(result, { timeout_ms: timeoutMs, dwell_s: dwell, hover_ms: hoverMs, mix: MIX, viewers, recordings: early, record_now: late, cells: [] })
  for (const lockMs of opt['lock-ms'].split(',').map(Number)) {
    for (const pattern of opt.patterns.split(',')) {
      const s = await stack(`lock${lockMs}-${pattern}`, {
        page,
        faults: lockMs ? [{ type: 'slow_lock', clock: 'stream', delay_ms: lockMs }] : [],
      })
      const plans = share.viewers.map((mine, v) => zapPlan({
        pattern, n: Number(opt.n), files: mine.map((i) => files[i]), dwell,
        seed: v ? `${opt['plan-seed']}/viewer${v + 1}` : opt['plan-seed'],
      }))
      // Long enough for the slowest viewer: the stays, and 2 s for each change.
      const length = Math.max(...plans.map((p) => p.reduce((a, x) => a + x.dwell_ms + 2000, 0)))
      const rows = []
      const ask = async (c, title, stop) => {
        const at = Date.now()
        const row = await schedule(s, c, at, stop, title)
        row.when = title
        row.asked_unix_ms = at
        rows.push(row)
      }
      let stop = 0
      let started = null
      let halfway = null
      const session = {
        // Everybody starts together, with the whole-session recordings running.
        ready: () => (started ??= (async () => {
          stop = Date.now() + length + (early ? 15000 : 0)
          for (const i of share.kept.slice(0, early)) await ask(s.channels[i], 'whole session', stop)
          if (early) await sleep(5000)
        })()),
        half: () => (halfway ??= (async () => {
          for (const i of share.kept.slice(early)) await ask(s.channels[i], 'asked for in mid-session', stop)
        })()),
        // Nobody leaves early: a finished viewer stays on the last channel
        // until the others and the recordings are through.
        left: viewers,
        done: async () => {
          session.left -= 1
          while (session.left > 0) await sleep(100)
          if (rows.length) await sleep(stop - Date.now())
        },
      }
      const everyone = await Promise.all(share.viewers.map(async (mine, v) => watch({
        s, mine, steps: plans[v], lockMs, pattern, session,
        url: v ? await s.startWeb(`plex:${42 + v}`) : s.url,
        who: viewers > 1 ? ` viewer ${v + 1}` : '',
        alone: viewers === 1 && early + late === 0,
      })))
      for (const [k, row] of rows.entries()) await collect(s, row, `served${k}`)
      await s.stop()
      const truth = s.truth()
      const held = holds(truth)
      if (rows.length) {
        for (const row of rows) row.connections = sent(truth, row.channel)
        const verdicts = python('judge', { cache, recordings: rows })
        rows.forEach((row, k) => Object.assign(row, { judged: verdicts[k], tuner: tunerStory(truth, row, Number(opt.tuners)) }))
      }
      for (const [v, samples] of everyone.entries()) {
        // Whose picture was it: matched against every frame of every stream.
        const verdicts = python('identify', {
          cache, streams: [...new Set(channels.map((c) => c.path))],
          shots: samples.flatMap((x) => x.shots.map((h, k) => ({ sample: x.i, k, file: x.file, unix_ms: h.unix_ms, gray: h.gray }))),
        })
        if (viewers > 1) fs.renameSync(path.join(out, 'identify.in.json'), path.join(out, `identify.viewer${v + 1}.in.json`))
        for (const x of samples) x.shots = x.shots.map(({ gray: _g, ...h }) => h)
        applyVerdicts(samples, verdicts)
        for (const x of samples) {
          x.already_tuned = held.some((h) => h.channel === x.channel && h.from < x.click_unix_ms && h.to > x.click_unix_ms)
          x.while_recording = rows.filter((w) => w.start_unix_ms <= x.click_unix_ms && w.stop_unix_ms > x.click_unix_ms).length
        }
        const scored = samples.filter((x) => !x.setup)
        result.cells.push({
          lock_ms: lockMs, pattern, hover_ms: hoverMs, tuners: Number(opt.tuners), viewer: v + 1, viewers,
          summary: summarize(scored, timeoutMs), samples, recordings: v === 0 ? rows : [],
        })
      }
      save()
    }
  }
  console.log(`\n${opt.label ?? ''} target=${opt.target} seed=${opt['plan-seed']}`)
  console.log('| lock ms | pattern | viewer | n | first frame p50 / p95 / max | steady p50 / p95 | faults |\n|---|---|---|---|---|---|---|')
  for (const c of result.cells) {
    const { summary: m } = c
    console.log(`| ${c.lock_ms} | ${c.pattern} | ${c.viewer} of ${c.viewers} | ${m.n} | ${m.p50_ms} / ${m.p95_ms} / ${m.max_ms} | ${m.steady_p50_ms} / ${m.steady_p95_ms} | ${JSON.stringify(m.faults)} |`)
  }
}

async function recordOne(job, index) {
  const at = job.lead_s + job.fault_at_s
  const inTuner = job.fault === 'network_pull' ? { type: 'network_pull', at, duration: job.fault_s, mode: 'timeout' }
    : job.fault === 'stall' ? { type: 'stall', at, duration: job.fault_s, resume: 'skip' } : null
  const s = await stack(`rec${String(index).padStart(2, '0')}-${job.fault}`, { faults: inTuner ? [inTuner] : [] })
  const meter = cpuMeter()
  const c = s.channels[job.channel]
  const start = s.tunerStart + Math.round(job.lead_s * 1000)
  const stop = start + job.window_s * 1000
  const row = { ...job, channel: c.number, file: c.file, start_unix_ms: start, stop_unix_ms: stop, down: [] }
  if (Date.now() > start - 2000) throw new Error('the stack came up after its window opened')
  Object.assign(row, await schedule(s, c, start, stop, `bench ${job.fault}`))
  if (row.id) {
    const faultAt = s.tunerStart + at * 1000
    await sleep(faultAt - Date.now())
    if (job.fault === 'kill_service') {
      const from = Date.now()
      await s.killService()
      await sleep(Number(opt['restart-after-s']) * 1000)
      await s.startService()
      row.down.push([from, Date.now()])
    } else if (job.fault === 'kill_ffmpeg') {
      let pids = []
      for (let i = 0; i < 50 && !pids.length; i += 1) {
        pids = s.ffmpegs()
        if (!pids.length) await sleep(100)
      }
      row.killed_ffmpegs = pids.length
      for (const pid of pids) process.kill(pid, 'SIGKILL')
    }
    await collect(s, row)
  }
  Object.assign(row, meter())
  await s.stop()
  stacks.delete(s)
  row.connections = sent(s.truth(), c.number)
  // The signal could not be received while the scripted fault was on.
  row.uncarried = inTuner ? [[s.tunerStart + at * 1000, s.tunerStart + (at + job.fault_s) * 1000]] : []
  return row
}

async function record() {
  const jobs = recordPlan({
    seed: opt['plan-seed'], reps: Number(opt.reps), files, windowSecs: Number(opt['window-s']),
    faults: opt.faults.split(','), faultSecs: Number(opt['fault-s']),
  })
  const rows = []
  const queue = [...jobs.entries()]
  await Promise.all(Array.from({ length: Number(opt.parallel) }, async () => {
    while (queue.length) {
      const [i, job] = queue.shift()
      const row = await recordOne(job, i).catch((e) => ({ ...job, harness_error: String(e.message) }))
      rows[i] = row
      console.error(`${opt.label ?? ''} ${i + 1}/${jobs.length} ${job.fault} ${row.harness_error ?? row.error ?? JSON.stringify(row.claimed)}`)
    }
  }))
  const good = rows.filter((r) => !r.harness_error)
  const verdicts = python('judge', { cache, recordings: good })
  good.forEach((r, i) => Object.assign(r, { judged: verdicts[i] }))
  Object.assign(result, { restart_after_s: Number(opt['restart-after-s']), pad: opt.pad, rows })
  console.log(`\n${opt.label ?? ''} target=${opt.target} seed=${opt['plan-seed']} window=${opt['window-s']} s`)
  console.log('| fault | channel | service says | plays | carried s | missing s | gaps in the window (s from start) |\n|---|---|---|---|---|---|---|')
  for (const r of rows) {
    const j = r.judged
    const gaps = j?.gaps.map(([a, b]) => `${a}-${b}`).join(', ')
    console.log(`| ${r.fault} | ${r.channel} | ${r.harness_error ? `HARNESS ${r.harness_error}` : r.error ?? r.claimed?.status} | ${r.served ? 'yes' : 'no'} | ${j?.carried_s ?? '-'} | ${j?.missing_s ?? '-'} | ${gaps ?? '-'} |`)
  }
}

async function picture() {
  const page = await buildPage()
  const seen = new Set()
  result.rows = []
  for (const [i, c] of channels.entries()) {
    if (seen.has(c.file)) continue
    seen.add(c.file)
    const s = await stack(`pic-${c.number}`, { page })
    const b = await browserPage(s.url)
    s.tee = []
    const target = s.channels[i]
    const r = await b.page.evaluate((a) => window.bench.inspect(a), {
      channel: { id: target.id, name: target.name }, seconds: Number(opt['watch-s']), stills: 12,
    })
    const media = path.join(s.dir, 'sent.bin')
    fs.writeFileSync(media, Buffer.concat(s.tee.flat()))
    await b.browser.close()
    await s.stop()
    const row = { channel: c.number, file: c.file, source: c.path, field_order: c.field_order, ...r, media }
    Object.assign(row, python('picture', { row }))
    delete row.pictures
    row.cues = row.cues?.slice(0, 6)
    result.rows.push(row)
    console.error(`${opt.label ?? ''} ${c.number} ${row.error ?? 'measured'}`)
    save()
  }
  console.log(`\n${opt.label ?? ''} target=${opt.target}`)
  console.log('| channel | source | sent | shown fps (dropped) | frame callbacks fps | different pictures/s | comb: shown / woven source / deinterlaced source | audio sent | speakers with sound | caption cues |\n|---|---|---|---|---|---|---|---|---|---|')
  for (const r of result.rows) {
    if (r.error) {
      console.log(`| ${r.channel} | ${r.error} |`)
      continue
    }
    console.log(`| ${r.channel} | ${r.source_desc} | ${r.sent.desc} | ${r.shown_fps.toFixed(2)} (${r.quality.dropped}) | ${r.presented_fps.toFixed(2)} | ${r.sent.different_per_s} | ${r.comb.shown} / ${r.comb.woven} / ${r.comb.deinterlaced} | ${r.sent.audio} | ${r.speakers} | ${r.cue_count} |`)
  }
}

try {
  await { zap, record, picture }[mode]()
  result.finished = new Date().toISOString()
  result.load_after = os.loadavg()
  console.log(`\n${save()}`)
} finally {
  await Promise.all([...stacks].map((s) => s.stop()))
}
process.exit(0)
