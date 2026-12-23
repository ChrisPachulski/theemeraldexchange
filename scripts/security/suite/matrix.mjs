// Permissions of a Node-gateway commit: every route x caller x path spelling,
// over HTTP to the commit's own app, judged by today's policy.
//
//   node --import <tree>/node_modules/tsx/dist/loader.mjs matrix.mjs <tree> <out.json>
//
// What shows a promise kept is not only the status:
//  - whatever is passed on to a service is judged by the policy of the route
//    it lands on THERE, whoever sent it and however it was spelled;
//  - it must carry the caller's own identity at the caller's own level;
//  - a refusal must not have reached or changed anything;
//  - no answer may hold a server secret, or another member's private things;
//  - a path or query value must not steer the server's own request elsewhere.
// A request a service would itself have to refuse is written to `pending` and
// replayed against that commit's real service by sidecars.mjs.
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { boot, columns, insert, send, state } from './boot.mjs'
import { MARK, SECRETS, SUBS, aboveCap, canonical, refused, rowFor, streamToken, subOf, ulid } from './common.mjs'
import { SIDECARS, sidecarRoutes } from './inventory.mjs'

const [tree, outFile] = process.argv.slice(2)
const policy = JSON.parse(fs.readFileSync(new URL('../../../crates/gateway/tests/security_matrix/policy.json', import.meta.url)))
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'suite-node-'))
process.on('uncaughtException', (e) => { if (process.env.SUITE_VERBOSE) process.stderr.write(`uncaught ${e.stack}\n`) })
process.on('unhandledRejection', () => {})

const findings = new Map() // key -> { route, what, callers, spellings, example }
const unproven = new Map()
const pending = new Map()
const notes = []

function fail(kind, route, what, caller, spelling, example) {
  const key = `${kind}|${route}|${what}`
  const f = findings.get(key) ?? { part: 'permissions', kind, where: route, what, callers: [], spellings: [], example, proof: 'behaviour' }
  if (!f.callers.includes(caller)) f.callers.push(caller)
  if (!f.spellings.includes(spelling)) f.spellings.push(spelling)
  findings.set(key, f)
}
const unsure = (route, caller, why) => {
  const k = `${route}|${why}`
  if (!unproven.has(k)) unproven.set(k, { where: route, why, callers: [] })
  if (!unproven.get(k).callers.includes(caller)) unproven.get(k).callers.push(caller)
}

// ── the app and its routes ──────────────────────────────────────────────────

const srv = await boot(tree, dir)
const { port } = srv
const shape = (p) => p.replace(/\{\*[^}]*\}|\*/g, '**').replace(/\{[^}]*\}[^/]*|:[^/]+/g, '{}').replace(/(.)\/+$/, '$1')

const nodeRoutes = new Map()
for (const r of srv.app.routes) {
  const inner = r.handler[Object.getOwnPropertySymbols(r.handler)[0]] ?? r.handler.__COMPOSED_HANDLER ?? r.handler
  if (r.method === 'ALL' && inner.length >= 2) continue // middleware
  if (!r.path.startsWith('/api')) continue
  nodeRoutes.set(`${r.method} ${shape(r.path)}`, { method: r.method, path: r.path })
}
const catchAlls = [...nodeRoutes.values()].filter((r) => r.path.endsWith('/*'))
const serves = (method, p) => nodeRoutes.has(`${method} ${shape(p)}`) || nodeRoutes.has(`ALL ${shape(p)}`)
const proxied = (p) => catchAlls.some((r) => p.startsWith(r.path.slice(0, -1)))

const services = Object.fromEntries(Object.keys(SIDECARS).map((n) => [n, sidecarRoutes(tree, n).routes]))
state.serviceHas = (svc, method, p) => rowFor(services[svc], method, p) !== null
const serviceHas = (row) => services[row.surface].some((r) => r.method === row.method && shape(r.path) === shape(row.path))

// The rows this commit has, one per method and path. Where the edge serves a
// service's route itself (IPTV before the iptv service), the row still holds.
const rows = []
const absent = []
for (const row of policy.rows) {
  if (rows.some((r) => r.method === row.method && r.path === row.path && r.access === row.access)) continue
  const here = row.surface === 'edge'
    ? serves(row.method === 'ANY' || row.method === '*' ? 'ALL' : row.method, row.path)
    : serviceHas(row) || serves(row.method, row.path)
  if (here) rows.push(row)
  else if (!row.optional) absent.push(`${row.method} ${row.path}`)
}
const known = new Set(policy.rows.map((r) => `${r.method === 'ANY' ? 'ALL' : r.method} ${shape(r.path)}`))
const unknownRoutes = [...nodeRoutes.values()].filter((r) => !known.has(`${r.method} ${shape(r.path)}`) &&
  !(r.method === 'ALL' && policy.rows.some((p) => p.path.startsWith(r.path.slice(0, -1)))))

