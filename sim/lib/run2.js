'use strict'
// Executor for generator-2 plans. Viewers stay attached for the whole scenario
// (lib/viewer.js, and lib/browser.js for the Chromium viewer); faults are
// explicit steps; every invariant is about what an attached viewer received.
const { HarnessError } = require('./stack')
const { attach, VB } = require('./viewer')
const { UP2 } = require('./scenario2')

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
// Verdict lines these invariants get in the canonical trace, in this order, whatever happened.
const VIEWER_INVS = ['start-playable', 'session-stable', 'viewer-recovers', 'playback-stalls', 'playback-rate', 'timestamps-continuous', 'av-sync', 'audio-video-present',
  'segments-decodable', 'segment-params-match', 'manifest-advances', 'manifest-segments-exist', 'dead-mark-accurate']
const BROWSER_INVS = ['player-plays', 'player-recovers', 'player-stalls', 'player-audio-video-present', 'player-rate']
const CAPPY = /429|cap|limit|concurr|max_|slot|busy|too_many/i
const OFFLINE = /offline|dead|unavailable/i

async function body({ plan, ctx, stack, provider, T, note, verdict, violations, need, browser, result }) {
  const B = ctx.B
  const metrics = { gen: 2, kind: plan.kind, sub: plan.params.sub, profile: plan.profile, bounds: VB, startups: [], zaps: [], faults: [], viewers: [], provider: {} }
  result.metrics = metrics
  const raised = new Set()
  // The machine itself is part of the measurement: every bound here is wall-clock. Record how loaded it was.
  const os = require('os')
  const machine = { cores: os.cpus().length, loadMax: os.loadavg()[0], timerLagMaxMs: 0, ticks: 0, lateTicks: 0 }
  metrics.machine = machine
  let lagAt = Date.now()
  const lagTimer = setInterval(() => { const n = Date.now(); const lag = n - lagAt - 200; machine.ticks++; if (lag > 250) machine.lateTicks++; machine.timerLagMaxMs = Math.max(machine.timerLagMaxMs, lag); lagAt = n; machine.loadMax = Math.max(machine.loadMax, os.loadavg()[0]) }, 200)
  const soft = (inv, detail) => { raised.add(inv); violations.push({ invariant: inv, detail: String(detail || '').slice(0, 1500) }); note(`VIOLATION ${inv}: ${detail}`) }
  const faults = new Map(plan.faults.map((f) => [f.id, f]))
  const active = new Map() // id -> { f, undo, at, pending }
  const cleared = [] // { f, from, to }
  const att = new Map() // viewer key -> { h, v, role }
  const everFaulted = new Set()
  const isUp = (f) => UP2.includes(f.type)
  const isSide = (f) => /^(panel|epg)_/.test(f.type) // provider control plane: must never disturb an attached viewer
  const touches = (f, ch) => (isSide(f) ? false : !isUp(f) ? true : f.ch === '*' ? true : f.many ? ch === 101 || ch === 102 || ch === f.ch : f.ch === ch)
  const chOf = (v) => (v.wantMovie !== undefined ? 'vod' : v.wantCh)
  const faultView = (v) => {
    const ch = chOf(v)
    let lastClear = 0
    for (const c of cleared) if (touches(c.f, ch)) lastClear = Math.max(lastClear, c.to)
    return { active: [...active.values()].some((a) => touches(a.f, ch)), lastClear }
  }
  const env = {
    req: ctx.req, gw: stack.gw, tmp: ctx.tmp, note, violate: soft, faultView, evidenceDir: require('path').join(require('path').dirname(ctx.tmp), 'evidence'),
    grant: async (v) => {
      if (v.wantMovie !== undefined) {
        if (v.vod) { await ctx.vodStop(v, v.vod); v.vod = null }
        const g = await ctx.vodGrant(v, v.wantMovie, v.startAt || 0)
        if (g.ok) { v.vod = g.g; return { ok: true, url: g.g.url } }
        return g
      }
      const g = await ctx.liveGrant(v, v.wantCh)
      if (g.ok) return { ok: true, url: v.live.url }
      // the server says the channel is offline: only true if we broke it
      if (OFFLINE.test(g.body || '') && !everFaulted.has(v.wantCh) && !everFaulted.has('*') && !everFaulted.has('all')) soft('dead-mark-accurate', `grant for channel ${v.wantCh}, which never had a fault, was refused as unavailable: ${g.status} ${g.body}`)
      return g
    },
  }
  const viewer = (k) => {
    if (k === 't') { if (!ctx.viewers[3]) ctx.viewers[3] = { i: 3, cookie: ctx.viewers[0].cookie, live: null, vod: null, seen: new Set(), missing: new Map() }; return ctx.viewers[3] } // the same member in a second tab
    if (k === 'p') { if (!ctx.viewers[4]) ctx.viewers[4] = { i: 4, cookie: stack.cookie(3), live: null, vod: null, seen: new Set(), missing: new Map() }; if (!ctx.viewers[3]) ctx.viewers[3] = { i: 3, cookie: ctx.viewers[0].cookie, live: null, vod: null, seen: new Set(), missing: new Map() }; return ctx.viewers[4] } // a member who never watches
    return ctx.viewers[k]
  }
  const quietFor = (ch) => ![...active.values()].some((a) => touches(a.f, ch))
  let br = null
  const bg = [] // background first-frame checks of viewers that were not waited for

  async function attachLive(k, ch, { role = 'main', optional = false, nowait = false, isZap = false } = {}) {
    const v = viewer(k)
    v.wantCh = ch; delete v.wantMovie
    let a = att.get(k)
    const quiet = quietFor(ch)
    const t0 = Date.now()
    if (a && isZap) a.h.retune()
    else { if (a) await detach(k, 'stop'); a = { h: attach(env, v, { mode: 'live', label: `v${v.i}/${role}` }), v, role }; att.set(k, a) }
    const zapN2 = a.h.S.zaps
    if (nowait) {
      // not waited for, but still held to the same bound when nothing was wrong with the channel in that time
      bg.push((async () => {
        const ok = await a.h.waitFirstFrame(VB.TTFF)
        if (ok) { (isZap ? metrics.zaps : metrics.startups).push({ viewer: `v${v.i}/${role}`, ch, ms: Date.now() - t0, underFault: !quiet }); return }
        const why = a.h.S.noGrantReason || ''
        if (att.get(k) !== a || a.h.S.stop || a.h.S.zaps !== zapN2) return // left or moved on meanwhile
        if (optional && CAPPY.test(why)) { note(`optional viewer v${v.i}/${role} refused by a cap (${why})`); return }
        const fv = faultView(v)
        if (quiet && !fv.active && !(fv.lastClear > t0)) soft('start-playable', `v${v.i}/${role} started channel ${ch} with no fault on it: no decoded frame within ${VB.TTFF} s; last manifest status ${a.h.S.lastStatus}, last grant refusal ${why || 'none'}`)
      })())
      return
    }
    const ok = await a.h.waitFirstFrame(quiet ? VB.TTFF : 8)
    const ms = Date.now() - t0
    if (ok) (isZap ? metrics.zaps : metrics.startups).push({ viewer: `v${v.i}/${role}`, ch, ms, underFault: !quiet })
    if (!ok && quiet) {
      const why = a.h.S.noGrantReason || ''
      if (optional && CAPPY.test(why)) { note(`optional viewer v${v.i}/${role} refused by a cap (${why}); continuing without it`); await detach(k, 'stop'); return }
      soft('start-playable', `v${v.i}/${role} ${isZap ? 'changed to' : 'started'} channel ${ch} with no fault on it: no decoded frame within ${VB.TTFF} s; last manifest status ${a.h.S.lastStatus}, last grant refusal ${why || 'none'}`)
    }
  }
  async function attachVod(k, movie, at, { optional = false, isSeek = false } = {}) {
    const v = viewer(k)
    v.wantMovie = movie; v.startAt = at
    let a = att.get(k)
    const quiet = active.size === 0
    const t0 = Date.now()
    if (a && isSeek) { if (v.vod) { await ctx.vodStop(v, v.vod); v.vod = null } a.h.retune() } else { if (a) await detach(k, 'stop'); a = { h: attach(env, v, { mode: 'vod', label: `v${v.i}/vod` }), v, role: 'vod' }; att.set(k, a) }
    const ok = await a.h.waitFirstFrame(quiet ? B.START : 10)
    if (ok) (isSeek ? metrics.zaps : metrics.startups).push({ viewer: `v${v.i}/vod`, movie, at, ms: Date.now() - t0, underFault: !quiet })
    if (!ok && quiet) soft('start-playable', `v${v.i} ${isSeek ? 'seek to' : 'start at'} ${at}s of movie ${movie} with no fault active: no decoded frame within ${B.START} s; last manifest status ${a.h.S.lastStatus}, last grant refusal ${a.h.S.noGrantReason || 'none'}`)
  }
  async function detach(k, how) {
    const a = att.get(k); if (!a) return
    att.delete(k)
    const m = await a.h.detach()
    metrics.viewers.push(m)
    if (how === 'vanish') { a.v.abandoned = (a.v.abandoned || []).concat([1]); a.v.live = null; a.v.vod = null; ctx.sawVanish = true } else { await ctx.liveStop(a.v); if (a.v.vod) { await ctx.vodStop(a.v, a.v.vod); a.v.vod = null } }
  }
  const everyViewer = (fn) => { for (const a of att.values()) fn(a); if (br) fn({ h: br, v: { wantCh: br.ch } }) }

  async function inject(f) {
    const rec = { f, at: Date.now(), undo: null, pending: null }
    if (ctx.recording) ctx.recording.sawFault = true
    if (isUp(f)) {
      const keys = f.ch === '*' ? ['*'] : f.many ? [...new Set([101, 102, f.ch])] : [f.ch]
      for (const k of keys) everFaulted.add(k === '*' ? 'all' : k)
      const ns = keys.map((k) => [k, provider.setFault(k, { type: f.type, ms: f.ms })])
      rec.undo = async () => { for (const [k, n] of ns) provider.removeFault(k, n) }
    } else if (isSide(f)) {
      const key = f.type.startsWith('epg') ? 'epg' : 'panel'
      const n = provider.setFault(key, { type: f.type })
      rec.undo = async () => provider.removeFault(key, n)
    } else if (f.type === 'kill_restart') {
      const pre = stack.ffmpegs().filter((p) => p.svc === stack.proc(f.svc)).map((p) => p.pid)
      rec.pending = (async () => {
        stack.kill9(f.svc); await stack.waitExit(f.svc, 5000); ctx.killedFf.push(...pre); ctx.killedSvc = true
        await sleep(f.downMs || 0)
        const ok = await stack.restart(f.svc)
        note(`kill -9 ${f.svc}; restarted healthy=${ok}; ffmpeg children at kill: ${pre.length}`)
        if (!ok) soft(`health:${f.svc}`, `${f.svc} did not come back healthy within 30 s after kill -9 + restart`)
      })()
      rec.undo = async () => { await rec.pending }
    } else if (f.type === 'sigstop') {
      // frozen for f.secs (3-8 s) whatever the hold: a process that is stopped for longer than a request bound cannot answer anyone, and that is the fault's doing
      stack.sigstop(f.svc); const t = setTimeout(() => stack.sigcont(f.svc), (f.secs || 5) * 1000)
      rec.undo = async () => { clearTimeout(t); stack.sigcont(f.svc) }
    } else if (f.type === 'ff_kill') {
      const ps = stack.ffmpegs(); for (const p of ps) { try { process.kill(p.pid, 'SIGKILL') } catch {} } note(`kill -9 ${ps.length} ffmpeg`)
      rec.undo = async () => {}
    } else if (/^ff_/.test(f.type)) {
      stack.ffMode(f.type === 'ff_die' ? 'die' : f.type === 'ff_hang' ? 'hang' : f.type === 'ff_slow' ? 'slow:' + (f.secs || 3) : 'dieafter:' + (f.secs || 2))
      rec.undo = async () => stack.ffMode('ok')
    } else throw new HarnessError('unknown v2 fault ' + f.type)
    active.set(f.id, rec)
    everyViewer((a) => { if (touches(f, chOf(a.v))) a.h.faultStarted && a.h.faultStarted() })
  }
  async function clear(id) {
    const rec = active.get(id); if (!rec) return
    await rec.undo()
    active.delete(id)
    const f = rec.f
    cleared.push({ f, from: rec.at, to: Date.now() })
    const label = f.svc ? `${f.type}:${f.svc}` : f.type
    const m = { id: f.id, type: label, ch: f.ch, moment: f.moment, conds: f.conds, heldMs: Date.now() - rec.at, recoveries: [] }
    metrics.faults.push(m)
    rec.metric = m
    everyViewer((a) => { if (touches(f, chOf(a.v))) a.h.faultCleared(label, true) })
  }
  const pendingViewers = () => { const out = []; everyViewer((a) => { if (a.h.S.pendingClear !== null) out.push(a) }); return out }
  const sample = () => { ctx.sampleDirs(); metrics.provider.peakConns = provider.peak.conns }

  // ---- steps -----------------------------------------------------------------
  try {
  for (let i = 0; i < plan.steps.length; i++) {
    const s = plan.steps[i]
    if ((s.op === 'fault' || s.op === 'clear' || s.op === 'recover') && !faults.has(s.id)) continue // dropped by the minimizer
    ctx.faultsActive = active.size > 0
    if (s.op === 'fault') { const f = faults.get(s.id); T(`fault#${f.id} ${f.svc ? f.type + ':' + f.svc : f.type}${f.ch ? ' ch=' + f.ch : ''}${f.many ? ' many' : ''} ${f.moment}${(f.conds || []).map((c) => '+' + c).join('')}`) } else T(`step ${i} ${Object.entries(s).map(([k, v]) => (k === 'op' ? v : `${k}=${Array.isArray(v) ? v.join('/') : v}`)).join(' ')}`)
    note(`step ${i} ${JSON.stringify(s)} activeFaults=${active.size}`)
    switch (s.op) {
      case 'attach': await attachLive(s.v, s.ch, s); break
      case 'zap': if (att.has(s.v)) await attachLive(s.v, s.ch, { ...s, role: att.get(s.v).role, isZap: true }); break
      case 'detach': if (s.v === 'b') { if (br) { metrics.viewers.push(await br.detach()); await br.leave(); await br.close(); br = null } } else await detach(s.v, s.how || 'stop'); break
      case 'hold': { const end = Date.now() + s.secs * 1000; while (Date.now() < end) { await sleep(Math.min(1000, end - Date.now())); sample() } break }
      case 'fault': await inject(faults.get(s.id)); break
      case 'clear': await clear(s.id); break
      case 'recover': { const end = Date.now() + s.secs * 1000; while (Date.now() < end && pendingViewers().some((a) => !a.h.provisional())) await sleep(250); break }
      case 'restart': {
        const svc = s.svc
        const pre = stack.ffmpegs().filter((p) => p.svc === stack.proc(svc)).map((p) => p.pid)
        const at = Date.now()
        stack.kill9(svc); await stack.waitExit(svc, 5000); ctx.killedFf.push(...pre); ctx.killedSvc = true
        const ok = await stack.restart(svc)
        if (!ok) soft(`health:${svc}`, `${svc} did not come back healthy within 30 s after kill -9 + restart`)
        const f = { type: 'kill_restart', svc, id: -1 }
        cleared.push({ f, from: at, to: Date.now() })
        metrics.faults.push({ id: null, type: `restart:${svc}`, moment: 'step', heldMs: Date.now() - at, recoveries: [] })
        everyViewer((a) => a.h.faultCleared(`restart:${svc}`, true))
        break
      }
      case 'race_start': {
        // several members ask for the same channel in the same instant
        if (s.dup) { const v = viewer(s.vs[0]); const rs = await Promise.all(Array.from({ length: s.dup }, () => ctx.req(v, 'POST', `/api/iptv/stream/live/${s.ch}/grant?client=avplayer`))); note(`dup grants: ${rs.map((r) => r.status).join(',')}`) }
        await Promise.all(s.vs.map((k) => attachLive(k, s.ch, { role: k === 0 ? 'main' : 'racer', optional: k !== 0 })))
        break
      }
      case 'twin': {
        if (!quietFor(s.ch)) break
        await attachLive('t', s.ch, { role: 'twin-tab', optional: true })
        await sleep(s.secs * 1000)
        await detach('t', s.vanish ? 'vanish' : 'stop')
        break
      }
      case 'overcap': {
        const v = viewer(s.v)
        const g = await ctx.liveGrant(v, s.ch)
        note(`over-cap grant: ${g.ok ? 'granted' : g.status + ' ' + g.body}`)
        const clean = g.ok || (g.status >= 400 && g.status !== 500 && g.status !== 502 && g.status !== 504 && /[{"]/.test(g.body || ''))
        verdict('cap-refusal-clean', clean, `a grant past the provider cap was answered ${g.status} ${g.body}`)
        if (g.ok) await ctx.liveStop(v); v.live = null
        break
      }
      case 'catalog_check': {
        const r = await ctx.req(ctx.viewers[0], 'GET', '/api/iptv/live?limit=50')
        const j = r.status === 200 ? ctx.J(r) : null
        const items = j && (j.items || (Array.isArray(j) ? j : null))
        verdict('catalog-survives-provider-outage', !!items && items.length >= 3, `after a provider outage at refresh time the channel list answers ${r.status} with ${items ? items.length : 'no'} channels (3 before)`)
        metrics.provider.apiRequests = provider.stats.apiRequests; metrics.provider.epgRequests = provider.stats.epgRequests || 0
        break
      }
      case 'vattach': await attachVod(s.v, s.movie, s.at, s); break
      case 'vseek': if (att.has(s.v)) await attachVod(s.v, s.movie, s.at, { isSeek: true }); break
      case 'br_open': case 'br_zap': {
        if (!br) br = await require('./browser').open2({ stack, ctx, note, soft, faultView: (ch) => faultView({ wantCh: ch }), VB })
        const quiet = quietFor(s.ch)
        const r = await br.tune(s.ch, quiet ? VB.TTFF : 8)
        if (r.ok) (s.op === 'br_zap' ? metrics.zaps : metrics.startups).push({ viewer: 'browser', ch: s.ch, ms: r.ms, underFault: !quiet })
        if (!r.ok && quiet) soft('player-plays', `the real web player did not show a moving picture within ${VB.TTFF} s of clicking channel ${s.ch} with no fault on it; ${r.detail}`)
        break
      }
      case 'settle': await settle(s); break
      case 'dvr_schedule': case 'dvr_expect_recording': case 'dvr_mid_check': await ctx.exec(s); break
      default: throw new HarnessError('unknown v2 step ' + s.op)
    }
    sample()
  }
  } finally { clearInterval(lagTimer); if (br) { try { await br.close() } catch {} } for (const a of att.values()) a.h.S.stop = true }

  async function settle(s) {
    for (const id of [...active.keys()]) { await clear(id); T(`clear fault#${id}`) }
    provider.clearFaults(); stack.ffMode('ok'); ctx.faultsActive = false
    T('heal')
    for (const svc of need) { stack.sigcont(svc); if (stack.procs[svc].exited) { note(`${svc} was down at heal; restarting`); await stack.restart(svc) } }
    for (const svc of need) { let ok = false; const end = Date.now() + 15000; while (Date.now() < end && !(ok = await stack.probe(svc, 3000))) await sleep(300); verdict(`health:${svc}`, ok, `${svc} did not answer health within 15 s after faults cleared`) }
    // 1. every viewer that was hit gets its full recovery bound
    for (;;) {
      const p = pendingViewers().filter((a) => Date.now() - a.h.S.pendingClear.at < a.h.overdueMs + 1000)
      if (!p.length) break
      await sleep(300); sample()
    }
    await Promise.all(bg)
    // 2. a strict stretch: nothing is excused any more
    const end = Date.now() + s.secs * 1000
    while (Date.now() < end) { await sleep(500); sample() }
    // 3. who is playing right now?
    const stuck = []
    for (const [k, a] of att) { const S = a.h.S; const fresh = S.lastNewSegAt && Date.now() - S.lastNewSegAt < (a.v.wantMovie !== undefined ? 60000 : 10000); if (!(S.firstFrameAt !== null && fresh)) stuck.push(`v${a.v.i}/${a.role} on ${chOf(a.v)}: firstFrame=${S.firstFrameAt !== null} lastSegmentAgeMs=${S.lastNewSegAt ? Date.now() - S.lastNewSegAt : null} manifest=${S.lastStatus} refusal=${S.noGrantReason || ''}`) }
    verdict('self-heal', stuck.length === 0, `${s.secs} s into the fault-free end of the run these attached viewers are not receiving new decodable segments: ${stuck.join(' ;; ')}`)
    // 4. the dead/unavailable mark: a member who was not watching asks for each channel we broke; the feed is back
    if (plan.kind !== 'vod') {
      const probe = viewer('p'); const bad = []
      for (const ch of [101, 102, 103]) {
        if (!(everFaulted.has(ch) || everFaulted.has('all'))) continue
        const g = await ctx.liveGrant(probe, ch)
        if (!g.ok && !CAPPY.test(`${g.status} ${g.body}`)) bad.push(`channel ${ch}: ${g.status} ${g.body}`)
        if (g.ok) await ctx.liveStop(probe)
        probe.live = null
      }
      verdict('dead-mark-clears', bad.length === 0, `at least ${VB.SUSTAIN + s.secs} s after the feed returned, a new viewer is still refused: ${bad.join(' ;; ')}`)
    }
    // 5. tuners and provider connections
    if (plan.kind !== 'vod') {
      // one tuner per (member, channel) that is being watched right now: the server does not share a tuner between members
      const want = new Set([...att.values()].map((a) => `${a.v.cookie.slice(-8)}:${a.v.wantCh}`)); if (br) want.add('browser:' + br.ch)
      const recOn = ctx.recording && Date.now() < ctx.recording.stop ? 1 : 0
      let n = 99; const tEnd = Date.now() + 20000
      while (Date.now() < tEnd) { n = stack.ffmpegs().filter((p) => p.svc === stack.proc('iptv')).length; if (n <= want.size + recOn) break; await sleep(500) }
      verdict('tuners-bounded', n <= want.size + recOn, `${n} ffmpeg alive for ${want.size} watching member/channel pair(s)${recOn ? ' + 1 recording' : ''}`)
      const cap = plan.params.maxConns || 2
      metrics.provider.peakConns = provider.peak.conns; metrics.provider.cap = cap
      verdict('provider-cap-respected', provider.peak.conns <= cap, `the provider saw ${provider.peak.conns} simultaneous connections; its account allows ${cap}`)
    }
    if (br) {
      const m = await br.detach(); metrics.viewers.push(m)
      for (const inv of BROWSER_INVS) T(`inv ${inv} ${raised.has(inv) ? 'FAIL' : 'PASS'}`)
      verdict('player-no-page-error', br.pageErrors.length === 0, JSON.stringify(br.pageErrors.slice(0, 3)))
      if (plan.params.end !== 'vanish') await br.leave()
      await br.close(); br = null
    }
    if (ctx.recording) { const k = plan.kind; plan.kind = 'dvr'; try { await ctx.tail(verdict) } finally { plan.kind = k } }
    // 6. freeze the viewers and write the verdicts
    for (const k of [...att.keys()]) {
      const a = att.get(k); att.delete(k)
      metrics.viewers.push(await a.h.detach()) // sessions stay open: teardown stops them or lets them vanish, as the plan says
    }
    for (const inv of VIEWER_INVS) T(`inv ${inv} ${raised.has(inv) ? 'FAIL' : 'PASS'}`)
    // directories of a kill -9ed process are never cleaned by anything (FINDINGS F2): do not sit out the long bound for them
    if (ctx.killedSvc && plan.params.end !== 'vanish' && !ctx.sawVanish) ctx.residualWaitMs = 8000
    for (const f of metrics.faults) f.recoveries = metrics.viewers.flatMap((m) => (m.recoveries || []).filter((r) => r.fault === f.type).map((r) => ({ viewer: m.viewer, ms: r.recoveredAfterMs, regrants: r.regrants })))
  }
}

module.exports = { body, VIEWER_INVS, BROWSER_INVS }
