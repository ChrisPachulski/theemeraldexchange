'use strict'
// Generator 2: seed -> plan, built so that the seed space is DENSE. Pure: no clock, no I/O.
//
// Every 200 consecutive seeds form one cycle that contains every cell of
//   upstream fault type (24) x live workload (5) x phase (6) = 720 cells
// by construction: the position of a seed inside its cycle decides the
// workload and which (fault, phase) pairs it carries; the seed's RNG decides
// everything else (channels, hold lengths, delays, extras). A second cycle
// rotates the assignment, so seeds 201..400 hit each cell with other partners.
const { rng } = require('./rng')
const { UPSTREAM } = require('./scenario')

const UP2 = [...UPSTREAM, 'pts_storm', 'drift', 'dup_pkts', 'reorder', 'av_diverge', 'degrade', 'params_change', 'slow_ok']
const LIVE_W = ['live_watch', 'zap', 'concurrent', 'dvr', 'browser_live']
const MOMENTS = ['startup', 'steady', 'zap', 'recovery']
const CONDS = ['second_viewer', 'after_restart']
const PHASES = [...MOMENTS, ...CONDS]
const VOD_F = ['kill_restart:transcoder', 'kill_restart:mediacore', 'kill_restart:gateway', 'sigstop:transcoder', 'sigstop:gateway', 'ff_kill', 'ff_die', 'ff_hang', 'ff_slow', 'ff_dieafter']
const OPS = ['gw_restart', 'iptv_restart_dvr', 'panel_refresh', 'epg_refresh', 'cap', 'race', 'ff_live', 'gw_sigstop', 'iptv_sigstop', 'panel_slow_refresh', 'twin_tabs', 'many_fail']
const CYCLE = 200
const PER_W = 34 // seeds per live workload per cycle: 5 x 34 = 170; then 18 vod + 12 ops
// the feed does not come back by itself after these clear (the open connection keeps the new codec), see README
const NOT_TRANSIENT = new Set([])

/** The (fault, moment, conds) slots of live-workload seed number j (0..33) in cycle c. */
function slotsFor(j, c, w) {
  const out = []
  for (const idx of [j, j + PER_W, j + 2 * PER_W]) {
    if (idx >= UP2.length * MOMENTS.length) continue
    const m = Math.floor(idx / UP2.length)
    const f = (idx + c * 7 + w * 5) % UP2.length // which fault sits at this place rotates with cycle and workload
    const conds = []
    if ((f + c) % 4 === m) conds.push('second_viewer')
    if ((f + c + 1 + (f >> 2)) % 4 === m) conds.push('after_restart')
    out.push({ type: UP2[f], moment: MOMENTS[m], conds })
  }
  return out
}