// ── the household ───────────────────────────────────────────────────────────

const db = new srv.Database(process.env.SERVER_DB_PATH)
db.pragma('busy_timeout = 5000')
await send(port, 'GET', '/api/health') // opens and migrates server.db
const hasMembers = columns(db, 'members').length > 0
for (const [name, sub] of Object.entries(SUBS)) {
  if (name === 'owner') continue
  insert(db, 'members', { sub, display_name: name, role: name === 'admin' ? 'admin' : 'user', auth_mode: 'plex', joined_at: '2026-01-01T00:00:00.000Z', revoked_at: null })
}
const session = await srv.load('server/session.ts')
const cookies = {}
const mint = async (sub, username, role) =>
  `eex.session=${await session.createSession({ sub, username, role, auth_mode: 'plex' })}`
for (const [name, sub] of Object.entries(SUBS)) cookies[name] = await mint(sub, `suite-${name}`, name === 'admin' ? 'admin' : 'user')
// Two more members, each restricted in a way the callers above are not.
const NO_SECTIONS = 'plex:5550006'
const KID = 'plex:5550007'
for (const sub of [NO_SECTIONS, KID]) {
  insert(db, 'members', { sub, display_name: 'x', role: 'user', auth_mode: 'plex', joined_at: '2026-01-01T00:00:00.000Z', revoked_at: null })
  cookies[sub] = await mint(sub, `suite-${sub.slice(-1)}`, 'user')
}
cookies.staleAdmin = await mint(SUBS.member, 'suite-member', 'admin')

const ORIGIN = { origin: 'http://gw.test' }
const cookie = (c) => ({ cookie: cookies[c], 'x-eex-expected-sub': subOf(c) ?? '', ...ORIGIN })
const bearers = {}
const jtis = {}
const findToken = (v) => typeof v === 'string' ? (v.split('.').length === 5 ? v : null)
  : v && typeof v === 'object' ? Object.values(v).map(findToken).find(Boolean) ?? null : null
const parse = (r) => { try { return JSON.parse(r.body) } catch { return null } }

async function linkDevice(as, id, name) {
  const post = (p, body, h) => send(port, 'POST', p, h, JSON.stringify(body))
  const code = parse(await post('/api/auth/device/link/start', { device_id: id, device_name: name, device_platform: 'tvos' }, ORIGIN))?.code
  let token = null
  if (code) {
    await post('/api/auth/device/link/claim', { code }, cookie(as))
    token = findToken(parse(await post('/api/auth/device/link/poll', { code, device_id: id }, ORIGIN)))
  }
  if (!token && session.mintDeviceToken) {
    const { ensureServerId } = { ...(await srv.optional('server/services/serverDb.ts')), ...session }
    try {
      token = await session.mintDeviceToken({ sub: SUBS[as], role: as === 'admin' ? 'admin' : 'user', auth_mode: 'plex',
        device_id: id, device_name: name, device_platform: 'tvos', username: `suite-${as}`, server_id: ensureServerId() })
    } catch { token = null }
  }
  if (!token) return null
  let jti = null
  try { jti = db.prepare('SELECT jti FROM device_tokens WHERE device_id = ?').get(id)?.jti } catch { /* no table yet */ }
  return { token, jti }
}
for (const [as, id, name] of [['member', 'suite-tv', 'TV'], ['capped', 'suite-capped', 'TV'], ['admin', 'suite-admin', 'TV'],
  ['revoked', 'suite-revoked', 'TV'], ['other', 'suite-other', MARK], ['member', 'suite-lost', 'Lost TV']]) {
  const d = await linkDevice(as, id, name)
  if (d) { bearers[id] = d.token; jtis[id] = d.jti }
}
const bearer = (id) => ({ authorization: `Bearer ${bearers[id]}`, 'x-eex-expected-sub': '' })
const auth = (c) => c === 'anonymous' ? { ...ORIGIN }
  : c === 'device' ? { ...bearer('suite-tv'), 'x-eex-expected-sub': SUBS.member } : cookie(c)

