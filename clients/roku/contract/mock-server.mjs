// A small mock of the endpoints the Roku channel uses. Response bodies are
// the files in contract/fixtures (shapes taken from the Rust handlers named in
// contract/fixtures/SOURCES.md); request validation mirrors those handlers:
// who needs a bearer, which bodies are rejected, which routes take ?t=.
import { createServer } from 'node:http'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { matches } from './rust-routes.mjs'

const dir = join(dirname(fileURLToPath(import.meta.url)), 'fixtures')
const fixture = (name) => readFileSync(join(dir, `${name}.json`), 'utf8')
export const TOKEN = 'test-device-token'
export const STREAM_TOKEN = 'tok'

const str = (v) => typeof v === 'string' && v.trim() !== ''
const int = (v) => Number.isInteger(v)
const bad = (error, status = 400) => ({ status, body: JSON.stringify({ error }) })

// auth: none | bearer | stream. `check(body, query)` returns an error reply or nothing.
const ROUTES = [
  ['GET', '/api/version', 'none', 'version'],
  ['GET', '/api/limits', 'none', 'limits'],
  ['POST', '/api/auth/device/link/start', 'bootstrap', 'link-start', (b) => (str(b?.device_id) && str(b?.device_name) && str(b?.device_platform) ? null : bad('missing_device_fields'))],
  ['POST', '/api/auth/device/link/poll', 'bootstrap', 'link-poll-authorized', (b) => (/^[A-Z2-9]{8}$/.test(b?.code ?? '') && str(b?.device_id) ? null : bad('invalid_request'))],
  ['GET', '/api/me', 'bearer', 'me'],
  ['GET', '/api/policy', 'bearer', 'policy'],
  ['GET', '/api/devices/self', 'bearer', 'devices-self'],
  ['DELETE', '/api/devices/self/{jti}', 'bearer', 'device-revoked'],
  ['GET', '/api/media/movies', 'bearer', 'movies', (_b, q) => listQuery(q)],
  ['GET', '/api/media/movies/{id}', 'bearer', 'movie'],
  ['GET', '/api/media/shows', 'bearer', 'shows', (_b, q) => listQuery(q)],
  ['GET', '/api/media/shows/{id}', 'bearer', 'show'],
  ['GET', '/api/media/shows/{id}/episodes', 'bearer', 'episodes'],
  ['GET', '/api/media/episodes', 'bearer', 'episodes-search', (_b, q) => (q.get('q') ? listQuery(q) : bad('q is required'))],
  ['GET', '/api/media/episodes/{id}', 'bearer', 'episode'],
  ['GET', '/api/media/watch', 'bearer', 'watch'],
  ['GET', '/api/media/watch/next-up', 'bearer', 'next-up'],
  // serde WatchUpsert: integers and a real boolean, or axum answers 422.
  ['POST', '/api/media/watch', 'bearer', 'ok', (b) => (['movie', 'episode'].includes(b?.media_kind) && int(b?.media_id) && int(b?.position_secs) && b.position_secs >= 0 && (b.duration_secs === undefined || int(b.duration_secs)) && typeof b.completed === 'boolean' ? null : bad('invalid watch body', 422))],
  ['GET', '/api/suggestions/{kind}', 'bearer', 'suggestions'],
  ['POST', '/api/media/playback/{kind}/{id}', 'bearer', null, (b) => (Array.isArray(b?.containers) && Array.isArray(b?.video_codecs) && Array.isArray(b?.audio_codecs) && (b.start_secs === undefined || (int(b.start_secs) && b.start_secs > 0)) ? null : bad('caps'))],
  ['GET', '/api/media/subtitles/{kind}/{id}', 'bearer', 'subtitles'],
  ['GET', '/api/media/subtitles/{kind}/{id}/file', 'bearer', 'vtt', (_b, q) => (q.get('language') && q.get('source') ? null : bad('missing query'))],
  ['GET', '/api/media/images/tmdb/{name}', 'bearer', 'image', (_b, q) => (/^\d+$/.test(q.get('w') ?? '') ? null : bad('w'))],
  ['GET', '/api/media/stream/{kind}/{id}', 'stream', 'bytes'],
  ['GET', '/api/transcode/session/{id}/index.m3u8', 'stream', 'm3u8'],
  ['GET', '/api/transcode/session/{id}/{segment}', 'stream', 'asset'],
  ['POST', '/api/transcode/session/{id}/heartbeat', 'stream', 'ok'],
  ['POST', '/api/transcode/session/{id}/stop', 'stream', 'ok'],
  ['GET', '/api/iptv/categories', 'bearer', 'categories', (_b, q) => (['live', 'vod', 'series'].includes(q.get('kind')) ? null : bad('invalid_kind'))],
  ['GET', '/api/iptv/live', 'bearer', 'live'],
  ['GET', '/api/iptv/epg/grid', 'bearer', 'epg-grid', (_b, q) => (Date.parse(q.get('from')) < Date.parse(q.get('to')) ? null : bad('invalid_window'))],
  ['POST', '/api/iptv/stream/live/{id}/grant', 'bearer', 'live-grant'],
  ['DELETE', '/api/iptv/sessions/{id}', 'bearer', 'ok'],
  ['GET', '/api/iptv/stream/live/{id}/remux/index.m3u8', 'stream', 'm3u8'],
  ['GET', '/api/iptv/stream/live/{id}/remux/seg', 'stream', 'bytes'],
  ['GET', '/api/dvr/recordings', 'bearer', 'dvr-list'],
  ['POST', '/api/dvr/recordings', 'bearer', 'dvr-scheduled', (b) => (int(b?.channel_stream_id) && str(b?.channel_name) && str(b?.title) && Date.parse(b?.start_utc) < Date.parse(b?.stop_utc) ? null : bad('invalid_time'))],
]