function plan2(seed, opts = {}) {
  const r = rng(seed ^ 0x5eed2)
  const long = !!opts.long
  const pos = ((seed - 1) % CYCLE + CYCLE) % CYCLE
  const cyc = Math.floor((seed - 1) / CYCLE)
  let kind; let j = 0; let sub = null
  if (pos < 170) { kind = LIVE_W[pos % 5]; j = Math.floor(pos / 5) } else if (pos < 188) { kind = 'vod'; j = pos - 170 } else { kind = 'ops'; j = pos - 188; sub = OPS[(j + cyc) % OPS.length] }
  if (opts.kind) { kind = opts.kind; if (kind === 'ops') sub = OPS[(j + cyc) % OPS.length] }
  const p = { gen: 2, seed, kind, profile: long ? 'long' : 'default', params: {}, steps: [], faults: [] }
  if (sub) p.params.sub = sub
  const S = (op, a = {}) => p.steps.push({ op, ...a })
  let fid = 0
  const F = (f) => { const id = fid++; p.faults.push({ id, ...f }); return id }
  const holdSecs = () => (long ? r.int(20, 90) : r.chance(0.06) ? r.int(20, 30) : r.int(2, 5))
  const gap = () => (long ? r.int(25, 60) : 0)
  p.params.end = r.chance(0.04) ? 'vanish' : 'stop'
  p.params.maxConns = 4

  if (kind === 'vod') {
    const movie = r.pick([0, 1]); p.params.movie = movie
    // two (fault, moment) pairs per seed: 10 faults x 4 moments = 40 pairs over 18 seeds (+ the next cycle rotates)
    const pairs = [j, j + 18, j + 36].filter((x) => x < 40 || long).map((x) => { const y = (x + cyc * 11) % 40; return { type: VOD_F[y % 10], moment: ['startup', 'steady', 'zap', 'recovery'][Math.floor(y / 10)], conds: [(y % 3 === 0 ? 'second_viewer' : null), (y % 4 === 1 ? 'after_restart' : null)].filter(Boolean) } })
      .sort((a, b) => MOMENTS.indexOf(a.moment) - MOMENTS.indexOf(b.moment)).slice(0, long ? 3 : 2)
    let attached = false; let prevFault = false
    const mk = (s) => { const [t, svc] = s.type.split(':'); const base = { type: t, moment: s.moment, conds: s.conds, w: 'vod' }; return t === 'kill_restart' ? { ...base, svc, downMs: r.pick([0, 500, 2000]) } : t === 'sigstop' ? { ...base, svc, secs: r.int(3, 6) } : t === 'ff_slow' ? { ...base, secs: r.int(2, 6) } : t === 'ff_dieafter' ? { ...base, secs: r.int(1, 4) } : base }
    for (const s of pairs) {
      if (s.conds.includes('second_viewer')) S('vattach', { v: 1, movie: 1 - movie, at: 0, optional: true })
      if (s.conds.includes('after_restart')) S('restart', { svc: 'transcoder' })
      const f = mk(s)
      if (s.moment === 'startup') {
        if (attached) S('detach', { v: 0 })
        const id = F(f); S('fault', { id }); S('vattach', { v: 0, movie, at: 0 }); S('hold', { secs: holdSecs() }); S('clear', { id }); S('recover', { id, secs: 20 }); attached = true
      } else {
        if (!attached) { S('vattach', { v: 0, movie, at: 0 }); attached = true; S('hold', { secs: 4 }) }
        if (s.moment === 'recovery' && !prevFault) { const pid = F({ type: 'ff_kill', moment: 'steady', conds: [], w: 'vod', primer: true }); S('fault', { id: pid }); S('hold', { secs: 3 }); S('clear', { id: pid }); S('hold', { secs: 1 }) }
        const id = F(f); S('fault', { id })
        if (s.moment === 'zap') S('vseek', { v: 0, movie, at: r.int(30, 400) })
        S('hold', { secs: holdSecs() }); S('clear', { id })
        if (s.moment !== 'recovery') S('recover', { id, secs: 20 })
      }
      prevFault = true
      if (gap()) S('hold', { secs: gap() })
    }
    if (r.chance(0.3)) S('vseek', { v: 0, movie, at: r.int(30, 500) })
    S('settle', { secs: long ? 60 : 8 })
    return p
  }

  if (kind === 'ops') return opsPlan(p, r, S, F, sub, long)

  // ---- live workloads --------------------------------------------------------
  const w = LIVE_W.indexOf(kind)
  const slots = slotsFor(j, cyc, w)
  if (long) { // the long profile walks through more of the table in one sitting
    for (let k = 1; k <= 2; k++) for (const s of slotsFor((j + 11 * k) % PER_W, cyc, w)) if (s.moment !== 'startup') slots.push(s)
    slots.sort((a, b) => (a.moment === 'startup' ? -1 : 0) - (b.moment === 'startup' ? -1 : 0))
  }
  const main = kind === 'browser_live' ? 'b' : 0 // 'b' = the Chromium viewer
  let second0 = false
  let cur = r.pick([101, 102]); const other = (c) => (c === 101 ? 102 : 101)
  p.params.channel = cur
  const by = kind === 'concurrent' ? null : 1 // bystander member on 103, attached for the whole run
  const att = (v, ch, a = {}) => (v === 'b' ? S('br_open', { ch, ...a }) : S('attach', { v, ch, ...a }))
  const zapTo = (v, ch, a = {}) => (v === 'b' ? S('br_zap', { ch, ...a }) : S('zap', { v, ch, ...a }))
  if (kind === 'concurrent') cur = 101
  const dest = (c) => (kind === 'concurrent' ? (c === 101 ? 103 : 101) : other(c)) // where a channel change goes; in `concurrent` 102 belongs to the neighbour
  if (by !== null) S('attach', { v: 1, ch: 103, role: 'bystander', optional: true, nowait: true })
  if (kind === 'concurrent') { S('attach', { v: 1, ch: 102, role: 'neighbour', nowait: true }) }
  // a second member on the faulted channel is attached from the start (on the channel of the first slot that needs one), so it is playing when the fault lands
  { let c = cur; for (const s of slots) { const ch = s.moment === 'zap' ? dest(c) : c; if (s.conds.includes('second_viewer')) { S('attach', { v: 2, ch, role: 'second', optional: true, nowait: true }); second0 = ch; break } c = ch } }
  let rec = null
  if (kind === 'dvr') { rec = { len: long ? 420 : 42 }; p.params.len = rec.len }
  let attached = false; let second = second0; let prevFault = false
  const start = (underFault) => {
    if (kind === 'dvr' && !p.steps.some((s) => s.op === 'dvr_schedule')) S('dvr_schedule', { ch: cur, startIn: 2, len: rec.len })
    if (!attached) {
      if (!underFault && kind !== 'browser_live' && r.chance(0.15)) S('race_start', { vs: [0, 2], ch: cur })
      else att(main, cur)
      attached = true
    }
  }
  for (let k = 0; k < slots.length; k++) {
    const s = slots[k]
    const f = { type: s.type, moment: s.moment, conds: s.conds, w: kind }
    if (s.type === 'slow_ok') f.ms = r.int(3000, 8000)
    if (r.chance(0.1) && kind !== 'dvr' && kind !== 'concurrent') f.many = true // every faultable channel fails at once
    const leave = second || s.conds.includes('second_viewer') ? r.chance(0.2) : false
    if (s.moment !== 'startup') { start(false); if (k === 0 || !prevFault) S('hold', { secs: 4 }) }
    if (s.moment === 'zap') { f.ch = dest(cur) } else f.ch = cur
    if (s.conds.includes('second_viewer') && !second) { S('attach', { v: 2, ch: f.ch, role: 'second', optional: true }); second = f.ch }
    else if (s.conds.includes('second_viewer') && second !== f.ch) { S('zap', { v: 2, ch: f.ch, optional: true }); second = f.ch }
    if (s.moment === 'recovery' && !prevFault) { const pid = F({ type: r.pick(['reset', 'stall', 'http5xx']), ch: cur, moment: 'steady', conds: [], w: kind, primer: true }); S('fault', { id: pid }); S('hold', { secs: 4 }); S('clear', { id: pid }); S('hold', { secs: r.int(1, 2) }) }
    if (s.conds.includes('after_restart')) S('restart', { svc: 'iptv' })
    const id = F(f)
    S('fault', { id })
    if (leave) { S('detach', { v: 2, how: 'stop' }); second = false; f.leaveAtFault = true }
    if (s.moment === 'startup') { if (attached) { S('detach', { v: main }); attached = false } start(true) }
    if (s.moment === 'zap') { zapTo(main, f.ch); cur = f.ch }
    S('hold', { secs: holdSecs() })
    S('clear', { id })
    if (slots[k + 1] && slots[k + 1].moment === 'recovery') S('hold', { secs: r.int(1, 2) }) // the next fault lands while this one is still being recovered from
    else S('recover', { id, secs: 20 })
    prevFault = true
    if (kind === 'zap' && r.chance(0.6)) { // the workload itself: hops, some without waiting
      const n = r.int(1, 2)
      for (let h = 0; h < n; h++) { cur = dest(cur); zapTo(main, cur, r.chance(0.3) ? { nowait: true } : {}) ; S('hold', { secs: r.int(1, 3) }) }
    }
    if (r.chance(0.1) && kind !== 'browser_live') { S('twin', { v: 0, ch: cur, secs: 6 }) }
    if (gap()) S('hold', { secs: gap() })
  }
  start(false)
  if (kind === 'dvr') { S('dvr_mid_check', {}) }
  p.params.last = cur
  S('settle', { secs: long ? 60 : 8 })
  return p
}

