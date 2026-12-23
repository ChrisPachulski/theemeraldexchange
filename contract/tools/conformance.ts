// The contract conformance runner.
//
//   npx tsx contract/tools/conformance.ts server
//       Boot the REAL gateway (target/debug/eex-gateway, or EEX_GATEWAY_BIN)
//       against the e2e stub upstreams, replay tests/vectors/api-auth.json
//       and api-gateway.json over HTTP, sweep every gateway-native GET, send
//       every client-reachable operation anonymously, and validate each real
//       response against contract/openapi.json.
//       Writes contract/reports/server-http.json.
//
//   npx tsx contract/tools/conformance.ts client <recording.jsonl|.har> [name]
//       Report a client's conformance pass rate from the requests it made
//       (JSONL of {method, path, status, requestBody, responseBody} or a HAR).
//       Writes contract/reports/client-<name>.json.
//
//   npx tsx contract/tools/conformance.ts record <listen> <target> <out.jsonl>
//       A recording reverse proxy: put it between a client and the gateway
//       to capture that client's requests for the `client` mode.
import { spawn, type ChildProcess } from 'child_process'
import { hkdfSync } from 'crypto'
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'fs'
import { createServer, request as httpRequest } from 'http'
import { createServer as netServer } from 'net'
import { tmpdir } from 'os'
import { dirname, join } from 'path'
import { EncryptJWT } from 'jose'
import { startStubUpstreams } from '../../tests/e2e/helpers/stubUpstreams.ts'
import { Contract, ROOT, readRecording, report, type Exchange } from './contractLib.ts'

const SESSION_SECRET = 'test-secret-test-secret-test-secret-test-secret'
const MEMBER = { sub: 'local:01JE2E000000000000000MEMBR', username: 'Contract Member', role: 'user' }
const ADMIN = { sub: 'local:01JE2E000000000000000ADMNN', username: 'Contract Admin', role: 'admin' }

type Step = {
  name?: string
  as: string
  method: string
  template: string
  path: string
  body?: unknown
  status: number
  body_contains?: unknown
  capture?: Record<string, string>
}
type VectorFile = { service: string; flows: { name: string; requires?: string[]; steps: Step[] }[] }

function freePort(): Promise<number> {
  return new Promise((res, rej) => {
    const s = netServer()
    s.once('error', rej)
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address() as { port: number }
      s.close(() => res(port))
    })
  })
}

async function cookie(who: typeof MEMBER): Promise<string> {
  const key = new Uint8Array(hkdfSync('sha256', SESSION_SECRET, '', 'eex/session/v1', 32))
  const jwe = await new EncryptJWT({ ...who, auth_mode: 'local' })
    .setProtectedHeader({ alg: 'dir', enc: 'A256GCM' })
    .setIssuedAt()
    .setExpirationTime('1h')
    .encrypt(key)
  return `eex.session=${jwe}`
}

function contains(got: unknown, want: unknown): boolean {
  if (Array.isArray(want)) {
    return Array.isArray(got) && got.length === want.length && want.every((w, i) => contains(got[i], w))
  }
  if (want && typeof want === 'object') {
    if (!got || typeof got !== 'object') return false
    return Object.entries(want).every(([k, w]) => contains((got as Record<string, unknown>)[k], w))
  }
  return got === want
}

function fill<T>(value: T, vars: Record<string, string>): T {
  if (typeof value === 'string') {
    return value.replace(/\{\{(\w+)\}\}/g, (_, k: string) => vars[k] ?? `{{${k}}}`) as T
  }
  if (Array.isArray(value)) return value.map((v) => fill(v, vars)) as T
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, fill(v, vars)])) as T
  }
  return value
}

function pointer(doc: unknown, ptr: string): unknown {
  return ptr
    .split('/')
    .slice(1)
    .reduce<unknown>((v, k) => (v == null ? undefined : (v as Record<string, unknown>)[k]), doc)
}

async function waitFor(url: string, ms: number): Promise<void> {
  const until = Date.now() + ms
  for (;;) {
    try {
      const r = await fetch(url)
      if (r.ok) return
    } catch {
      // not listening yet
    }
    if (Date.now() > until) throw new Error(`gateway did not answer ${url} within ${ms} ms`)
    await new Promise((r) => setTimeout(r, 150))
  }
}

