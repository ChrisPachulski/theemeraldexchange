'use strict'
// Fake Xtream provider: account/catalog JSON, an empty XMLTV feed, and a
// continuous live MPEG-TS feed per channel. The feed is a real ffmpeg-encoded
// clip looped forever with PTS/DTS/PCR and continuity counters restamped in
// JS, which is also where the feed faults are injected.
const http = require('http')
const fs = require('fs')
const path = require('path')

const TS = 188
const WRAP = 2 ** 33

function readPts(b, o) {
  return ((b[o] >> 1) & 7) * 2 ** 30 + (((b[o + 1] << 7) | (b[o + 2] >> 1)) & 0x7fff) * 2 ** 15 +
    (((b[o + 3] << 7) | (b[o + 4] >> 1)) & 0x7fff)
}
function writePts(b, o, v) {
  const hi = Math.floor(v / 2 ** 30) & 7
  const mid = Math.floor(v / 2 ** 15) & 0x7fff
  const lo = v & 0x7fff
  b[o] = (b[o] & 0xf1) | (hi << 1)
  b[o + 1] = mid >> 7
  b[o + 2] = ((mid & 0x7f) << 1) | 1
  b[o + 3] = lo >> 7
  b[o + 4] = ((lo & 0x7f) << 1) | 1
}
const mod = (v) => ((v % WRAP) + WRAP) % WRAP

/** Index a clip once: packet offsets, audio PIDs. */
function loadClip(file) {
  const buf = fs.readFileSync(file)
  const n = Math.floor(buf.length / TS)
  const audio = new Set()
  const pids = new Uint16Array(n)
  for (let i = 0; i < n; i++) {
    pids[i] = ((buf[i * TS + 1] & 0x1f) << 8) | buf[i * TS + 2]
    const o = i * TS
    if (buf[o] !== 0x47) throw new Error('clip not TS-aligned: ' + file)
    if (!(buf[o + 1] & 0x40)) continue
    const afc = (buf[o + 3] >> 4) & 3
    let p = o + 4
    if (afc & 2) p += 1 + buf[o + 4]
    if (!(afc & 1) || p + 9 >= o + TS) continue
    if (buf[p] === 0 && buf[p + 1] === 0 && buf[p + 2] === 1 && buf[p + 3] >= 0xc0 && buf[p + 3] <= 0xdf) {
      audio.add(((buf[o + 1] & 0x1f) << 8) | buf[o + 2])
    }
  }
  const audioAt = new Uint8Array(n)
  for (let i = 0; i < n; i++) audioAt[i] = audio.has(pids[i]) ? 1 : 0
  return { buf, n, audio, audioAt }
}

/** Copy packet i of clip, shifted by `offset` ticks, with rewritten continuity. */
function stamp(clip, i, offset, cc, breakCc) {
  const pkt = Buffer.from(clip.buf.subarray(i * TS, i * TS + TS))
  const pid = ((pkt[1] & 0x1f) << 8) | pkt[2]
  const afc = (pkt[3] >> 4) & 3
  if (afc & 1) {
    let c = cc.get(pid)
    c = c === undefined ? pkt[3] & 0xf : (c + 1) & 0xf
    if (breakCc) c = (c + 7) & 0xf
    cc.set(pid, c)
    pkt[3] = (pkt[3] & 0xf0) | c
  }
  let p = 4
  if (afc & 2) {
    const len = pkt[4]
    if (len > 0 && (pkt[5] & 0x10) && len >= 7) {
      // PCR: 33-bit base, 6 reserved, 9-bit extension
      const base = pkt[6] * 2 ** 25 + pkt[7] * 2 ** 17 + pkt[8] * 2 ** 9 + pkt[9] * 2 + (pkt[10] >> 7)
      const v = mod(base + offset)
      pkt[6] = Math.floor(v / 2 ** 25) & 0xff
      pkt[7] = Math.floor(v / 2 ** 17) & 0xff
      pkt[8] = Math.floor(v / 2 ** 9) & 0xff
      pkt[9] = Math.floor(v / 2) & 0xff
      pkt[10] = ((v & 1) << 7) | (pkt[10] & 0x7f)
    }
    p = 5 + len
  }
  if ((pkt[1] & 0x40) && (afc & 1) && p + 14 < TS && pkt[p] === 0 && pkt[p + 1] === 0 && pkt[p + 2] === 1) {
    const sid = pkt[p + 3]
    if ((sid >= 0xc0 && sid <= 0xef) || sid === 0xbd) {
      const flags = pkt[p + 7] >> 6
      if (flags & 2) writePts(pkt, p + 9, mod(readPts(pkt, p + 9) + offset))
      if (flags === 3) writePts(pkt, p + 14, mod(readPts(pkt, p + 14) + offset))
    }
  }
  return { pkt, pid }
}