/** Wider scope: restarts with sessions attached, provider outages at refresh time, caps, races. */
function opsPlan(p, r, S, F, sub, long) {
  const ch = r.pick([101, 102]); p.params.channel = ch; p.params.last = ch
  const hold = () => (long ? r.int(20, 90) : r.int(4, 8))
  const meta = { moment: 'steady', conds: [], w: 'ops' }
  const base = () => { S('attach', { v: 1, ch: 103, role: 'bystander', optional: true, nowait: true }); S('attach', { v: 0, ch }); S('hold', { secs: 4 }) }
  if (sub === 'gw_restart' || sub === 'gw_sigstop' || sub === 'iptv_sigstop' || sub === 'ff_live') {
    S('attach', { v: 2, ch, role: 'second', optional: true, nowait: true }); base()
    const f = sub === 'gw_restart' ? { type: 'kill_restart', svc: 'gateway', downMs: r.pick([0, 500, 2000]) } : sub === 'gw_sigstop' ? { type: 'sigstop', svc: 'gateway', secs: r.int(3, 8) }
      : sub === 'iptv_sigstop' ? { type: 'sigstop', svc: 'iptv', secs: r.int(3, 8) } : { type: r.pick(['ff_kill', 'ff_dieafter', 'ff_hang', 'ff_die']), secs: 2 }
    const id = F({ ...f, ...meta, conds: ['second_viewer'] }); S('fault', { id }); S('hold', { secs: f.type === 'ff_kill' ? 2 : hold() }); S('clear', { id }); S('recover', { id, secs: 25 })
  } else if (sub === 'iptv_restart_dvr') {
    p.params.len = long ? 300 : 55
    S('dvr_schedule', { ch, startIn: 2, len: p.params.len }); S('attach', { v: 2, ch: 103, role: 'second', optional: true, nowait: true }); S('attach', { v: 0, ch: r.pick([ch, 103]) }); S('hold', { secs: 4 }); S('dvr_expect_recording', {})
    const id = F({ type: 'kill_restart', svc: r.pick(['iptv', 'iptv', 'gateway']), downMs: r.pick([0, 500, 2000]), ...meta, conds: ['second_viewer'] }); S('fault', { id }); S('hold', { secs: 3 }); S('clear', { id }); S('recover', { id, secs: 25 }); S('dvr_mid_check', {})
    p.kindTail = 'dvr'
  } else if (sub === 'panel_refresh' || sub === 'epg_refresh' || sub === 'panel_slow_refresh') {
    p.params.syncCron = '*/15 * * * * *' // the catalog + guide refresh fires every 15 s, so the outage below always spans one
    base()
    const t = sub === 'epg_refresh' ? r.pick(['epg_5xx', 'epg_hang', 'epg_garbage']) : sub === 'panel_slow_refresh' ? 'panel_slow' : r.pick(['panel_5xx', 'panel_hang', 'panel_garbage', 'panel_empty'])
    const id = F({ type: t, ...meta, moment: 'refresh' }); S('fault', { id }); S('hold', { secs: long ? r.int(40, 90) : 20 }); S('zap', { v: 0, ch: ch === 101 ? 102 : 101 }); S('hold', { secs: 4 }); S('clear', { id }); S('hold', { secs: 17 }); S('catalog_check', {})
    p.params.last = ch === 101 ? 102 : 101
  } else if (sub === 'cap') {
    p.params.maxConns = 2
    S('attach', { v: 0, ch: 101 }); S('attach', { v: 1, ch: 102 }); S('hold', { secs: 3 }); S('overcap', { v: 2, ch: 103 }); S('hold', { secs: 3 }); S('detach', { v: 1, how: 'stop' }); S('attach', { v: 2, ch: 103, role: 'after-cap' }); S('hold', { secs: 4 })
    p.params.last = 101; p.params.channel = 101
  } else if (sub === 'race') {
    S('race_start', { vs: [0, 1, 2], ch }); S('hold', { secs: 6 }); S('detach', { v: 1, how: 'stop' }); S('hold', { secs: 4 }); S('race_start', { vs: [1], ch, dup: r.int(3, 5) }); S('hold', { secs: 4 })
  } else if (sub === 'twin_tabs') {
    base(); S('twin', { v: 0, ch, secs: 8 }); S('hold', { secs: 4 }); S('twin', { v: 0, ch, secs: 3, vanish: true }); S('hold', { secs: 4 })
  } else if (sub === 'many_fail') {
    S('attach', { v: 1, ch: 102, nowait: true }); S('attach', { v: 2, ch: 103, role: 'second', optional: true, nowait: true }); S('attach', { v: 0, ch: 101 }); S('hold', { secs: 4 })
    const id = F({ type: r.pick(['http5xx', 'stall', 'reset', 'http404']), ch: '*', many: true, ...meta }); S('fault', { id }); S('hold', { secs: long ? r.int(30, 90) : r.int(8, 20) }); S('clear', { id }); S('recover', { id, secs: 25 })
    p.params.last = 101; p.params.channel = 101; p.params.noBystander = true
  }
  S('settle', { secs: long ? 60 : 8 })
  return p
}

