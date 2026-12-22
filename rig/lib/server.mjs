// The rig's own origin: serves the player page and reverse-proxies /api/* to
// the real gateway (same shape as the Vite dev proxy the e2e tier uses), and
// answers the gateway's not-under-test upstreams (*arr, SAB) with empty JSON.

import { createReadStream, existsSync, readFileSync, statSync } from 'node:fs'
import http from 'node:http'
import { dirname, join, normalize } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const PAGE_DIR = join(HERE, '..', 'page')

const MIME = { mp4: 'video/mp4', webm: 'video/webm', mkv: 'video/x-matroska', js: 'text/javascript', html: 'text/html' }

export async function startRigServer({ hlsJsPath, adapterScript, clock, selftestDir }) {
  const state = { gateway: null, shim: null, requests: [] }
  const hlsJs = readFileSync(hlsJsPath)
  const html = `<!doctype html><meta charset="utf-8"><title>rig</title><body style="background:#222">
<script>window.__rigClock = ${JSON.stringify(clock)}</script>
<script src="/rig/hls.js"></script><script src="/rig/adapter.js"></script><script src="/rig/player.js"></script></body>`
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://x')
    const p = url.pathname
    if (p.startsWith('/api/') && state.shim) return shimRoute(req, res, state, url)
    if (p.startsWith('/api/')) return proxy(req, res, state, state.gateway)
    if (p.startsWith('/stub/')) {
      res.writeHead(200, { 'content-type': 'application/json' })
      return res.end('[]')
    }
    if (p === '/rig/' || p === '/rig/index.html') {
      res.writeHead(200, { 'content-type': 'text/html' })
      return res.end(html)
    }
    if (p === '/rig/hls.js') {
      res.writeHead(200, { 'content-type': 'text/javascript' })
      return res.end(hlsJs)
    }
    if (p === '/rig/adapter.js') {
      res.writeHead(200, { 'content-type': 'text/javascript' })
      return res.end(adapterScript)
    }
    if (p === '/rig/player.js') {
      res.writeHead(200, { 'content-type': 'text/javascript', 'cache-control': 'no-store' })
      return res.end(readFileSync(join(PAGE_DIR, 'player.js')))
    }
    if (p.startsWith('/rig/selftest/')) return serveFile(req, res, join(selftestDir, normalize(decodeURIComponent(p.slice('/rig/selftest/'.length))).replace(/^(\.\.[/\\])+/, '')))
    res.writeHead(404)
    res.end('not found')
  })
  await new Promise((r) => server.listen(0, '127.0.0.1', r))
  const port = server.address().port
  return {
    origin: `http://127.0.0.1:${port}`,
    port,
    setGateway: (u) => {
      state.gateway = new URL(u)
    },
    /** No gateway binary on this commit: the rig answers the gateway's
     *  playback route itself (see shimPlayback) and proxies the rest. */
    setShim: ({ mediaCore, transcoder }) => {
      state.shim = { mediaCore: new URL(mediaCore), transcoder: new URL(transcoder) }
    },
    /** Requests proxied since the last call (path without tokens, status, bytes). */
    drainRequests: () => state.requests.splice(0),
    close: () => new Promise((r) => {
      server.closeAllConnections?.()
      server.close(r)
    }),
  }
}

function serveFile(req, res, file) {
  if (!existsSync(file)) {
    res.writeHead(404)
    return res.end()
  }
  const size = statSync(file).size
  const type = MIME[file.split('.').pop()] || 'application/octet-stream'
  const m = /^bytes=(\d*)-(\d*)$/.exec(req.headers.range || '')
  if (m) {
    const start = m[1] ? Number(m[1]) : Math.max(0, size - Number(m[2]))
    const end = m[1] && m[2] ? Math.min(size - 1, Number(m[2])) : size - 1
    if (start >= size) {
      res.writeHead(416, { 'content-range': `bytes */${size}` })
      return res.end()
    }
    res.writeHead(206, { 'content-type': type, 'accept-ranges': 'bytes', 'content-range': `bytes ${start}-${end}/${size}`, 'content-length': end - start + 1 })
    return createReadStream(file, { start, end }).pipe(res)
  }
  res.writeHead(200, { 'content-type': type, 'accept-ranges': 'bytes', 'content-length': size })
  createReadStream(file).pipe(res)
}

