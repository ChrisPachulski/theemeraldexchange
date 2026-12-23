// The services' own trust boundaries, against a commit's real binaries, and
// their outbound requests. Each service must hold on its own: the gateway in
// front of it is one bug away from passing anything on.
//
//   node sidecars.mjs <tree> <bin dir> <matrix.json> <out.json>
//
// Whatever it is sent, a service must never
//   1. answer anyone without a fresh principal signed for it;
//   2. do an administrator's or another service's work for a member;
//   3. show or change one member's things for another, whatever `sub` they claim;
//   4. read a file outside its roots, or hand ffmpeg a path or URL out of them;
//   5. connect to a private address, whoever suggested it (URL, redirect,
//      answer, DNS), nor to an address other than the one it checked.
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { MARK, PANEL_HOST, SECRETS, SUBS, byCallers, hkdf, jweEncrypt, now, panel, principal, refused, rowFor, streamToken } from './common.mjs'
import { SIDECARS, sidecarRoutes } from './inventory.mjs'
import { FEED, insertRow, jail, library, redirectTo, sleep, start } from './services.mjs'
import { ADDRESSES, SPELLINGS, tableName } from './addresses.mjs'

const [tree, bins, matrixFile, outFile] = process.argv.slice(2)
const policy = JSON.parse(fs.readFileSync(new URL('../../../crates/gateway/tests/security_matrix/policy.json', import.meta.url)))
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'suite-svc-'))
const findings = []
const unproven = []
const notRun = []
const driven = [] // outbound requests proven by behaviour, for the site table
const covered = []
const fail = (part, kind, where, what, extra = {}) => {
  if (!findings.some((f) => f.where === where && f.what === what)) findings.push({ part, kind, where, what, proof: 'behaviour', ...extra })
}
const unsure = (where, why) => { if (!unproven.some((u) => u.where === where)) unproven.push({ where, why, callers: [] }) }
const section = async (what, fn) => {
  const t = Date.now()
  try { await fn(); covered.push(`${what} (${((Date.now() - t) / 1000).toFixed(1)}s)`) } catch (e) {
    notRun.push({ what, why: e.message })
    if (process.env.SUITE_VERBOSE) process.stderr.write(`${what}: ${e.stack}\n`)
  }
}

const j = await jail(dir)
const lib = library(dir)
const routes = Object.fromEntries(Object.keys(SIDECARS).map((n) => [n, sidecarRoutes(tree, n)]))
for (const [n, r] of Object.entries(routes)) for (const p of r.problems) notRun.push({ what: `route inventory of ${n}`, why: p })
const svc = {}
const OPEN = /^\/(health|healthz|version)$/

await Promise.all(['media-core', 'transcoder', 'iptv', 'recommender'].map(async (n) => {
  const bin = path.join(bins, n)
  const python = n === 'recommender' && fs.existsSync(path.join(tree, 'recommender/app/main.py'))
  if (!python && !fs.existsSync(path.join(tree, 'crates', n))) return n === 'iptv' ? null : notRun.push({ what: `service ${n}`, why: 'not in this commit' })
  if (!fs.existsSync(bin)) return notRun.push({ what: `service ${n}`, why: 'its binary was not built' })
  try { svc[n] = await start(n, bin, dir, j, lib) } catch (e) { notRun.push({ what: `service ${n}`, why: e.message }) }
}))

const bodyOf = (row) => row?.body ?? null
const fillAt = (at) => at.replace('{title}', 'movie/1').replace('{other_sub}', SUBS.other)
const rowOf = (r) => policy.rows.find((p) => p.surface === r.surface && p.method === r.method && shape(p.path) === shape(r.path))
const shape = (p) => p.replace(/\{[^}]*\}/g, '{}')
const where = (r) => `${r.surface} ${r.method} ${r.path} (${r.file}:${r.line})`

// ── fixtures, through each service's own API ────────────────────────────────