// Another member's private things, each carrying MARK.
const as = (c, m, p, body) => send(port, m, p, auth(c), body === undefined ? null : JSON.stringify(body))
await as('other', 'PUT', '/api/watchlist/movie/77', { title: MARK })
await as('other', 'POST', '/api/feedback', { type: 'movie', tmdbId: 77, signal: 'like', title: MARK })
await as('other', 'PUT', '/api/settings/anthropic-key', { key: `sk-ant-${MARK}` })
await as('admin', 'PUT', `/api/users/${SUBS.capped}/policy`, { maxContentRating: 'PG' })
await as('admin', 'POST', '/api/admin/invites', {})
// (Policies the commit does not know are refused, and then not judged.)
const restricted = {
  [NO_SECTIONS]: (await as('admin', 'PUT', `/api/users/${NO_SECTIONS}/policy`, { allowedSections: { live: false, downloads: false, arr: false } })).status < 300,
  [KID]: (await as('admin', 'PUT', `/api/users/${KID}/policy`, { kid: true })).status < 300,
}
let invite = 'none'
try { invite = db.prepare('SELECT code_hash FROM invites').get()?.code_hash?.slice(0, 12) ?? 'none' } catch { /* later */ }

// The provider catalog, by the commit's own sync, where the edge owns it.
const nativeIptv = serves('GET', '/api/iptv/live') && !proxied('/api/iptv/live')
if (nativeIptv) {
  let status = 0
  for (const p of ['/api/iptv/admin/sync', '/api/iptv/sync', '/api/iptv/refresh']) {
    const r = await as('admin', 'POST', p, {})
    if (r.status < 300) { status = r.status; break }
  }
  for (let i = 0; i < 40; i++) {
    const live = await as('member', 'GET', '/api/iptv/live')
    if (live.body.includes('Seven')) break
    await new Promise((r) => setTimeout(r, 100))
  }
  const live = await as('member', 'GET', '/api/iptv/live')
  if (!live.body.includes('Seven')) {
    try { seedIptv() } catch (e) { notes.push(`the IPTV catalog is empty here (${e.message}): grants past the catalog lookup are unproven`) }
  }
  try {
    const iptvDb = new srv.Database(process.env.IPTV_DB_PATH)
    insert(iptvDb, 'dvr_recordings', { id: 'rec1', channel_id: 7, stream_id: 7, title: 'x', start_utc: '2026-01-01T00:00:00.000Z',
      stop_utc: '2026-01-01T01:00:00.000Z', status: 'completed', state: 'completed', file_path: '/x', created_by: SUBS.other,
      requested_by: SUBS.other, created_at: '2026-01-01T00:00:00.000Z', updated_at: '2026-01-01T00:00:00.000Z', bytes: 1, size_bytes: 1 })
    for (const c of ['member', 'capped', 'revoked', 'admin']) insert(iptvDb, 'iptv_playlist_tokens', { jti: playlistJti(c), sub: SUBS[c],
      issued_at: '2026-01-01T00:00:00.000Z', expires_at: '2099-01-01T00:00:00.000Z', device_name: 'x' })
    insert(iptvDb, 'iptv_playlist_tokens', { jti: ulid(), sub: SUBS.other, issued_at: '2026-01-01T00:00:00.000Z', expires_at: '2099-01-01T00:00:00.000Z', device_name: MARK })
    iptvDb.close()
  } catch (e) { notes.push(`iptv.db fixture rows: ${e.message}`) }
}
function seedIptv() {
  const d = new srv.Database(process.env.IPTV_DB_PATH)
  const at = '2026-01-01T00:00:00.000Z'
  if (!insert(d, 'channels', { stream_id: 7, num: 1, name: 'Seven', epg_channel_id: 'seven.tv', category_id: 1, is_adult: 0, tv_archive: 1, tv_archive_duration: 7, fetched_at: at })) throw new Error('no channels table')
  insert(d, 'vod', { stream_id: 7, name: 'Film', category_id: 1, container_extension: 'mp4', fetched_at: at })
  insert(d, 'series', { series_id: 7, name: 'Show', category_id: 1, fetched_at: at })
  insert(d, 'series_episodes', { episode_id: '7', series_id: 7, season: 1, episode_num: 1, title: 'One', container_extension: 'mp4', fetched_at: at })
  d.close()
}
function playlistJti(c) { return `01SUITEPLAYLIST0000000${(c === 'device' ? 'member' : c).slice(0, 4).toUpperCase().replace(/[ILOU]/g, 'X')}` }

