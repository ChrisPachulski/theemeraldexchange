'use strict'
// seed -> plan. Pure: no clock, no I/O. The plan (workload steps + fault
// schedule bound to step indexes) is the whole input of a run.
const { rng } = require('./rng')

const KINDS = [
  ['live_watch', 26], ['zap', 14], ['concurrent', 12], ['vod', 24], ['dvr', 8], ['browser_live', 10], ['live_disk', 6],
]
const UPSTREAM = ['http5xx', 'reset', 'stall', 'trickle', 'pts_back', 'pts_fwd', 'ts_wrap', 'discontinuity', 'no_audio',
  'codec_change', 'playlist_stale', 'hls_upstream', 'redirect', 'wrong_ct', 'eof', 'http404']
const FF = ['ff_kill', 'ff_die', 'ff_hang', 'ff_slow', 'ff_dieafter']

function weighted(r, table) {
  const total = table.reduce((a, [, w]) => a + w, 0)
  let x = r.next() * total
  for (const [k, w] of table) { if ((x -= w) < 0) return k }
  return table[table.length - 1][0]
}

function plan(seed, opts = {}) {
  const r = rng(seed)
  let kind = weighted(r, KINDS)
  if (opts.kind) kind = opts.kind
  const p = { seed, kind, params: {}, steps: [], faults: [] }
  const S = (op, a = {}) => p.steps.push({ op, ...a })
  const live = kind !== 'vod'
  const svcs = live ? ['iptv', 'gateway'] : ['transcoder', 'mediacore', 'gateway']
  const ch = r.pick([101, 102])
  p.params.channel = ch
  p.params.end = r.next() < (kind === 'vod' ? 0.35 : 0.15) ? 'vanish' : 'stop'
  p.params.feedCheck = live && r.chance(0.25)

  if (kind === 'live_watch' || kind === 'live_disk') {
    S('start', { v: 0, ch }); S('watch', { v: 0, n: 3 })
    const c = r.pick(['none', 'dup_start', 'storm', 'restart_client'])
    if (c === 'dup_start') S('dup_start', { v: 0, ch, n: r.int(3, 6) })
    else if (c === 'storm') S('storm', { v: 0, ch, n: r.int(4, 8) })
    else if (c === 'restart_client') { S('stop', { v: 0 }); S('start', { v: 0, ch }) }
    S('watch', { v: 0, n: 4 }); S('watch', { v: 0, n: 4 }); S('watch', { v: 0, n: 4 }); S('watch', { v: 0, n: 3 })
    if (kind === 'live_disk') p.params.disk = { dir: 'remux', sizeKb: 6144 }
  } else if (kind === 'zap') {
    const n = r.int(4, 7)
    let cur = ch
    S('start', { v: 0, ch: cur }); S('watch', { v: 0, n: 2 })
    for (let i = 0; i < n; i++) {
      cur = r.pick([101, 102, 103].filter((c) => c !== cur))
      S(r.chance(0.3) ? 'start_nowait' : 'start', { v: 0, ch: cur }); S('watch', { v: 0, n: r.int(1, 2) })
    }
    p.params.last = cur
  } else if (kind === 'concurrent') {
    S('start', { v: 0, ch: 101 }); S('start', { v: 1, ch: 102 }); S('watch', { v: 0, n: 2 }); S('watch', { v: 1, n: 2 })
    S('start_over_cap', { v: 2, ch: 103 }); S('watch', { v: 0, n: 2 }); S('watch', { v: 1, n: 2 })
    if (r.chance(0.5)) S('dup_start', { v: 1, ch: 102, n: r.int(2, 4) })
    S('watch', { v: 0, n: 2 }); S('watch', { v: 1, n: 2 })
  } else if (kind === 'vod') {
    const movie = r.pick([0, 1]); p.params.movie = movie
    S('vod_start', { v: 0, movie, at: 0 }); S('vod_fetch', { v: 0, n: 3 })
    S('vod_seek', { v: 0, movie, at: r.int(10, 70) }); S('vod_fetch', { v: 0, n: 2 })
    const c = r.pick(['seek_spam', 'dup_start', 'none', 'two_viewers'])
    if (c === 'seek_spam') S('vod_seek_spam', { v: 0, movie, n: r.int(4, 8), ats: Array.from({ length: 8 }, () => r.int(0, 80)) })
    else if (c === 'dup_start') S('vod_dup_start', { v: 0, movie, n: r.int(3, 5) })
    else if (c === 'two_viewers') { S('vod_start', { v: 1, movie: 1 - movie, at: 0 }); S('vod_fetch', { v: 1, n: 2 }) }
    S('vod_fetch', { v: 0, n: 2 }); S('vod_fetch', { v: 0, n: 2 })
    if (r.chance(0.2)) p.params.disk = { dir: 'scratch', sizeKb: 24576 }
  } else if (kind === 'dvr') {
    const len = r.int(40, 55)
    p.params.len = len
    S('dvr_schedule', { ch, startIn: 2, len }); S('wait', { secs: 14 }); S('dvr_expect_recording', {})
    S('wait', { secs: 6 }); S('dvr_mid_check', {}); S('wait', { secs: 6 }); S('dvr_mid_check', {})
    if (r.chance(0.4)) { S('start', { v: 0, ch: 103 }); S('watch', { v: 0, n: 2 }) }
  } else if (kind === 'browser_live') {
    S('br_open', { ch }); S('br_watch', { secs: 4 }); S('br_watch', { secs: 4 }); S('br_watch', { secs: 4 })
  }

  // ---- fault schedule -------------------------------------------------------
  const nFaults = weighted(r, [[0, 10], [1, 45], [2, 30], [3, 15]])
  const body = p.steps.length
  for (let i = 0; i < nFaults; i++) {
    const at = r.int(kind === 'dvr' ? 1 : 0, body - 1)
    const fam = weighted(r, kind === 'vod'
      ? [['svc', 45], ['ff', 40], ['disk', p.params.disk ? 25 : 0]]
      : kind === 'browser_live' ? [['upstream', 60], ['svc', 30], ['ff', 10]]
        : [['upstream', 45], ['svc', 28], ['ff', 20], ['disk', p.params.disk ? 30 : 0], ['panel', 4]])
    const hold = r.int(1, 3) // persistent faults clear after this many steps
    const delayMs = r.int(0, 1500)
    let f
    if (fam === 'svc') {
      const svc = r.pick(svcs)
      f = r.chance(0.6) ? { type: 'kill_restart', svc, delayMs, downMs: r.pick([0, 500, 2000]) }
        : { type: 'sigstop', svc, delayMs, secs: r.int(2, 6) }
    } else if (fam === 'ff') {
      const t = r.pick(FF)
      f = t === 'ff_kill' ? { type: t, delayMs } : t === 'ff_slow' ? { type: t, secs: r.int(2, 6), hold }
        : t === 'ff_dieafter' ? { type: t, secs: r.int(1, 4), hold } : { type: t, hold }
    } else if (fam === 'disk') f = { type: 'disk_fill', hold }
    else if (fam === 'panel') f = { type: 'panel_5xx', hold }
    else {
      let t = r.pick(UPSTREAM)
      if (t === 'eof' && p.faults.some((x) => x.type === 'eof')) t = 'reset' // two fast EOFs = dead channel by design
      // 103 is the bystander: never faulted, so it must always stay playable.
      const target = kind === 'zap' || kind === 'concurrent' ? r.pick([101, 102]) : ch
      f = { type: t, ch: target, hold }
    }
    p.faults.push({ id: i, at, ...f })
  }
  p.faults.sort((a, b) => a.at - b.at || a.id - b.id)
  return p
}

module.exports = { plan, KINDS, UPSTREAM }
