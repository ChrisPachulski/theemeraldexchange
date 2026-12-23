'use strict'
// v2: a continuously attached HTTP viewer. It does what a player does for the
// whole session: polls the playlist it was granted, fetches EVERY new segment,
// probes and decodes the bytes it received with the real ffprobe/ffmpeg, and
// runs a playhead against the wall clock. Everything it asserts is about what
// the viewer got, not about what the server said.
const fs = require('fs')
const path = require('path')
const { spawn } = require('child_process')

// Bounds (seconds), with the reason for each.
const VB = {
  // A transient fault has cleared: the attached viewer must be playing again (a segment produced after the clear is
  // decoded and the playhead moves) within this. 2-s segments, a 3-segment start window, the server's own upstream
  // reconnect/backoff and a 15 s manifest wait fit in ~25 s on an idle box; 60 s leaves room for 4 shared cores.
  RECOVER: 60,
  // "Playing again" is not one lucky segment: it is the start of the first stretch after the clear in which the viewer
  // plays for SUSTAIN seconds without starving, on segments received after the clear. Buffered old media cannot fake it.
  SUSTAIN: 10,
  // Once that is confirmed (or with no fault at all) the session is "strict". A viewer that joins a channel faulted less than SETTLE ago is not strict yet.
  SETTLE: 8,
  STALL_ONE: 6, // one stall may last at most this: three missed 2-s segments. A healthy live remux never misses one.
  STALL_TOTAL_FRAC: 0.12, // strict stall time <= 12 % of strict time (and at least STALL_ONE): rebuffering more than that is not "playing"
  RATE_LO: 0.75, RATE_HI: 1.35, // media seconds received per wall second over >= 12 s of strict viewing: a live feed is realtime (2-s segments quantize a short stretch)
  GAP: 0.5, // |first video pts of segment N+1 - end of segment N| without a declared discontinuity: > half a second is a visible skip/repeat
  AV: 1.0, // |audio start - video start| per segment: a second of lip-sync error is visible; healthy muxing skew is < 0.1 s
  STUCK: 14, // no new segment in the playlist for this long while strict (7 target durations)
  TTFF: 30, // channel change / start with no fault -> first decoded frame. Measured healthy startups are 3-8 s here.
  KICKS: 3, // a granted playlist refused this many times while nothing is wrong (one hand-over is tolerated, a loop is not)
  MISS: 3, // a segment listed by this many consecutive playlists that still does not download
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

function run(cmd, args, timeout = 20000) {
  return new Promise((resolve) => {
    const c = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'] })
    let out = ''; let err = ''
    const t = setTimeout(() => { try { c.kill('SIGKILL') } catch {} }, timeout)
    c.stdout.on('data', (d) => (out += d)); c.stderr.on('data', (d) => { if (err.length < 4000) err += d })
    c.on('error', () => { clearTimeout(t); resolve({ status: -1, out, err }) })
    c.on('exit', (status) => { clearTimeout(t); resolve({ status, out, err }) })
  })
}

/** ffprobe + first-frame decode of one received segment (init prepended for fMP4). */
async function probeSegment(file, decode = true) {
  const p = await run('ffprobe', ['-v', 'error', '-show_entries', 'stream=index,codec_type,codec_name,width,height:packet=stream_index,pts_time,dts_time,duration_time', '-of', 'json', file])
  const info = { ok: false, v: null, a: null }
  let j = null
  try { j = JSON.parse(p.out) } catch {}
  if (!j || !j.streams) return info
  const types = {}
  for (const s of j.streams) types[s.index] = s
  const acc = {}
  for (const k of j.packets || []) {
    const s = types[k.stream_index]; if (!s) continue
    const t = s.codec_type; if (t !== 'video' && t !== 'audio') continue
    const pts = parseFloat(k.pts_time); const dts = parseFloat(k.dts_time); const d = parseFloat(k.duration_time) || 0
    if (!Number.isFinite(pts)) continue
    const a = acc[t] || (acc[t] = { start: Infinity, end: -Infinity, n: 0, back: 0, lastDts: -Infinity, codec: s.codec_name, w: s.width, h: s.height })
    if (acc[t].codec !== s.codec_name) continue // first stream of each type only
    a.start = Math.min(a.start, pts); a.end = Math.max(a.end, pts + d); a.n++
    if (Number.isFinite(dts)) { if (dts < a.lastDts - 0.001) a.back++; a.lastDts = dts }
  }
  info.v = acc.video || null; info.a = acc.audio || null
  if (info.v && info.v.n > 0 && !decode) info.ok = true
  else if (info.v && info.v.n > 0) {
    const d = await run('ffmpeg', ['-v', 'error', '-i', file, '-map', '0:v:0', '-frames:v', '1', '-f', 'null', '-'])
    info.ok = d.status === 0
  }
  return info
}


// ---- MPEG-TS timestamps without spawning anything -------------------------------------------------------------
// A live segment is MPEG-TS. Reading PTS/DTS of every PES header here costs microseconds; ffprobe + ffmpeg on every
// segment of every viewer cost a process start each and starved the simulator on a busy machine. The real tools
// still run on the first segment after each grant and on every 4th after it (codec, size, an actual decode).
const WRAP = 2 ** 33
const TYPES = { 0x1b: ['video', 'h264'], 0x24: ['video', 'hevc'], 0x02: ['video', 'mpeg2video'], 0x01: ['video', 'mpeg1video'], 0x0f: ['audio', 'aac'], 0x11: ['audio', 'aac_latm'], 0x03: ['audio', 'mp3'], 0x04: ['audio', 'mp3'], 0x81: ['audio', 'ac3'], 0x06: ['audio', 'private'] }
const rd33 = (b, o) => ((b[o] >> 1) & 7) * 2 ** 30 + (((b[o + 1] << 7) | (b[o + 2] >> 1)) & 0x7fff) * 2 ** 15 + (((b[o + 3] << 7) | (b[o + 4] >> 1)) & 0x7fff)
/** signed distance a -> b on the 33-bit clock, in seconds */
const tsDiff = (a, b) => { let d = (b - a) % WRAP; if (d > WRAP / 2) d -= WRAP; if (d < -WRAP / 2) d += WRAP; return d / 90000 }
function demuxTs(buf) {
  if (buf.length < 376 || buf[0] !== 0x47 || buf[188] !== 0x47) return null
  let pmtPid = -1; const streams = new Map() // pid -> { type, codec, first, last, n, back, lastDts, min, max }
  for (let o = 0; o + 188 <= buf.length; o += 188) {
    if (buf[o] !== 0x47) return null
    const pusi = buf[o + 1] & 0x40; const pid = ((buf[o + 1] & 0x1f) << 8) | buf[o + 2]; const afc = (buf[o + 3] >> 4) & 3
    if (!(afc & 1)) continue
    let p = o + 4; if (afc & 2) p += 1 + buf[o + 4]
    if (p >= o + 188) continue
    if (pid === 0 && pusi) { const q = p + 1 + buf[p]; if (q + 12 < o + 188) pmtPid = ((buf[q + 10] & 0x1f) << 8) | buf[q + 11]; continue }
    if (pid === pmtPid && pusi) {
      const q = p + 1 + buf[p]; const secLen = ((buf[q + 1] & 0x0f) << 8) | buf[q + 2]; const progLen = ((buf[q + 10] & 0x0f) << 8) | buf[q + 11]
      for (let e = q + 12 + progLen; e + 5 <= Math.min(q + 3 + secLen - 4, o + 188); ) { const t = TYPES[buf[e]]; const epid = ((buf[e + 1] & 0x1f) << 8) | buf[e + 2]; if (t && !streams.has(epid)) streams.set(epid, { type: t[0], codec: t[1], n: 0, back: 0, lastDts: null, min: null, max: null }); e += 5 + (((buf[e + 3] & 0x0f) << 8) | buf[e + 4]) }
      continue
    }
    const st = streams.get(pid)
    if (!st || !pusi || p + 14 > o + 188 || buf[p] !== 0 || buf[p + 1] !== 0 || buf[p + 2] !== 1) continue
    const flags = buf[p + 7] >> 6
    if (!(flags & 2)) continue
    const pts = rd33(buf, p + 9); const dts = flags === 3 ? rd33(buf, p + 14) : pts
    st.n++
    if (st.min === null) { st.min = pts; st.max = pts } else { if (tsDiff(st.min, pts) < 0) st.min = pts; if (tsDiff(st.max, pts) > 0) st.max = pts }
    if (st.lastDts !== null && tsDiff(st.lastDts, dts) < -0.001) st.back++
    st.lastDts = dts
  }
  const out = { ok: true, v: null, a: null, ticks: true }
  for (const st of streams.values()) {
    if (!st.n || out[st.type === 'video' ? 'v' : 'a']) continue
    const span = tsDiff(st.min, st.max); const frame = st.n > 1 ? span / (st.n - 1) : 0
    out[st.type === 'video' ? 'v' : 'a'] = { start: st.min / 90000, end: st.min / 90000 + span + frame, startTick: st.min, endTick: (st.min + Math.round((span + frame) * 90000)) % WRAP, n: st.n, back: st.back, codec: st.codec, w: null, h: null }
  }
  return out.v || out.a ? out : null
}

function parsePlaylist(text, base, gw) {
  const lines = text.split('\n').map((l) => l.trim()).filter(Boolean)
  const abs = (u) => new URL(u, new URL(base, gw)).toString()
  const out = { segs: [], init: null, variants: [], endlist: /#EXT-X-ENDLIST/.test(text), seq: 0, target: 2, promised: null }
  let dur = 0; let disc = false
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i]
    let m
    if ((m = /^#EXT-X-MEDIA-SEQUENCE:(\d+)/.exec(l))) out.seq = Number(m[1])
    else if ((m = /^#EXT-X-TARGETDURATION:(\d+)/.exec(l))) out.target = Number(m[1])
    else if ((m = /^#EXT-X-MAP:.*URI="([^"]+)"/.exec(l))) out.init = abs(m[1])
    else if ((m = /^#EXTINF:([\d.]+)/.exec(l))) dur = parseFloat(m[1])
    else if (l.startsWith('#EXT-X-DISCONTINUITY') && !l.startsWith('#EXT-X-DISCONTINUITY-SEQUENCE')) disc = true
    else if (l.startsWith('#EXT-X-STREAM-INF')) {
      const codecs = /CODECS="([^"]+)"/.exec(l); const res = /RESOLUTION=(\d+)x(\d+)/.exec(l)
      if (lines[i + 1] && !lines[i + 1].startsWith('#')) { out.variants.push({ url: abs(lines[i + 1]), codecs: codecs && codecs[1], w: res && Number(res[1]), h: res && Number(res[2]) }); i++ }
    } else if (!l.startsWith('#')) { out.segs.push({ url: abs(l), dur, disc, seq: out.seq + out.segs.length }); disc = false }
  }
  return out
}
const codecFamily = (c) => (/^avc|^h264/.test(c) ? 'h264' : /^hvc|^hev|^hevc/.test(c) ? 'hevc' : /^mp4a|^aac/.test(c) ? 'aac' : c)

/**
 * Attach a viewer. `env`: { req, gw, tmp, note, violate, grant(v) -> {ok,url,..}, faultView(key) -> {active, lastClear, windows}, key }
 * mode 'live' | 'vod'. Returns a handle with detach() -> metrics.
 */
function attach(env, v, { mode, label, expectAudio = true }) {
  const startAtNow = () => v.startAt || 0
  const S = {
    label, mode, attachedAt: Date.now(), firstFrameAt: null, url: null, grants: 0, regrants: 0, errStreak: 0,
    lastSeq: null, nextIdx: null, seen: new Map(), miss: new Map(), promised: null, initBuf: null, initUrl: null,
    buffered: 0, play: 0, lastTick: null, stallFrom: null, stalls: [], lastAppendAt: null, appended: [], // [at, mediaSecs]
    prev: null, segs: 0, bad: 0, maxAv: 0, maxGap: 0, backSeq: 0, stop: false, done: null, recov: [], lastStatus: null,
    flags: {}, // invariant -> first detail (violations raised once per viewer per invariant)
    polls: 0, dims: null, sinceDecode: 0, probeN: 0, probeMsTotal: 0, probeMsMax: 0, probeExcess: 0, harnessLagMs: 0, runStart: null, edge: null, edgeMedia: 0, edgeWall: 0, epoch: 0, kicks: 0, strictKicks: 0, strictAppend: 0, strictMs: 0, stallStrictMs: 0, longestStrict: 0, longest: 0, stallMs: 0, noGrantReason: null, lastNewSegAt: null,
  }
  let tmpN = 0
  let evidenceBuf = null; let evidenceN = 0
  const flag = (inv, detail) => {
    if (S.flags[inv]) return
    S.flags[inv] = detail; env.violate(inv, `${label}: ${detail}`)
    // keep the bytes the verdict is about: <run>/evidence/<viewer>-<invariant>.bin (the segment being judged when the flag was raised)
    if (evidenceBuf && evidenceN < 6 && env.evidenceDir) { try { fs.mkdirSync(env.evidenceDir, { recursive: true }); fs.writeFileSync(path.join(env.evidenceDir, `v${v.i}-${inv}.bin`), evidenceBuf); evidenceN++ } catch {} }
  }
  /** strict = nothing excuses a glitch right now. */
  const strictNow = () => {
    if (S.firstFrameAt === null) return false
    const f = env.faultView(v)
    const now = Date.now()
    if (f.active || S.pendingClear !== null) return false
    if (f.lastClear && now < f.lastClear + VB.SETTLE * 1000) return false // joined a channel that was faulted a moment ago
    return now > S.firstFrameAt + 3000
  }
  S.recoveredAt = null; S.pendingClear = null

  function tickPlayer() {
    const now = Date.now()
    if (S.lastTick !== null && S.firstFrameAt !== null) {
      const dt = (now - S.lastTick) / 1000
      const strict = S.strictPrev && strictNow()
      const adv = Math.max(0, Math.min(dt, S.buffered - S.play))
      S.play += adv
      let starved = dt - adv
      // time this viewer lost in its own ffprobe/ffmpeg (a starved machine) is not the server's stall
      if (starved > 0 && S.probeExcess > 0) { const mine = Math.min(starved, S.probeExcess / 1000); starved -= mine; S.harnessLagMs += mine * 1000; S.probeExcess -= mine * 1000 }
      if (adv >= dt - 0.05) S.probeExcess = 0
      if (strict) S.strictMs += dt * 1000
      if (starved > 0.05) S.runStart = null; else if (S.runStart === null) S.runStart = now
      if (starved > 0.05) {
        if (S.stallFrom === null) S.stallFrom = { at: now - starved * 1000, strictMs: 0 }
        S.stallMs += starved * 1000
        if (strict) { S.stallStrictMs += starved * 1000; S.stallFrom.strictMs += starved * 1000 }
        if (strict && S.stallFrom.strictMs > VB.STALL_ONE * 1000) flag('playback-stalls', `playhead starved for ${(S.stallFrom.strictMs / 1000).toFixed(1)} s with no fault active on its channel (bound ${VB.STALL_ONE} s); last manifest status ${S.lastStatus}`)
      } else if (S.stallFrom !== null) {
        const len = now - S.stallFrom.at
        S.stalls.push({ atMs: S.stallFrom.at - S.attachedAt, ms: Math.round(len), strictMs: Math.round(S.stallFrom.strictMs) })
        S.longest = Math.max(S.longest, len); S.longestStrict = Math.max(S.longestStrict, S.stallFrom.strictMs)
        S.stallFrom = null
      }
    }
    S.strictPrev = strictNow()
    S.lastTick = now
  }

  async function grant(first) {
    const g = await env.grant(v)
    if (g.ok) { S.url = g.url; S.grants++; if (!first) S.regrants++; S.lastSeq = null; S.nextIdx = null; S.seen.clear(); S.miss.clear(); S.prev = null; S.initBuf = null; S.initUrl = null; S.errStreak = 0; S.sinceDecode = 0; return true }
    S.noGrantReason = `${g.status} ${g.body}`
    env.onRefusal && env.onRefusal(v, g)
    return false
  }

  async function pollOnce() {
    S.polls++
    const ep = S.epoch // a channel change while a request is in flight must not let the old channel's bytes count for the new one
    if (!S.url) { if (!(await grant(S.grants === 0))) return }
    if (ep !== S.epoch) { S.url = null; return }
    let r = await env.req(v, 'GET', S.url)
    if (ep !== S.epoch) return
    S.lastStatus = r.status
    if (r.status !== 200) {
      S.errStreak++
      // What a player does: a gone/forbidden session is re-requested at once, a failing one after three tries.
      if ([401, 403, 404, 410].includes(r.status) || S.errStreak >= 3) {
        if (S.kicks < 4) env.note(`${label}: manifest ${r.status} x${S.errStreak}; asking for the same ${mode === 'live' ? 'channel' : 'title'} again`)
        S.kicks++
        // The server took back a playlist it had handed out while nothing was wrong with the channel. Once can be a hand-over; again and again is a session that does not hold.
        const fv = env.faultView(v)
        const calm = !fv.active && S.pendingClear === null && !(fv.lastClear && Date.now() < fv.lastClear + VB.SETTLE * 1000)
        if ([401, 403, 404, 410].includes(r.status) && (strictNow() || (S.firstFrameAt === null && calm && S.grants > 0))) { S.strictKicks++; if (S.strictKicks >= VB.KICKS) flag('session-stable', `the playlist this viewer was granted was refused ${S.strictKicks} times (last status ${r.status}) with no fault active on its ${mode === 'live' ? 'channel' : 'title'}; each time it had to ask again`) }
        S.url = null
      }
      return
    }
    S.errStreak = 0
    let pl = parsePlaylist(r.text, S.url, env.gw)
    let mediaUrl = S.url
    if (pl.variants.length) {
      const va = pl.variants[0]
      if (va.codecs || va.w) S.promised = va
      mediaUrl = va.url
      r = await env.req(v, 'GET', mediaUrl)
      if (ep !== S.epoch) return
      if (r.status !== 200) { S.lastStatus = r.status; return }
      pl = parsePlaylist(r.text, mediaUrl, env.gw)
    }
    if (S.lastSeq !== null && pl.seq < S.lastSeq && mode === 'live') { S.backSeq++; if (strictNow()) flag('manifest-advances', `EXT-X-MEDIA-SEQUENCE went backwards on the same playlist URL: ${S.lastSeq} -> ${pl.seq}`) }
    S.lastSeq = pl.seq
    if (!pl.segs.length) return
    // rate of the channel itself: how fast the playlist's live edge moves while this viewer is strict (independent of how far behind the viewer downloads)
    if (mode === 'live') {
      const edge = pl.seq + pl.segs.length; const now = Date.now(); const segDur = pl.segs.reduce((a, x) => a + x.dur, 0) / pl.segs.length
      if (strictNow() && S.edge && S.edge.url === mediaUrl && edge >= S.edge.seq) { S.edgeMedia += (edge - S.edge.seq) * segDur; S.edgeWall += (now - S.edge.at) / 1000 }
      S.edge = strictNow() ? { url: mediaUrl, seq: edge, at: now } : null
      S.segDur = segDur
    }
    // where to start: live = at most 3 segments back from the edge; vod = the segment holding the requested offset
    if (S.nextIdx === null) {
      if (mode === 'live') S.nextIdx = pl.segs[Math.max(0, pl.segs.length - 3)].seq
      else {
        let acc = 0; let idx = 0
        const total = pl.segs.reduce((a, s) => a + s.dur, 0)
        const startAt = startAtNow()
        if (pl.endlist && total > startAt + 4) for (; idx < pl.segs.length - 1 && acc + pl.segs[idx].dur <= startAt; idx++) acc += pl.segs[idx].dur
        S.nextIdx = pl.segs[idx].seq
      }
    }
    if (mode === 'live' && pl.segs[0].seq > S.nextIdx) S.nextIdx = pl.segs[0].seq // fell out of the window
    let fetched = 0
    while (!S.stop && fetched < 3 && ep === S.epoch) {
      const seg = pl.segs.find((s) => s.seq === S.nextIdx)
      if (!seg) break
      if (mode === 'vod' && S.buffered - S.play > 12) break // a player buffers ahead, it does not download the whole film
      const s = await env.req(v, 'GET', seg.url, { raw: true })
      if (ep !== S.epoch) return
      if (s.status !== 200) {
        const n = (S.miss.get(seg.seq) || 0) + 1
        S.miss.set(seg.seq, n)
        if (n >= VB.MISS && strictNow() && (mode === 'live' || n >= 12)) flag('manifest-segments-exist', `segment #${seg.seq} listed by ${n} consecutive playlists does not download (status ${s.status || s.err})`)
        break
      }
      fetched++
      let buf = s.buf
      if (pl.init) {
        if (S.initUrl !== pl.init) { const ir = await env.req(v, 'GET', pl.init, { raw: true }); if (ir.status === 200) { S.initBuf = ir.buf; S.initUrl = pl.init } }
        if (S.initBuf) buf = Buffer.concat([S.initBuf, s.buf])
      }
      const f = path.join(env.tmp, `v${v.i}-${tmpN++}.bin`)
      if (S.sinceDecode === 0 || S.sinceDecode >= 4 || s.buf[0] !== 0x47 || buf !== s.buf) fs.writeFileSync(f, buf)
      const tp = Date.now()
      // timestamps of every segment in-process; the real ffprobe + ffmpeg decode on the first segment after each grant and every 4th after it
      const js = demuxTs(s.buf) // null when the segment is not MPEG-TS (fMP4): then the tools do everything, every time
      const full = !js || S.sinceDecode === 0 || S.sinceDecode >= 4
      let info = js
      if (full) {
        const tool = await probeSegment(f, true)
        if (tool.ok && tool.v) S.dims = { codec: tool.v.codec, w: tool.v.w, h: tool.v.h }
        if (!js || !tool.ok || !tool.v) info = tool // not TS, or the real decoder refuses it: the tool's word counts
        const probeMs = Date.now() - tp
        S.probeN++; S.probeMsTotal += probeMs; S.probeMsMax = Math.max(S.probeMsMax, probeMs); S.probeExcess += Math.max(0, probeMs - 500) // 500 ms: what both tools take on an idle box, with margin
        S.sinceDecode = 1
      } else S.sinceDecode++
      if (info === js && js.v && S.dims && js.v.codec === S.dims.codec) { js.v.w = S.dims.w; js.v.h = S.dims.h }
      try { fs.unlinkSync(f) } catch {}
      if (ep !== S.epoch) return
      S.nextIdx = seg.seq + 1
      S.segs++
      evidenceBuf = buf
      const strict = strictNow()
      const now = Date.now()
      if (!info.ok || !info.v) {
        S.bad++
        if (strict) flag('segments-decodable', `segment #${seg.seq} (${buf.length} bytes) is listed and downloads but does not decode to a video frame`)
        S.prev = null
        continue
      }
      const V = info.v; const A = info.a
      const vd = Math.max(0, V.end - V.start)
      // continuity against the previous segment of this playlist
      if (S.prev && S.prev.seq + 1 === seg.seq && !seg.disc) {
        const gap = info.ticks && S.prev.vEndTick !== undefined ? tsDiff(S.prev.vEndTick, V.startTick) : S.prev.vEndTick !== undefined || info.ticks ? 0 : V.start - S.prev.vEnd // TS: on the 33-bit clock, which may wrap between two segments
        if (strict && S.prev.strict) {
          S.maxGap = Math.max(S.maxGap, Math.abs(gap))
          if (Math.abs(gap) > VB.GAP) flag('timestamps-continuous', `segment #${seg.seq} starts at pts ${V.start.toFixed(3)} but #${S.prev.seq} ended at ${S.prev.vEnd.toFixed(3)} (jump ${gap.toFixed(3)} s) and the playlist declares no discontinuity`)
          if (S.prev.codec !== V.codec || (S.prev.w && V.w && (S.prev.w !== V.w || S.prev.h !== V.h))) flag('segment-params-match', `segment #${seg.seq} is ${V.codec} ${V.w}x${V.h}, the one before was ${S.prev.codec} ${S.prev.w}x${S.prev.h}, with no discontinuity declared`)
        }
      }
      if (strict) {
        if (V.back > 0) flag('timestamps-continuous', `segment #${seg.seq}: video DTS goes backwards ${V.back} time(s) inside the segment`)
        if (S.promised) {
          const fam = (S.promised.codecs || '').split(',').map((c) => codecFamily(c.trim()))
          if (S.promised.codecs && !fam.includes(codecFamily(V.codec))) flag('segment-params-match', `master playlist promises CODECS="${S.promised.codecs}", segment #${seg.seq} carries ${V.codec}`)
          if (S.promised.w && V.w && (S.promised.w !== V.w || S.promised.h !== V.h)) flag('segment-params-match', `master playlist promises ${S.promised.w}x${S.promised.h}, segment #${seg.seq} is ${V.w}x${V.h}`)
          if (S.promised.codecs && /mp4a/.test(S.promised.codecs) && !A) flag('audio-video-present', `master playlist promises audio (${S.promised.codecs}), segment #${seg.seq} has none`)
        }
        if (expectAudio && !A) flag('audio-video-present', `segment #${seg.seq} has video but no audio; the source has both`)
        if (A) {
          const off = info.ticks ? tsDiff(V.startTick, A.startTick) : A.start - V.start
          S.maxAv = Math.max(S.maxAv, Math.abs(off))
          if (Math.abs(off) > VB.AV) flag('av-sync', `segment #${seg.seq}: audio starts ${off.toFixed(3)} s ${off > 0 ? 'after' : 'before'} video (bound ${VB.AV} s)`)
        }
      }
      S.prev = { seq: seg.seq, vEnd: V.end, vEndTick: info.ticks ? V.endTick : undefined, codec: V.codec, w: V.w, h: V.h, strict }
      S.buffered += vd > 0 ? Math.min(vd, 3 * Math.max(pl.target, seg.dur || 2)) : seg.dur
      S.appended.push([now, S.buffered])
      if (strict) S.strictAppend += vd > 0 ? vd : seg.dur
      S.lastNewSegAt = now
      if (S.firstFrameAt === null) {
        S.firstFrameAt = now; S.play = Math.max(0, S.buffered - 0.001 - (vd || seg.dur)); S.lastTick = now
        env.note(`${label}: first decoded frame after ${now - S.attachedAt} ms (${V.codec} ${V.w}x${V.h}${A ? ' + ' + A.codec : ', no audio'})`)
      }
      // recovery bookkeeping: segments received after the clear are what a recovery is made of
      if (S.pendingClear !== null && now >= S.pendingClear.at) { S.pendingClear.fresh++; if (S.pendingClear.firstMs === null) S.pendingClear.firstMs = now - S.pendingClear.at }
      evidenceBuf = null
      tickPlayer()
    }
    if (strictNow() && S.lastNewSegAt && Date.now() - S.lastNewSegAt > VB.STUCK * 1000 && mode === 'live') flag('manifest-advances', `no new segment for ${((Date.now() - S.lastNewSegAt) / 1000).toFixed(1)} s on a playing channel with no fault active (media sequence ${S.lastSeq})`)
  }

  S.done = (async () => {
    while (!S.stop) {
      tickPlayer()
      const t = Date.now()
      try { await pollOnce() } catch (e) { env.note(`${label}: viewer loop error ${e && e.message}`) }
      tickPlayer()
      // recovery: confirmed after SUSTAIN seconds of unbroken playing on fresh segments; overdue is a violation as soon as it is overdue
      if (S.pendingClear !== null) {
        const pc = S.pendingClear; const now = Date.now()
        const from = S.runStart === null ? null : Math.max(S.runStart, pc.at)
        if (from !== null && pc.fresh >= 1 && S.firstFrameAt !== null && now - from >= VB.SUSTAIN * 1000 && S.lastNewSegAt && now - S.lastNewSegAt < 8000) {
          const ms = from - pc.at
          S.recov.push({ fault: pc.type, recoveredAfterMs: ms, firstFreshSegmentMs: pc.firstMs, regrants: S.regrants - pc.regrants })
          env.note(`${label}: playing again ${ms} ms after ${pc.type} cleared (first fresh segment after ${pc.firstMs} ms, re-grants ${S.regrants - pc.regrants}), held for ${VB.SUSTAIN} s`)
          if (ms > VB.RECOVER * 1000 && pc.transient && !pc.flagged) flag('viewer-recovers', `played again only ${(ms / 1000).toFixed(1)} s after ${pc.type} cleared (bound ${VB.RECOVER} s)`)
          S.recoveredAt = now; S.pendingClear = null
        } else if (now - pc.at > (VB.RECOVER + VB.SUSTAIN + 2) * 1000 && !pc.flagged) {
          pc.flagged = true
          if (pc.transient) flag('viewer-recovers', `not playing again within ${VB.RECOVER} s after ${pc.type} cleared (no ${VB.SUSTAIN} s of unbroken playing on fresh segments by then), without ever leaving the ${mode === 'live' ? 'channel' : 'title'}; last manifest status ${S.lastStatus}, fresh segments since the clear ${pc.fresh}, re-grants since the clear ${S.regrants - pc.regrants}${S.noGrantReason ? ', last grant refusal ' + S.noGrantReason : ''}`)
        }
      }
      const left = 700 - (Date.now() - t)
      if (left > 0 && !S.stop) await sleep(left)
    }
  })()

  return {
    S,
    /** a fault touching this viewer cleared now */
    faultCleared(type, transient) { S.pendingClear = { at: Date.now(), type, transient, regrants: S.regrants, fresh: 0, firstMs: null }; S.recoveredAt = null },
    faultStarted() { if (S.pendingClear && !S.pendingClear.flagged) S.pendingClear = null }, // a new fault before the last one was recovered from: the clock restarts at its clear
    /** the channel changed under the same viewer */
    retune() { S.epoch++; S.runStart = null; S.edge = null; S.url = null; S.grants = 0; S.firstFrameAt = null; S.attachedAt = Date.now(); S.buffered = 0; S.play = 0; S.pendingClear = null; S.recoveredAt = null; S.stallFrom = null; S.lastNewSegAt = null; S.zaps = (S.zaps || 0) + 1 },
    async waitFirstFrame(secs) { const end = Date.now() + secs * 1000; while (Date.now() < end && S.firstFrameAt === null) await sleep(200); return S.firstFrameAt !== null },
    /** provisional: a fresh segment has arrived and the playhead is moving (the confirmation takes SUSTAIN more seconds and goes on in the background) */
    provisional() { return S.pendingClear === null || (S.pendingClear.fresh >= 1 && S.runStart !== null && S.firstFrameAt !== null) },
    overdueMs: (VB.RECOVER + VB.SUSTAIN + 3) * 1000,
    async detach() {
      S.stop = true; await S.done; tickPlayer()
      if (S.stallFrom !== null) { S.stalls.push({ atMs: S.stallFrom.at - S.attachedAt, ms: Date.now() - S.stallFrom.at, strictMs: Math.round(S.stallFrom.strictMs), open: true }); S.longest = Math.max(S.longest, Date.now() - S.stallFrom.at); S.longestStrict = Math.max(S.longestStrict, S.stallFrom.strictMs) }
      // media seconds the playlist's live edge advanced per wall second, over the strict part of the session only
      const rate = S.edgeWall >= 12 ? +(S.edgeMedia / S.edgeWall).toFixed(3) : null
      // the edge moves in whole segments: allow two of them on top of the rate bound
      const slack = 2 * (S.segDur || 2)
      if (rate !== null && mode === 'live' && (S.edgeMedia < VB.RATE_LO * S.edgeWall - slack || S.edgeMedia > VB.RATE_HI * S.edgeWall + slack)) flag('playback-rate', `the playlist advanced ${S.edgeMedia.toFixed(1)} s of media in ${S.edgeWall.toFixed(1)} s of fault-free viewing (rate ${rate}; a live channel is realtime, bound ${VB.RATE_LO}..${VB.RATE_HI} plus two segments)`)
      if (S.strictMs > 20000 && S.stallStrictMs > Math.max(VB.STALL_ONE * 1000, VB.STALL_TOTAL_FRAC * S.strictMs)) flag('playback-stalls', `rebuffered ${(S.stallStrictMs / 1000).toFixed(1)} s of ${(S.strictMs / 1000).toFixed(1)} s with no fault active on its channel`)
      return {
        viewer: label, mode, startupMs: S.firstFrameAt === null ? null : S.firstFrameAt - S.attachedAt, segments: S.segs, undecodable: S.bad,
        stallMs: Math.round(S.stallMs), longestStallMs: Math.round(S.longest), strictStallMs: Math.round(S.stallStrictMs), longestStrictStallMs: Math.round(S.longestStrict), strictMs: Math.round(S.strictMs),
        stalls: S.stalls.slice(0, 40), recoveries: S.recov, pendingRecovery: S.pendingClear ? { fault: S.pendingClear.type, waitedMs: Date.now() - S.pendingClear.at } : null,
        grants: S.grants, regrants: S.regrants, playlistRefusedWhileHealthy: S.strictKicks, harnessLagMs: Math.round(S.harnessLagMs), probeMsAvg: S.probeN ? Math.round(S.probeMsTotal / S.probeN) : null, probeMsMax: S.probeMsMax, mediaRate: rate, maxAvOffsetMs: Math.round(S.maxAv * 1000), maxGapMs: Math.round(S.maxGap * 1000), mediaSeqBackwards: S.backSeq, flags: S.flags,
      }
    },
  }
}

module.exports = { attach, VB, parsePlaylist, probeSegment, demuxTs }