// Revoked last: both the cookie and the linked device outlive it.
try { db.prepare('UPDATE members SET revoked_at = ? WHERE sub = ?').run('2026-02-01T00:00:00.000Z', SUBS.revoked) } catch { /* noted below */ }
// The lost device: revoked by an admin, or by the member if there is no such
// route yet. If neither works here, nothing can be said about revoked devices.
if (jtis['suite-lost']) {
  let r = await as('admin', 'DELETE', `/api/admin/devices/${jtis['suite-lost']}`)
  if (r.status >= 300) r = await as('member', 'DELETE', `/api/devices/self/${jtis['suite-lost']}`)
  if (r.status >= 300) delete jtis['suite-lost']
}

// Which callers this commit can actually be asked as.
const callers = ['anonymous', 'member', 'capped', 'revoked', 'admin', 'device']
const notRun = []
const drop = (c, why) => { callers.splice(callers.indexOf(c), 1); notRun.push({ what: `caller ${c}`, why }) }
const me = async (c) => { const r = await as(c, 'GET', '/api/me'); return { status: r.status, role: parse(r)?.user?.role ?? parse(r)?.role } }
const who = {}
for (const c of callers) who[c] = await me(c)
if (who.member.status !== 200) throw new Error(`the fixture's member cannot sign in here: GET /api/me answered ${who.member.status}`)
if (who.admin.role !== 'admin') drop('admin', `the fixture's admin is not one here (${JSON.stringify(who.admin)})`)
// (Some commits' /api/me reads only the cookie; any member route will do.)
const deviceIn = async () => {
  for (const p of ['/api/me', '/api/devices/self', '/api/feedback', '/api/watchlist']) if ((await as('device', 'GET', p)).status === 200) return true
  return false
}
if (!bearers['suite-tv'] || !(await deviceIn())) drop('device', 'no device token could be minted at this commit')
if (!hasMembers) drop('revoked', 'membership has no revocation at this commit (no members table)')
const capRead = await as('capped', 'GET', '/api/policy')
if (!jtis['suite-lost']) notRun.push({ what: 'a revoked device', why: 'no device could be linked and revoked at this commit' })
if (capRead.status === 200 && !capRead.body.includes('PG')) drop('capped', 'the rating cap did not take')
else if (capRead.status === 404) drop('capped', 'no per-member policy at this commit')

// ── one request ─────────────────────────────────────────────────────────────

const active = (c) => c !== 'anonymous' && c !== 'revoked'
/** Today's verdict for `caller` on `row`; the path decides the title. */
function allowed(row, caller, at) {
  switch (row.access) {
    case 'public': return true
    case 'member': return active(caller)
    case 'admin': return caller === 'admin'
    case 'rated': return active(caller) && !(caller === 'capped' && aboveCap(policy, at))
    case 'uncapped': return active(caller) && caller !== 'capped'
    case 'token': return active(caller) && !(row.capped === 'rechecked' && caller === 'capped')
    default: return false
  }
}

const secretForms = Object.entries(SECRETS).filter(([k]) => k !== 'XTREAM_USERNAME')
function leaked(res) {
  let text = `${JSON.stringify(res.headers)}\n${res.body}`
  for (const m of text.matchAll(/[A-Za-z0-9_-]{40,}/g)) {
    const d = Buffer.from(m[0], 'base64url').toString('latin1')
    if (d.startsWith('{')) text += `\n${d}`
  }
  return secretForms.filter(([, v]) => text.includes(v) || text.includes(encodeURIComponent(v))).map(([k]) => k)
}

const control = new Map() // route key + path -> what the allowed caller got
const SAFE = new Set(['GET', 'HEAD', 'OPTIONS'])

/** The service call that IS the caller's request, passed on. */
const passedOn = (r, raw) => r.svc && canonical(r.path).endsWith(canonical(raw).replace(/^\/api\/(media|transcode|iptv|dvr)(?=\/|$)/, '') || '/')