function heldSecs(plan, id) {
  const a = plan.steps.findIndex((s) => s.op === 'fault' && s.id === id); const b = plan.steps.findIndex((s) => s.op === 'clear' && s.id === id)
  return a < 0 ? 0 : plan.steps.slice(a, b < 0 ? undefined : b).reduce((n, s) => n + (s.op === 'hold' ? s.secs : 0), 0)
}

/** Phase tags of every fault of a plan, for the coverage table. Works for both generators. */
function cellsOf(plan) {
  const out = []
  if (plan.gen === 2) {
    for (const f of plan.faults) {
      const t = f.svc ? `${f.type}:${f.svc}` : f.type
      for (const ph of [f.moment, ...(f.conds || [])]) out.push({ fault: t, workload: plan.kind === 'ops' ? `ops` : plan.kind, phase: ph, long: heldSecs(plan, f.id) >= 20, id: f.id })
    }
    return out
  }
  // generator 1: a fault is bound to a step index; classify by what that step does
  const steps = plan.steps
  const firstStart = steps.findIndex((s) => /^(start|vod_start|br_open|dvr_schedule)$/.test(s.op))
  const sorted = plan.faults.slice().sort((a, b) => a.at - b.at)
  for (const f of sorted) {
    const st = steps[f.at] || {}
    const t = f.svc ? `${f.type}:${f.svc}` : f.type
    let moment = 'steady'
    if (f.at === firstStart || (f.at === 0)) moment = 'startup'
    else if (/^(start|start_nowait|vod_seek|vod_seek_spam)$/.test(st.op)) moment = plan.kind === 'zap' || plan.kind === 'vod' ? 'zap' : 'startup'
    const phases = [moment]
    // "during recovery": another fault of this plan cleared at most one step earlier
    if (sorted.some((g) => g !== f && g.at < f.at && g.at + (g.hold || 1) >= f.at - 1 && g.at + (g.hold || 1) <= f.at)) phases.push('recovery')
    if (sorted.some((g) => g !== f && g.type === 'kill_restart' && (g.at === f.at - 1))) phases.push('after_restart')
    // generator 1 never attaches a second viewer to the faulted channel (its `concurrent` kind uses different channels)
    for (const ph of phases) out.push({ fault: t, workload: plan.kind, phase: ph, long: false })
  }
  return out
}

module.exports = { plan2, cellsOf, UP2, LIVE_W, PHASES, VOD_F, OPS, CYCLE }
