#!/usr/bin/env node
// The playback rig. See rig/README.md.
//
//   node rig/run.mjs [--only <id-glob>[,<glob>…]] [--json <file>] [--html <file>]
//                    [--retries N] [--deadline-ms N] [--list] [--keep] [--gen-only]
//
// Exit code: 0 all non-blocked cases passed · 1 a case failed · 2 harness error.

import { execFileSync, spawnSync } from 'node:child_process'
import { copyFileSync, existsSync, linkSync, mkdirSync, readdirSync, readFileSync, rmSync, statfsSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import os from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import { ensureSelfTestClips, launchBrowser, runSelfTest } from './lib/browser.mjs'
import { CLOCK, ensureFixture, ffmpegVersion, probeSummary } from './lib/fixtures.mjs'
import { judge } from './lib/judge.mjs'
import { MATRIX, selectCases } from './lib/matrix.mjs'
import { installFfmpegWrapper, parsePlan, recordedCommands, recordedInvocations } from './lib/plan.mjs'
import { summarize, writeHtml, writeJson } from './lib/report.mjs'
import { startRigServer } from './lib/server.mjs'
import { buildSpaAdapter } from './lib/spaAdapter.mjs'
import { bootStack, ffmpegCommandsFor, HarnessError, killAllServices, listMovies, scanLibrary } from './lib/stack.mjs'

const RIG = dirname(fileURLToPath(import.meta.url))
const REPO = resolve(RIG, '..')
const CACHE = process.env.RIG_CACHE_DIR || join(RIG, '.cache')
const OUT = process.env.RIG_OUT_DIR || join(RIG, 'out')

function parseArgs(argv) {
  const a = { only: [], json: null, html: null, retries: 3, deadlineMs: 60_000, list: false, keep: false, genOnly: false }
  for (let i = 0; i < argv.length; i++) {
    const k = argv[i]
    const next = () => {
      if (i + 1 >= argv.length) throw new HarnessError(`${k} needs a value`)
      return argv[++i]
    }
    if (k === '--only') a.only.push(next())
    else if (k.startsWith('--only=')) a.only.push(k.slice(7))
    else if (k === '--json') a.json = resolve(next())
    else if (k.startsWith('--json=')) a.json = resolve(k.slice(7))
    else if (k === '--html') a.html = resolve(next())
    else if (k === '--retries') a.retries = Number(next())
    else if (k === '--deadline-ms') a.deadlineMs = Number(next())
    else if (k === '--list') a.list = true
    else if (k === '--keep') a.keep = true
    else if (k === '--gen-only') a.genOnly = true
    else if (k === '-h' || k === '--help') {
      console.log(readFileSync(fileURLToPath(import.meta.url), 'utf8').split('\n').slice(1, 8).map((l) => l.replace(/^\/\/ ?/, '')).join('\n'))
      process.exit(0)
    } else throw new HarnessError(`unknown argument ${k}`)
  }
  return a
}

const log = (s) => process.stderr.write(`${s}\n`)

function git(args) {
  try {
    return execFileSync('git', ['-C', REPO, ...args], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim()
  } catch {
    return null
  }
}

/** hls.js exactly as the checkout pins it: its node_modules first, else the
 *  locked version installed once into rig/.cache/npm. */
function resolveHlsJs() {
  const pick = (base) => {
    try {
      const req = createRequire(base)
      const pkg = req.resolve('hls.js/package.json')
      for (const f of ['dist/hls.min.js', 'dist/hls.js']) if (existsSync(join(dirname(pkg), f))) return { path: join(dirname(pkg), f), version: JSON.parse(readFileSync(pkg, 'utf8')).version }
    } catch { /* next */ }
    return null
  }
  let want = null
  try {
    const lock = JSON.parse(readFileSync(join(REPO, 'package-lock.json'), 'utf8'))
    want = lock.packages?.['node_modules/hls.js']?.version ?? null
  } catch { /* no lockfile */ }
  if (!want) {
    try {
      const pkg = JSON.parse(readFileSync(join(REPO, 'package.json'), 'utf8'))
      want = (pkg.dependencies?.['hls.js'] || pkg.devDependencies?.['hls.js'] || '').replace(/^[^\d]*/, '') || null
    } catch { /* no package.json */ }
  }
  const inRepo = pick(join(REPO, 'package.json'))
  if (inRepo && (!want || inRepo.version === want)) return { ...inRepo, from: 'checkout node_modules' }
  const cacheBase = join(CACHE, 'npm')
  const cached = pick(join(cacheBase, 'package.json'))
  if (cached && (!want || cached.version === want)) return { ...cached, from: 'rig/.cache/npm' }
  mkdirSync(cacheBase, { recursive: true })
  if (!existsSync(join(cacheBase, 'package.json'))) writeFileSync(join(cacheBase, 'package.json'), '{"name":"rig-cache","private":true}\n')
  log(`  installing hls.js@${want || 'latest'} into rig/.cache/npm …`)
  const r = spawnSync('npm', ['install', '--no-audit', '--no-fund', '--no-save', '--prefix', cacheBase, `hls.js@${want || 'latest'}`], { encoding: 'utf8' })
  const installed = pick(join(cacheBase, 'package.json'))
  if (installed) return { ...installed, from: 'rig/.cache/npm (npm install)' }
  if (inRepo) return { ...inRepo, from: `checkout node_modules (wanted ${want})` }
  throw new HarnessError(`hls.js not found: not in the checkout's node_modules and \`npm install hls.js@${want}\` failed: ${(r.stderr || '').slice(-300)}`)
}

const titleFor = (i) => {
  const a = 'abcdefghijklmnopqrstuvwxyz'
  return `Rigfixture ${a[Math.floor(i / 676) % 26]}${a[Math.floor(i / 26) % 26]}${a[i % 26]}q`
}

async function pool(items, n, fn) {
  let i = 0
  await Promise.all(Array.from({ length: n }, async () => {
    while (i < items.length) {
      const it = items[i++]
      await fn(it)
    }
  }))
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

/** Push one test frame through hwupload -> libplacebo -> hwdownload and
 *  compare it with the same frame converted in software. */
function vulkanRendersCorrectly(ffmpeg) {
  const src = ['-f', 'lavfi', '-i', 'testsrc2=size=64x64:rate=1:duration=1']
  const gray = (extra) => {
    const r = spawnSync(ffmpeg, ['-hide_banner', '-loglevel', 'error', ...extra, '-frames:v', '1', '-pix_fmt', 'gray', '-f', 'rawvideo', '-'], { timeout: 30_000, maxBuffer: 1 << 20 })
    return r.status === 0 && r.stdout.length === 64 * 64 ? r.stdout : null
  }
  const ref = gray([...src])
  const vk = gray(['-init_hw_device', 'vulkan', ...src, '-vf', 'format=p010le,hwupload,libplacebo=format=yuv420p,hwdownload,format=yuv420p'])
  if (!ref) return null
  if (!vk) return false
  let d = 0
  for (let i = 0; i < ref.length; i++) d += Math.abs(ref[i] - vk[i])
  return d / ref.length < 20
}

/** POST the transcoder's keyframe prewarm for one file and wait for the probe
 *  it starts to finish. Returns what happened (recorded with the case). */
async function warmKeyframes(stack, wrapper, path) {
  const before = new Set(recordedInvocations(wrapper.logDir, path).map((x) => x.name))
  let status = null
  let route = null
  for (const r of ['/api/transcode/warm', '/warm']) {
    try {
      const res = await fetch(stack.urls.transcoder + r, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ path }), signal: AbortSignal.timeout(5000) })
      status = res.status
      route = r
      if (res.status !== 404) break
    } catch (e) {
      status = String(e.cause?.code || e.message)
    }
  }
  if (!(status >= 200 && status < 300)) return { ok: false, detail: `transcoder keyframe prewarm unavailable (${route} -> ${status}); the case ran cold` }
  let probe = null
  for (let i = 0; i < 40 && !probe; i++) {
    probe = recordedInvocations(wrapper.logDir, path).find((x) => !before.has(x.name)) || null
    if (!probe) await sleep(100)
  }
  if (!probe) return { ok: true, detail: `${route} -> ${status}; no probe process observed (already cached?)` }
  for (let i = 0; i < 300 && existsSync(`/proc/${probe.pid}`); i++) await sleep(100)
  await sleep(400)
  return { ok: true, detail: `${route} -> ${status}; keyframe probe (${probe.tool}) finished` }
}