async function bootGateway(): Promise<{ base: string; stop: () => void }> {
  const bin = process.env.EEX_GATEWAY_BIN ?? join(ROOT, 'target', 'debug', 'eex-gateway')
  if (!existsSync(bin)) {
    throw new Error(`no gateway binary at ${bin}; build it: cargo build -p gateway --bin eex-gateway`)
  }
  const [port, stubPort] = [await freePort(), await freePort()]
  const { server: stub } = await startStubUpstreams(stubPort)
  const dataDir = mkdtempSync(join(tmpdir(), 'eex-contract-'))
  const data = (name: string) => join(dataDir, name)
  const STUB = `http://127.0.0.1:${stubPort}`
  // Pinned environment, nothing inherited but PATH: placeholder secrets only.
  const env: Record<string, string> = {
    PATH: process.env.PATH ?? '/usr/bin:/bin',
    NODE_ENV: 'test',
    RUST_LOG: 'error',
    PORT: String(port),
    SESSION_SECRET,
    STREAM_TOKEN_SECRET: 'stream-token-secret-test-placeholder-xxxxxxxxx',
    DEVICE_TOKEN_SECRET: 'device-token-secret-test-placeholder-yyyyyyyyy',
    INTERNAL_PRINCIPAL_SECRET: 'internal-principal-secret-test-placeholder-zzz',
    SERVE_SPA: '0',
    MIN_FREE_GB: '100',
    SERVER_DB_PATH: data('server.db'),
    MEDIA_DB_PATH: data('media.db'),
    RECOMMENDER_DB_PATH: data('exchange.db'),
    REJECTIONS_PATH: data('rejections.json'),
    USER_FEEDBACK_PATH: data('user-feedback.json'),
    USER_WATCHLIST_PATH: data('user-watchlist.json'),
    USER_POLICIES_PATH: data('user-policies.json'),
    USAGE_LOG_PATH: data('usage.jsonl'),
    GRAB_LOG_PATH: data('grabs.jsonl'),
    DB_BACKUP_DIR: data('backups'),
    SONARR_URL: `${STUB}/sonarr`,
    SONARR_API_KEY: 'test-sonarr-key',
    RADARR_URL: `${STUB}/radarr`,
    RADARR_API_KEY: 'test-radarr-key',
    SAB_URL: `${STUB}/sab`,
    SAB_API_KEY: 'test-sab-key',
    USE_MEDIA_CORE: '1',
    MEDIA_CORE_URL: `${STUB}/media-core`,
    MEDIA_TRANSCODER_URL: `${STUB}/transcoder`,
    IPTV_SERVICE_URL: `${STUB}/iptv`,
    DVR_ENABLED: '1',
  }
  const gateway: ChildProcess = spawn(bin, [], { env, stdio: ['ignore', 'ignore', 'inherit'] })
  const stop = () => {
    gateway.kill('SIGTERM')
    stub.close()
  }
  const base = `http://127.0.0.1:${port}`
  try {
    await waitFor(`${base}/api/health`, 30_000)
  } catch (e) {
    stop()
    throw e
  }
  // The two members the vectors name. The gateway has no test-only route, so
  // their rows go straight into the throwaway server.db it just migrated.
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(data('server.db'))
  for (const m of [MEMBER, ADMIN]) {
    db.prepare(
      'INSERT INTO members (sub, display_name, role, auth_mode, invited_by, joined_at, revoked_at) VALUES (?, ?, ?, ?, NULL, ?, NULL)',
    ).run(m.sub, m.username, m.role, 'local', new Date().toISOString())
  }
  db.close()
  return { base, stop }
}

async function send(
  base: string,
  method: string,
  path: string,
  headers: Record<string, string>,
  body: unknown,
): Promise<{ status: number; contentType: string; json: unknown }> {
  const h: Record<string, string> = { origin: base, ...headers }
  if (body !== undefined) h['content-type'] = 'application/json'
  const res = await fetch(base + path, {
    method,
    headers: h,
    body: body === undefined ? undefined : JSON.stringify(body),
    redirect: 'manual',
  })
  const contentType = res.headers.get('content-type') ?? ''
  const text = await res.text()
  let json: unknown
  try {
    json = text ? JSON.parse(text) : undefined
  } catch {
    json = undefined
  }
  return { status: res.status, contentType, json }
}

function writeReport(rel: string, value: unknown): void {
  const file = join(ROOT, rel)
  mkdirSync(dirname(file), { recursive: true })
  writeFileSync(file, JSON.stringify(value, null, 2) + '\n')
}

