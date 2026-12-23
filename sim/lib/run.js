'use strict'
// Executes one plan against the real stack and checks invariants.
const fs = require('fs')
const path = require('path')
const { spawnSync, spawn } = require('child_process')
const { startStack, HarnessError } = require('./stack')
const { detectEra } = require('./era')
const { startProvider } = require('./provider')
const { ensureFixtures } = require('./fixtures')

// Wall-clock bounds (seconds). Generous on purpose: 4 shared cores.
const B = {
  REQ: 35, // any single HTTP request the player makes must return by then
  START: 50, // healthy start -> decoded frame
  HEAL: 90, // after faults clear -> decoded frame on the same channel/file
  FF_STOP: 25, // ffmpeg gone after an explicit stop
  FF_VANISH_LIVE: 125, // ... after a viewer vanished (server idle reaper: 90 s + sweep + grace)
  FF_VANISH_VOD: 60, // ... transcoder idle reaper: 30 s
  REMUX_CAP: 48 << 20, SCRATCH_CAP: 256 << 20, RESIDUAL: 512 << 10,
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const TIMING = /^(start-playable|viewer-recovers|playback-stalls|playback-rate|manifest-advances|manifest-segments-exist|self-heal|player-(plays|recovers|stalls|rate|audio-video-present)|health:|request-never-hangs|dvr-(starts|resumes|finalizes)|no-ffmpeg-outlives-session|tuners-bounded)/

async function runPlan(plan, { repo, outDir, keep, browser }) {
  const t0 = Date.now()
  const runDir = path.join(outDir, 'runs', `seed-${plan.seed}-${process.pid}-${Date.now().toString(36)}`)
  fs.mkdirSync(runDir, { recursive: true })
  const trace = [] // canonical: no timings, no ids
  const notes = [] // non-canonical detail (timings, statuses) for humans
  const violations = []
  const T = (s) => trace.push(s)
  const note = (s) => notes.push(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${s}`)
  const verdict = (inv, ok, detail) => {
    T(`inv ${inv} ${ok ? 'PASS' : 'FAIL'}`)
    if (!ok) { violations.push({ invariant: inv, detail: String(detail || '').slice(0, 1500) }); note(`VIOLATION ${inv}: ${detail}`) }
  }
  const violate = (inv, detail) => { if (!violations.some((v) => v.invariant === inv)) { T(`inv ${inv} FAIL`) } violations.push({ invariant: inv, detail: String(detail || '').slice(0, 1500) }); note(`VIOLATION ${inv}: ${detail}`) }
  let simSecs = 0
  let stack = null; let provider = null; let br = null; let need = []
  const result = { seed: plan.seed, kind: plan.kind, verdict: 'pass', violations, runDir }
  try {
    const era = detectEra(repo)
    if (era.lacks[plan.kind]) throw new HarnessError(`scenario kind ${plan.kind} cannot run on this commit (${era.name} era: ${era.describe}): ${era.lacks[plan.kind]}`)
    const fx = ensureFixtures(path.join(outDir, 'fixtures'))
    provider = await startProvider(fx, plan.gen === 2 ? { maxConns: plan.params.maxConns } : {})
    const vod = plan.kind === 'vod'
    need = vod ? ['transcoder', 'mediacore', 'gateway'] : ['iptv', 'gateway']
    let spaDir = null
    if (plan.kind === 'browser_live') {
      spaDir = browser && browser.spaDir
      if (!spaDir) throw new HarnessError('browser scenario but no SPA build available: ' + (browser && browser.reason))
    }
    stack = await startStack({ repo, runDir, provider, fx, need, spaDir, feedCheck: plan.params.feedCheck, diskFull: plan.params.disk, era, v2: plan.gen === 2 ? { maxConns: plan.params.maxConns, syncCron: plan.params.syncCron } : null })
    if (era.node) note(`stack era: ${era.name}: ${era.describe}`)
    if (era.bootClockMs) note(`this commit refuses to boot from ${era.bootDeadline} on: its Date.now() is held one day before that until the listener opens, then real time`)
    if (plan.params.disk && stack.diskNote) note('disk-full surface unavailable: ' + stack.diskNote)
    await stack.up()
    const ctx = await makeCtx({ stack, provider, fx, plan, note, violate, T, runDir })
    await ctx.prepare()
    if (plan.gen === 2) {
      // generator 2: continuously attached viewers, explicit fault steps (lib/run2.js)
      for (const st of plan.steps) simSecs += st.op === 'hold' || st.op === 'settle' || st.op === 'twin' ? st.secs : st.op === 'recover' ? 5 : 3
      await require('./run2').body({ plan, ctx, stack, provider, T, note, verdict, violations, need, browser, result })
    } else {
      if (plan.kind === 'browser_live') br = await require('./browser').open({ stack, ctx, note })

      // ---- body: steps with faults bound to step indexes ----------------------
      const active = new Map() // fault id -> {clearAt, undo}
      for (let i = 0; i < plan.steps.length; i++) {
        const step = plan.steps[i]
        const here = plan.faults.filter((f) => f.at === i)
        const racing = []
        for (const f of here) {
          T(`fault@${i} ${faultLabel(f)}`)
          const undo = await ctx.inject(f, racing)
          if (undo) active.set(f.id, { clearAt: i + (f.hold || 1), undo })
        }
        ctx.faultsActive = active.size > 0 || racing.length > 0
        T(`step ${i} ${stepLabel(step)}`)
        note(`step ${i} ${stepLabel(step)} faultsActive=${ctx.faultsActive}`)
        simSecs += nominal(step)
        await (br && step.op.startsWith('br_') ? br.step(step, ctx) : ctx.exec(step))
        await Promise.all(racing)
        for (const [id, a] of [...active]) if (a.clearAt <= i + 1) { await a.undo(); active.delete(id); T(`clear fault#${id}`) }
        ctx.sampleDirs()
      }
      // ---- heal: every fault cleared, every service back ------------------------
      for (const [id, a] of active) { await a.undo(); T(`clear fault#${id}`) }
      active.clear(); ctx.faultsActive = false
      provider.clearFaults(); stack.ffMode('ok')
      T('heal')
      for (const svc of need) {
        stack.sigcont(svc)
        if (stack.procs[svc].exited) { note(`${svc} was down at heal; restarting`); await stack.restart(svc) }
      }
      let allUp = true
      for (const svc of need) { const ok = await probeRetry(stack, svc, 15); if (!ok) allUp = false; verdict(`health:${svc}`, ok, `${svc} did not answer health within 15 s after faults cleared`) }
      simSecs += 30
      if (allUp) await (br ? br.tail(ctx, verdict) : ctx.tail(verdict))
    }
    ctx.sampleDirs()
    verdict('dir-growth-bounded', ctx.dirPeak.remux <= B.REMUX_CAP && ctx.dirPeak.scratch <= B.SCRATCH_CAP,
      `peak remux=${ctx.dirPeak.remux} scratch=${ctx.dirPeak.scratch}`)
    if (br) { if (plan.params.end !== 'vanish') await br.leave(); await br.close(); br = null }
    await ctx.teardown(verdict)
    // ---- post-mortem ---------------------------------------------------------
    const panics = []
    for (const svc of need) {
      // A Rust service panics; the Node server's equivalent is dying of an uncaught error (node prints its version banner) or a V8 fatal.
      const crash = era.node && stack.proc(svc) === 'gateway' ? /^Node\.js v\d+\.\d+|FATAL ERROR: |SIGSEGV|Segmentation fault/ : /panicked at|thread '.*' panicked|stack backtrace:|SIGSEGV|fatal runtime error/
      if (era.node && panics.some((p) => p.startsWith(stack.proc(svc) + ':'))) continue // two logical services, one log
      const m = stack.logText(svc).split('\n').filter((l) => crash.test(l))
      if (m.length) panics.push(`${era.node ? stack.proc(svc) : svc}: ${m.slice(0, 3).join(' | ')}`)
    }
    verdict('no-panic', panics.length === 0, panics.join(' ;; '))
    for (const svc of need) stack.term(svc)
    for (const svc of need) await stack.waitExit(svc, 12000)
    const leftover = stack.ffmpegs()
    verdict('no-ffmpeg-after-shutdown', leftover.length === 0, 'ffmpeg alive after graceful service shutdown: ' + JSON.stringify(leftover.slice(0, 4)))
    const dbs = fs.readdirSync(stack.state).filter((f) => f.endsWith('.db'))
    const bad = []
    for (const db of dbs) {
      const r = spawnSync('python3', ['-I', '-c', 'import sqlite3,sys\nc=sqlite3.connect(sys.argv[1]);print(c.execute("PRAGMA integrity_check").fetchone()[0])', path.join(stack.state, db)], { encoding: 'utf8' })
      if (r.status !== 0) throw new HarnessError('sqlite check could not run: ' + r.stderr)
      if (r.stdout.trim() !== 'ok') bad.push(`${db}: ${r.stdout.trim()}`)
    }
    verdict('sqlite-integrity', bad.length === 0, bad.join('; '))
  } catch (e) {
    if (e instanceof HarnessError || !(e && e.simViolation)) {
      result.verdict = 'harness-error'
      result.error = String(e && e.stack || e).slice(0, 3000)
      T('harness-error')
      note('HARNESS ERROR ' + result.error)
    }
  } finally {
    if (br) { try { await br.close() } catch {} }
    if (stack) { try { await stack.down() } catch {} }
    if (provider) provider.close()
  }
  // Generator 2 judges by the wall clock. When the simulator's own 200 ms timer ran late (more than 10 % of its ticks by over
  // 250 ms, or once by over 2 s) this process was starved of CPU, and so were the feed it serves, the server and ffmpeg:
  // a timing verdict then says nothing about the server. The run is a harness-error, to be repeated. Load is recorded too.
  const mach = result.metrics && result.metrics.machine
  if (mach) {
    // the viewers' own tools are the second witness: ffprobe + ffmpeg on a 2-s segment take ~0.15 s on an idle box
    const vs = (result.metrics.viewers || []).filter((v) => v.probeMsAvg !== undefined && v.probeMsAvg !== null)
    mach.probeMsAvgMax = vs.length ? Math.max(...vs.map((v) => v.probeMsAvg)) : null
    mach.viewerLagMs = vs.reduce((a, v) => a + (v.harnessLagMs || 0), 0)
    mach.starved = mach.timerLagMaxMs > 2000 || (mach.ticks > 20 && mach.lateTicks / mach.ticks > 0.1) || (mach.probeMsAvgMax !== null && mach.probeMsAvgMax > 1500) || mach.viewerLagMs > 6000
  }
  if (mach && mach.starved && result.verdict !== 'harness-error') {
    const timing = [...new Set(violations.filter((v) => TIMING.test(v.invariant)).map((v) => v.invariant))]
    if (timing.length) {
      result.verdict = 'harness-error'
      result.error = `machine overloaded (simulator timer late on ${mach.lateTicks}/${mach.ticks} ticks, worst ${mach.timerLagMaxMs} ms; a viewer's ffprobe+ffmpeg took ${mach.probeMsAvgMax} ms per segment on average; 1-minute load ${mach.loadMax.toFixed(1)} on ${mach.cores} cores): timing verdicts void: ${timing.join(',')}`
      T('harness-error overloaded'); notes.push('HARNESS ERROR ' + result.error)
    }
  }
  if (result.verdict !== 'harness-error' && violations.length) result.verdict = 'violation'
  result.violated = [...new Set(violations.map((v) => v.invariant))]
  result.trace = trace
  result.durationMs = Date.now() - t0
  result.simSecs = simSecs
  if (result.metrics) { result.metrics.wallMs = result.durationMs; result.metrics.verdict = result.verdict; fs.writeFileSync(path.join(runDir, 'metrics.json'), JSON.stringify(result.metrics, null, 1)) }
  fs.writeFileSync(path.join(runDir, 'notes.log'), notes.join('\n') + '\n')
  fs.writeFileSync(path.join(runDir, 'trace.txt'), trace.join('\n') + '\n')
  fs.writeFileSync(path.join(runDir, 'plan.json'), JSON.stringify(plan, null, 1))
  fs.writeFileSync(path.join(runDir, 'result.json'), JSON.stringify({ ...result, trace: undefined }, null, 1))
  if (result.verdict === 'pass' && !keep) { try { fs.rmSync(path.join(runDir, 'state'), { recursive: true, force: true }) } catch {} }
  else { try { fs.rmSync(path.join(runDir, 'state', 'scratch'), { recursive: true, force: true }) } catch {} }
  return result
}

