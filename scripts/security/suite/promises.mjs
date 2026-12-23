// The promises no single request can show: who may join and as what, what
// lifts a safeguard, what revoking ends, what is one member's alone, and what
// a stranger may read. Each is a short story played against the commit's own
// gateway, Node or Rust, with this file playing Plex, Apple, Google, WorkOS,
// Radarr, Sonarr and the services behind it.
//
//   promises.mjs <tree> <out.json> node|rust main|strict|outage|unclaimed
//   (node: under tsx)
//
// Every story first does what IS allowed. If that does not work the commit
// lacks the feature (or this file cannot speak to it), and the story is
// reported as not asked rather than as kept.
import child from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { jail } from './services.mjs'
import { environment, mediaDb } from './boot.mjs'
import { MARK, SECRETS, hkdf, jweEncrypt, now, readPrincipal, sidecar, streamToken, thirdParty } from './common.mjs'

const [tree, outFile, kind, phase] = process.argv.slice(2)
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'suite-promises-'))
process.on('uncaughtException', () => { if (phase === 'boots') process.exit(4) })
process.on('unhandledRejection', () => {})
for (const s of ['SIGTERM', 'SIGINT']) process.on(s, () => process.exit(5))

const findings = new Map()
const asked = []
const notAsked = []
function broken(promise, where, what, caller = '') {
  const k = `${where}|${what}`
  const f = findings.get(k) ?? { part: 'permissions', kind: 'promise', promise, where, what, callers: [], spellings: [], proof: 'behaviour' }
  if (caller && !f.callers.includes(caller)) f.callers.push(caller)
  findings.set(k, f)
}
class NotHere extends Error {}
const need = (ok, why) => { if (!ok) throw new NotHere(why) }
async function story(promise, fn) {
  try { await fn((where, what, caller) => broken(promise, where, what, caller)); asked.push(promise) } catch (e) {
    notAsked.push({ promise, why: e instanceof NotHere ? e.message : `could not be played: ${e.message}` })
    if (process.env.SUITE_VERBOSE) process.stderr.write(`${promise}: ${e.stack}\n`)
  }
}

// ── the cast ────────────────────────────────────────────────────────────────

const OWNER = 'plex:5550000'
const names = { 5550000: 'suite-owner' } // plex id -> username
const shares = new Set() // plex ids the household's Plex server is shared with
const world = { arr: null, resources: null, free: 9e12, workos: {} }
/** Titles whose rating is missing or strange: media-core id -> certification. */
const ODD = { 11: 'Unrated', 12: '18', 13: '', 14: 'r', 15: ' R ', 16: 0, 17: undefined, 18: 'NC-17' }
const ids = Object.keys(ODD).map(Number)
const log = [] // everything the gateway sent anywhere
const rsa = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 })
const stranger = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 })
const jwk = { ...rsa.publicKey.export({ format: 'jwk' }), kid: 'suite', alg: 'RS256', use: 'sig' }
const json = (body, status = 200) => ({ status, headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) })

/** Everybody else. `host` is who was asked; the path is theirs. */
function reply(host, method, url, headers, body) {
  const p = url.pathname
  log.push({ host, method, path: p, search: url.search, headers, body, claims: readPrincipal(headers.authorization) })
  if (host === 'plex.tv') {
    const id = String(headers['x-plex-token'] ?? '').replace('plex-token-', '')
    const pin = p.match(/\/pins\/(\d+)/)?.[1]
    if (pin) return json({ id: Number(pin), code: 'x', authToken: `plex-token-${pin}` })
    if (p.endsWith('/user')) return json({ id: Number(id), uuid: 'x', username: names[id] ?? `p${id}`, email: `p${id}@example.com`, thumb: null })
    if (p.endsWith('/resources')) return world.resources ?? json([{ name: 'x', clientIdentifier: shares.has(id) ? 'suite-plex-server' : 'someone-elses-server', owned: true, home: false, provides: 'server', connections: [], accessToken: 'suiteplexresourcetoken01' }])
  }
  if (/appleid\.apple\.com|googleapis\.com/.test(host)) return json({ keys: [jwk] })
  if (host === 'api.workos.com' && p.endsWith('/authenticate')) {
    let b = {}
    try { b = JSON.parse(body) } catch { b = Object.fromEntries(new URLSearchParams(body)) }
    const user = world.workos[b.code]
    return user ? json({ user }) : json({ error: 'invalid_grant' }, 400)
  }
  if (host === 'radarr' || host === 'sonarr') {
    const special = world.arr?.(host, method, p)
    if (special) return special
    if (host === 'radarr' && method === 'GET' && p.endsWith('/movie') && !url.search) {
      const list = JSON.parse(thirdParty(host, method, p, url.searchParams, {}).body)
      return json(list.concat(ids.map((id) => ({ ...list[0], id, tmdbId: id, title: `m${id}`, certification: ODD[id] }))))
    }
    if (p.endsWith('/rootfolder')) return json([{ id: 1, path: '/lib', accessible: true, freeSpace: world.free }])
  }
  if (host === 'media-core' || host === 'transcoder' || host === 'iptv') return sidecar(host, method, p)
  return thirdParty(host, method, p, url.searchParams, {})
}

