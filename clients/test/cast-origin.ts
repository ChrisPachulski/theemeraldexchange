// Which origins may host the Cast receiver page, asked of the REAL gateway.
//
// Boots eex-gateway with a stub media-core / transcoder / iptv behind it and
// loads clients/chromecast/receiver/ in headless Chromium from three places:
//
//   same       the gateway's own origin (it serves the page, SERVE_SPA)
//   allowed    another origin that is in ALLOWED_ORIGINS (the hosted site of a
//              split deployment)
//   elsewhere  another origin that is not
//
// A cookie-signed web session mints the grants, as the browser sender does.
// The receiver page then gets ONLY the grant, and has to read every stream
// with the `?t=` token alone: no cookie, no Authorization header.
//
//   EEX_GATEWAY_BIN=/path/to/eex-gateway npx tsx clients/test/cast-origin.ts
//
// Prints one line per check; exits 1 when an answer differs from what
// clients/chromecast/README.md states.

import { spawn } from 'node:child_process'
import { createHmac, hkdfSync, randomUUID } from 'node:crypto'
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createServer, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { EncryptJWT } from 'jose'
// @ts-expect-error plain ES module without types
import { launchChromium } from '../shared/browser.mjs'
import { E2E_ADMIN_SUB, E2E_SESSION_SECRET } from '../../tests/e2e/helpers/session'
import { RECEIVER_SDK_URL } from './fake-cast'

const ROOT = resolve(import.meta.dirname, '../..')
const BIN = process.env.EEX_GATEWAY_BIN ?? join(ROOT, 'target/debug/eex-gateway')
const PORT = Number(process.env.EEX_CAST_PORT ?? 3135)
const GATEWAY = `http://127.0.0.1:${PORT}`
const STREAM_SECRET = 'stream-token-secret-test-placeholder-xxxxxxxxx'
const RECEIVER = join(ROOT, 'clients/chromecast/receiver')
const HLS = join(ROOT, 'tests/fixtures/hls-alt-audio')

/** The fake receiver SDK, with nobody on the other end of its port. */
const SDK = readFileSync(join(import.meta.dirname, 'fake-cast.js'), 'utf-8').replace(/^export /gm, '') + '\ninstallReceiverSdk(window, { post() {}, on() {} })'

let failed = 0
function check(name: string, got: unknown, want: unknown) {
  const ok = JSON.stringify(got) === JSON.stringify(want)
  if (!ok) failed += 1
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}: ${JSON.stringify(got)}${ok ? '' : ` (expected ${JSON.stringify(want)})`}`)
}

const listen = (server: Server) =>
  new Promise<string>((done) => server.listen(0, '127.0.0.1', () => done(`http://127.0.0.1:${(server.address() as AddressInfo).port}`)))

/** Requests the sidecars saw, so a check can tell "reached the transcoder". */
const upstream: string[] = []

function sidecars(): Server {
  return createServer((req, res) => {
    const url = new URL(req.url ?? '/', 'http://x')
    upstream.push(`${req.method} ${url.pathname}`)
    const json = (body: unknown) => {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify(body))
    }
    const p = url.pathname
    // Movie 7 direct-plays, movie 42 needs the transcoder.
    if (/\/play\/movie\/\d+\/grant$/.test(p)) return json({ directPlay: p.includes('/7/'), file: { duration_secs: 3600 } })
    if (p.endsWith('/media/stream/movie/42')) {
      const s = '/api/transcode/session/s1'
      return json({ sessionId: 's1', manifestUrl: `${s}/index.m3u8`, masterUrl: `${s}/master.m3u8`, heartbeatUrl: `${s}/heartbeat`, subtitle: { url: `${s}/sub_0.vtt`, language: 'en', forced: false } })
    }
    if (p.endsWith('/media/stream/movie/7')) {
      res.writeHead(206, { 'content-type': 'video/mp4', 'content-range': 'bytes 0-3/4', 'accept-ranges': 'bytes' })
      return res.end('film')
    }
    if (p.endsWith('.vtt')) {
      res.writeHead(200, { 'content-type': 'text/vtt' })
      return res.end('WEBVTT\n')
    }
    if (p.endsWith('/index.m3u8')) {
      res.writeHead(200, { 'content-type': 'application/vnd.apple.mpegurl' })
      return res.end(readFileSync(join(HLS, '0.m3u8')))
    }
    const file = join(HLS, p.split('/').pop() ?? '')
    if (req.method === 'GET' && existsSync(file) && /\.(m3u8|mpegts)$/.test(file)) {
      res.writeHead(200, { 'content-type': file.endsWith('.m3u8') ? 'application/vnd.apple.mpegurl' : 'video/mp2t' })
      return res.end(readFileSync(file))
    }
    json({ ok: true })
  })
}