function startProvider(fx, opts = {}) {
  const maxConns = String(opts.maxConns || 2)
  const peak = { conns: 0 }
  const clips = { A: loadClip(fx.clipA), B: loadClip(fx.clipB), C: fx.clipC && fs.existsSync(fx.clipC) ? loadClip(fx.clipC) : null }
  const clipTicks = Math.round(fx.clipSecs * 90000)
  const t0 = Date.now()
  const CHANNELS = [
    { stream_id: 101, num: 1, name: 'SIM One' },
    { stream_id: 102, num: 2, name: 'SIM Two' },
    { stream_id: 103, num: 3, name: 'SIM Three' },
  ]
  // faults: Map<channelKey ('*' or id), {type, ...}>
  const faults = new Map()
  const conns = new Set()
  const stats = { liveRequests: {}, apiRequests: 0 }
  const hlsSegs = fs.readdirSync(fx.hlsDir).filter((f) => /^s\d+\.ts$/.test(f)).length
  let hlsFrozenAt = null

  const faultFor = (id) => faults.get(String(id)) || faults.get('*') || null
  // v2: a channel can also carry "sticky" parameters that outlive a fault (the feed came back different).
  const sticky = new Map()

  function serveLive(req, res, id) {
    stats.liveRequests[id] = (stats.liveRequests[id] || 0) + 1
    const f = faultFor(id)
    const kind = f && f.type
    if (kind === 'http5xx') { res.writeHead(f.status || 503); return res.end('upstream unavailable') }
    if (kind === 'http404') { res.writeHead(404); return res.end() }
    if (kind === 'redirect' && !req.url.includes('r=1')) {
      res.writeHead(302, { location: req.url + (req.url.includes('?') ? '&' : '?') + 'r=1' }); return res.end()
    }
    if (kind === 'hls_upstream' || kind === 'playlist_stale') {
      res.writeHead(302, { location: `/hls/${id}/index.m3u8` }); return res.end()
    }
    if (kind === 'slow_ok' && !req.simDelayed) { req.simDelayed = true; return void setTimeout(() => { if (!res.destroyed) serveLive(req, res, id) }, f.ms || 4000) }
    res.writeHead(200, { 'content-type': kind === 'wrong_ct' ? 'text/html' : 'video/mp2t' })
    const st = {
      id, res, clip: sticky.get(String(id)) === 'C' && clips.C ? clips.C : clips.A, i: 0, aOff: 0, held: null, t0f: null, cc: new Map(), sent: 0, started: Date.now(),
      // a live feed's clock keeps running between connections
      offset: Math.round(((Date.now() - t0) / 1000) * 90000) + 900000,
      resetAfter: null, done: false, stormLeft: 0, applied: new Set(),
    }
    conns.add(st)
    peak.conns = Math.max(peak.conns, conns.size)
    const rate = () => st.clip.buf.length / fx.clipSecs // bytes/sec, realtime
    const tick = () => {
      if (st.done) return
      const f = faultFor(id)
      const k = f && f.type
      // one-shot faults applied once per (connection, fault instance)
      if (f && !st.applied.has(f.nonce)) {
        if (k === 'pts_fwd') { st.offset += (f.secs || 7200) * 90000; st.applied.add(f.nonce) }
        if (k === 'pts_back') { st.offset -= (f.secs || 30) * 90000; st.applied.add(f.nonce) }
        if (k === 'ts_wrap') {
          // place the current timestamp ~2 s before the 33-bit wrap
          const cur = mod(st.offset + (st.i / st.clip.n) * clipTicks)
          st.offset += WRAP - cur - 2 * 90000; st.applied.add(f.nonce)
        }
        if (k === 'discontinuity') { st.stormLeft = f.count || 40; st.applied.add(f.nonce) }
        if (k === 'reset') { st.resetAfter = st.sent + 20000; st.applied.add(f.nonce) }
        if (k === 'eof') {
          // once per fault, not per connection: a feed that EOFs on every dial is a dead channel
          // by the server's own definition (2 fast clean EOFs => tagged dead for 10 minutes).
          st.applied.add(f.nonce)
          if (!f.fired) { f.fired = true; return finish(() => res.end()) }
        }
        if (k === 'codec_change') { st.clip = clips.B; st.i = 0; st.cc = new Map(); st.applied.add(f.nonce) }
        // v2 faults
        if (k === 'params_change' && clips.C) { sticky.set(String(id), 'C'); st.applied.add(f.nonce); return finish(() => res.end()) } // feed drops, comes back 640x360 / other GOP
        if (k === 'pts_storm' || k === 'degrade' || k === 'drift' || k === 'av_diverge') { st.applied.add(f.nonce); st.t0f = Date.now(); st.stormN = 0 }
      }
      if (k === 'pts_storm' && st.t0f !== null) {
        // repeated jumps for as long as the fault is held: back 20 s, forward 5 min, a wrap, in turn, every 1.5 s
        const n = Math.floor((Date.now() - st.t0f) / 1500)
        while (st.stormN < n) {
          const m = st.stormN++ % 3
          if (m === 0) st.offset -= 20 * 90000
          else if (m === 1) st.offset += 300 * 90000
          else { const cur = mod(st.offset + (st.i / st.clip.n) * clipTicks); st.offset += WRAP - cur - 90000 }
        }
      }
      if (k === 'drift' && st.t0f !== null) { st.offset += Math.round(90000 * 0.05 * 0.4) } // PTS runs 40 % fast against the wall clock (per 50 ms tick)
      st.aOff = k === 'av_diverge' && st.t0f !== null ? Math.min(8, (Date.now() - st.t0f) / 1000 * 0.5) * 90000 : 0 // audio PTS walks away from video, 0.5 s per second, up to 8 s
      if (k === 'stall') return // socket open, no bytes
      let r = rate()
      if (k === 'trickle') r *= 0.08
      // slowly worse: the feed's delivery rate ramps from 100 % to 5 % of realtime over rampSecs and stays there (the connection clock is slowed, nothing is replayed later)
      if (k === 'degrade' && st.t0f !== null) st.started += 50 * (1 - Math.max(0.05, 1 - (Date.now() - st.t0f) / 1000 / (f.rampSecs || 12)))
      const elapsed = (Date.now() - st.started) / 1000
      const target = Math.floor((elapsed + 2) * r) // 2 s head start
      const out = []
      let bytes = 0
      while (st.sent + bytes < target && bytes < 512 * 1024) {
        let brk = false
        if (st.stormLeft > 0 && st.i % 40 === 0) { st.offset += 10 * 90000 * (st.stormLeft % 2 ? -1 : 1.5); st.stormLeft--; brk = true }
        const isAud = st.aOff && st.clip.audioAt[st.i]
        const { pkt, pid } = stamp(st.clip, st.i, st.offset + (isAud ? Math.round(st.aOff) : 0), st.cc, brk)
        st.i++
        if (st.i >= st.clip.n) { st.i = 0; st.offset += clipTicks }
        if (k === 'no_audio' && st.clip.audio.has(pid)) continue
        if (k === 'dup_pkts' && st.i % 7 === 0) { out.push(pkt); bytes += TS } // every 7th packet sent twice (same continuity counter)
        if (k === 'reorder' && st.i % 11 === 0 && !st.held) { st.held = pkt; continue } // every 11th packet arrives 3 packets late
        out.push(pkt); bytes += TS
        if (st.held && st.i % 11 === 3) { out.push(st.held); bytes += TS; st.held = null }
      }
      if (out.length) { res.write(Buffer.concat(out)); st.sent += bytes }
      if (st.resetAfter !== null && st.sent >= st.resetAfter) {
        return finish(() => (res.socket && res.socket.resetAndDestroy ? res.socket.resetAndDestroy() : res.destroy()))
      }
    }
    const timer = setInterval(tick, 50)
    function finish(how) { if (st.done) return; st.done = true; clearInterval(timer); conns.delete(st); if (how) how() }
    res.on('close', () => finish())
    res.on('error', () => finish())
    tick()
  }

  function serveHls(req, res, id, file) {
    const segDur = 1.6
    if (file === 'index.m3u8') {
      const f = faultFor(id)
      let seq = Math.floor((Date.now() - t0) / 1000 / segDur)
      if (f && f.type === 'playlist_stale') { if (hlsFrozenAt === null) hlsFrozenAt = seq; seq = hlsFrozenAt } else hlsFrozenAt = null
      let m = `#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:${seq}\n`
      for (let s = seq; s < seq + 3; s++) m += `#EXTINF:${segDur},\nseg${s}.ts\n`
      res.writeHead(200, { 'content-type': 'application/vnd.apple.mpegurl' }); return res.end(m)
    }
    const mm = /^seg(\d+)\.ts$/.exec(file)
    if (!mm) { res.writeHead(404); return res.end() }
    const s = Number(mm[1])
    const clip = loadSeg(s % hlsSegs)
    const offset = Math.floor(s / hlsSegs) * clipTicks + 900000
    const cc = new Map(); const out = []
    for (let i = 0; i < clip.n; i++) out.push(stamp(clip, i, offset, cc, false).pkt)
    res.writeHead(200, { 'content-type': 'video/mp2t' }); res.end(Buffer.concat(out))
  }
  const segCache = new Map()
  function loadSeg(k) {
    if (!segCache.has(k)) segCache.set(k, loadClip(path.join(fx.hlsDir, `s${k}.ts`)))
    return segCache.get(k)
  }

  const server = http.createServer((req, res) => {
    const u = new URL(req.url, 'http://x')
    res.on('error', () => {})
    let m
    if (u.pathname === '/player_api.php') {
      stats.apiRequests++
      const pf = faults.get('panel')
      if (pf && pf.type === 'panel_5xx') { res.writeHead(503); return res.end('panel down') }
      if (pf && pf.type === 'panel_hang') return // never answers
      if (pf && pf.type === 'panel_slow' && !req.simDelayed) { req.simDelayed = true; return void setTimeout(() => server.emit('request', req, res), pf.ms || 6000) } // slow but correct
      if (pf && pf.type === 'panel_garbage') { res.writeHead(200, { 'content-type': 'application/json' }); return res.end('{"user_info":') }
      if (pf && pf.type === 'panel_empty' && u.searchParams.get('action') === 'get_live_streams') { res.writeHead(200, { 'content-type': 'application/json' }); return res.end('[]') }
      const action = u.searchParams.get('action')
      let body
      if (!action) {
        body = { user_info: { auth: 1, status: 'Active', username: 'sim', max_connections: maxConns, active_cons: '0', exp_date: null },
          server_info: { url: '127.0.0.1', server_protocol: 'http', timezone: 'UTC' } }
      } else if (action === 'get_live_categories') body = [{ category_id: '1', category_name: 'SIM', parent_id: 0 }]
      else if (action === 'get_live_streams') {
        body = CHANNELS.map((c) => ({ ...c, stream_type: 'live', stream_icon: '', epg_channel_id: `sim${c.num}.tv`, category_id: '1',
          added: '1700000000', is_adult: 0, tv_archive: 0, tv_archive_duration: 0 }))
      } else body = []
      res.writeHead(200, { 'content-type': 'application/json' }); return res.end(JSON.stringify(body))
    }
    if ((m = /^\/live\/[^/]+\/[^/]+\/(\d+)\.ts$/.exec(u.pathname))) return serveLive(req, res, m[1])
    if ((m = /^\/hls\/(\d+)\/([\w.]+)$/.exec(u.pathname))) return serveHls(req, res, m[1], m[2])
    if (u.pathname === '/xmltv.php') {
      stats.epgRequests = (stats.epgRequests || 0) + 1
      const ef = faults.get('epg')
      if (ef && ef.type === 'epg_5xx') { res.writeHead(503); return res.end('epg down') }
      if (ef && ef.type === 'epg_hang') return
      if (ef && ef.type === 'epg_garbage') { res.writeHead(200, { 'content-type': 'application/xml' }); return res.end('<tv><programme start="nonsense" channel="sim1.tv"><title>x</tit') }
      res.writeHead(200, { 'content-type': 'application/xml' }); return res.end('<tv></tv>')
    }
    res.writeHead(404); res.end()
  })
  let nonce = 0
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const port = server.address().port
      resolve({
        port, base: `http://127.0.0.1:${port}`, channels: CHANNELS, stats, peak, maxConns: Number(maxConns),
        setFault(key, f) { const n = ++nonce; faults.set(String(key), { ...f, nonce: n }); return n },
        removeFault(key, n) { const f = faults.get(String(key)); if (f && f.nonce === n) faults.delete(String(key)) },
        clearFaults() { faults.clear() },
        clearSticky() { sticky.clear() },
        openConns: () => conns.size,
        connsFor: (id) => [...conns].filter((c) => String(c.id) === String(id)).length,
        close() { for (const c of conns) { c.done = true; try { c.res.destroy() } catch {} } server.closeAllConnections && server.closeAllConnections(); server.close() },
      })
    })
  })
}

module.exports = { startProvider }