const over = {
  ...(kind === 'rust' ? { ADMIN_SUBS: 'plex:5550000,google:5550000' } : {}),
  PLEX_SERVER_ID: 'suite-plex-server', ALLOW_UNSCOPED_PLEX_LOGIN: '0', ADMINS: 'suite-legacy-admin',
  // Behind no trusted proxy, and with a write allowance small enough to spend.
  ...(phase === 'unclaimed' ? { ADMIN_SUBS: '', ADMINS: '' } : {}),
  ...(phase === 'strict' ? { TRUST_CLIENT_IP_HEADERS: '0', ARR_MUTATE_RATE_CAPACITY: '3', ARR_MUTATE_RATE_REFILL: '1' } : {}),
}
if (phase === 'boots') Object.assign(over, JSON.parse(process.env.SUITE_OVER ?? '{}')) // settings.mjs
const said = [] // the gateway's own log
let shared = null
let ips = 0
let port
let stop = () => {}
let app = null
const agent = new http.Agent({ keepAlive: true })
if (kind === 'node') {
  const b = await import('./boot.mjs')
  b.state.reply = (url, method, headers, body) => reply(url.hostname, method, url, headers, body)
  b.state.said = said
  const srv = await b.boot(tree, dir, { over, titles: ids })
  port = srv.port
  app = srv.app
  await ask('GET', '/api/health') // opens and migrates server.db
  shared = new srv.Database(path.join(dir, 'server.db'))
  shared.pragma('busy_timeout = 5000')
} else {
  const fake = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      const m = req.url.match(/^\/@([^/?]+)(.*)$/) ?? [null, 'unknown', req.url]
      const a = reply(m[1], req.method, new URL(m[2].startsWith('/') ? m[2] : `/${m[2]}`, 'http://x'), req.headers, Buffer.concat(chunks).toString())
      res.writeHead(a.status, a.headers)
      res.end(a.body)
    })
  })
  await new Promise((r) => fake.listen(0, '127.0.0.1', r))
  const base = `http://127.0.0.1:${fake.address().port}`
  port = await new Promise((r) => { const s = net.createServer().listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => r(p)) }) })
  const env = { ...environment(dir, over) }
  for (const k of Object.keys(env)) if (/_URL$/.test(k)) env[k] = env[k].replace(/^http:\/\/([a-z-]+):\d+/, `${base}/@$1`)
  env.EEX_TELEMETRY_DSN = ''
  fs.mkdirSync(path.join(dir, 'mux'), { recursive: true })
  mediaDb(tree, DatabaseSync, env.MEDIA_DB_PATH, ids)
  // An older commit may not let its providers be pointed here: it is jailed,
  // so what it sends them goes nowhere.
  const j = await jail(dir)
  const proc = child.spawn(process.env.SUITE_GATEWAY, ['--nocapture'], { cwd: dir, env: { PATH: process.env.PATH, HOME: dir, RUST_LOG: 'info', ...j.env, ...env, SECURITY_PROMISES_PORT: String(port), SECURITY_PROMISES_FAKE: base } })
  for (const s of [proc.stdout, proc.stderr]) s.on('data', (d) => said.push(d.toString()))
  stop = () => { proc.kill('SIGKILL'); j.close() }
  process.on('exit', () => proc.kill('SIGKILL'))
  let dead = false
  proc.on('exit', () => { dead = true })
  for (let i = 0; i < 100; i++) {
    if (dead) { process.stderr.write(`Error: the gateway stopped: ${said.join('').slice(-600)}\n`); fs.rmSync(dir, { recursive: true, force: true }); process.exit(3) }
    if ((await ask('GET', '/api/health')).status === 200) break
    await new Promise((r) => setTimeout(r, 100))
  }
}