function listQuery(q) {
  for (const k of ['limit', 'offset']) if (q.has(k) && !/^\d+$/.test(q.get(k))) return bad(`bad ${k}`)
  return null
}

const RAW = {
  vtt: ['text/vtt', 'WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\n'],
  m3u8: ['application/vnd.apple.mpegurl', '#EXTM3U\n#EXT-X-TARGETDURATION:3\n#EXTINF:3,\nseg_00000.ts?t=tok\n'],
  asset: ['application/octet-stream', 'asset'],
  bytes: ['application/octet-stream', 'bytes'],
  image: ['image/jpeg', 'jpeg'],
}

export function startMock() {
  const log = []
  const server = createServer(async (req, res) => {
    const url = new URL(req.url, 'http://mock.invalid')
    const chunks = []
    for await (const c of req) chunks.push(c)
    const text = Buffer.concat(chunks).toString('utf8')
    const entry = { method: req.method, path: url.pathname, headers: req.headers, body: text }
    log.push(entry)
    const send = (status, body, type = 'application/json') => {
      entry.status = status
      res.writeHead(status, { 'content-type': type })
      res.end(body)
    }
    const route = ROUTES.filter(([method, pattern]) => method === req.method && matches(pattern, url.pathname)).sort((a, b) => a[1].split('{').length - b[1].split('{').length)[0]
    if (!route) return send(404, JSON.stringify({ error: 'not_found' }))
    const [, , auth, name, check] = route
    const bearer = req.headers.authorization
    if (auth === 'bearer') {
      if (!bearer) return send(401, JSON.stringify({ error: 'unauthenticated' }))
      if (bearer !== `Bearer ${TOKEN}`) return send(401, JSON.stringify({ error: 'unauthenticated', reason: 'invalid_bearer' }))
    }
    // crates/auth/src/csrf.rs native_bootstrap: only a cookie-less, origin-less
    // request skips the origin gate.
    if (auth === 'bootstrap' && (req.headers.cookie || req.headers.origin)) return send(403, JSON.stringify({ error: 'forbidden', reason: 'origin' }))
    if (auth === 'stream' && url.searchParams.get('t') !== STREAM_TOKEN) return send(401, JSON.stringify({ error: 'invalid_token' }))
    let body
    if (text) {
      if (!(req.headers['content-type'] ?? '').includes('application/json')) return send(415, JSON.stringify({ error: 'content_type' }))
      try {
        body = JSON.parse(text)
      } catch {
        return send(400, JSON.stringify({ error: 'invalid_json' }))
      }
    }
    const refused = check?.(body, url.searchParams)
    if (refused) return send(refused.status, refused.body)
    if (name === null) return send(200, fixture(body.force_hls || body.start_secs ? 'playback-hls' : 'playback-direct'))
    if (RAW[name]) return send(200, RAW[name][1], RAW[name][0])
    send(200, fixture(name))
  })
  return new Promise((done) => server.listen(0, '127.0.0.1', () => done({ server, log, origin: `http://127.0.0.1:${server.address().port}` })))
}

export const mockRoutes = ROUTES.map(([method, path, auth]) => ({ method, path, auth }))