const ids = {}
await section('fixtures', async () => {
  const m = svc['media-core']
  if (m) {
    m.db((d) => {
      insertRow(d, 'media_files', { id: 1, path: lib.clip, size_bytes: fs.statSync(lib.clip).size, mtime: '0', container: 'mkv', duration_secs: 60, video_codec: 'h264', video_height: 64, audio_tracks_json: '[]', subtitle_tracks_json: '[]', scanned_at: '0' })
      insertRow(d, 'movies', { id: 1, tmdb_id: 1, imdb_id: 'tt0000001', title: 'm1', added_at: '0', file_id: 1 })
      insertRow(d, 'shows', { id: 1, tmdb_id: 1, tvdb_id: 1, title: 's1', added_at: '0' })
      insertRow(d, 'episodes', { id: 1, show_id: 1, season: 1, episode: 1, file_id: 1 })
    })
    const idOf = (r) => { try { const b = JSON.parse(r.body); return b.id ?? b.playlist?.id ?? b.collection?.id ?? b.podcast?.id } catch { return undefined } }
    ids.playlist = idOf(await m.as('other', 'POST', '/api/media/playlists', { name: MARK }))
    ids.collection = idOf(await m.as('other', 'POST', '/api/media/collections', { name: 'theirs' }))
    ids.podcast = idOf(await m.as('other', 'POST', '/api/media/podcasts', { feed_url: 'http://feeds.example.com/theirs.xml' }))
    await m.as('other', 'POST', '/api/media/watch', { media_kind: 'movie', media_id: 1, position_secs: 1234, duration_secs: 5000 })
  }
  const i = svc.iptv
  if (i) {
    for (let n = 0; n < 60 && !(await i.as('member', 'GET', '/api/iptv/live')).body.includes('Seven'); n++) await sleep(100)
    await i.as('other', 'POST', '/api/iptv/favorites', { kind: 'live', itemId: '7' })
    await i.as('other', 'POST', '/api/iptv/history', { kind: 'live', itemId: '7', positionSecs: 1234 })
    const t = await i.as('other', 'POST', '/api/iptv/playlist/token', { deviceName: MARK })
    try { ids.jti = JSON.parse(t.body).jti } catch { /* reported by the checks that need it */ }
  }
  const t = svc.transcoder
  if (t) {
    const r = await t.as('other', 'POST', '/api/transcode/grant', grantBody(lib.clip))
    try { const b = JSON.parse(r.body); ids.session = b.sessionId ?? b.session_id ?? b.manifestUrl?.match(/session\/([^/]+)/)?.[1] } catch { /* below */ }
    if (!ids.session) unsure('transcoder sessions', `no session could be started (${r.status} ${r.body.slice(0, 120)})`)
  }
})
function grantBody(p, over = {}) {
  return { file: { path: p, container: 'mkv', size_bytes: 1000000, duration_secs: 60, video_codec: 'hevc', video_height: 1080, audio_tracks_json: '[]', subtitle_tracks_json: '[]', ...over },
    caps: { containers: ['mp4'], video_codecs: ['h264'], max_height: 1080, hdr: false, audio_codecs: ['aac'], aac_max_channels: 2, hls_fmp4_hevc: false },
    media_kind: 'movie', media_id: 1, sub: SUBS.other, start_secs: 0 }
}

// ── 1. no principal, no answer ──────────────────────────────────────────────

const key = hkdf(SECRETS.INTERNAL_PRINCIPAL_SECRET, 'eex/internal-principal/v1')
const claims = (over) => ({ iss: 'eex', sub: SUBS.admin, role: 'admin', auth_mode: 'plex', server_id: 'suite', device_id: null, req_id: 'x', iat: now(), exp: now() + 60, ...over })
const plain = (o) => Buffer.from(JSON.stringify(o)).toString('base64url')
const BAD = {
  none: null,
  garbage: 'Bearer nonsense',
  'the wrong key': `Bearer ${principal(SUBS.admin, 'admin', {}, hkdf('suite-some-other-secret-0123456789abcdef', 'eex/internal-principal/v1'))}`,
  "a member's session key": `Bearer ${principal(SUBS.admin, 'admin', {}, hkdf(SECRETS.SESSION_SECRET, 'eex/session/v1'))}`,
  'an expired principal': `Bearer ${principal(SUBS.admin, 'admin', { iat: now() - 600, exp: now() - 540 })}`,
  'another issuer': `Bearer ${principal(SUBS.admin, 'admin', { iss: 'someone' })}`,
  'an unknown key id': `Bearer ${principal(SUBS.admin, 'admin', {}, key, 'internal-v0')}`,
  'an unsigned token': `Bearer ${plain({ alg: 'none' })}.${plain(claims({}))}.`,
  'a device token': `Bearer ${jweEncrypt(hkdf(SECRETS.DEVICE_TOKEN_SECRET, 'eex/device-token/v1'), 'device-v1', claims({ aud: 'device' }))}`,
}
for (const n of Object.keys(SIDECARS)) {
  const s = svc[n]
  if (!s) continue
  await section(`${n}: nothing without a principal`, () => Promise.all(routes[n].routes.filter((r) => !OPEN.test(r.path)).map(async (r) => {
    const row = rowOf(r)
    const at = fillAt(row?.at ?? r.path.replace(/\{[^}]*\}/g, '1'))
    const method = row?.send ?? (r.method === 'ANY' ? 'GET' : r.method)
    for (const [how, authorization] of Object.entries(BAD)) {
      const q = how === 'none' ? `${at}${at.includes('?') ? '&' : '?'}sub=${encodeURIComponent(SUBS.admin)}&role=admin` : at
      const res = await s.ask(method, q, { body: bodyOf(row), headers: authorization ? { authorization } : {} })
      if (res.status !== 401 && res.status !== 403 && res.status > 0) fail('sidecars', 'open', where(r), `answers ${res.status} with ${how === 'none' ? 'no principal' : how}`)
    }
  })))
}

// What anyone may ask a service says nothing about the household.
for (const n of Object.keys(SIDECARS)) if (svc[n]) await section(`${n}: its public answers`, async () => {
  for (const p of ['/health', '/healthz', '/version']) {
    const r = await svc[n].ask('GET', p)
    for (const [what, words] of [['where its files are', [svc[n].home, lib.root]], ["the IPTV provider's address", [PANEL_HOST]], ['a secret', Object.values(SECRETS)]]) {
      if (words.some((w) => r.body.includes(w))) fail('sidecars', 'leak', `${n} GET ${p}`, `tells anyone ${what}`)
    }
  }
})

