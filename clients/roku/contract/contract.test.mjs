// Contract check for the Roku channel.
//  1. Every request the channel can issue (dumped from the BrightScript
//     request catalog by running it under the brs interpreter) matches a route
//     the Rust routers really declare, with that method.
//  2. Replayed against the mock - URL, headers and body exactly as the
//     catalog builds them - every one is accepted, and the mock's own route
//     table is itself checked against the Rust routers.
//  3. The channel cannot issue anything else: no component writes an
//     "/api/..." literal or opens its own roUrlTransfer.
//  4. requests.json on disk is current.
import assert from 'node:assert/strict'
import { readFileSync, readdirSync, statSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { after, before, test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { buildRequestsJson, dumpRequests } from '../scripts/emit-requests.mjs'
import { mockRoutes, startMock, TOKEN } from './mock-server.mjs'
import { resolve, rustRoutes } from './rust-routes.mjs'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const tables = rustRoutes()
const requests = dumpRequests()
let mock

before(async () => {
  mock = await startMock()
})
after(() => mock.server.close())

const send = (r, headers = r.headers) =>
  fetch(mock.origin + r.url, { method: r.method, headers, body: r.body ? JSON.stringify(r.body) : undefined })

test('the Rust routers were found', () => {
  assert.ok(tables.gateway.length > 40, `gateway routes: ${tables.gateway.length}`)
  for (const [prefix, routes] of Object.entries(tables.upstream)) assert.ok(routes.length > 5, `${prefix}: ${routes.length}`)
})

test('the catalog covers the channel', () => {
  assert.ok(requests.length >= 40, `only ${requests.length} requests dumped`)
})

for (const r of requests) {
  test(`${r.id}: ${r.method} ${r.path} is a real route`, () => {
    const hit = resolve(tables, r.method, r.path)
    assert.ok(hit.ok, hit.reason)
  })

  test(`${r.id}: ${r.method} ${r.url} is accepted by the mock as sent`, async () => {
    const res = await send(r)
    assert.equal(res.status, 200, await res.text())
    const sent = mock.log.at(-1)
    assert.equal(sent.headers.cookie, undefined)
    assert.equal(sent.headers.origin, undefined)
    if (r.auth === 'bearer') assert.equal(sent.headers.authorization, `Bearer ${TOKEN}`)
    else assert.equal(sent.headers.authorization, undefined, `${r.id} must not carry the bearer`)
    if (r.body) assert.match(sent.headers['content-type'], /application\/json/)
  })
}

test('every mock route is itself a real Rust route', () => {
  for (const m of mockRoutes) {
    const path = m.path.replace(/\{[^}]+\}/g, 'x')
    const hit = resolve(tables, m.method, path.replace('/x.m3u8', '/index.m3u8'))
    assert.ok(hit.ok, `mock ${m.method} ${m.path}: ${hit.reason}`)
  }
})

test('a bearer route without the bearer is refused, and with a wrong one says invalid_bearer', async () => {
  const me = requests.find((r) => r.id === 'me')
  assert.equal((await send(me, {})).status, 401)
  const wrong = await send(me, { Authorization: 'Bearer nope' })
  assert.equal(wrong.status, 401)
  assert.equal((await wrong.json()).reason, 'invalid_bearer')
})

test('link bootstrap is refused when it looks like a browser (why the channel sends no Origin)', async () => {
  const start = requests.find((r) => r.id === 'link.start')
  assert.equal((await send(start, { ...start.headers, Origin: 'https://elsewhere.invalid' })).status, 403)
})

test('bodies the server would reject are rejected by the mock (the catalog bodies are not)', async () => {
  const start = requests.find((r) => r.id === 'link.start')
  assert.equal((await send({ ...start, body: { device_id: 'x' } })).status, 400)
  const watch = requests.find((r) => r.id === 'media.watch.save')
  assert.equal((await send({ ...watch, body: { ...watch.body, position_secs: 1.5 } })).status, 422)
  assert.equal((await send({ ...watch, body: { ...watch.body, completed: 0 } })).status, 422)
})

test('a stream URL without its token is refused', async () => {
  const hb = requests.find((r) => r.id === 'transcode.heartbeat')
  assert.equal((await send({ ...hb, url: hb.url.replace('?t=tok', '') })).status, 401)
})

const walk = (dir) => readdirSync(dir).flatMap((n) => (statSync(join(dir, n)).isDirectory() ? walk(join(dir, n)) : [join(dir, n)]))
const code = (file) =>
  readFileSync(file, 'utf8')
    .split('\n')
    .map((l) => (/^\s*'/.test(l) ? '' : l))
    .join('\n')

test('no component builds a request outside the catalog', () => {
  const files = [...walk(join(root, 'components')), join(root, 'source', 'main.brs')].filter((f) => f.endsWith('.brs'))
  assert.ok(files.length >= 12)
  for (const f of files) {
    const src = code(f)
    assert.ok(!/"[^"\n]*\/api\//.test(src), `${f} contains an /api/ literal`)
    if (!f.endsWith('ApiTask.brs')) assert.ok(!/roUrlTransfer/i.test(src), `${f} opens its own roUrlTransfer`)
  }
})

test('every catalog builder is in the dump (EE_AllRequests misses none)', () => {
  const src = readFileSync(join(root, 'source/lib/Requests.brs'), 'utf8')
  const builders = [...src.matchAll(/^function (EE_Req[A-Z]\w*)\(/gm)].map((m) => m[1]).filter((n) => !['EE_ReqList', 'EE_RequestUrl', 'EE_RequestHeaders'].includes(n))
  const all = src.slice(src.indexOf('function EE_AllRequests'))
  for (const b of builders) assert.ok(all.includes(`${b}(`), `${b} is not sampled in EE_AllRequests`)
  // ...and every builder the screens call exists in the catalog file.
  const used = new Set()
  for (const f of walk(join(root, 'components')).filter((f) => f.endsWith('.brs'))) for (const m of code(f).matchAll(/\b(EE_Req[A-Z]\w*)\(/g)) used.add(m[1])
  for (const u of used) assert.ok(builders.includes(u) || u === 'EE_ReqList', `${u} is called but not defined in Requests.brs`)
})

test('requests.json is current', () => {
  const onDisk = JSON.parse(readFileSync(join(root, 'requests.json'), 'utf8'))
  assert.deepEqual(onDisk, buildRequestsJson(), 'run: npm run requests')
  for (const r of onDisk.requests) assert.ok(r.gatewayRoute, `${r.method} ${r.path} has no Rust route`)
})