function compactObs(o) {
  if (!o) return null
  const { events, ...rest } = o
  return { ...rest, events: (events || []).slice(0, 60) }
}

async function main() {
  const args = parseArgs(process.argv.slice(2))
  const cases = selectCases(args.only)
  if (args.list) {
    for (const c of cases) console.log(`${c.id}\t${c.category}\t${c.note || ''}`)
    return 0
  }
  if (cases.length === 0) throw new HarnessError(`--only ${args.only.join(',')} matches no case (see --list)`)
  const started = new Date()
  const t0 = Date.now()
  const jsonPath = args.json || join(OUT, 'results.json')
  const htmlPath = args.html || join(dirname(jsonPath), 'matrix.html')
  const meta = {
    rig_version: 1,
    started: started.toISOString(),
    argv: process.argv.slice(2),
    git: { commit: git(['rev-parse', 'HEAD']), branch: git(['rev-parse', '--abbrev-ref', 'HEAD']), dirty: (git(['status', '--porcelain', '--untracked-files=no']) || '') !== '' },
    host: { ffmpeg: await ffmpegVersion(), node: process.version, cpus: os.cpus().length, platform: `${os.platform()} ${os.release()}` },
    matrix_total: MATRIX.length,
  }
  const results = new Map()
  const record = (c, r) => results.set(c.id, { id: c.id, category: c.category, note: c.note || null, request: c.request || {}, ...r })
  const finish = (harnessError) => {
    meta.finished = new Date().toISOString()
    meta.wall_ms = Date.now() - t0
    if (harnessError) meta.harness_error = harnessError
    const list = cases.map((c) => results.get(c.id) || { id: c.id, category: c.category, note: c.note || null, request: c.request || {}, status: 'harness-error', ttff_ms: null, plan: null, reason: harnessError || 'not run', source: null })
    const data = { meta, summary: summarize(list), cases: list }
    writeJson(jsonPath, data)
    writeHtml(htmlPath, data)
    const s = data.summary
    log('')
    log(`cases ${s.counts.total} · pass ${s.counts.pass} · fail ${s.counts.fail} · blocked ${s.counts.blocked}${s.counts['harness-error'] ? ` · harness-error ${s.counts['harness-error']}` : ''}`)
    log(`time to first frame: median ${s.ttff_ms.median ?? '—'} ms, worst ${s.ttff_ms.worst ?? '—'} ms (${s.ttff_ms.worst_case ?? '—'}) · wall ${Math.round(meta.wall_ms / 1000)} s`)
    log(`results: ${jsonPath}`)
    log(`matrix:  ${htmlPath}`)
    for (const c of list.filter((x) => x.status === 'fail')) log(`  FAIL ${c.id}${c.stability ? ` [${c.stability}]` : ''}: ${String(c.reason).slice(0, 220)}`)
    return s.counts['harness-error'] ? 2 : s.counts.fail ? 1 : 0
  }

  // ── 1. fixtures ──────────────────────────────────────────────────────────
  log(`[1/5] fixtures (${cases.length} cases, cache ${CACHE})`)
  const fx = new Map()
  await pool(cases.filter((c) => !c.blocked), Number(process.env.RIG_GEN_JOBS || 2), async (c) => {
    const t = Date.now()
    const r = await ensureFixture(c, CACHE, MATRIX)
    if (r.path) r.probe = await probeSummary(r.path)
    fx.set(c.id, r)
    if (!r.cached) log(`  generated ${c.id} in ${((Date.now() - t) / 1000).toFixed(1)} s${r.blocked ? ' -> BLOCKED' : ''}`)
  })
  for (const c of cases) {
    const r = fx.get(c.id)
    if (c.blocked) record(c, { status: 'blocked', ttff_ms: null, plan: null, reason: c.blocked, source: null })
    else if (r.blocked) record(c, { status: 'blocked', ttff_ms: null, plan: null, reason: r.blocked.includes('needs a real') ? r.blocked.replace(/^cannot synthesize fixture[^:]*: /, '') : c.blockedHint ? `${c.blockedHint} (${r.blocked.replace(/\[[^\]]*@ 0x[0-9a-f]+\]\s*/g, '').slice(0, 260)})` : r.blocked, source: null })
  }
  const runnable = cases.filter((c) => fx.get(c.id)?.path)
  if (args.genOnly) {
    log(`fixtures ready: ${runnable.length} generated or cached, ${cases.length - runnable.length} blocked`)
    return 0
  }

  let server = null
  let stack = null
  let browser = null
  const work = join(CACHE, 'work', `run-${process.pid}`)
  try {
    // Segments, logs and reports need room; a full disk mid-run looks like a
    // thousand unrelated failures.
    try {
      const st = statfsSync(CACHE)
      const freeMb = Math.floor((Number(st.bavail) * Number(st.bsize)) / 1e6)
      meta.host.free_disk_mb = freeMb
      if (freeMb < Number(process.env.RIG_MIN_FREE_MB || 1500)) throw new HarnessError(`only ${freeMb} MB free under ${CACHE}; the rig wants at least ${process.env.RIG_MIN_FREE_MB || 1500} MB (RIG_MIN_FREE_MB)`)
    } catch (e) {
      if (e instanceof HarnessError) throw e
    }
    // ── 2. player assets + rig origin ───────────────────────────────────────
    log('[2/5] player assets')
    const hlsJs = resolveHlsJs()
    const adapter = buildSpaAdapter(REPO)
    meta.player = { hls_version: hlsJs.version, hls_from: hlsJs.from, adapter: adapter.report }
    log(`  hls.js ${hlsJs.version} (${hlsJs.from})`)
    log(`  ${adapter.report.hls}`)
    log(`  ${adapter.report.caps}`)
    const clips = await ensureSelfTestClips(CACHE)
    // A full run owns the fixture cache: drop clips no current recipe names.
    if (args.only.length === 0) {
      const keep = new Set([...fx.values(), ...Object.values(clips)].map((r) => r.path).filter(Boolean).map((p) => basename(p)))
      let dropped = 0
      for (const f of readdirSync(join(CACHE, 'fixtures'))) {
        if (!keep.has(f)) {
          rmSync(join(CACHE, 'fixtures', f), { recursive: true, force: true })
          dropped++
        }
      }
      if (dropped) log(`  pruned ${dropped} stale fixture file(s) from the cache`)
    }
    server = await startRigServer({ hlsJsPath: hlsJs.path, adapterScript: adapter.script, clock: CLOCK, selftestDir: join(CACHE, 'fixtures') })

    // ── 3. the real stack ───────────────────────────────────────────────────
    log('[3/5] booting transcoder + media-core + gateway')
    rmSync(work, { recursive: true, force: true })
    const libraryRoot = join(work, 'library', 'movies')
    mkdirSync(libraryRoot, { recursive: true })
    const placed = new Map()
    runnable.forEach((c, i) => {
      const title = titleFor(i)
      const name = `${title}${c.titleSuffix || ''} (1990)`
      const dir = join(libraryRoot, name)
      mkdirSync(dir, { recursive: true })
      const dest = join(dir, `${name}.${c.ext}`)
      const put = () => {
        try {
          linkSync(fx.get(c.id).path, dest)
        } catch {
          copyFileSync(fx.get(c.id).path, dest)
        }
      }
      // `fresh`: the file reaches the library only when its case starts.
      if (!c.fresh) put()
      placed.set(c.id, { title, path: dest, put: c.fresh ? put : null })
    })
    const settled = runnable.filter((c) => !c.fresh).length
    const realFfmpeg = process.env.RIG_SERVER_FFMPEG || '/usr/bin/ffmpeg'
    const wrapper = installFfmpegWrapper(work, realFfmpeg, realFfmpeg.replace(/ffmpeg$/, 'ffprobe'))
    process.env.RIG_SERVER_FFMPEG_WRAPPED = wrapper.ffmpeg
    stack = await bootStack({ repoRoot: REPO, workDir: work, libraryRoot, rigOrigin: server.origin, stubBase: `${server.origin}/stub`, wrapper, log, useShim: (u) => server.setShim(u) })
    if (stack.gateway) server.setGateway(stack.urls.gateway)
    // Host capability the transcoder's Dolby Vision tone-map (libplacebo on
    // Vulkan) needs — and it must RENDER correctly, not merely open: a software
    // Vulkan (lavapipe) can create the device and still output garbage.
    meta.host.vulkan = vulkanRendersCorrectly(realFfmpeg)
    meta.host.server_ffmpeg = (spawnSync(realFfmpeg, ['-version'], { encoding: 'utf8' }).stdout || '').split('\n')[0]
    meta.stack = { gateway: stack.gatewayMode, binaries: stack.bins, stale_binary_warnings: stack.stale, server_ffmpeg: realFfmpeg, principal_mode: stack.principalMode }
    for (const [k, b] of Object.entries(stack.bins)) log(`  ${k}: ${b || '(none — rig shim)'}`)
    const rows = await scanLibrary(stack, settled, log)
    log(`  library scan indexed ${rows.length} of ${settled} files`)
    if (rows.length === 0 && settled > 0) {
      throw new HarnessError(`media-core indexed none of the ${runnable.length} library files:\n${stack.mediaCore.logTail(15)}`)
    }
    // Titles are "Rigfixture <code>…": key each row by its first two words.
    const key = (t) => String(t || '').toLowerCase().split(/\s+/).slice(0, 2).join(' ').replace(/[^a-z ]/g, '')
    const byTitle = new Map(rows.map((r) => [key(r.title || r.name), r]))

    // ── 4. browser ──────────────────────────────────────────────────────────
    log('[4/5] browser')
    const launched = await launchBrowser(REPO)
    browser = launched.browser
    const context = await browser.newContext({ viewport: { width: 900, height: 600 } })
    await context.addCookies([{ name: 'eex.session', value: stack.cookie.split('=').slice(1).join('='), url: server.origin, httpOnly: true, sameSite: 'Lax' }])
    const page = await context.newPage()
    const consoleLog = []
    page.on('console', (m) => {
      if (['error', 'warning'].includes(m.type()) && consoleLog.length < 30) consoleLog.push(`${m.type()}: ${m.text().replace(/([?&]t=)[^&\s]+/g, '$1<token>').slice(0, 300)}`)
    })
    page.on('pageerror', (e) => consoleLog.push(`pageerror: ${String(e).slice(0, 300)}`))
    await page.goto(`${server.origin}/rig/`)
    const selftest = await runSelfTest(page, server.origin, clips)
    const honest = await page.evaluate(() => window.rigHonestCaps())
    meta.browser = { version: `Chromium ${browser.version()}`, how: launched.how, user_agent: await page.evaluate(() => navigator.userAgent), selftest, honest_caps: honest.caps, caps_source: honest.source }
    const dec = (mode) => Object.entries(selftest).filter(([, v]) => v[mode]?.ok === true).map(([k]) => k).join(', ')
    const nodec = (mode) => Object.entries(selftest).filter(([, v]) => v[mode]?.ok === false).map(([k]) => k).join(', ')
    log(`  ${meta.browser.version} via ${launched.how}`)
    log(`  decodes (file): ${dec('file')}`)
    log(`  decodes (MSE):  ${dec('mse')}`)
    log(`  cannot decode:  file: ${nodec('file') || 'none'} · MSE: ${nodec('mse') || 'none'}`)
    log(`  probed caps: ${JSON.stringify(honest.caps)}`)
    server.drainRequests()

    // ── 5. the matrix ───────────────────────────────────────────────────────
    log(`[5/5] playing ${runnable.length} cases`)
    const seenCmds = new Set()
    const playOnce = async (c) => {
      const f = fx.get(c.id)
      const place = placed.get(c.id)
      let fresh = null
      if (place.put) {
        // Drop the file in, have it indexed, and play it at once: no earlier
        // scan, play or overnight job has seen it.
        const t = Date.now()
        place.put()
        place.put = null
        await stack.api('/api/media/scan', { method: 'POST', body: '{}' }).catch(() => null)
        for (let i = 0; i < 120 && !byTitle.has(key(place.title)); i++) {
          await sleep(500)
          if (i % 20 === 19) await stack.api('/api/media/scan', { method: 'POST', body: '{}' }).catch(() => null)
          for (const r of await listMovies(stack).catch(() => [])) byTitle.set(key(r.title || r.name), r)
        }
        fresh = { added_to_library_ms_before_play: Date.now() - t }
      }
      const row = byTitle.get(key(place.title))
      if (!row) {
        return { status: 'fail', reason: `the library scan did not index this file (${place.path.split('/').pop()}); it can never be played`, ttff_ms: null, plan: null, obs: null, planDetail: null, warnings: [], serverLog: { media_core: stack.mediaCore.logSince(0, 4000).filter((l) => l.includes(place.title)).slice(0, 8) } }
      }
      // Seconds of the title during which an image subtitle is due (only used
      // to look for burned-in text in the picture).
      const structured = c.subs && typeof c.subs === 'object'
      const cueSeconds = []
      if (structured) for (const e of c.subs.expect) if (e.kind === 'image' && !e.optional) for (const q of e.cues) for (let t = Math.ceil(q.start); t < Math.floor(q.end); t++) cueSeconds.push(t)
      // `warm`: have the transcoder cache this file's keyframes first, the
      // state every file of a settled library is in (see matrix.mjs).
      let warmed = null
      if (c.warm) {
        warmed = await warmKeyframes(stack, wrapper, place.path)
        recordedCommands(wrapper.logDir, place.path, seenCmds)
      }
      consoleLog.length = 0
      server.drainRequests()
      const logMark = { t: stack.transcoder.logSize(), m: stack.mediaCore.logSize(), g: stack.gateway?.logSize() ?? 0 }
      const procCmds = []
      const poll = setInterval(() => {
        for (const p of ffmpegCommandsFor(place.path)) if (!procCmds.some((x) => x.pid === p.pid)) procCmds.push(p)
      }, 150)
      let obs = null
      let pageError = null
      try {
        await page.goto(`${server.origin}/rig/`)
        obs = await Promise.race([
          page.evaluate((o) => window.rigPlay(o), {
            kind: 'movie', id: row.id, startSecs: c.request?.start_secs || 0, forceHls: !!c.request?.force_hls, capsProfile: c.request?.caps || null,
            deadlineMs: c.deadlineMs || args.deadlineMs, hasAudio: c.audio !== false && f.probe.streams.some((s) => s.type === 'audio'),
            needAdvance: c.needAdvance ?? null, needAdvanceHls: 3.0, needAdvanceProgressive: 1.5, reachSec: c.reach ?? null, switchAudio: c.switchAudio ?? null, cueSeconds, subs: structured ? { language: c.subs.expect[0]?.language || 'eng' } : c.subs ? {} : null,
          }),
          new Promise((_, rej) => setTimeout(() => rej(new Error('page did not answer within the case deadline + 30 s')), (c.deadlineMs || args.deadlineMs) + 30_000)),
        ])
      } catch (e) {
        pageError = String(e).slice(0, 400)
      }
      clearInterval(poll)
      await new Promise((r) => setTimeout(r, 150))
      let commands = recordedCommands(wrapper.logDir, place.path, seenCmds)
      if (commands.length === 0) commands = procCmds.map((p) => p.argv)
      const requests = server.drainRequests()
      const plan = parsePlan(commands, obs)
      const verdict = pageError ? { status: 'harness-error', reason: pageError, warnings: [] } : judge(c, f.probe, obs, plan, { selftest, requests, host: meta.host })
      const sid = obs?.grant?.sessionId
      const serverLog = verdict.status === 'pass' ? null : {
        transcoder: stack.transcoder.logSince(logMark.t, 30).filter((l) => !sid || l.includes(sid) || /WARN|ERROR/.test(l) || l.includes(place.title)),
        media_core: stack.mediaCore.logSince(logMark.m, 12).filter((l) => /WARN|ERROR/.test(l) || l.includes(place.title)),
        gateway: stack.gateway ? stack.gateway.logSince(logMark.g, 12).filter((l) => /WARN|ERROR/.test(l)) : ['(rig shim: no gateway process on this commit)'],
      }
      if (obs && warmed) obs.warmed = warmed
      if (obs && fresh) obs.fresh = fresh
      if (obs) {
        obs.console = consoleLog.slice(0, 12)
        obs.http = {
          total: requests.length,
          errors: requests.filter((r) => !(r.status >= 200 && r.status < 400)).slice(0, 12),
          sample: requests.slice(0, 8).map((r) => `${r.method} ${r.path.split('?')[0]} -> ${r.status} (${r.bytes} B)`),
        }
      }
      return { ...verdict, ttff_ms: obs?.first?.ttff_ms ?? null, plan: plan.summary, planDetail: plan, obs, serverLog, library_path: place.path.replace(work, '<work>') }
    }

    for (const [i, c] of runnable.entries()) {
      const f = fx.get(c.id)
      const t = Date.now()
      const first = await playOnce(c)
      const attempts = [first]
      if (first.status === 'fail' && args.retries > 0) {
        for (let k = 0; k < args.retries; k++) attempts.push(await playOnce(c))
      }
      const fails = attempts.filter((a) => a.status === 'fail').length
      const passes = attempts.filter((a) => a.status === 'pass').length
      // The reported attempt: the first one (what a viewer hits), unless it was a harness error.
      const shown = first
      let stability = null
      if (first.status === 'fail' && attempts.length > 1) stability = passes === 0 && fails === attempts.length ? `consistent (failed ${fails}/${attempts.length})` : `flaky (failed ${fails}/${attempts.length}, passed ${passes})`
      record(c, {
        status: shown.status, stability, ttff_ms: shown.ttff_ms, plan: shown.plan, reason: shown.reason, warnings: shown.warnings || [],
        delivery: shown.obs?.grant?.delivery ?? null, source: f.probe, plan_detail: shown.planDetail, observations: compactObs(shown.obs), server_log: shown.serverLog,
        library_path: shown.library_path,
        attempts: attempts.length > 1 ? attempts.map((a) => ({ status: a.status, ttff_ms: a.ttff_ms, reason: a.reason })) : undefined,
      })
      const mark = { pass: 'ok  ', fail: 'FAIL', blocked: 'blkd', 'harness-error': 'HERR' }[shown.status]
      log(`  ${String(i + 1).padStart(3)}/${runnable.length} ${mark} ${c.id.padEnd(34)} ${String(shown.ttff_ms ?? '—').padStart(6)} ms  ${shown.plan || ''}${shown.status !== 'pass' ? `\n           ${stability ? `[${stability}] ` : ''}${String(shown.reason).slice(0, 260)}` : ''}  (${((Date.now() - t) / 1000).toFixed(1)} s)`)
    }
    return finish(null)
  } catch (e) {
    if (!(e instanceof HarnessError)) log(String(e?.stack || e))
    const msg = e instanceof HarnessError ? e.message : `rig crashed: ${String(e?.stack || e).slice(0, 600)}`
    log(`\nHARNESS ERROR: ${msg}`)
    return finish(msg)
  } finally {
    await browser?.close().catch(() => undefined)
    await stack?.stop().catch(() => undefined)
    await server?.close().catch(() => undefined)
    if (!args.keep) rmSync(work, { recursive: true, force: true })
    else log(`kept work dir: ${work}`)
  }
}

// Never leave the servers running behind a dying harness.
for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(sig, () => {
    killAllServices()
    process.exit(130)
  })
}
for (const ev of ['uncaughtException', 'unhandledRejection']) {
  process.on(ev, (e) => {
    process.stderr.write(`HARNESS ERROR: ${ev}: ${e?.stack || e}\n`)
    killAllServices()
    process.exit(2)
  })
}

main().then(
  (code) => process.exit(code),
  (e) => {
    process.stderr.write(`HARNESS ERROR: ${e?.message || e}\n`)
    process.exit(2)
  },
)