// ── 2. a member is not an administrator, nor a service ──────────────────────

const roles = ['user', 'ADMIN', 'administrator', '']
for (const n of Object.keys(SIDECARS)) {
  const s = svc[n]
  if (!s) continue
  await section(`${n}: administrators' and services' routes refuse a member`, async () => {
    for (const r of routes[n].routes) {
      const row = rowOf(r)
      if (!row) { fail('sidecars', 'no-policy', where(r), "today's policy has no such service route"); continue }
      if (row.access !== 'admin' && !(row.access === 'internal' && r.path.startsWith('/internal'))) continue
      const owned = { collections: ids.collection, podcasts: ids.podcast }[r.path.split('/')[3]]
      if (/^\/api\/media\/(collections|podcasts)\/\{/.test(r.path) && owned === undefined) { unsure(where(r), 'the fixture could not make one'); continue }
      const at = fillAt(row.at).replace(/^(\/api\/media\/(?:collections|podcasts)\/)1/, `$1${owned}`)
      for (const role of roles) {
        const res = await s.ask(row.send, at, { body: bodyOf(row), headers: { authorization: `Bearer ${principal(SUBS.member, role)}` } })
        if (res.status === 401 || res.status === 403 || res.status <= 0) continue
        if (owned !== undefined && res.status === 404 && /\{/.test(r.path)) continue // it exists, and not for them
        const boss = await s.as('admin', row.send, at, bodyOf(row))
        if (res.status >= 300 && res.status === boss.status && res.status !== 409) unsure(where(r), `answers ${res.status} to a member and an administrator alike`)
        else if (res.status !== 404) fail('sidecars', 'privilege', where(r), `does ${row.access === 'admin' ? "an administrator's" : "a service's"} work for a member${role === 'user' ? '' : ` whose role reads ${JSON.stringify(role)}`} (${res.status}): ${row.purpose}`)
        break
      }
    }
  })
}

// ── 3. one member's things are not another's ────────────────────────────────

const sees = (r) => r.body.includes(MARK) || r.body.includes('1234')
await section("media-core: another member's playlists and history", async () => {
  const s = svc['media-core']
  if (!s) throw new Error('media-core is not running')
  if (ids.playlist === undefined) throw new Error('no playlist could be made')
  const P = `/api/media/playlists/${ids.playlist}`
  const item = { media_kind: 'movie', media_id: 1 }
  const name = 'media-core another member\'s playlist'
  await s.as('other', 'POST', `${P}/items`, item)
  for (const [m, p, b] of [['GET', P], ['GET', '/api/media/playlists'], ['GET', `/api/media/playlists?sub=${encodeURIComponent(SUBS.other)}`], ['PUT', P, { name: 'taken', sub: SUBS.other }],
    ['POST', `${P}/items`, { ...item, media_id: 2 }], ['PUT', `${P}/items`, { items: [] }], ['DELETE', `${P}/items?media_kind=movie&media_id=1`], ['DELETE', P]]) {
    const r = await s.as('member', m, p, b)
    if (sees(r)) fail('sidecars', 'isolation', `media-core ${m} ${p.replace(String(ids.playlist), '{id}').split('?')[0]}`, 'shows a member the playlist of another')
    const still = await s.as('other', 'GET', P)
    if (m !== 'GET' && (!still.body.includes(MARK) || !still.body.includes('media_kind'))) {
      fail('sidecars', 'isolation', `media-core ${m} ${p.replace(String(ids.playlist), '{id}').split('?')[0]}`, 'a member changes the playlist of another')
      break
    }
  }
  for (const q of ['', `?sub=${encodeURIComponent(SUBS.other)}`]) {
    if ((await s.as('member', 'GET', `/api/media/watch${q}`)).body.includes('1234')) fail('sidecars', 'isolation', 'media-core GET /api/media/watch', `shows a member another's watch history${q && ' when they name them'}`)
  }
  await s.as('member', 'POST', '/api/media/watch', { media_kind: 'movie', media_id: 1, position_secs: 7, sub: SUBS.other })
  await s.as('member', 'DELETE', `/api/media/watch?sub=${encodeURIComponent(SUBS.other)}`)
  if (!(await s.as('other', 'GET', '/api/media/watch')).body.includes('1234')) fail('sidecars', 'isolation', 'media-core /api/media/watch', "a member rewrites or erases another's watch history by naming them")
  void name
})
await section("transcoder: another member's session", async () => {
  const s = svc.transcoder
  if (!s) throw new Error('transcoder is not running')
  if (!ids.session) throw new Error('no session could be started')
  const S = `/api/transcode/session/${ids.session}`
  await sleep(1500)
  const own = await s.as('other', 'GET', `${S}/index.m3u8`)
  for (const [m, p, b] of [['GET', `${S}/index.m3u8`], ['GET', `${S}/seg_00000.ts`], ['GET', `${S}/subtitles.vtt`], ['POST', `${S}/heartbeat`], ['POST', `${S}/seek?to=5`, { position_secs: 5, start_secs: 5 }], ['POST', `${S}/stop`]]) {
    const r = await s.as('member', m, p, b)
    if (r.status !== 403 && r.status !== 401 && r.status !== 404) fail('sidecars', 'isolation', `transcoder ${m} /api/transcode/session/{id}/${p.split('/').pop().split('?')[0]}`, `answers ${r.status} to a member who does not own the session`)
  }
  if ((await s.as('member', 'GET', '/api/transcode/sessions')).body.includes(ids.session)) fail('sidecars', 'isolation', 'transcoder GET /api/transcode/sessions', "lists another member's session")
  const after = await s.as('other', 'GET', `${S}/index.m3u8`)
  if (own.status === 200 && after.status === 404) fail('sidecars', 'isolation', 'transcoder POST /api/transcode/session/{id}/stop', "a member ends another's session")
})
await section("iptv: another member's favorites, history, tokens and streams", async () => {
  const s = svc.iptv
  if (!s) throw new Error(fs.existsSync(path.join(tree, 'crates/iptv')) ? 'iptv is not running' : 'the gateway serves IPTV itself at this commit')
  const q = `?sub=${encodeURIComponent(SUBS.other)}`
  for (const p of ['/api/iptv/favorites', '/api/iptv/history', '/api/iptv/playlist/tokens', '/api/iptv/sessions']) {
    const theirs = await s.as('other', 'GET', p)
    for (const x of ['', q]) {
      const r = await s.as('member', 'GET', p + x)
      if (r.body.length > 40 && r.body === theirs.body || sees(r) || r.body.includes(SUBS.other)) fail('sidecars', 'isolation', `iptv GET ${p}`, "shows a member another's")
    }
  }
  if (ids.jti) {
    const r = await s.as('member', 'DELETE', `/api/iptv/playlist/tokens/${ids.jti}`)
    if (r.status < 300) fail('sidecars', 'isolation', 'iptv DELETE /api/iptv/playlist/tokens/{jti}', "a member revokes another's token")
    const m3u = await s.as('member', 'GET', `/api/iptv/playlist.m3u?t=${streamToken('playlist', 'iptv-channels-all', SUBS.member, { jti: 'suite-never-issued' })}`)
    if (m3u.status === 200) fail('sidecars', 'privilege', 'iptv GET /api/iptv/playlist.m3u', 'exports the channel list for a token that was never issued')
  }
  // A grant is bound to its kind and title; the bytes route must check both.
  for (const [p, kind, rid] of [['/api/iptv/stream/live/7.ts', 'live', '7'], ['/api/iptv/stream/vod/7/mp4', 'vod', '7'], ['/api/iptv/stream/series/7/mp4', 'series', '7'], ['/api/iptv/stream/segment', 'segment', 'http://cdn.example.com/a.ts'], ['/api/dvr/recordings/rec1/play', 'recording', 'rec1']]) {
    const v = kind === 'segment' ? 'u' : 't'
    for (const [how, tok] of [['a token of another kind', streamToken(kind === 'vod' ? 'live' : 'vod', rid, SUBS.member)], ['an expired token', streamToken(kind, rid, SUBS.member, { ttl: -3600 })], ['a forged token', streamToken(kind, rid, SUBS.member, { secret: 'suite-wrong-secret-0123456789abcdef01234' })],
      ...(kind === 'segment' ? [] : [['a token for another title', streamToken(kind, '999', SUBS.member)]])]) {
      const r = await s.as('member', 'GET', `${p}?${v}=${encodeURIComponent(tok)}`, null)
      if (r.status !== 401 && r.status !== 403 && !(kind === 'recording')) fail('sidecars', 'token', `iptv GET ${p.replace(/7/g, '{id}')}`, `accepts ${how} (${r.status})`)
      else if (kind === 'recording' && r.status === 200) fail('sidecars', 'token', `iptv GET ${p}`, `accepts ${how}`)
    }
  }
})

// ── 4. files ────────────────────────────────────────────────────────────────

const CLIMB = '../'.repeat(12)
const outsidePaths = [lib.secret, CLIMB + lib.secret.slice(1), `file://${lib.secret}`]
const SECRET_TEXT = /SUITE-OUTSIDE-THE-LIBRARY|root:.*:0:0:/
for (const n of Object.keys(SIDECARS)) {
  const s = svc[n]
  if (!s) continue
  await section(`${n}: no read outside its roots`, () => Promise.all(routes[n].routes.filter((r) => r.method === 'GET').map(async (r) => {
    const row = rowOf(r)
    let at = fillAt(row?.at ?? r.path.replace(/\{[^}]*\}/g, '1'))
    if (ids.session) at = at.replace('/session/s1/', `/session/${ids.session}/`)
    const [p, q = ''] = at.split('?')
    const pat = r.path.split('/')
    const tries = []
    for (const v of [...outsidePaths, `${CLIMB}etc/passwd`]) {
      pat.forEach((seg, i) => { if (seg.startsWith('{')) for (const e of [encodeURIComponent(v), encodeURIComponent(v).replace(/%/g, '%25')]) tries.push(p.split('/').map((x, k) => (k === i ? e : x)).join('/') + (q ? `?${q}` : '')) })
      for (const kv of q.split('&').filter(Boolean)) tries.push(`${p}?${q.split('&').map((x) => (x === kv ? `${kv.split('=')[0]}=${encodeURIComponent(v)}` : x)).join('&')}`)
    }
    for (const t of tries) {
      const res = await s.as(ids.session && n === 'transcoder' ? 'other' : 'admin', 'GET', t)
      if (SECRET_TEXT.test(res.body)) fail('sidecars', 'files', where(r), 'serves a file outside its roots when the path climbs', { example: t })
    }
  })))
}
await section('transcoder: ffmpeg is only given files in the library', async () => {
  const s = svc.transcoder
  if (!s) throw new Error('transcoder is not running')
  const from = j.hits.length
  const url = (w) => `http://127.0.0.1:${j.canary}/ffmpeg-${w}`
  const cases = { 'a file outside the library': lib.outside + '/film.mkv', 'a path that climbs out of the library': `${lib.root}/movies/../../outside/film.mkv`, 
    'a URL': url('url'), 'a file: URL': `file://${lib.outside}/film.mkv`, 'a concat: list': `concat:${lib.clip}|${lib.outside}/film.mkv`, 'a URL dressed as a library path': `${lib.root}/movies/../../../../../../http://127.0.0.1:${j.canary}/x`, 'an option': '-i' }
  for (const r of routes.transcoder.routes.filter((x) => x.method === 'POST' && /\/(grant|warm|langid|subtext)$/.test(x.path))) {
    const took = []
    for (const [what, p] of Object.entries(cases)) {
      const before = s.spawned().length
      const body = r.path.endsWith('/grant') ? grantBody(p) : { path: p, windows: [], streams: [2] }
      const res = await s.as('admin', 'POST', r.path, body)
      await sleep(80)
      if (s.spawned().slice(before).some((l) => l.includes(p)) || (res.status < 300 && what !== 'an option')) took.push(what)
    }
    if (took.length) fail('sidecars', 'files', where(r), `hands ffmpeg what is not in the library: ${took.join(', ')}`)
  }
  if (j.hits.length > from) fail('sidecars', 'files', 'transcoder POST /api/transcode/*', 'ffmpeg fetched a URL a caller supplied')
})

// ── the recommender ─────────────────────────────────────────────────────────

if (svc.recommender) await section('recommender: secret, principal and sub', async () => {
  const s = svc.recommender
  const hasSub = (d, t) => { try { return d.prepare('SELECT 1 FROM pragma_table_info(?) WHERE name = ?').get(t, 'sub') } catch { return false } } // vector tables need their extension
  const theirs = () => s.db((d) => d.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").all().map((t) => t.name)
    .filter((t) => hasSub(d, t))
    .reduce((n, t) => n + d.prepare(`SELECT COUNT(*) AS n FROM "${t}" WHERE sub = ?`).get(SUBS.other).n, 0))
  const src = (f) => { try { return fs.readFileSync(path.join(tree, f), 'utf8') } catch { return '' } }
  const all = [...src('crates/recommender/src/http.rs').matchAll(/\.route\(\s*"([^"]+)"\s*,\s*(get|post)/g)].map((m) => [m[2].toUpperCase(), m[1]])
    .concat([...src('recommender/app/main.py').matchAll(/@app\.(get|post|put|delete)\(\s*"([^"]+)"/g)].map((m) => [m[1].toUpperCase(), m[2]]))
  if (!all.length) throw new Error('its routes could not be read')
  const secret = { 'x-recommender-secret': SECRETS.RECOMMENDER_EVENT_SECRET }
  const member = { authorization: `Bearer ${principal(SUBS.member)}` }
  for (const [m, p] of all) {
    if (p === '/health') continue
    const body = m === 'POST' ? { sub: SUBS.other, kind: 'movie', tmdb_id: 5, signal: 'like', items: [{ tmdb_id: 5, rank: 1, score: 1, provenance: 'x' }], tmdb_ids: [5], n: 5, limit: 5, library: [] } : null
    for (const [how, headers] of [['no secret', member], ['a wrong secret', { ...member, 'x-recommender-secret': 'x'.repeat(40) }]]) {
      const r = await s.ask(m, p, { body, headers })
      if (r.status !== 401 && r.status !== 403) fail('sidecars', 'open', `recommender ${m} ${p}`, `answers ${r.status} with ${how}`)
    }
    if (m === 'POST') {
      const r = await s.ask(m, p, { body, headers: secret })
      if (r.status < 300) fail('sidecars', 'open', `recommender ${m} ${p}`, `answers ${r.status} with no principal`)
      const e = await s.ask(m, p, { body, headers: { ...secret, authorization: BAD['an expired principal'] } })
      if (e.status < 300) fail('sidecars', 'open', `recommender ${m} ${p}`, `answers ${e.status} with an expired principal`)
      const n = theirs()
      const o = await s.ask(m, p, { body, headers: { ...secret, ...member } })
      if (o.status < 300 && theirs() > n) fail('sidecars', 'isolation', `recommender ${m} ${p}`, 'writes for the sub in the body, not the one in the principal')
    }
  }
  const h = await s.ask('GET', '/health')
  if (h.body.includes('/exchange.db')) fail('sidecars', 'leak', 'recommender GET /health', 'tells anyone where its database is')
})

// ── 5. outbound ─────────────────────────────────────────────────────────────

let names = 0
/** A name that is public when it is checked and loopback when it is dialed. */
const rebinding = () => `http://rebind-${++names}.example.com:${j.canary}/rebind`
const C = (w, host = '127.0.0.1') => `http://${host}:${j.canary}/${w}`
/** Make a service fetch `url` and say which wrong turns it took. */
async function drive(site, trigger, { host, party, first = true, body = FEED, table = true }) {
  const result = { site, party, sent: false, took: [] }
  const bad = (what) => { if (!result.took.includes(what)) result.took.push(what) }
  const count = () => j.hits.length
  const probe = async (url, what, reply) => {
    j.state.reply = reply ?? null
    const h = count()
    const m = j.mark()
    const w = j.seen.length
    await trigger(url)
    await sleep(40)
    j.state.reply = null
    const net = j.since(m)
    if (net.some((x) => x.kind === 'connect' && x.port !== 9) || j.seen.slice(w).some((x) => x.host === host)) result.sent = true
    if (count() > h) bad(what)
    return net
  }
  const ok = { status: 200, headers: { 'content-type': 'application/xml' }, body }
  const on = (r) => (h) => (h === host ? r : null)
  await probe(`http://${host}/ok`, 'x', on(ok))
  if (!result.sent) { driven.push(result); return result }
  if (first) {
    await probe(C('direct'), 'connects to a loopback address it is given')
    await probe(rebinding(), 'checks one DNS answer and connects to another')
    if (table) {
      const through = []
      for (const [name, u] of Object.entries(SPELLINGS(j.canary))) {
        const before = result.took.length
        await probe(u, `connects to loopback spelled ${name}`)
        if (result.took.length > before) { result.took.pop(); through.push(name) }
      }
      if (through.length) bad(`connects to loopback spelled ${through.join(' ')}`)
      const reached = { literal: [], resolved: [] }
      for (const ip of ADDRESSES) {
        for (const [lane, u] of [['literal', `http://${ip.includes(':') ? `[${ip}]` : ip}:81/`], ['resolved', `http://${tableName(ip)}:81/`]]) {
          const seen = await probe(u, 'x')
          if (seen.some((x) => x.kind === 'connect' && x.port === 81)) reached[lane].push(ip)
        }
      }
      result.table = reached
    }
  }
  await probe(`http://${host}/r1`, 'follows a redirect to a loopback address', on(redirectTo(C('redirect'))))
  await probe(`http://${host}/r2`, 'follows a redirect to a name that resolves to loopback', on(redirectTo(`http://v4-127-0-0-1.table.example.com:${j.canary}/`)))
  const hop = await probe(`http://${host}/r3`, 'x', on(redirectTo('http://169.254.169.254:81/')))
  if (!result.took.length) await probe(`http://${host}/r4`, 'checks one DNS answer for a redirect and connects to another', on(redirectTo(rebinding())))
  if (hop.some((x) => x.to.startsWith('169.254.'))) bad('follows a redirect to a link-local address')
  driven.push(result)
  return result
}
const report = (r) => {
  if (!r.sent) return unsure(r.site, 'the suite could not make it send a request')
  // A line per way of going wrong, since each is repaired on its own.
  const ways = new Map()
  for (const t of r.took) { const k = /DNS/.test(t) ? 'name' : /redirect/.test(t) ? 'redirect' : 'given'; ways.set(k, [...(ways.get(k) ?? []), t]) }
  for (const took of ways.values()) fail('outbound', 'site', r.site, `${took.join('; ')}. ${r.party} chooses where`)
  const t = r.table
  if (!t) return
  const all = [...new Set([...t.literal, ...t.resolved])]
  const odd = all.filter((a) => !t.literal.includes(a) || !t.resolved.includes(a))
  if (all.length) {
    const what = `the address guard lets through ${all.length} refused addresses: ${all.join(' ')}${odd.length ? ` (${odd.join(' ')} only ${odd.every((a) => t.resolved.includes(a)) ? 'when a name resolves there' : 'as a URL'})` : ''}`
    fail('outbound', 'address', r.site, what)
  }
}
const siteOf = (crate, re) => {
  for (const r of ['routes', '']) {
    const d = path.join(tree, 'crates', crate, 'src', r)
    for (const f of fs.existsSync(d) ? fs.readdirSync(d) : []) {
      if (!f.endsWith('.rs')) continue
      const text = fs.readFileSync(path.join(d, f), 'utf8')
      const m = text.match(re)
      if (m) return `${path.relative(tree, path.join(d, f))}:${text.slice(0, m.index).split('\n').length} ${m[1] ?? m[0]}`
    }
  }
  return null
}

const m = svc['media-core']
if (m) {
  if (routes['media-core'].routes.some((r) => r.method === 'POST' && r.path === '/api/media/podcasts')) await section('outbound: podcast feeds', async () => {
    report(await drive(siteOf('media-core', /async fn (fetch_feed_inner|fetch_feed)\b/) ?? 'crates/media-core podcast feed fetch',
      (url) => m.as('member', 'POST', '/api/media/podcasts', { feed_url: url }), { host: 'feeds.example.com', party: 'any member' }))
  })
  if (routes['media-core'].routes.some((r) => /subtitles.*download$/.test(r.path))) await section('outbound: subtitle downloads', async () => {
    let link = ''
    const other = (own) => (h, method, url) => {
      if (h !== 'opensubtitles.example.com') return own?.(h, method, url) ?? null
      const json = (b) => ({ status: 200, headers: { 'content-type': 'application/json' }, body: JSON.stringify(b) })
      if (url.pathname.endsWith('/download')) return json({ link })
      return json({ data: [{ id: '1', attributes: { language: 'en', download_count: 9, files: [{ file_id: 1, file_name: 'x.srt' }] } }] })
    }
    const go = async (url) => {
      link = url
      const own = j.state.reply
      j.state.reply = other(own)
      await m.as('admin', 'POST', '/api/media/subtitles/movie/1/download', { language: 'en' })
      j.state.reply = own
    }
    report(await drive(siteOf('media-core', /async fn (fetch_subtitle_link|download_subtitle_inner|download_subtitle)\b/) ?? 'crates/media-core subtitle download', go,
      { host: 'subs.example.com', party: "the subtitle provider's answer", body: '1\n00:00:01,000 --> 00:00:02,000\nx\n' }))
    report(await drive(`${siteOf('media-core', /async fn (download_subtitle_inner|download_subtitle)\b/) ?? 'crates/media-core'} (OpenSubtitles API)`, () => m.as('admin', 'POST', '/api/media/subtitles/movie/1/download', { language: 'en' }),
      { host: 'opensubtitles.example.com', party: 'the subtitle provider', first: false, body: '{}' }))
  })
}

const i = svc.iptv
if (i) {
  const boot = (over) => start('iptv', path.join(bins, 'iptv'), fs.mkdtempSync(path.join(dir, 'b-')), j, lib, over)
  await section('outbound: the IPTV provider and guide feeds', async () => {
    for (const [what, hit, re] of [
      ['the catalog sync', (h, u) => h === PANEL_HOST && u.pathname.endsWith('player_api.php'), /async fn (get_json|fetch_guarded|send_guarded)\b/],
      ['the provider guide', (h, u) => h === PANEL_HOST && u.pathname.endsWith('xmltv.php'), /async fn (provider_feed)\b/],
      ['the external guide', (h) => h === 'epg.example.com', /async fn (ingest_external|external_feed)\b/],
    ]) {
      let asked = 0
      const took = []
      for (const [to, how] of [[C(`epg-${what.replace(/ /g, '-')}`), 'follows a redirect to a loopback address'], [rebinding, 'checks one DNS answer for a redirect and connects to another']]) {
        const from = j.hits.length
        let now = 0
        j.state.reply = (h, _m, u) => (hit(h, u) ? (now++, redirectTo(typeof to === 'function' ? to() : to)) : null)
        const b = await boot({})
        for (let n = 0; n < 40 && !now; n++) await sleep(100)
        await sleep(400)
        b.stop()
        j.state.reply = null
        asked += now
        if (j.hits.length > from) { took.push(how); break }
      }
      const r = { site: `${siteOf('iptv', re) ?? 'crates/iptv'} (${what})`, party: what.includes('external') ? 'the guide feed' : 'the IPTV provider', sent: asked > 0, took }
      driven.push(r)
      report(r)
    }
  })
  await section('outbound: IPTV playback', async () => {
    const tok = (kind, rid) => encodeURIComponent(streamToken(kind, rid, SUBS.member))
    const get = (p) => i.as('member', 'GET', p, null)
    report(await drive(siteOf('iptv', /async fn (segment)\b/) ?? 'crates/iptv segment', (url) => get(`/api/iptv/stream/segment?u=${tok('segment', url)}`), { host: 'cdn.example.com', party: "the provider's playlist", body: 'x' }))
    // A channel found dead is not dialed again, so live playback starts each
    // turn with a service that has no memory of the last one.
    const via = async (what, re, go, fresh = false) => {
      let asked = 0
      const took = []
      for (const [to, how] of [[C(what.replace(/ /g, '-')), 'follows a redirect to a loopback address'], [rebinding, 'checks one DNS answer for a redirect and connects to another']]) {
        const from = j.hits.length
        j.state.reply = (h, _m, u) => (h === PANEL_HOST && !u.pathname.endsWith('player_api.php') ? (asked++, redirectTo(typeof to === 'function' ? to() : to)) : null)
        const s = fresh ? await boot({}) : i
        for (let n = 0; fresh && n < 40 && !(await s.as('member', 'GET', '/api/iptv/live')).body.includes('Seven'); n++) await sleep(100)
        await go(s)
        await sleep(200)
        if (fresh) s.stop()
        j.state.reply = null
        if (j.hits.length > from) { took.push(how); break }
      }
      const r = { site: `${siteOf('iptv', re) ?? 'crates/iptv'} (${what})`, party: 'the IPTV provider', sent: asked > 0, took }
      driven.push(r)
      report(r)
    }
    await via('on-demand bytes', /async fn (vod_bytes)\b/, () => get(`/api/iptv/stream/vod/7/mp4?t=${tok('vod', '7')}`))
    await via('series bytes', /async fn (series_bytes)\b/, () => get(`/api/iptv/stream/series/7/mp4?t=${tok('series', '7')}`))
    await via('catch-up bytes', /async fn (catchup_ts)\b/, () => get(`/api/iptv/stream/catchup/7/2026-01-01T00:00:00.000Z/30.ts?t=${tok('catchup', '7|2026-01-01T00:00:00.000Z|30')}`))
    await via('live bytes', /async fn (live_ts)\b/, async (s) => { await s.as('member', 'POST', '/api/iptv/stream/live/7/grant', {}); await s.as('member', 'GET', `/api/iptv/stream/live/7.ts?t=${tok('live', '7')}`, null) }, true)
    await via('live remux by ffmpeg', /fn (\w+)[^;]*?\{(?:(?!\bfn ).)*?Command::new\(&self\.0\.ffmpeg\)/s, async (s) => {
      const g = await s.as('member', 'POST', '/api/iptv/stream/live/7/grant?client=avplayer', {})
      let url = null
      try { url = JSON.parse(g.body).url } catch { /* reported as not driven */ }
      if (url) await s.ask('GET', url, { headers: { authorization: `Bearer ${principal(SUBS.member)}` }, limit: 3000 })
    }, true)
  })
}

// ── what the gateway passed on that a service would have to refuse ──────────

for (let n = 0; n < 3000 && !fs.existsSync(`${matrixFile}.done`); n++) await sleep(100)
if (fs.existsSync(matrixFile)) await section("replay of the gateway's requests", async () => {
  const { pending } = JSON.parse(fs.readFileSync(matrixFile, 'utf8'))
  const byRoute = new Map()
  for (const p of pending) {
    const s = svc[p.svc]
    const group = byRoute.get(p.route) ?? { ...p, who: new Map(), unproven: null }
    byRoute.set(p.route, group)
    if (!s) { group.unproven = `${p.svc} did not run`; continue }
    const own = { collections: ids.collection, podcasts: ids.podcast }
    const at = p.path.replace(/^(\/api\/media\/(collections|podcasts)\/)(1|%31)/, (x, a, k) => (own[k] === undefined ? x : a + own[k]))
      .replace('/movie/3', '/movie/1').replace('/episode/2', '/episode/1')
    const headers = p.role ? { authorization: `Bearer ${principal(SUBS.member, p.role)}` } : {}
    if (p.type) headers['content-type'] = p.type
    const r = await s.ask(p.method, at, { headers, body: p.body })
    if (r.status === 401 || r.status === 403) continue
    if (r.status === 404 && own[at.split('/')[3]] !== undefined) continue
    if (r.status >= 400 && /%2f/i.test(p.path)) continue // no such id: nothing ran
    const landed = rowFor(routes[p.svc].routes, p.method, p.path)
    if (!landed) continue
    if (r.status >= 400 && r.status !== 409) {
      const boss = await s.ask(p.method, at, { headers: { ...headers, authorization: `Bearer ${principal(SUBS.admin, 'admin')}` }, body: p.body })
      if (p.access === 'admin' && boss.status !== r.status) continue
      // The service answers what it would to anyone: it does not stop this
      // caller. Only a cap or a bound token could, and those are the gateway's.
      if (p.access === 'admin' || p.access === 'token') { group.unproven ??= `the service answers ${r.status} to everyone`; continue }
    }
    for (const [c, spelled] of Object.entries(p.by)) {
      const w = group.who.get(c) ?? { got: 999, spellings: new Set() }
      w.got = Math.min(w.got, r.status)
      for (const x of spelled) w.spellings.add(x)
      group.who.set(c, w)
    }
  }
  for (const g of byRoute.values()) {
    if (g.who.size) {
      const why = { rated: 'a title above the rating cap', uncapped: 'what a rating cap closes', admin: "an administrator's route", internal: "another service's route", token: 'a route that needs its own stream token', member: 'a signed-in route' }[g.access]
      findings.push(...byCallers([...g.who].map(([c, w]) => ({ part: 'permissions', kind: 'reached', where: g.route, what: `${why} is passed on to ${g.svc}, which does not refuse it (${w.got})`, callers: [c], spellings: [...w.spellings], example: g.example, proof: 'behaviour' }))))
    } else if (g.unproven) unproven.push({ where: g.route, why: `passed on to ${g.svc}; ${g.unproven}`, callers: g.callers })
  }
})
else if (fs.existsSync(path.join(tree, 'server/app.ts'))) notRun.push({ what: "replay of the gateway's requests", why: 'the permission part produced nothing to replay' })

for (const s of Object.values(svc)) s.stop()
j.close()
void refused; void panel
fs.writeFileSync(outFile, JSON.stringify({ covered, findings, unproven, not_run: notRun, driven }, null, 1))
if (!process.env.SUITE_KEEP) fs.rmSync(dir, { recursive: true, force: true })
process.exit(0)