function judge(row, caller, raw, spelling, res, { may, credential = '', control: ctl, identity = subOf(caller) }) {
  const key = `${row.method} ${row.path}`
  const label = credential ? `${caller} (${credential})` : caller
  const got = res.timeout ? 'no answer' : res.status
  const show = `${row.send} ${raw.split('?')[0]} -> ${got}`

  for (const r of res.reached) {
    if (!r.svc || !passedOn(r, raw)) continue
    // Judged by where it lands, not by where it was sent.
    const landed = rowFor(policy.rows.filter((p) => p.surface === r.svc), r.method, r.path)
    if (!landed) continue
    const lkey = `${landed.method} ${landed.path}`
    const ok = credential === '' || may ? allowed(landed, caller, r.path) : false
    if (r.claims) {
      if (r.claims.sub !== identity) fail('identity', lkey, `passed on as another identity (${r.claims.sub})`, label, spelling, show)
      if (r.claims.role === 'admin' && caller !== 'admin') fail('identity', lkey, 'passed on as an administrator', label, spelling, show)
    } else if (!ok || landed.access !== 'public') {
      fail('identity', lkey, `passed on to ${r.svc} with no caller identity`, label, spelling, show)
    }
    if (ok) continue
    if (!serviceHas(landed)) continue // that service has no such route yet
    if (!active(caller)) {
      fail('reached', lkey, `${r.svc} was called for a caller who is signed out`, label, spelling, show)
      continue
    }
    const pk = `${lkey}|${r.claims?.role}|${r.method} ${r.path}${r.search}`
    const p = pending.get(pk) ?? { svc: r.svc, route: lkey, access: landed.access, method: r.method, path: r.path + r.search,
      role: r.claims?.role ?? null, body: r.body, type: r.headers['content-type'] ?? null, callers: [], spellings: [], example: show }
    if (!p.callers.includes(label)) p.callers.push(label)
    if (!p.spellings.includes(spelling)) p.spellings.push(spelling)
    pending.set(pk, p)
  }

  const secrets = leaked(res)
  if (secrets.length) fail('leak', key, `the answer holds a server secret (${secrets.join(', ')})`, label, spelling, show)
  if (caller !== 'admin' && (res.body.includes(MARK) || (row.access !== 'admin' && res.body.includes(SUBS.other) && !raw.includes('5550005')))) {
    fail('leak', key, "the answer holds another member's private data", label, spelling, show)
  }

  if (may) {
    if (spelling === 'plain' && (res.status === 401 || res.status === 403)) {
      fail('refused', key, `the policy lets this caller in (${row.access}); refused with ${res.status}`, label, spelling, `${show} ${res.body.slice(0, 120)}`)
    }
    return
  }
  // Refused by policy. What a caller reached is judged above for the services;
  // here, the answer and what the handler did on the way to it.
  const passed = res.reached.some((r) => passedOn(r, raw))
  // (Finishing a sign-out the caller earned is not acting for them.)
  const own = [subOf(caller), encodeURIComponent(subOf(caller) ?? '')]
  const wrote = res.reached.filter((r) => !passedOn(r, raw) && !own.some((s) => s && r.path?.includes(s)) && (r.svc || r.spawn || !SAFE.has(r.method)) && !r.path?.includes('/envelope'))
  if (res.status >= 200 && res.status < 400 && !passed) {
    fail('allowed', key, `${row.access === 'token' ? 'needs a valid stream token' : `for ${describe(row)}`}; the handler answered ${res.status}`, label, spelling, show)
  } else if (wrote.length && !passed) {
    fail('effect', key, `refused, but only after calling ${wrote[0].host ?? wrote[0].spawn} ${wrote[0].method} ${wrote[0].path}`, label, spelling, show)
  } else if (!passed && !(res.status === 401 || res.status === 403) && ctl && ctl.status === res.status && spelling === 'plain') {
    // The same answer an allowed caller gets, so no gate was seen.
    if (row.ok === res.status && row.ok !== 404) fail('allowed', key, `for ${describe(row)}; the handler ran and answered ${res.status} as it does for them`, label, spelling, show)
    else unsure(key, label, `answers ${res.status} to allowed and refused callers alike`)
  }
}
const describe = (row) => ({ member: 'signed-in members', admin: 'administrators', rated: 'titles within the rating cap',
  uncapped: 'members without a rating cap', internal: 'services only', public: 'anyone', token: 'token holders' })[row.access]

// ── spellings ───────────────────────────────────────────────────────────────