/** One request, exactly as given. `from` is the address a proxy would name. */
function ask(method, raw, { headers = {}, body, origin = 'http://gw.test', from } = {}) {
  const text = body === undefined ? null : typeof body === 'string' ? body : JSON.stringify(body)
  return new Promise((resolve) => {
    const out = { status: 0, headers: {}, body: '', json: null }
    const done = () => { clearTimeout(timer); try { out.json = JSON.parse(out.body) } catch { /* not JSON */ } resolve(out) }
    let req = null
    const timer = setTimeout(() => { req?.destroy(); done() }, 5000)
    const ip = from ?? `10.9.${(++ips >> 8) & 255}.${ips & 255}`
    req = http.request({ suite: true, host: '127.0.0.1', port, method, path: raw, agent, headers: {
      host: 'gw.test', 'cf-connecting-ip': ip, 'x-forwarded-for': ip, ...(origin ? { origin } : {}),
      ...(text !== null ? { 'content-type': 'application/json', 'content-length': Buffer.byteLength(text) } : {}), ...headers,
    } }, (res) => {
      out.status = res.statusCode
      out.headers = res.headers
      const chunks = []
      res.on('data', (c) => chunks.push(c))
      res.on('end', () => { out.body = Buffer.concat(chunks).toString(); done() })
      res.on('error', done)
    })
    req.on('error', done)
    req.end(text ?? undefined)
  })
}
if (phase === 'boots') {
  const up = (await ask('GET', '/api/auth/methods')).status || (await ask('GET', '/api/health')).status
  stop()
  fs.rmSync(dir, { recursive: true, force: true })
  process.exit(up ? 0 : 4)
}

// (In the server's own process it must be the server's own library: a second
// one closing the file would drop the first one's locks.)
const db = (fn) => { if (shared) return fn(shared); const d = new DatabaseSync(path.join(dir, 'server.db')); d.exec('PRAGMA busy_timeout = 5000'); try { return fn(d) } finally { d.close() } }
const member = (sub) => { try { return db((d) => d.prepare('SELECT * FROM members WHERE sub = ?').get(sub)) ?? null } catch { return null } }
const ok = (r) => r.status >= 200 && r.status < 300
const cookieOf = (r) => (r.headers['set-cookie'] ?? []).map((c) => c.split(';')[0]).find((c) => /^(__Host-|__Secure-)?eex\.session=./.test(c)) ?? null
const tokenOf = (r) => (typeof r.json?.token === 'string' ? r.json.token : null)

/** Someone signed in: `as(who, 'GET', path)`. */
const as = (who, method, p, body, headers = {}) => ask(method, p, { body, headers: { ...(who.cookie ? { cookie: who.cookie } : { authorization: `Bearer ${who.token}` }), 'x-eex-expected-sub': who.sub, ...headers } })
const role = async (who) => { const r = await as(who, 'GET', '/api/me'); return r.status === 200 ? r.json?.user?.role ?? r.json?.role : r.status }
let next = 6660000
/** Sign in through Plex. */
async function plex(id, invite) {
  const r = await ask('POST', '/api/auth/plex/check', { body: { pinId: Number(id), ...(invite ? { inviteCode: invite } : {}) } })
  const cookie = cookieOf(r)
  return { r, sub: `plex:${id}`, id, cookie, in: Boolean(cookie) }
}
let plexWorks = false
/** Signed in all the same where Plex cannot be played here: a members row and
 *  the session cookie the server would have made. */