/** A plain static host for the receiver, standing in for "somewhere else". */
function staticHost(): Server {
  return createServer((req, res) => {
    const name = new URL(req.url ?? '/', 'http://x').pathname.replace(/^\/cast\//, '')
    const file = join(RECEIVER, name)
    if (name.includes('..') || !existsSync(file)) {
      res.writeHead(404)
      return res.end()
    }
    const type = name.endsWith('.html') ? 'text/html' : name.endsWith('.js') ? 'text/javascript' : 'image/png'
    res.writeHead(200, { 'content-type': type })
    res.end(readFileSync(file))
  })
}

function streamToken(kind: string, rid: string, ttl: number): string {
  const now = Math.floor(Date.now() / 1000)
  const canonical = JSON.stringify({ exp: now + ttl, iat: now, jti: randomUUID(), k: kind, nbf: Math.min(now, now + ttl), rid, sub: E2E_ADMIN_SUB, v: 1 })
  return `${Buffer.from(canonical).toString('base64url')}.${createHmac('sha256', STREAM_SECRET).update(canonical).digest('base64url')}`
}

async function main() {
  const work = mkdtempSync(join(tmpdir(), 'eex-cast-'))
  mkdirSync(join(work, 'dist'), { recursive: true })
  writeFileSync(join(work, 'dist/index.html'), '<!doctype html><title>spa</title>')
  cpSync(RECEIVER, join(work, 'dist/cast'), { recursive: true })

  const side = sidecars()
  const allowedHost = staticHost()
  const otherHost = staticHost()
  const [stub, allowed, elsewhere] = await Promise.all([listen(side), listen(allowedHost), listen(otherHost)])

  const db = (name: string) => join(work, name)
  const gateway = spawn(BIN, [], {
    cwd: work,
    stdio: process.env.DEBUG ? 'inherit' : 'ignore',
    env: {
      PATH: process.env.PATH ?? '/usr/bin:/bin',
      NODE_ENV: 'test',
      PORT: String(PORT),
      SESSION_SECRET: E2E_SESSION_SECRET,
      STREAM_TOKEN_SECRET: STREAM_SECRET,
      DEVICE_TOKEN_SECRET: 'device-token-secret-test-placeholder-yyyyyyyyy',
      INTERNAL_PRINCIPAL_SECRET: 'internal-principal-secret-test-placeholder-zzz',
      ADMIN_SUBS: E2E_ADMIN_SUB,
      SERVE_SPA: '1',
      ALLOWED_ORIGINS: allowed,
      USE_MEDIA_CORE: '1',
      MEDIA_CORE_URL: stub,
      MEDIA_TRANSCODER_URL: stub,
      IPTV_SERVICE_URL: stub,
      SONARR_URL: stub, SONARR_API_KEY: 'x', RADARR_URL: stub, RADARR_API_KEY: 'x', SAB_URL: stub, SAB_API_KEY: 'x',
      SERVER_DB_PATH: db('server.db'), MEDIA_DB_PATH: db('media.db'), RECOMMENDER_DB_PATH: db('exchange.db'),
      REJECTIONS_PATH: db('a.json'), USER_FEEDBACK_PATH: db('b.json'), USER_WATCHLIST_PATH: db('c.json'), USER_POLICIES_PATH: db('d.json'),
      USAGE_LOG_PATH: db('e.jsonl'), GRAB_LOG_PATH: db('f.jsonl'), DB_BACKUP_DIR: db('backups'),
    },
  })
  const browser = await launchChromium()
  try {
    let up = false
    for (let i = 0; i < 120 && !up; i++) {
      await new Promise((r) => setTimeout(r, 250))
      up = await fetch(`${GATEWAY}/api/health`).then((r) => r.ok, () => false)
    }
    if (!up) throw new Error(`the gateway did not start (EEX_GATEWAY_BIN=${BIN})`)

    // --- the sender: a cookie-signed web session mints the grant -----------
    const key = new Uint8Array(hkdfSync('sha256', E2E_SESSION_SECRET, '', 'eex/session/v1', 32))
    const cookie = `eex.session=${await new EncryptJWT({ sub: E2E_ADMIN_SUB, username: 'e2e-admin', role: 'admin', auth_mode: 'local' })
      .setProtectedHeader({ alg: 'dir', enc: 'A256GCM' })
      .setIssuedAt()
      .setExpirationTime('1h')
      .encrypt(key)}`
    const mint = (id: number, origin: string, headers: Record<string, string> = { cookie }) =>
      fetch(`${GATEWAY}/api/media/playback/movie/${id}`, {
        method: 'POST',
        headers: { origin, 'content-type': 'application/json', ...headers },
        body: JSON.stringify({ containers: ['mp4'], video_codecs: ['h264'], hdr: false, alt_audio: true }),
      })
    check('grant, web session on the server itself', (await mint(42, GATEWAY)).status, 200)
    const split = await mint(42, allowed)
    check('grant, web session on the allow-listed site', [split.status, split.headers.get('access-control-allow-origin') === allowed], [200, true])
    check('grant, the same cookie from an unknown origin', (await mint(42, elsewhere)).status, 403)
    check('grant without a session', (await mint(42, GATEWAY, {})).status, 401)
    const hls = (await split.json()) as Record<string, string>
    const direct = (await (await mint(7, GATEWAY)).json()) as Record<string, string>
    check('grant kinds', [hls.delivery, direct.delivery], ['hls', 'progressive'])
    check('the grant answer carries no cookie, bearer or session secret', /eex\.session|bearer|eyJhbGciOiJkaXI/i.test(JSON.stringify([hls, direct])), false)

    // --- the receiver page, per hosting ------------------------------------
    for (const [label, origin] of [['same', GATEWAY], ['allowed', allowed], ['elsewhere', elsewhere]] as const) {
      const context = await browser.newContext()
      const page = await context.newPage()
      const sent: Array<Record<string, string>> = []
      page.on('request', (r: { url(): string; headers(): Record<string, string> }) => {
        if (r.url().includes('/api/')) sent.push(r.headers())
      })
      await context.route(RECEIVER_SDK_URL, (route: { fulfill(o: object): unknown }) =>
        route.fulfill({ status: 200, contentType: 'text/javascript', body: SDK }),
      )
      await page.goto(`${origin}/cast/index.html`)
      await page.waitForFunction('window.__device && window.__device.started')
      check(`[${label}] page origin`, await page.evaluate('location.origin'), origin)

      const read = (url: string, method = 'GET') =>
        page.evaluate(
          async ([u, m]: string[]) => {
            try {
              const r = await fetch(u, { method: m, credentials: 'omit' })
              await r.arrayBuffer()
              return r.status
            } catch {
              return 'blocked'
            }
          },
          [GATEWAY + url, method],
        )
      const readable = label !== 'elsewhere'
      const out = (await page.evaluate(
        async ([server, grant]: [string, object]) => {
          const load = { media: { customData: { serverUrl: server, grant, item: { kind: 'movie', id: 42 }, startSecs: 60 } } }
          const w = window as unknown as { __device: { interceptors: { LOAD(l: object): Promise<{ media?: { contentUrl?: string; hlsVideoSegmentFormat?: string } }> } } }
          const r = await w.__device.interceptors.LOAD(load)
          return { url: r.media?.contentUrl ?? null, format: r.media?.hlsVideoSegmentFormat ?? null }
        },
        [GATEWAY, hls] as [string, object],
      )) as { url: string | null; format: string | null }
      check(`[${label}] the receiver code reads the playlist by token`, out.format, readable ? 'mpeg2_ts' : null)

      check(`[${label}] master playlist`, await read(hls.url), readable ? 200 : 'blocked')
      const token = new URL(GATEWAY + hls.url).searchParams.get('t')
      const session = '/api/transcode/session/s1'
      check(`[${label}] audio rendition`, await read(`${session}/French.m3u8?t=${token}`), readable ? 200 : 'blocked')
      check(`[${label}] segment`, await read(`${session}/0_000.mpegts?t=${token}`), readable ? 200 : 'blocked')
      check(`[${label}] sidecar subtitle`, await read((hls.subtitle as unknown as { url: string }).url), readable ? 200 : 'blocked')
      check(`[${label}] direct-play file read by script`, await read(direct.url), readable ? 206 : 'blocked')
      const before = upstream.filter((u) => u.endsWith('/heartbeat')).length
      check(`[${label}] heartbeat`, await read(hls.heartbeatUrl, 'POST'), readable ? 200 : 'blocked')
      check(`[${label}] ... and it reached the transcoder`, upstream.filter((u) => u.endsWith('/heartbeat')).length - before, 1)
      check(`[${label}] stop`, await read(hls.stopUrl, 'POST'), readable ? 200 : 'blocked')
      check(`[${label}] live channel playlist`, await read(`/api/iptv/stream/live/9/remux/index.m3u8?t=${streamToken('remux', '9', 600)}`), readable ? 200 : 'blocked')
      check(`[${label}] an expired token`, await read(`${session}/index.m3u8?t=${streamToken('remux', 'media:session:s1', -60)}`), readable ? 401 : 'blocked')
      check(`[${label}] a token for another session`, await read(`/api/transcode/session/s2/index.m3u8?t=${token}`), readable ? 401 : 'blocked')
      check(`[${label}] the token does not open the rest of the API`, await read(`/api/me?t=${token}`), readable ? 401 : 'blocked')
      check(`[${label}] nothing but the token was sent`, sent.some((h) => 'cookie' in h || 'authorization' in h), false)
      await context.close()
    }

    const preflight = await fetch(`${GATEWAY}${direct.url}`, {
      method: 'OPTIONS',
      headers: { origin: allowed, 'access-control-request-method': 'GET', 'access-control-request-headers': 'range' },
    })
    console.log(`INFO  preflight asking for Range from the allow-listed origin: ${preflight.status}, allow-headers "${preflight.headers.get('access-control-allow-headers')}"`)
    const page = await fetch(`${GATEWAY}/cast/index.html`)
    console.log(`INFO  receiver page served by the gateway: ${page.status}, x-frame-options ${page.headers.get('x-frame-options')}, csp ${page.headers.get('content-security-policy')}`)
  } finally {
    await browser.close()
    gateway.kill('SIGTERM')
    side.close()
    allowedHost.close()
    otherHost.close()
    rmSync(work, { recursive: true, force: true })
  }
}

main().then(
  () => {
    console.log(failed ? `${failed} check(s) FAILED` : 'all checks passed')
    process.exit(failed ? 1 : 0)
  },
  (err) => {
    console.error(err)
    process.exit(1)
  },
)