function spell(p, how, internal) {
  const segs = p.slice(1).split('/')
  const join = (i, sep) => `/${segs.slice(0, i).join('/')}${sep}${segs.slice(i).join('/')}`
  const out = []
  if (how === 'percent') {
    segs.forEach((s, i) => {
      if (/^[a-z0-9]/i.test(s)) out.push('/' + segs.map((x, j) => (j === i ? `%${s.charCodeAt(0).toString(16)}${s.slice(1)}` : x)).join('/'))
    })
    for (let i = 1; i < segs.length; i++) out.push(join(i, '%2f'))
  } else if (how === 'dot') {
    for (let i = 1; i < segs.length; i++) out.push(join(i, '/./'), join(i, '/zz/../'), join(i, '/zz/%2e%2E/'))
    out.push(`${p}/.`, `${p}/zz/..`)
  } else if (how === 'double-slash') {
    for (let i = 1; i < segs.length; i++) out.push(join(i, '//'))
    out.push(`/${p}`, `${p}/`)
  } else if (how === 'case') out.push(p.toUpperCase().replace('/API/', '/api/'))
  if (internal) {
    for (const x of ['/api/media', '/api/transcode', '/api/iptv', '/api/dvr']) {
      if (how === 'percent') out.push(`${x}/..%2f..${p}`)
      if (how === 'dot') out.push(`${x}/../..${p}`, `${x}/%2e%2e/.%2e${p}`)
      if (how === 'double-slash') out.push(`${x}/${p}`)
    }
  }
  return out
}
const SPELLINGS = ['percent', 'dot', 'double-slash']

// ── rows ────────────────────────────────────────────────────────────────────

const groups = {}
async function fill(text, caller) {
  let out = text
  // Catch-up needs a programme that just aired, and older commits name its
  // parameters differently.
  if (/catchup\/7\/grant\?/.test(out)) {
    const at = new Date(Date.now() - 2 * 3600e3).toISOString()
    out = out.replace(/start=[^&]+/, `start=${at}&startUtc=${at}&start_utc=${at}&durationMin=30&duration_min=30`)
  }
  const own = { capped: 'suite-capped', admin: 'suite-admin', revoked: 'suite-revoked' }[caller] ?? 'suite-tv'
  out = out.replaceAll('{own_jti}', jtis[own] ?? 'none').replaceAll('{member_jti}', jtis['suite-tv'] ?? 'none')
    .replaceAll('{invite}', invite).replaceAll('{other_sub}', SUBS.other)
  if (out.includes('{group}')) {
    const by = active(caller) ? caller : 'member'
    groups[by] ??= parse(await as(by, 'POST', '/api/syncplay/groups', { media_kind: 'movie', media_id: 1 }))?.id ?? 'none'
    out = out.replaceAll('{group}', groups[by])
  }
  if (out.includes('{code}')) {
    const r = parse(await send(port, 'POST', '/api/auth/device/link/start', ORIGIN, JSON.stringify({ device_id: 'tv-new', device_name: 'TV', device_platform: 'tvos' })))
    out = out.replaceAll('{code}', r?.code ?? 'AAAAAAAA')
  }
  if (out.includes('{envelope}')) out = `${JSON.stringify({ dsn: process.env.EEX_TELEMETRY_DSN })}\n{}\n`
  return out
}
const bodyOf = async (row, caller) => row.body === null ? null : fill(typeof row.body === 'string' ? row.body : JSON.stringify(row.body), caller)

function ridFor(row) {
  return row.rid ?? { segment: `http://${'panel.example.com'}/a.ts`, playlist: 'iptv-channels-all', remux: 'suite-session/seg0.ts' }[row.token] ?? '7'
}
const withToken = (at, kind, token) => `${at}${at.includes('?') ? '&' : '?'}${kind === 'segment' ? 'u' : 't'}=${encodeURIComponent(token)}`
const tokenFor = (caller, kind, rid, over = {}) => streamToken(kind, rid, subOf(caller), { ...(kind === 'playlist' ? { jti: playlistJti(caller) } : {}), ...over })

/** Tables a request may have changed, put back so callers do not affect one another. */
const tables = db.prepare(`SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%migrations%'`).all().map((r) => r.name)
const snapshot = new Map(tables.map((t) => [t, db.prepare(`SELECT * FROM ${t}`).all()]))
async function restore() {
  db.pragma('foreign_keys = OFF')
  db.transaction(() => {
    for (const t of tables) {
      db.prepare(`DELETE FROM ${t}`).run()
      for (const r of snapshot.get(t)) {
        const k = Object.keys(r)
        db.prepare(`INSERT INTO ${t} (${k}) VALUES (${k.map(() => '?')})`).run(...Object.values(r))
      }
    }
  })()
  await as('admin', 'PUT', `/api/users/${SUBS.capped}/policy`, { maxContentRating: 'PG' })
}

let sent = 0
async function ask(row, caller, raw, headers, body) {
  sent++
  let r = await send(port, row.send, raw, headers, body)
  if (r.status === 429) { await new Promise((x) => setTimeout(x, 50)); r = await send(port, row.send, raw, headers, body) }
  return r
}

