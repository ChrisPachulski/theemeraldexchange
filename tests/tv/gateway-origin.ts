// How does a packaged TV app get past the REAL gateway's origin checks?
//
// Boots target/debug/eex-gateway (build: cargo build -p gateway --bin
// eex-gateway) through the integration helper, with ALLOWED_ORIGINS set to a
// stand-in for the hosted site, and replays what each kind of TV client
// sends. It changes nothing on the server: it records what the gateway
// answers today, for three page origins:
//
//   "null"                                  Tizen / webOS (file://)
//   https://appassets.androidplatform.net   the Android TV WebView host
//   (no Origin header)                      a native client, for reference
//
// and runs the whole link-code pairing (start -> claim -> poll -> Bearer).
//
//   EEX_GATEWAY_BIN=$PWD/target/debug/eex-gateway npx tsx tests/tv/gateway-origin.ts
//
// Writes tests/tv/results/gateway-origin.json. Exit 1 only if the gateway
// could not be started or the native-client reference pairing fails.

import { spawn } from 'child_process'
import { mkdirSync, writeFileSync } from 'fs'
import { hkdfSync } from 'crypto'
import { EncryptJWT } from 'jose'
import { E2E_ADMIN_SUB, E2E_SESSION_SECRET } from '../e2e/helpers/session'

const PORT = Number(process.env.EEX_E2E_BACKEND_PORT ?? 3125)
const BASE = `http://127.0.0.1:${PORT}`
const SITE = 'https://exchange.example.test'
const ORIGINS: Array<[string, string | null]> = [
  ['tizen/webos (Origin: null)', 'null'],
  ['android tv (appassets)', 'https://appassets.androidplatform.net'],
  ['hosted site (allow-listed)', SITE],
  ['native (no Origin)', null],
]

type Shot = { status: number; acao: string | null; acac: string | null; body: string }

async function call(method: string, path: string, opts: { origin?: string | null; bearer?: string; cookie?: string; body?: unknown; preflight?: string } = {}): Promise<Shot> {
  const headers: Record<string, string> = {}
  if (opts.origin) headers.Origin = opts.origin
  if (opts.bearer) headers.Authorization = `Bearer ${opts.bearer}`
  if (opts.cookie) headers.Cookie = opts.cookie
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  if (opts.preflight) {
    headers['Access-Control-Request-Method'] = opts.preflight
    headers['Access-Control-Request-Headers'] = 'authorization,content-type'
  }
  const res = await fetch(BASE + path, { method, headers, body: opts.body === undefined ? undefined : JSON.stringify(opts.body) })
  return {
    status: res.status,
    acao: res.headers.get('access-control-allow-origin'),
    acac: res.headers.get('access-control-allow-credentials'),
    body: (await res.text()).slice(0, 200),
  }
}

async function adminCookie(): Promise<string> {
  const key = new Uint8Array(hkdfSync('sha256', E2E_SESSION_SECRET, '', 'eex/session/v1', 32))
  const jwe = await new EncryptJWT({ sub: E2E_ADMIN_SUB, username: 'e2e-admin', role: 'admin', auth_mode: 'local' })
    .setProtectedHeader({ alg: 'dir', enc: 'A256GCM' })
    .setIssuedAt()
    .setExpirationTime('1h')
    .encrypt(key)
  return `eex.session=${jwe}`
}

/** start -> claim (a member on the hosted site) -> poll, as a client whose
 *  requests carry `origin`. Returns each step and whether a token came back. */