async function server(): Promise<number> {
  const contract = new Contract()
  const { base, stop } = await bootGateway()
  const creds: Record<string, Record<string, string>> = {
    anonymous: {},
    member: { cookie: await cookie(MEMBER), 'x-eex-expected-sub': MEMBER.sub },
    admin: { cookie: await cookie(ADMIN) },
  }
  const exchanges: Exchange[] = []
  const stepFailures: string[] = []
  const skipped: string[] = []
  try {
    // 1. The shared vectors, over real HTTP through every edge layer.
    for (const rel of ['tests/vectors/api-auth.json', 'tests/vectors/api-gateway.json']) {
      const file = JSON.parse(readFileSync(join(ROOT, rel), 'utf8')) as VectorFile
      for (const flow of file.flows) {
        if (flow.requires?.length) {
          skipped.push(`${rel}: ${flow.name} (needs ${flow.requires.join(', ')})`)
          continue
        }
        const vars: Record<string, string> = {}
        for (const step of flow.steps) {
          const actor = fill(step.as, vars)
          const headers = actor.startsWith('bearer:')
            ? { authorization: `Bearer ${actor.slice(7)}` }
            : creds[actor]
          if (!headers) throw new Error(`unknown actor ${actor}`)
          const path = fill(step.path, vars)
          const body = step.body === undefined ? undefined : fill(step.body, vars)
          const res = await send(base, step.method, path, headers, body)
          const who = `${flow.name} / ${step.method} ${step.name ?? path}`
          if (res.status !== step.status) stepFailures.push(`${who}: expected ${step.status}, got ${res.status}`)
          if (step.body_contains !== undefined && !contains(res.json, fill(step.body_contains, vars))) {
            stepFailures.push(`${who}: body does not contain ${JSON.stringify(step.body_contains)}`)
          }
          for (const [name, ptr] of Object.entries(step.capture ?? {})) {
            const v = pointer(res.json, ptr)
            if (v === undefined) stepFailures.push(`${who}: nothing to capture at ${ptr}`)
            else vars[name] = String(v)
          }
          exchanges.push({
            method: step.method,
            path,
            status: res.status,
            requestBody: body,
            responseBody: res.json,
            contentType: res.contentType,
            source: `vector: ${flow.name}`,
          })
        }
      }
    }
    // 2. Every gateway-native GET with no path parameter, as the admin.
    for (const { method, template, op } of contract.operations()) {
      if (method !== 'GET' || template.includes('{') || op['x-eex-via'] !== 'gateway') continue
      if (op['x-eex-auth'].startsWith('stream-token')) continue
      const required = (op.parameters ?? []).filter((p) => p.in === 'query' && p.required)
      const query = required.length ? '?' + required.map((p) => `${p.name}=1`).join('&') : ''
      const res = await send(base, 'GET', template + query, creds.admin, undefined)
      exchanges.push({
        method,
        path: template + query,
        status: res.status,
        responseBody: res.json,
        contentType: res.contentType,
        source: 'sweep: admin GET',
      })
    }
    // 3. Every client-reachable operation, anonymously: the auth class holds
    // at the real edge (401 unless public) and the refusal body conforms.
    const sample = (t: string) =>
      t
        .replace('{kind}', 'movie')
        .replace('{signal}', 'like')
        .replace('{file}', '7.ts')
        .replace('{ext}', 'mp4')
        .replace(/\{[^}]+\}/g, '7')
    for (const { method, template, op } of contract.operations()) {
      // Registered only without media-core; this gateway runs with it.
      if (op['x-eex-condition'] === 'USE_MEDIA_CORE unset') continue
      const res = await send(base, method, sample(template), {}, method === 'GET' || method === 'DELETE' ? undefined : {})
      const isPublic = op['x-eex-auth'] === 'public'
      if (!isPublic && res.status !== 401) {
        stepFailures.push(`anonymous ${method} ${template}: expected 401 for ${op['x-eex-auth']}, got ${res.status}`)
      }
      if (isPublic && res.status === 401) {
        stepFailures.push(`anonymous ${method} ${template}: public operation answered 401`)
      }
      exchanges.push({
        method,
        path: sample(template),
        status: res.status,
        requestBody: undefined,
        responseBody: res.json,
        contentType: res.contentType,
        source: 'sweep: anonymous',
      })
    }
  } finally {
    stop()
  }
  const r = report(contract, exchanges)
  const out = {
    generated_by: 'npx tsx contract/tools/conformance.ts server',
    gateway: 'target/debug/eex-gateway over HTTP, stub upstreams (tests/e2e/helpers/stubUpstreams.ts)',
    ...r,
    step_failures: stepFailures,
    skipped_flows: skipped,
  }
  writeReport('contract/reports/server-http.json', out)
  console.log(JSON.stringify({ ...out, failures: out.failures.slice(0, 40) }, null, 2))
  return r.failures.length || stepFailures.length ? 1 : 0
}