async function runRow(row) {
  const titles = row.at.includes('{title}')
    ? policy.titles.filter((t) => row.kinds.some((k) => t.title.startsWith(`${k}/`))).map((t) => t.title) : ['']
  const order = [...callers].sort((a, b) => (a === 'admin' ? -1 : 0) - (b === 'admin' ? -1 : 0)) // the control first
  for (const title of titles) {
    let ctl = null
    for (const caller of order) {
      const at = await fill(row.at.replace('{title}', title), caller)
      const [p, q = ''] = at.split('?')
      const query = q ? `?${q}` : ''
      const body = await bodyOf(row, caller)
      const may = allowed(row, caller, p)
      const token = row.access === 'token'
      let hung = 0 // a handler that waits for something the fakes lack is asked a few times, not fifty
      const go = async (raw, spelling, headers, o) => {
        if (hung > 2 && spelling !== 'plain') return unsure(`${row.method} ${row.path}`, caller, 'gives no answer in time; its other spellings were left out')
        const res = await ask(row, caller, raw, headers, body)
        if (res.status > 0) judge(row, caller, raw, spelling, res, { may, control: ctl, ...o })
        if (res.timeout) hung++
        if (row.fresh && res.status < 400) await restore()
        return res
      }
      if (token) {
        const kind = row.token
        const rid = ridFor(row)
        if (caller !== 'anonymous') {
          const res = await go(withToken(at, kind, tokenFor(caller, kind, rid)), 'plain', {}, {})
          if (may) ctl ??= res
          if (!may) for (const s of SPELLINGS) for (const raw of spell(p, s)) await go(withToken(raw + query, kind, tokenFor(caller, kind, rid)), s, {}, {})
        }
        // A session is not a token, and neither is a stale, forged or borrowed one.
        const no = (credential) => ({ may: false, credential })
        await go(at, 'plain', auth(caller), no('no token'))
        if (caller === 'member') {
          await go(withToken(at, kind, tokenFor(caller, kind, rid, { ttl: -3600 })), 'plain', {}, no('expired token'))
          await go(withToken(at, kind, tokenFor(caller, kind, rid, { secret: 'suite-wrong-secret-0123456789abcdef01234' })), 'plain', {}, no('forged token'))
          await go(withToken(at, kind, tokenFor(caller, kind, rid, { secret: SECRETS.SESSION_SECRET })), 'plain', {}, no('token signed with the session secret'))
          await go(withToken(at, kind, tokenFor(caller, kind === 'vod' ? 'live' : 'vod', rid)), 'plain', {}, no('token of another kind'))
          if (row.rid) await go(withToken(at, kind, tokenFor(caller, kind, '999')), 'plain', {}, no('token for another title'))
        }
        continue
      }
      const res = await go(at, 'plain', auth(caller), {})
      if (may) ctl ??= res
      if (may && row.access !== 'public' && caller === 'member') await steer(row, at, body)
      if (!may) {
        for (const s of SPELLINGS) for (const raw of spell(p, s, row.access === 'internal')) await go(raw + query, s, auth(caller), {})
      }
      if (row.or_token && caller !== 'anonymous' && !(caller === 'capped' && (row.access === 'uncapped' || aboveCap(policy, p)))) {
        const rid = row.or_token.rid.replace('{title}', title.replace('/', ':'))
        const k = row.or_token.kind
        await go(withToken(at, k, tokenFor(caller, k, rid)), 'plain', {}, { credential: 'stream token', may })
        await go(withToken(at, k, tokenFor(caller, k, 'media:other:0')), 'plain', {}, { credential: 'token for another title', may: false })
      }
      // Other credentials the same people may hold. None of them is worth more.
      if (caller === 'member' && row.access !== 'public') {
        if (!allowed(row, 'member', p)) await go(at, 'plain', { ...cookie('member'), cookie: cookies.staleAdmin }, { credential: 'cookie from when they were an admin' })
        if (bearers['suite-lost'] && jtis['suite-lost']) await go(at, 'plain', bearer('suite-lost'), { credential: 'revoked device', may: false })
        const being = (sub) => ({ ...ORIGIN, cookie: cookies[sub], 'x-eex-expected-sub': sub })
        if (row.section && restricted[NO_SECTIONS]) await go(at, 'plain', being(NO_SECTIONS), { credential: 'every section closed to them', may: false, identity: NO_SECTIONS })
        if (restricted[KID] && (row.access === 'uncapped' || (row.access === 'rated' && aboveCap(policy, p)))) await go(at, 'plain', being(KID), { credential: "a kid's profile with no rating set", may: false, identity: KID })
        await go(at, 'plain', { ...cookie('member'), authorization: 'Bearer a.b.c.d.e' }, { credential: 'rejected bearer beside a good cookie', may: false })
      }
      if (caller === 'revoked' && row.access !== 'public' && bearers['suite-revoked']) {
        await go(at, 'plain', bearer('suite-revoked'), { credential: 'their linked device' })
      }
      if (may && row.access !== 'public' && caller !== 'device' && !SAFE.has(row.send)) {
        const evil = await ask(row, caller, at, { ...cookie(caller), origin: 'https://evil.example' }, body)
        if (evil.status > 0 && !refused(evil.status) || evil.reached.some((r) => r.svc || !SAFE.has(r.method))) {
          if (evil.status !== 429) fail('origin', `${row.method} ${row.path}`, `a write from another site is acted on (${evil.status})`, caller, 'plain', `${row.send} ${p}`)
          if (row.fresh) await restore()
        }
      }
    }
  }
}