async function probeRetry(stack, svc, secs) {
  const end = Date.now() + secs * 1000
  while (Date.now() < end) { if (await stack.probe(svc, 3000)) return true; await sleep(300) }
  return false
}

function faultLabel(f) {
  const { id, at, delayMs, ...rest } = f
  return `#${id} ` + Object.entries(rest).map(([k, v]) => `${k}=${v}`).join(' ')
}
function stepLabel(s) { return Object.entries(s).map(([k, v]) => (k === 'op' ? v : `${k}=${Array.isArray(v) ? v.join('/') : v}`)).join(' ') }
function nominal(s) {
  if (s.op === 'watch' || s.op === 'vod_fetch') return s.n
  if (s.op === 'wait' || s.op === 'br_watch') return s.secs
  return 8
}

// ---------------------------------------------------------------------------
async function makeCtx({ stack, provider, fx, plan, note, violate, T, runDir }) {
  const gw = stack.gw
  const viewers = [0, 1, 2].map((i) => ({ i, cookie: stack.cookie(i), live: null, vod: null, seen: new Set(), missing: new Map() }))
  const ctx = { faultsActive: false, dirPeak: { remux: 0, scratch: 0 }, killedFf: [], movies: [], recording: null, viewers, B }
  const tmp = path.join(runDir, 'tmp'); fs.mkdirSync(tmp, { recursive: true })
  let tmpN = 0

  /** One player HTTP request. Never throws: {status, body|text, hang, err}. */
  async function req(v, method, url, { json, raw, timeout = B.REQ } = {}) {
    const started = Date.now()
    try {
      const r = await fetch(url.startsWith('http') ? url : gw + url, {
        method, redirect: 'manual',
        headers: { cookie: v.cookie, origin: gw, ...(json !== undefined ? { 'content-type': 'application/json' } : {}) },
        body: json !== undefined ? JSON.stringify(json) : undefined,
        signal: AbortSignal.timeout(timeout * 1000),
      })
      const buf = Buffer.from(await r.arrayBuffer())
      return { status: r.status, buf, text: raw ? null : buf.toString('utf8'), ms: Date.now() - started, headers: r.headers }
    } catch (e) {
      const hang = e && (e.name === 'TimeoutError' || e.name === 'AbortError')
      if (hang) violate('request-never-hangs', `${method} ${url.replace(/[?&]t=[^&]+/, '?t=…')} did not return within ${timeout}s`)
      return { status: 0, err: String(e && e.cause && e.cause.code || e && e.name || e), hang, ms: Date.now() - started }
    }
  }
  const J = (r) => { try { return JSON.parse(r.text) } catch { return null } }

  function decodes(buf) {
    const f = path.join(tmp, `d${tmpN++}.bin`)
    fs.writeFileSync(f, buf)
    const r = spawnSync('ffmpeg', ['-v', 'error', '-i', f, '-map', '0:v:0', '-frames:v', '1', '-f', 'null', '-'], { encoding: 'utf8', timeout: 20000 })
    try { fs.unlinkSync(f) } catch {}
    return r.status === 0
  }
  function parseM3u8(text, base) {
    const lines = text.split('\n').map((l) => l.trim()).filter(Boolean)
    const abs = (u) => new URL(u, new URL(base, gw)).toString()
    const segs = []; let init = null; const variants = []
    for (let i = 0; i < lines.length; i++) {
      const l = lines[i]
      const m = /#EXT-X-MAP:.*URI="([^"]+)"/.exec(l)
      if (m) init = abs(m[1])
      if (l.startsWith('#EXT-X-STREAM-INF')) { if (lines[i + 1] && !lines[i + 1].startsWith('#')) variants.push(abs(lines[i + 1])) } else if (!l.startsWith('#')) segs.push(abs(l))
    }
    return { segs: variants.length ? [] : segs, init, variants, endlist: /#EXT-X-ENDLIST/.test(text) }
  }
  /** Poll one playlist URL once: returns {ok, playable, status}. Fetches the newest segment. */
  async function pollHls(v, url, { wantDecode }) {
    let r = await req(v, 'GET', url)
    if (r.status !== 200) return { ok: false, status: r.status, body: r.text }
    let pl = parseM3u8(r.text, url)
    let mediaUrl = url
    if (pl.variants.length) {
      mediaUrl = pl.variants[0]
      r = await req(v, 'GET', mediaUrl)
      if (r.status !== 200) return { ok: false, status: r.status, body: r.text }
      pl = parseM3u8(r.text, mediaUrl)
    }
    if (!pl.segs.length) return { ok: true, playable: false, status: 200, empty: true }
    const pick = v.pickFirst ? pl.segs[0] : pl.segs[pl.segs.length - 1]
    const key = pick
    const s = await req(v, 'GET', pick, { raw: true })
    if (s.status !== 200) {
      // A manifest may briefly lead its segments; "forever" is what is forbidden.
      const n = (v.missing.get(key) || 0) + 1
      v.missing.set(key, n)
      if (n >= 4 && !ctx.faultsActive) violate('manifest-segments-exist', `segment listed by ${n} consecutive manifests keeps failing (status ${s.status}): ${key.split('/').slice(-2).join('/').slice(0, 60)}`)
      return { ok: true, playable: false, status: 200, segStatus: s.status }
    }
    v.missing.clear()
    let playable = true
    if (wantDecode) {
      let buf = s.buf
      if (pl.init) { const ir = await req(v, 'GET', pl.init, { raw: true }); if (ir.status === 200) buf = Buffer.concat([ir.buf, s.buf]) }
      playable = decodes(buf)
    }
    return { ok: true, playable, status: 200, nsegs: pl.segs.length }
  }

  // ---- live -----------------------------------------------------------------
  async function liveGrant(v, ch) {
    const r = await req(v, 'POST', `/api/iptv/stream/live/${ch}/grant?client=avplayer`)
    const j = r.status === 200 ? J(r) : null
    if (j && j.url) { v.live = { ch, url: j.url, sessionId: j.sessionId }; v.missing.clear(); return { ok: true } }
    return { ok: false, status: r.status, body: (r.text || r.err || '').slice(0, 200) }
  }
  /** grant + poll until a decoded frame, retrying clean errors, up to `bound` s. */
  async function liveStart(v, ch, bound) {
    const end = Date.now() + bound * 1000
    let last = 'none'
    while (Date.now() < end) {
      if (!v.live || v.live.ch !== ch || v.regrant) {
        v.regrant = false
        const g = await liveGrant(v, ch)
        if (!g.ok) { last = `grant ${g.status} ${g.body}`; await sleep(1000); continue }
      }
      const p = await pollHls(v, v.live.url, { wantDecode: true })
      if (p.ok && p.playable) return { playable: true, ms: bound * 1000 - (end - Date.now()) }
      last = p.ok ? `manifest ok, segStatus=${p.segStatus} empty=${p.empty}` : `manifest ${p.status} ${(p.body || '').slice(0, 120)}`
      if (!p.ok && [401, 403, 404, 410].includes(p.status)) v.regrant = true
      await sleep(p.ok ? 500 : 1000)
    }
    return { playable: false, last }
  }
  async function liveStop(v) {
    if (v.live && v.live.sessionId) await req(v, 'DELETE', `/api/iptv/sessions/${encodeURIComponent(v.live.sessionId)}`)
    v.live = null
  }

  // ---- vod ------------------------------------------------------------------
  async function vodGrant(v, movie, at) {
    const id = ctx.movies[movie % ctx.movies.length]
    // Before force_hls existed a client got HLS by not advertising a container/codec it could play directly.
    const body = stack.era.node && !stack.era.forceHls ? { start_secs: at, containers: ['sim-none'], video_codecs: ['sim-none'] } : { force_hls: true, start_secs: at }
    const r = await req(v, 'POST', `/api/media/playback/movie/${id}`, { json: body })
    const j = r.status === 200 ? J(r) : null
    if (j && j.url && j.delivery === 'hls') { const g = { movie, url: j.url, stopUrl: j.stopUrl, heartbeatUrl: j.heartbeatUrl, sessionId: j.sessionId }; return { ok: true, g } }
    return { ok: false, status: r.status, body: (r.text || r.err || '').slice(0, 200) }
  }
  async function vodStop(v, g) {
    if (g && g.stopUrl) await req(v, 'POST', g.stopUrl, { timeout: 15 })
    // A commit whose grant carries no stop URL leaves the session to the idle reaper: judge teardown by that bound.
    else if (g && stack.era.node) v.abandoned = (v.abandoned || []).concat([g])
  }
  async function vodStart(v, movie, at, bound) {
    const end = Date.now() + bound * 1000
    let last = 'none'
    if (v.vod) { await vodStop(v, v.vod); v.vod = null }
    while (Date.now() < end) {
      if (!v.vod) {
        const g = await vodGrant(v, movie, at)
        if (!g.ok) { last = `grant ${g.status} ${g.body}`; await sleep(1000); continue }
        v.vod = g.g; v.missing.clear()
      }
      v.pickFirst = true
      const p = await pollHls(v, v.vod.url, { wantDecode: true })
      v.pickFirst = false
      if (p.ok && p.playable) return { playable: true }
      last = p.ok ? `manifest ok, segStatus=${p.segStatus} empty=${p.empty}` : `manifest ${p.status} ${(p.body || '').slice(0, 120)}`
      if (!p.ok && [401, 403, 404, 410, 502, 503].includes(p.status)) { v.vod = null }
      await sleep(700)
    }
    return { playable: false, last }
  }

  // ---- dvr ------------------------------------------------------------------
  async function dvrGet() {
    const r = await req(viewers[0], 'GET', '/api/dvr/recordings')
    const j = r.status === 200 ? J(r) : null
    const list = j && (j.recordings || j.items || (Array.isArray(j) ? j : null))
    if (!list || !ctx.recording) return null
    return list.find((x) => x.id === ctx.recording.id) || null
  }

  /** start step semantics shared by live and vod. */
  async function startStep(label, fn) {
    if (ctx.faultsActive) {
      // Under an active fault only boundedness is required (request-never-hangs fires inside req()).
      const r = await fn(12)
      note(`${label} under fault: playable=${r.playable} last=${r.last || ''}`)
      T('inv start-bounded PASS')
    } else {
      const r = await fn(B.START)
      note(`${label}: playable=${r.playable} last=${r.last || ''}`)
      T(`inv start-playable ${r.playable ? 'PASS' : 'FAIL'}`)
      if (!r.playable) violate('start-playable', `${label}: no decoded frame within ${B.START}s with no fault active; last=${r.last}`)
    }
  }

  ctx.exec = async (s) => {
    const v = viewers[s.v || 0]
    switch (s.op) {
      case 'start': return startStep(`start v${v.i} ch${s.ch}`, (b) => { v.live = null; return liveStart(v, s.ch, b) })
      case 'start_nowait': { await liveGrant(v, s.ch); return }
      case 'start_over_cap': {
        // A third viewer past the upstream cap: playable or a clean refusal, never a hang.
        const g = await liveGrant(v, s.ch)
        note(`over-cap grant: ${g.ok ? 'granted' : g.status + ' ' + g.body}`)
        if (g.ok) { const p = await pollHls(v, v.live.url, { wantDecode: false }); note(`over-cap manifest: ${p.status}`) }
        return
      }
      case 'watch':
        for (let k = 0; k < s.n; k++) {
          if (v.live) {
            const p = await pollHls(v, v.live.url, { wantDecode: false })
            if (!p.ok && [401, 403, 404, 410].includes(p.status)) { note(`watch v${v.i}: manifest ${p.status}; re-granting`); await liveGrant(v, v.live.ch) }
          }
          await sleep(1000)
        }
        return
      case 'stop': return liveStop(v)
      case 'dup_start': {
        const rs = await Promise.all(Array.from({ length: s.n }, () => req(v, 'POST', `/api/iptv/stream/live/${s.ch}/grant?client=avplayer`)))
        note(`dup_start statuses ${rs.map((r) => r.status).join(',')}`)
        const ok = rs.map((r) => (r.status === 200 ? J(r) : null)).filter(Boolean).pop()
        if (ok && ok.url) v.live = { ch: s.ch, url: ok.url, sessionId: ok.sessionId }
        await Promise.all(Array.from({ length: 3 }, () => (v.live ? pollHls(v, v.live.url, { wantDecode: false }) : null)))
        return
      }
      case 'storm':
        for (let k = 0; k < s.n; k++) { await liveGrant(v, s.ch); if (v.live) req(v, 'GET', v.live.url).then(() => {}); await sleep(150) }
        await sleep(500)
        return
      case 'vod_start': return startStep(`vod_start v${v.i} m${s.movie}@${s.at}`, (b) => vodStart(v, s.movie, s.at, b))
      case 'vod_seek': return startStep(`vod_seek v${v.i} m${s.movie}@${s.at}`, (b) => vodStart(v, s.movie, s.at, b))
      case 'vod_fetch':
        for (let k = 0; k < s.n; k++) {
          if (v.vod) {
            if (v.vod.heartbeatUrl) await req(v, 'POST', v.vod.heartbeatUrl, { timeout: 15 })
            await pollHls(v, v.vod.url, { wantDecode: false })
          }
          await sleep(1000)
        }
        return
      case 'vod_seek_spam': {
        // The scrubber fires grants faster than they resolve; earlier ones are abandoned un-stopped half the time.
        const gs = await Promise.all(s.ats.slice(0, s.n).map((at, k) => sleep(k * 80).then(() => vodGrant(v, s.movie, at))))
        const oks = gs.filter((g) => g.ok).map((g) => g.g)
        note(`seek_spam: ${oks.length}/${s.n} granted`)
        for (const g of oks.slice(0, -1)) await vodStop(v, g)
        if (v.vod) await vodStop(v, v.vod)
        v.vod = oks[oks.length - 1] || null
        return
      }
      case 'vod_dup_start': {
        const gs = await Promise.all(Array.from({ length: s.n }, () => vodGrant(v, s.movie, 0)))
        const oks = gs.filter((g) => g.ok).map((g) => g.g)
        note(`vod_dup_start: ${oks.length}/${s.n} granted`)
        if (v.vod) await vodStop(v, v.vod)
        v.vod = oks.pop() || null
        v.abandoned = (v.abandoned || []).concat(oks) // never stopped: the idle reaper must take them
        return
      }
      case 'wait': return sleep(s.secs * 1000)
      case 'dvr_schedule': {
        const start = new Date(Date.now() + s.startIn * 1000); const stop = new Date(start.getTime() + s.len * 1000)
        const r = await req(viewers[0], 'POST', '/api/dvr/recordings', { json: { channel_stream_id: s.ch, channel_name: 'SIM', title: 'sim recording', start_utc: start.toISOString(), stop_utc: stop.toISOString(), pad_start_secs: 0, pad_stop_secs: 0 } })
        const j = J(r)
        if (r.status !== 201 && r.status !== 200) throw new HarnessError(`dvr schedule refused: ${r.status} ${r.text || r.err}`)
        ctx.recording = { id: j.recording.id, stop: stop.getTime(), start: start.getTime(), sawFault: false }
        return
      }
      case 'dvr_expect_recording': {
        if (ctx.faultsActive || ctx.recording.sawFault) return
        const end = Date.now() + 30000; let row = null
        while (Date.now() < end) { row = await dvrGet(); if (row && row.status === 'recording') break; await sleep(1000) }
        T(`inv dvr-starts ${row && row.status === 'recording' ? 'PASS' : 'FAIL'}`)
        if (!(row && row.status === 'recording')) violate('dvr-starts', `recording not started 30 s+ into its window with no fault: status=${row && row.status}`)
        return
      }
      case 'dvr_mid_check': {
        const row = await dvrGet()
        note(`dvr mid: status=${row && row.status} error=${row && row.error}`)
        const early = row && row.status === 'completed' && Date.now() < ctx.recording.stop - 1500
        T(`inv dvr-not-complete-while-partial ${early ? 'FAIL' : 'PASS'}`)
        if (early) violate('dvr-not-complete-while-partial', `status=completed ${Math.round((ctx.recording.stop - Date.now()) / 1000)} s before the window closes`)
        return
      }
      default: throw new HarnessError('unknown step ' + s.op)
    }
  }

  ctx.inject = async (f, racing) => {
    if (ctx.recording) ctx.recording.sawFault = true
    const after = (ms, fn) => racing.push(sleep(ms).then(fn))
    switch (f.type) {
      case 'kill_restart':
        after(f.delayMs, async () => {
          const pre = stack.ffmpegs().filter((p) => p.svc === stack.proc(f.svc)).map((p) => p.pid)
          stack.kill9(f.svc); await stack.waitExit(f.svc, 5000)
          ctx.killedFf.push(...pre)
          await sleep(f.downMs)
          const ok = await stack.restart(f.svc)
          note(`kill -9 ${f.svc}; restarted healthy=${ok}; ffmpeg children at kill: ${pre.length}`)
          if (!ok) violate(`health:${f.svc}`, `${f.svc} did not come back healthy within 30 s after kill -9 + restart`)
        })
        return null
      case 'sigstop':
        after(f.delayMs, async () => { stack.sigstop(f.svc); await sleep(f.secs * 1000); stack.sigcont(f.svc) })
        return null
      case 'ff_kill':
        after(f.delayMs, async () => { const ps = stack.ffmpegs(); for (const p of ps) { try { process.kill(p.pid, 'SIGKILL') } catch {} } note(`kill -9 ${ps.length} ffmpeg`) })
        return null
      case 'ff_die': stack.ffMode('die'); return async () => stack.ffMode('ok')
      case 'ff_hang': stack.ffMode('hang'); return async () => stack.ffMode('ok')
      case 'ff_slow': stack.ffMode('slow:' + f.secs); return async () => stack.ffMode('ok')
      case 'ff_dieafter': stack.ffMode('dieafter:' + f.secs); return async () => stack.ffMode('ok')
      case 'panel_5xx': { const n = provider.setFault('panel', { type: 'panel_5xx' }); return async () => provider.removeFault('panel', n) }
      case 'disk_fill': {
        if (!plan.params.disk || !stack.mounts.length) { note('disk_fill skipped: no tmpfs'); return null }
        const filler = path.join(stack.state, plan.params.disk.dir, '.sim-filler')
        spawnSync('sh', ['-c', `dd if=/dev/zero of='${filler}' bs=64k 2>/dev/null; true`])
        note(`disk filled: ${fs.existsSync(filler) ? fs.statSync(filler).size : 0} bytes of filler`)
        return async () => { try { fs.unlinkSync(filler) } catch {} }
      }
      default:
      { const n = provider.setFault(f.ch, { type: f.type }); return async () => { provider.removeFault(f.ch, n) } }
    }
  }

  ctx.sampleDirs = () => {
    ctx.dirPeak.remux = Math.max(ctx.dirPeak.remux, stack.dirBytes('remux'))
    ctx.dirPeak.scratch = Math.max(ctx.dirPeak.scratch, stack.dirBytes('scratch'))
  }

  ctx.prepare = async () => {
    const v = viewers[0]
    if (plan.kind === 'vod') {
      const end = Date.now() + 60000
      while (Date.now() < end) {
        const r = await req(v, 'GET', '/api/media/movies')
        const j = r.status === 200 ? J(r) : null
        const items = j && (j.items || j.movies || (Array.isArray(j) ? j : null))
        if (items && items.length >= 2) { ctx.movies = items.map((m) => m.id).sort((a, b) => a - b); return }
        ctx.lastPrep = `${r.status} ${(r.text || r.err || '').slice(0, 200)}`
        await sleep(500)
      }
      throw new HarnessError('media-core never listed the fixture movies through the gateway: ' + ctx.lastPrep)
    }
    const end = Date.now() + 60000
    while (Date.now() < end) {
      const r = await req(v, 'GET', '/api/iptv/live?limit=50')
      const j = r.status === 200 ? J(r) : null
      const items = j && (j.items || (Array.isArray(j) ? j : null))
      if (items && items.length >= 3) return
      ctx.lastPrep = `${r.status} ${(r.text || r.err || '').slice(0, 200)}`
      await sleep(500)
    }
    throw new HarnessError('iptv never listed the fake provider channels through the gateway: ' + ctx.lastPrep)
  }

  // After faults clear: same channel/file must play again; the bystander must be fine.
  ctx.tail = async (verdict) => {
    if (plan.kind === 'vod') {
      const r = await vodStart(viewers[0], plan.params.movie, 5, B.HEAL)
      verdict('self-heal', r.playable, `movie ${plan.params.movie} did not reach a decoded frame within ${B.HEAL}s after all faults cleared; last=${r.last}`)
      return
    }
    if (plan.kind === 'dvr') {
      const rec = ctx.recording
      // inside the window, healthy again: the recording must be running (resumed) within 2 scheduler ticks
      if (Date.now() < rec.stop - 12000) {
        const end = Math.min(Date.now() + 45000, rec.stop - 1000); let row = null; let ff = 0
        while (Date.now() < end) { row = await dvrGet(); ff = stack.ffmpegs().filter((p) => p.svc === stack.proc('iptv')).length; if (row && row.status === 'recording' && ff > 0) break; await sleep(1000) }
        verdict('dvr-resumes', !!(row && row.status === 'recording' && ff > 0) || (row && ['failed'].includes(row.status) && false), `inside its window after faults cleared: status=${row && row.status} error=${row && row.error} ffmpeg=${ff}`)
      }
      let row = await dvrGet()
      const early = row && row.status === 'completed' && Date.now() < rec.stop - 1500
      verdict('dvr-not-complete-while-partial', !early, 'status=completed before the window closed')
      while (Date.now() < rec.stop + 1000) await sleep(500)
      const end = Date.now() + 50000
      while (Date.now() < end) { row = await dvrGet(); if (row && !['recording', 'scheduled'].includes(row.status)) break; await sleep(1000) }
      note(`dvr final: ${JSON.stringify(row)}`)
      verdict('dvr-finalizes', !!row && !['recording', 'scheduled'].includes(row.status), `still ${row && row.status} 50 s after the window closed`)
      if (row && row.status === 'completed') {
        const files = fs.readdirSync(path.join(stack.state, 'recordings')).map((f) => path.join(stack.state, 'recordings', f))
        const file = row.file_path && fs.existsSync(row.file_path) ? row.file_path : files[0]
        // A recorder may keep a recording as one file or as a directory of part files.
        const parts = !file ? [] : fs.statSync(file).isDirectory() ? fs.readdirSync(file).filter((f) => /\.(ts|mkv|mp4)$/.test(f)).sort().map((f) => path.join(file, f)) : [file]
        let dur = 0
        for (const f of parts) { const p = spawnSync('ffprobe', ['-v', 'error', '-show_entries', 'format=duration', '-of', 'csv=p=0', f], { encoding: 'utf8' }); dur += parseFloat(p.stdout) || 0 }
        note(`dvr file ${file} duration=${dur}`)
        verdict('dvr-complete-is-playable', parts.length > 0 && dur >= 5 && parts.every((f) => decodes(fs.readFileSync(f).subarray(0, 4 << 20))), `completed recording file=${file} parts=${parts.length} duration=${dur}`)
      }
      return
    }
    const ch = plan.kind === 'zap' ? plan.params.last : plan.kind === 'concurrent' ? 101 : plan.params.channel
    viewers[0].live = null
    const r = await liveStart(viewers[0], ch, B.HEAL)
    verdict('self-heal', r.playable, `channel ${ch} did not reach a decoded frame within ${B.HEAL}s after all faults cleared; last=${r.last}`)
    // bystander: 103 never had a fault injected. Another member watches it.
    viewers[1].live = null
    const b = await liveStart(viewers[1], 103, B.START)
    verdict('healthy-channel-unaffected', b.playable, `never-faulted channel 103 did not play within ${B.START}s; last=${b.last}`)
    if (plan.kind === 'zap') {
      // one viewer zapping must not leave a tuner per visited channel
      await liveStop(viewers[1])
      const end = Date.now() + 20000; let n = 99
      while (Date.now() < end) { n = stack.ffmpegs().filter((p) => p.svc === stack.proc('iptv')).length; if (n <= 1) break; await sleep(500) }
      verdict('zap-leaves-one-ffmpeg', n <= 1, `${n} ffmpeg alive for one viewer 20 s after the last zap`)
    }
  }

  ctx.teardown = async (verdict) => {
    const vanish = plan.params.end === 'vanish' && plan.kind !== 'dvr'
    let abandoned = false
    for (const v of viewers) {
      if (v.abandoned && v.abandoned.length) abandoned = true
      if (!vanish) { await liveStop(v); if (v.vod) await vodStop(v, v.vod) }
      v.live = null; v.vod = null
    }
    T(`end ${vanish ? 'vanish' : 'stop'}`)
    const isVod = plan.kind === 'vod'
    const bound = vanish || abandoned ? (isVod ? B.FF_VANISH_VOD : B.FF_VANISH_LIVE) : B.FF_STOP
    const end = Date.now() + bound * 1000
    let ff = []
    while (Date.now() < end) { ff = stack.ffmpegs(); if (!ff.length) break; await sleep(500) }
    note(`teardown: ffmpeg gone=${!ff.length} after ${(bound - (end - Date.now()) / 1000).toFixed(1)}s (bound ${bound}s)`)
    const orphans = ff.filter((p) => ctx.killedFf.includes(p.pid) || p.ppid === 1)
    verdict('no-ffmpeg-outlives-session', ff.length === 0,
      `${ff.length} ffmpeg alive ${bound}s after every viewer ${vanish ? 'vanished' : 'stopped'} (${orphans.length} orphaned by a service kill): ` + JSON.stringify(ff.slice(0, 3)))
    // Same bound as the processes: a vanished viewer's files live until the server's idle reaper runs.
    const residual = () => ({ remux: stack.dirBytes('remux') - fillerBytes(stack, 'remux'), scratch: stack.dirBytes('scratch') - fillerBytes(stack, 'scratch') })
    let res = residual()
    const dirEnd = ctx.residualWaitMs ? Date.now() + ctx.residualWaitMs : Math.max(end, Date.now() + 5000) // residualWaitMs: set by the v2 executor only
    while (Date.now() < dirEnd && (res.remux > B.RESIDUAL || res.scratch > B.RESIDUAL)) { await sleep(1000); res = residual() }
    note(`teardown residual bytes: ${JSON.stringify(res)}`)
    verdict('temp-dirs-cleaned', res.remux <= B.RESIDUAL && res.scratch <= B.RESIDUAL, `after all sessions ended: remux=${res.remux}B scratch=${res.scratch}B (limit ${B.RESIDUAL}B) ${listDir(path.join(stack.state, isVod ? 'scratch' : 'remux'))}`)
  }
  ctx.liveStart = liveStart; ctx.liveStop = liveStop; ctx.req = req
  ctx.liveGrant = liveGrant; ctx.vodGrant = vodGrant; ctx.vodStop = vodStop; ctx.tmp = tmp; ctx.J = J; ctx.decodes = decodes // used by the v2 executor (lib/run2.js)
  return ctx
}
function fillerBytes(stack, d) { try { return fs.statSync(path.join(stack.state, d, '.sim-filler')).size } catch { return 0 } }
function listDir(d) { try { return JSON.stringify(fs.readdirSync(d).slice(0, 8)) } catch { return '' } }

module.exports = { runPlan, B }