async function placed(id, role = 'user') {
  // (The Rust gateway asks Plex about a Plex member; about others it does not.)
  const mode = kind === 'rust' ? 'google' : 'plex'
  const sub = `${mode}:${id}`
  if (id !== '5550000') db((d) => d.prepare("INSERT OR IGNORE INTO members (sub, display_name, role, auth_mode, joined_at) VALUES (?, ?, ?, ?, '2026-01-01T00:00:00.000Z')").run(sub, names[id] ?? `p${id}`, role, mode))
  const cookie = `eex.session=${jweEncrypt(hkdf(SECRETS.SESSION_SECRET, 'eex/session/v1'), kind === 'rust' ? 'session-v1' : null, { sub, username: names[id] ?? `p${id}`, role, auth_mode: mode, iat: now(), exp: now() + 86400 })}`
  const who = { r: { status: 0, headers: {}, body: '' }, sub, id, cookie }
  who.in = await works(who)
  return who
}
/** A new person whom the household's Plex server is shared with, signed in. */
async function join(name) {
  const id = String(++next)
  if (name) names[id] = name
  const who = plexWorks ? await plex(id, await invited()) : await placed(id)
  need(who.in, `a member with an invite cannot sign in here (${who.r.status} ${who.r.body.slice(0, 80)})`)
  shares.add(id)
  return who
}
const inviteOf = (r) => r.json?.code ?? r.json?.invite?.code ?? null
async function invited(over = {}, by = owner) {
  const r = await as(by, 'POST', '/api/admin/invites', over)
  return ok(r) ? inviteOf(r) : null
}
async function link(who, id = `tv-${++next}`) {
  const start = await ask('POST', '/api/auth/device/link/start', { body: { device_id: id, device_name: 'TV', device_platform: 'tvos' } })
  const code = start.json?.code
  if (!code && plexWorks) {
    // Before link codes, a device paired by its owner's own Plex sign-in.
    const r = await ask('POST', '/api/auth/device/poll', { body: { pinId: Number(who.id), device_id: id, device_name: 'TV', device_platform: 'tvos' } })
    if (tokenOf(r)) return { sub: who.sub, token: tokenOf(r), id, code: null, r }
  }
  need(code, 'no device can be linked here')
  need(ok(await as(who, 'POST', '/api/auth/device/link/claim', { code })), 'a member cannot approve a device here')
  const r = await ask('POST', '/api/auth/device/link/poll', { body: { code, device_id: id } })
  need(tokenOf(r), 'an approved device gets no token here')
  return { sub: who.sub, token: tokenOf(r), id, code, r }
}
const jtiOf = (id) => db((d) => d.prepare('SELECT jti FROM device_tokens WHERE device_id = ? ORDER BY rowid DESC').get(id))?.jti
/** Whether this credential still opens anything. */
const works = async (who) => {
  if (!who.cookie && !who.token) return false
  for (const p of ['/api/me', '/api/devices/self', '/api/watchlist', '/api/policy']) if (ok(await as(who, 'GET', p))) return true
  return false
}

function idToken(provider, sub, over = {}, { key = rsa.privateKey, alg = 'RS256', kid = 'suite' } = {}) {
  const b = (o) => Buffer.from(JSON.stringify(o)).toString('base64url')
  const iss = provider === 'apple' ? 'https://appleid.apple.com' : 'https://accounts.google.com'
  const head = `${b({ alg, kid })}.${b({ iss, aud: `suite.${provider}`, sub, iat: now(), exp: now() + 600, email: `${sub.slice(-4)}@example.com`, email_verified: true, ...over })}`
  const sig = alg === 'none' ? '' : alg === 'HS256' ? crypto.createHmac('sha256', rsa.publicKey.export({ type: 'spki', format: 'pem' })).update(head).digest('base64url')
    : crypto.sign('sha256', Buffer.from(head), key).toString('base64url')
  return `${head}.${sig}`
}
const appleSub = () => `${String(++next).slice(-6).padStart(6, '0')}.${crypto.randomBytes(16).toString('hex')}.0001`
const googleSub = () => String(++next)
const workosUser = () => `user_01${String(++next).padStart(24, '0')}`

names[5550000] = 'suite-owner'
shares.add('5550000')
let owner = phase === 'boots' ? null : await plex('5550000')
plexWorks = owner?.in ?? false
if (!plexWorks && phase !== 'unclaimed') owner = await placed('5550000', 'admin')

const save = (late) => fs.writeFileSync(outFile, JSON.stringify({ findings: [...findings.values()], asked, not_asked: late ? [...notAsked, { promise: 'the rest', why: 'time ran out' }] : notAsked }, null, 1))
setTimeout(() => { save(true); process.exit(0) }, 200000)
const { play } = await import('./promises-played.mjs')
try { await play({ MARK, ODD, OWNER, SECRETS, app, appleSub, as, ask, cookieOf, db, dir, env: environment(dir, over), googleSub, hkdf, idToken, invited, inviteOf, join, jtiOf, jweEncrypt, link, log, member, names, need, now, ok, owner, phase, placed, plex, plexWorks, role, said, shares, story, stranger, streamToken, tokenOf, tree, works, world, workosUser, fresh: () => String(++next) }) } catch (e) {
  process.stderr.write(`Error: ${e.message}\n`)
  process.exit(3)
}

save()
stop()
fs.rmSync(dir, { recursive: true, force: true })
process.exit(0)