async function pair(origin: string | null, deviceId: string) {
  const start = await call('POST', '/api/auth/device/link/start', { origin, body: { device_id: deviceId, device_name: 'TV', device_platform: 'tizen' } })
  let code = ''
  try {
    code = (JSON.parse(start.body) as { code?: string }).code ?? ''
  } catch {
    /* refused */
  }
  if (!code) return { start, claim: null, poll: null, me: null, token: '', paired: false }
  const claim = await call('POST', '/api/auth/device/link/claim', { origin: SITE, cookie: await adminCookie(), body: { code } })
  const res = await fetch(BASE + '/api/auth/device/link/poll', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...(origin ? { Origin: origin } : {}) },
    body: JSON.stringify({ code, device_id: deviceId }),
  })
  const text = await res.text()
  const poll: Shot = { status: res.status, acao: res.headers.get('access-control-allow-origin'), acac: res.headers.get('access-control-allow-credentials'), body: text.replace(/"token":"[^"]+"/, '"token":"<redacted>"').slice(0, 200) }
  let token = ''
  try {
    token = (JSON.parse(text) as { token?: string }).token ?? ''
  } catch {
    /* refused */
  }
  const me = token ? await call('GET', '/api/me', { origin, bearer: token }) : null
  return { start, claim, poll, me, token, paired: !!token && me?.status === 200 }
}

async function main() {
  const server = spawn('npx', ['tsx', 'tests/e2e/helpers/integrationServer.ts'], {
    env: { ...process.env, EEX_E2E_BACKEND_PORT: String(PORT), EEX_E2E_STUB_PORT: String(PORT + 1), EEX_E2E_ALLOWED_ORIGINS: SITE },
    stdio: 'ignore',
    detached: true,
  })
  const stop = () => {
    try {
      process.kill(-server.pid!, 'SIGTERM')
    } catch {
      /* already gone */
    }
  }
  try {
    let up = false
    for (let i = 0; i < 80 && !up; i++) {
      await new Promise((r) => setTimeout(r, 250))
      up = await fetch(BASE + '/api/health').then((r) => r.ok, () => false)
    }
    if (!up) throw new Error('the gateway did not start (is target/debug/eex-gateway built? set EEX_GATEWAY_BIN)')

    const result: Record<string, unknown> = { gateway: BASE, allowedOrigins: [SITE], generatedAt: new Date().toISOString(), origins: {} }
    const out = result.origins as Record<string, unknown>
    const show = (s: Shot | null) => (s ? `${s.status} ACAO=${s.acao === null ? '(none)' : `"${s.acao}"`}` : 'n/a')
    // A device token obtained the way a native client does, to see what an
    // already-paired packaged page would get with it.
    const reference = await pair(null, 'device-ref-0123456789abcdef')
    let n = 0
    for (const [label, origin] of ORIGINS) {
      const preflight = origin ? await call('OPTIONS', '/api/auth/device/link/start', { origin, preflight: 'POST' }) : null
      const { token: _token, ...pairing } = await pair(origin, `device-${n++}-0123456789abcdef`)
      const bearerGet = reference.token ? await call('GET', '/api/me', { origin, bearer: reference.token }) : null
      // A Bearer-only state change: a claim of a code that does not exist
      // (404 unknown_code = it passed the Origin gate; 403 = it did not).
      const bearerPost = reference.token
        ? await call('POST', '/api/auth/device/link/claim', { origin, bearer: reference.token, body: { code: 'ZZZZZZZZ' } })
        : null
      out[label] = { preflight, ...pairing, withAToken: { bearerGet, bearerPost } }
      console.log(
        `${label.padEnd(28)} preflight ${show(preflight)} | link/start ${show(pairing.start)}${pairing.start.status >= 400 ? ` ${pairing.start.body}` : ''}` +
          ` | paired=${pairing.paired} | with a token: GET /api/me ${show(bearerGet)}, POST ${show(bearerPost)}`,
      )
    }
    mkdirSync('tests/tv/results', { recursive: true })
    writeFileSync('tests/tv/results/gateway-origin.json', JSON.stringify(result, null, 2) + '\n')
    if (!reference.paired) throw new Error('reference pairing (no Origin) failed')
  } finally {
    stop()
  }
}

main().then(
  () => process.exit(0),
  (err) => {
    console.error(String(err))
    process.exit(1)
  },
)