function proxy(req, res, state, target) {
  if (!target) {
    res.writeHead(503)
    return res.end('rig: gateway not booted')
  }
  const started = Date.now()
  const entry = { method: req.method, path: req.url.replace(/([?&]t=)[^&]+/g, '$1<token>'), status: null, bytes: 0, ms: null }
  if (state.requests.length < 400) state.requests.push(entry)
  const headers = { ...req.headers, host: target.host }
  const up = http.request({ host: target.hostname, port: target.port, method: req.method, path: req.url, headers }, (ur) => {
    entry.status = ur.statusCode
    res.writeHead(ur.statusCode, ur.headers)
    ur.on('data', (d) => {
      entry.bytes += d.length
    })
    ur.on('end', () => {
      entry.ms = Date.now() - started
    })
    ur.pipe(res)
  })
  up.on('error', (e) => {
    entry.status = 0
    entry.error = String(e.code || e.message)
    if (!res.headersSent) res.writeHead(502)
    res.end()
  })
  res.on('close', () => up.destroy())
  req.pipe(up)
}

// ── gateway shim ────────────────────────────────────────────────────────────
// Commits from before the Rust gateway (crate `gateway`) shipped the gateway
// as a Node server that needs a native addon build to run. There the rig
// stands in for the ONE gateway route playback needs, doing exactly what both
// gateways do (routes/media.ts, later crates/gateway/src/proxy/media.rs):
//   1. POST media-core /api/media/play/{kind}/{id}/grant  (capability decision)
//   2. direct play -> the proxied stream URL; else
//      GET media-core /api/media/stream/{kind}/{id}?caps  (transcoder handoff),
//      wait up to 12 s for the manifest to list a segment, answer the grant.
// Everything else under /api/media and /api/transcode is proxied untouched to
// the REAL media-core / transcoder. No tokens: the services run with
// internal-principal mode off in this mode.

function shimRoute(req, res, state, url) {
  const p = url.pathname
  const m = /^\/api\/media\/playback\/([^/]+)\/([^/]+)$/.exec(p)
  if (m && req.method === 'POST') return void shimPlayback(req, res, state, decodeURIComponent(m[1]), decodeURIComponent(m[2]))
  if (p.startsWith('/api/media')) return proxy(req, res, state, state.shim.mediaCore)
  if (p.startsWith('/api/transcode')) return proxy(req, res, state, state.shim.transcoder)
  res.writeHead(404, { 'content-type': 'application/json' })
  res.end('{"error":"not_found"}')
}