function client(file: string, name: string): number {
  const contract = new Contract()
  const all = readRecording(file)
  // A dev-server proxy answering 502 with no JSON body means no backend was
  // there (the mocked e2e tier leaves some calls unmocked): neither the
  // client's nor the server's doing, so those are counted apart.
  const answered = (ex: Exchange) => !(ex.status === 502 && ex.responseBody === undefined)
  const exchanges = all.filter(answered)
  const r = report(contract, exchanges)
  // The same failure usually repeats per request: group it.
  const grouped = new Map<string, { count: number; first: (typeof r.failures)[number] }>()
  for (const f of r.failures) {
    const k = `${f.verdict} ${f.operation ?? f.exchange} ${f.detail ?? ''}`
    const g = grouped.get(k)
    if (g) g.count++
    else grouped.set(k, { count: 1, first: f })
  }
  const out = {
    generated_by: `npx tsx contract/tools/conformance.ts client ${file.replace(ROOT + '/', '')} ${name}`,
    client: name,
    recorded: all.length,
    no_backend_answered: all.length - exchanges.length,
    ...r,
    // What the client itself got wrong: a route that does not exist, a
    // method the route does not serve, a request body off the schema.
    client_side_violations:
      (r.by_verdict.no_such_route ?? 0) + (r.by_verdict.wrong_method ?? 0) + (r.by_verdict.request_schema ?? 0),
    failures: [...grouped.values()].map((g) => ({ count: g.count, ...g.first })),
  }
  writeReport(`contract/reports/client-${name}.json`, out)
  console.log(JSON.stringify(out, null, 2))
  return 0
}

/** Forward everything to `target`, appending each /api/ exchange to `out`. */
function record(listen: number, target: number, out: string): void {
  mkdirSync(dirname(out), { recursive: true })
  createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (c: Buffer) => chunks.push(c))
    req.on('end', () => {
      const reqBody = Buffer.concat(chunks)
      const upstream = httpRequest(
        { host: '127.0.0.1', port: target, method: req.method, path: req.url, headers: req.headers },
        (up) => {
          res.writeHead(up.statusCode ?? 502, up.headers)
          const got: Buffer[] = []
          let size = 0
          up.on('data', (c: Buffer) => {
            res.write(c)
            if (size < 4_000_000) got.push(c)
            size += c.length
          })
          up.on('end', () => {
            res.end()
            const path = req.url ?? ''
            if (!path.startsWith('/api/')) return
            const type = String(up.headers['content-type'] ?? '')
            const parse = (b: Buffer) => {
              try {
                return b.length ? JSON.parse(b.toString('utf8')) : undefined
              } catch {
                return undefined
              }
            }
            const encoded = up.headers['content-encoding']
            appendFileSync(
              out,
              JSON.stringify({
                method: req.method,
                path,
                status: up.statusCode,
                contentType: type,
                requestBody: parse(reqBody),
                responseBody: type.includes('json') && !encoded ? parse(Buffer.concat(got)) : undefined,
              }) + '\n',
            )
          })
        },
      )
      upstream.on('error', () => {
        res.writeHead(502, { 'content-type': 'application/json' })
        res.end('{"error":"recorder_upstream_unreachable"}')
      })
      upstream.end(reqBody)
    })
  }).listen(listen, '127.0.0.1', () => console.log(`[record] :${listen} -> :${target}, writing ${out}`))
}

const [mode, ...args] = process.argv.slice(2)
if (mode === 'server') {
  server().then(
    (code) => process.exit(code),
    (e) => {
      console.error(e)
      process.exit(2)
    },
  )
} else if (mode === 'client' && args[0]) {
  process.exit(client(args[0], args[1] ?? 'client'))
} else if (mode === 'record' && args.length === 3) {
  record(Number(args[0]), Number(args[1]), args[2])
} else {
  console.error('usage: conformance.ts server | client <recording> [name] | record <listen> <target> <out.jsonl>')
  process.exit(2)
}