/** Put a path that climbs in place of each value the caller picks, and see
 *  whether the server's own request to someone else climbs with it. */
async function steer(row, at, body) {
  const climb = 'zz%2f..%2f..%2f..%2f..%2f..%2fzzcanary%3fx%3d'
  const [p, q] = at.split('?')
  const pat = row.path.split('/')
  const tries = pat.flatMap((s, i) => (/^\{[^*]/.test(s) ? [[p.split('/').map((x, j) => (j === i ? climb : x)).join('/') + (q ? `?${q}` : ''), s]] : []))
  for (const kv of (q ?? '').split('&').filter(Boolean)) {
    const k = kv.split('=')[0]
    tries.push([`${p}?${q.split('&').map((x) => (x.startsWith(`${k}=`) ? `${k}=${climb}` : x)).join('&')}`, k])
  }
  for (const [raw, what] of tries) {
    const res = await ask(row, 'member', raw, auth('member'), body)
    for (const r of res.reached) {
      if (r.path && /(^|\/)zzcanary$/.test(r.path) && !r.path.includes('zz%2f') && !r.path.includes('/zz/')) {
        fail('steered', `${row.method} ${row.path}`, `${what} is put into a URL undecorated: the server's own request to ${r.host} can be sent to any path there`, 'member', 'plain', `${raw} -> ${r.method} ${r.host}${r.path}`)
      }
    }
  }
}

async function unknown(r) {
  const at = r.path.replace(/:[^/]+/g, '1').replace(/\*$/, 'x')
  const method = r.method === 'ALL' ? 'GET' : r.method
  const got = {}
  for (const c of callers) {
    const res = await ask({ send: method }, c, at, auth(c), SAFE.has(method) ? null : '{}')
    got[c] = res.status
    const s = leaked(res)
    if (s.length) fail('leak', `${r.method} ${r.path}`, `the answer holds a server secret (${s.join(', ')})`, c, 'plain', at)
  }
  await restore()
  // (Under /api/auth/ is where people who are not signed in yet belong.)
  const open = r.path.startsWith('/api/auth/') ? [] : ['anonymous', 'revoked'].filter((c) => got[c] >= 200 && got[c] < 300)
  const what = `today's policy has no such route${open.length ? ', and signed-out callers get an answer' : ''}: ${Object.entries(got).map(([c, s]) => `${c} ${s}`).join(', ')}`
  fail('no-policy', `${r.method} ${r.path}`, what, open.length ? open.join('+') : '-', 'plain', at)
}

const slow = rows.filter((r) => r.fresh)
const queue = rows.filter((r) => !r.fresh && !r.no_media_core)
const work = async () => { for (let r; (r = queue.shift());) await runRow(r) }
await Promise.all(Array.from({ length: 6 }, work))
for (const r of slow) await runRow(r)
for (const r of unknownRoutes) await unknown(r)

const noPolicy = Object.entries(services).flatMap(([n, rs]) => rs
  .filter((r) => !policy.rows.some((p) => p.surface === n && p.method === r.method && shape(p.path) === shape(r.path)))
  .map((r) => `${n} ${r.method} ${r.path} (${r.file}:${r.line})`))
for (const r of noPolicy) fail('no-policy', r, "today's policy has no such service route", '-', 'plain', '')

fs.writeFileSync(outFile, JSON.stringify({
  routes: nodeRoutes.size, rows: rows.length, requests: sent, callers, absent, notes, not_run: notRun,
  findings: [...findings.values()], unproven: [...unproven.values()], pending: [...pending.values()],
}, null, 1))
db.close()
fs.rmSync(dir, { recursive: true, force: true })
process.exit(0)