async function shimPlayback(req, res, state, kind, id) {
  const started = Date.now()
  const entry = { method: 'POST', path: req.url, status: null, bytes: 0, ms: null, shim: true }
  if (state.requests.length < 400) state.requests.push(entry)
  const send = (status, obj) => {
    const body = JSON.stringify(obj)
    entry.status = status
    entry.bytes = body.length
    entry.ms = Date.now() - started
    res.writeHead(status, { 'content-type': 'application/json' })
    res.end(body)
  }
  try {
    const chunks = []
    for await (const c of req) chunks.push(c)
    let r = {}
    try {
      r = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') || {}
    } catch { /* defaults */ }
    const list = (k, d) => (Array.isArray(r[k]) && r[k].length ? r[k] : [d])
    const caps = {
      containers: list('containers', 'mp4'), video_codecs: list('video_codecs', 'h264'),
      max_height: typeof r.max_height === 'number' ? r.max_height : 2160, hdr: !!r.hdr,
      audio_codecs: list('audio_codecs', 'aac'), aac_max_channels: Number(r.aac_max_channels) >= 2 ? Math.floor(Number(r.aac_max_channels)) : 2,
      hls_fmp4_hevc: !!r.hls_fmp4_hevc, dolby_vision: !!r.dolby_vision,
    }
    const maxBitrate = Number.isFinite(r.max_bitrate) && r.max_bitrate > 0 ? Math.floor(r.max_bitrate) : null
    const startSecs = Number.isFinite(r.start_secs) && r.start_secs > 0 ? Math.floor(r.start_secs) : null
    const forceHls = !!r.force_hls
    const mc = state.shim.mediaCore.origin
    const tc = state.shim.transcoder.origin
    const g = await fetch(`${mc}/api/media/play/${encodeURIComponent(kind)}/${encodeURIComponent(id)}/grant`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ ...caps, ...(maxBitrate ? { max_bitrate: maxBitrate } : {}) }), signal: AbortSignal.timeout(10_000),
    })
    if (g.status === 404) return send(404, { error: 'not_found' })
    if (!g.ok) return send(502, { error: 'grant_failed', upstream_status: g.status, upstream: (await g.text()).slice(0, 200) })
    const grant = await g.json()
    const durationSecs = grant?.file?.duration_secs ?? null
    if (grant.directPlay && !forceHls) {
      return send(200, { delivery: 'progressive', url: `/api/media/stream/${kind}/${id}`, durationSecs })
    }
    const q = new URLSearchParams()
    q.set('containers', caps.containers.join(','))
    q.set('video_codecs', caps.video_codecs.join(','))
    q.set('max_height', String(caps.max_height))
    q.set('hdr', String(caps.hdr))
    q.set('audio_codecs', caps.audio_codecs.join(','))
    q.set('aac_max_channels', String(caps.aac_max_channels))
    q.set('hls_fmp4_hevc', String(caps.hls_fmp4_hevc))
    if (r.native_hls) q.set('native_hls', 'true')
    if (r.alt_audio) q.set('alt_audio', 'true')
    if (caps.dolby_vision) q.set('dolby_vision', 'true')
    if (maxBitrate) q.set('max_bitrate', String(maxBitrate))
    if (startSecs) q.set('start_secs', String(startSecs))
    if (forceHls) q.set('force_transcode', 'true')
    const h = await fetch(`${mc}/api/media/stream/${encodeURIComponent(kind)}/${encodeURIComponent(id)}?${q}`, { signal: AbortSignal.timeout(10_000) })
    if (h.status === 503) return send(503, { error: 'transcoder_unavailable', upstream: (await h.text()).slice(0, 200) })
    if (!h.ok) return send(502, { error: 'transcode_start_failed', upstream_status: h.status, upstream: (await h.text()).slice(0, 200) })
    const handoff = await h.json().catch(() => null)
    const sid = handoff?.sessionId
    const manifest = handoff?.manifestUrl
    if (!sid || !manifest) return send(503, { error: 'transcoder_unavailable', upstream: JSON.stringify(handoff).slice(0, 200) })
    const deadline = Date.now() + 12_000
    let ready = false
    while (Date.now() < deadline && !ready) {
      try {
        const m = await fetch(`${tc}${manifest}`, { signal: AbortSignal.timeout(Math.max(500, deadline - Date.now())) })
        if (m.ok && /\.(?:ts|m4s)(\?|\s|$)/m.test(await m.text())) ready = true
      } catch { /* transient */ }
      if (!ready) await new Promise((x) => setTimeout(x, 250))
    }
    let trickplayUrl = null
    const base = manifest.endsWith('/index.m3u8') ? manifest.slice(0, -'/index.m3u8'.length) : null
    if (ready && base) {
      try {
        const t = await fetch(`${tc}${base}/iframe.m3u8`, { signal: AbortSignal.timeout(1000) })
        if (t.ok && (await t.text()).includes('#EXT-X-I-FRAMES-ONLY')) trickplayUrl = `${base}/iframe.m3u8`
      } catch { /* no previews */ }
    }
    const sub = handoff.subtitle && handoff.subtitle.url ? { url: handoff.subtitle.url, language: handoff.subtitle.language ?? null, forced: !!handoff.subtitle.forced } : null
    return send(200, {
      delivery: 'hls', url: handoff.masterUrl || manifest, heartbeatUrl: handoff.heartbeatUrl || null,
      stopUrl: base ? `${base}/stop` : manifest, sessionId: sid, durationSecs, subtitle: sub, trickplayUrl, manifestReady: ready,
    })
  } catch (e) {
    return send(502, { error: 'rig_shim_error', detail: String(e?.cause?.code || e?.message || e).slice(0, 200) })
  }
}
