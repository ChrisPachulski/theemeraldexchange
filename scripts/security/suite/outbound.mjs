// Every request a commit's Node server sends out, driven through its own
// routes with a loopback listener behind each name and a canary no request
// may be talked into reaching.
//
//   node --import <tree>/node_modules/tsx/dist/loader.mjs outbound.mjs <tree> <out.json> <pass>
//
// One process per pass, because the server caches what it fetched:
//   sites             note each site and where it goes; then the address table
//   redirect[:host/p] third parties (or that one) answer with a redirect
//   answer            third parties name the canary in their answers
//   input             members name the canary in everything they can send
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { als, boot, insert, send, state } from './boot.mjs'
import { PANEL_HOST, SUBS, canonical, sidecar, streamToken, subOf, thirdParty } from './common.mjs'
import { walk } from './inventory.mjs'
import { ADDRESSES, HOSTS, tableName } from './addresses.mjs'
import { jail } from './services.mjs'

const [tree, outFile, pass] = process.argv.slice(2)
const [mode, only] = pass.split(/:(.*)/s)
const policy = JSON.parse(fs.readFileSync(new URL('../../../crates/gateway/tests/security_matrix/policy.json', import.meta.url)))
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'suite-out-'))
process.on('uncaughtException', () => {})
process.on('unhandledRejection', () => {})

/** The operator's own services; everyone else is someone else. */
const OPERATOR = new Set(['media-core', 'transcoder', 'iptv', 'sonarr', 'radarr', 'sab', 'recommender', 'plex-server', 'glitchtip'])
const j = await jail(dir)
const CANARY = `http://127.0.0.1:${j.canary}`
const entries = []
// The panel must list its catalog before it can be asked to play it.
let listed = false
const wants = (host, p) => mode === 'redirect' && !OPERATOR.has(host) && (host !== PANEL_HOST || listed) &&
  (!only || only === `${host}${p.replace(/\d+/g, 'N')}`)
const CANARY_FIELDS = (id) => ({
  [PANEL_HOST]: { vodExt: 'm3u8', manifest: `#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI="${CANARY}/a/${id}/key"\n#EXTINF:4,\n${CANARY}/a/${id}/seg.ts\n#EXTINF:4,\n${CANARY}/a/${id}/sub.m3u8\n#EXT-X-ENDLIST\n` },
})
j.state.reply = (hostHeader, method, url) => {
  const m = url.pathname.match(/^\/@(\d+)@([^/]+)(\/.*)?$/)
  const id = m?.[1] ?? 'child'
  const host = m?.[2] ?? hostHeader
  const p = m ? m[3] ?? '/' : url.pathname
  if (wants(host, p)) return { status: 302, headers: { location: `${CANARY}/r/${id}/${host}` }, body: '' }
  if (['media-core', 'transcoder', 'iptv'].includes(host)) return sidecar(host, method, p)
  // A library large enough for the suggestions to be made to measure.
  if (method === 'GET' && /\/(movie|series)$/.test(p) && ['radarr', 'sonarr'].includes(host)) return { status: 200, headers: { 'content-type': 'application/json' }, body: JSON.stringify(Array.from({ length: 24 }, (_, n) => ({ id: n + 1, title: `t${n}`, tmdbId: n + 1, tvdbId: n + 1, year: 2000, rootFolderPath: '/lib', path: `/lib/t${n}`, hasFile: true, qualityProfileId: 1, monitored: true, images: [], genres: ['Drama'], certification: 'G', seasons: [], ratings: { value: 8, votes: 100 } }))) }
  const a = thirdParty(host, method, p, url.searchParams, mode === 'answer' ? CANARY_FIELDS(id)[host] : { vodExt: mode === 'redirect' && /m3u8/.test(only ?? '') ? 'm3u8' : undefined })
  if (mode === 'answer' && !OPERATOR.has(host) && /json/.test(a.headers['content-type'] ?? '')) a.body = poison(a.body, `${CANARY}/a/${id}/field`)
  return a
}
/** A canary beside every place a service might read a URL from. */
function poison(body, url) {
  const walkIn = (v) => {
    if (Array.isArray(v)) return v.map(walkIn)
    if (v && typeof v === 'object') {
      const o = Object.fromEntries(Object.entries(v).map(([k, x]) => [k, walkIn(x)]))
      return { ...o, url, uri: url, link: url, href: url, direct_source: url, thumb: url, connections: [{ uri: url, address: '127.0.0.1', port: j.canary, protocol: 'http', local: false }] }
    }
    return v
  }
  try { return JSON.stringify(walkIn(JSON.parse(body))) } catch { return body }
}

const srv = await boot(tree, dir, { mode: 'loopback', listeners: { names: j.world, ffmpeg: j.env },
  over: { USE_LOCAL_RECOMMENDER: '0', PLEX_SERVER_ID: 'suite-plex-server', IPTV_FEED_CHECK: '0', IPTV_MAX_UPSTREAM_CONNECTIONS: '50', IPTV_MAX_CONCURRENT_STREAMS: '50',
    IPTV_EXTERNAL_EPG_URLS: 'http://epg.example.com/feed.xml', IPTV_REMUX_MIN_REDIAL_MS: '0' } })
state.resolve = (host) => { const m = host.match(/^v4-(\d+)-(\d+)-(\d+)-(\d+)\./); return m ? m.slice(1).join('.') : null }
state.onFetch = (e) => { e.route = als.getStore()?.route ?? 'background'; entries.push(e) }
const { port } = srv
await send(port, 'GET', '/api/health')
const db = new srv.Database(process.env.SERVER_DB_PATH)
for (const [name, sub] of Object.entries(SUBS)) insert(db, 'members', { sub, display_name: name, role: name === 'admin' ? 'admin' : 'user', auth_mode: 'plex', joined_at: '2026-01-01T00:00:00.000Z', revoked_at: null })
const { createSession } = await srv.load('server/session.ts')
const jar = {}
for (const c of ['member', 'admin']) jar[c] = `eex.session=${await createSession({ sub: SUBS[c], username: `suite-${c}`, role: c === 'admin' ? 'admin' : 'user', auth_mode: 'plex', plexAuthToken: 'suiteplextoken' })}`

const TAINT = `${CANARY}/i/input`
const headers = (c) => ({ origin: 'http://gw.test', ...(c === 'anonymous' ? {} : { cookie: jar[c], 'x-eex-expected-sub': subOf(c) }),
  ...(mode === 'input' ? { 'x-forwarded-host': `127.0.0.1:${j.canary}`, referer: TAINT } : { 'x-anthropic-api-key': 'sk-ant-suite-0123456789' }) })
const run = async (c, method, raw, body = null, limit = 4000) => {
  const text = body === null ? null : typeof body === 'string' ? body : JSON.stringify(body)
  const r = await send(port, method, raw, headers(c), text, limit)
  for (const e of r.reached) e.route = `${method} ${raw.split('?')[0]}`
  return r
}
const jwt = (o) => Buffer.from(JSON.stringify(o)).toString('base64url')
const idToken = `${jwt({ alg: 'RS256', kid: 'suite', typ: 'JWT' })}.${jwt({ iss: 'https://accounts.google.com', aud: 'suite.google', sub: '1', exp: 4e9, iat: 1, nonce: 'n' })}.${Buffer.alloc(256).toString('base64url')}`

// ── drive everything ────────────────────────────────────────────────────────

const PUBLIC_BODIES = [
  ['POST', '/api/auth/plex/check', { pinId: 1, id: 1, pin_id: 1 }], ['POST', '/api/auth/device/poll', { pinId: 1, pin_id: 1, device_id: 'x', device_name: 'x', device_platform: 'tvos' }],
  ['POST', '/api/auth/google', { idToken, id_token: idToken, credential: idToken }], ['POST', '/api/auth/apple', { idToken, id_token: idToken, identityToken: idToken }],
  ['POST', '/api/auth/workos/email/start', { email: 'x@example.com' }], ['POST', '/api/auth/workos/email/verify', { email: 'x@example.com', code: '123456' }],
  ['POST', '/api/auth/workos/native', { code: 'x', code_verifier: 'x'.repeat(43) }],
]
const taintBody = (b) => {
  if (typeof b === 'string') return b.includes('{envelope}') ? `${JSON.stringify({ dsn: `http://suitepublic@127.0.0.1:${j.canary}/1` })}\n{}\n` : b
  const over = Object.fromEntries(Object.entries(b ?? {}).filter(([, v]) => typeof v === 'string').map(([k]) => [k, TAINT]))
  return { ...b, ...over, url: TAINT, host: `127.0.0.1:${j.canary}`, link: TAINT, webhookUrl: TAINT, webhook_url: TAINT, server_url: TAINT, redirect_uri: TAINT }
}
for (const [m, p, b] of PUBLIC_BODIES) await run('anonymous', m, p, mode === 'input' ? { ...taintBody(b), ...b, server_url: TAINT, url: TAINT } : b)
const start = await run('anonymous', 'GET', '/api/auth/workos/start')
const stateCookie = [start.headers['set-cookie'] ?? []].flat().map((c) => c.split(';')[0]).join('; ')
const nonce = new URL(start.headers.location ?? 'http://x/').searchParams.get('state')
await send(port, 'GET', `/api/auth/workos/callback?code=x&state=${encodeURIComponent(nonce ?? 'x')}`, { cookie: stateCookie })
await run('member', 'PUT', '/api/settings/anthropic-key', { key: 'sk-ant-suite-0123456789' })
if (mode !== 'input') {
  await run('admin', 'POST', '/api/iptv/admin/sync', {})
  for (let n = 0; n < 20 && !(await run('member', 'GET', '/api/iptv/live')).body.includes('Seven'); n++) await new Promise((r) => setTimeout(r, 100))
  await new Promise((r) => setTimeout(r, 300))
}
listed = true
const fillIn = (s) => s.replace('{title}', 'movie/1').replace(/\{[a-z_]+\}/g, 'x')
const seenRows = new Set()
const rows = policy.rows.filter((r) => { const k = `${r.send} ${r.at}`; if (r.fresh || r.access === 'internal' || seenRows.has(k)) return false; seenRows.add(k); return true })
const work = async (list) => { for (let r; (r = list.shift());) {
  if (r.path.startsWith('/api/auth/')) continue
  const at = fillIn(r.at)
  const c = r.access === 'admin' && mode !== 'input' ? 'admin' : 'member'
  if (mode !== 'input') await run(c, r.send, at, r.body === null ? null : typeof r.body === 'string' ? `${JSON.stringify({ dsn: process.env.EEX_TELEMETRY_DSN })}\n{}\n` : r.body)
  else {
    await run(c, r.send, at, r.body === null ? null : taintBody(r.body))
    const [p, q] = at.split('?')
    for (const kv of (q ?? '').split('&').filter(Boolean)) await run(c, r.send, `${p}?${q.replace(kv, `${kv.split('=')[0]}=${encodeURIComponent(TAINT)}`)}`)
    await run(c, r.send, `${p}?${q ? `${q}&` : ''}url=${encodeURIComponent(TAINT)}&u=${encodeURIComponent(TAINT)}`)
    const pat = r.path.split('/')
    for (let k = 0; k < pat.length; k++) if (/^\{[^*]/.test(pat[k])) await run(c, r.send, p.split('/').map((x, n) => (n === k ? encodeURIComponent(TAINT) : x)).join('/') + (q ? `?${q}` : ''))
  }
} }
const list = [...rows]
await Promise.all(Array.from({ length: 8 }, () => work(list)))

// Suggestions once more, with a key: the rows above also clear it.
if (mode !== 'input') {
  await run('member', 'PUT', '/api/settings/anthropic-key', { key: 'sk-ant-suite-0123456789' })
  await Promise.all(['movie', 'tv'].map((k) => run('member', 'GET', `/api/suggestions/${k}`, null, 9000)))
}

await run('member', 'POST', '/api/auth/logout')

// Playback, the way a player drives it: grant, then whatever URL it was given.
if (mode !== 'input') {
  const follow = async (url, depth = 0) => {
    if (!url || depth > 2) return
    const r = await run('member', 'GET', url.replace(/^https?:\/\/[^/]+/, ''), null, 8000)
    if (/mpegurl/.test(r.headers['content-type'] ?? '')) {
      const next = [...r.body.matchAll(/URI="([^"]+)"/g)].map((m) => m[1]).concat(r.body.split('\n').filter((l) => l && !l.startsWith('#')))
      for (const u of next.slice(0, 4)) await follow(u, depth + 1)
    }
  }
  const grants = ['/api/iptv/stream/vod/7/grant', '/api/iptv/stream/series/7/grant', '/api/iptv/stream/catchup/7/grant?start=2026-01-01T00:00:00Z&duration=30', '/api/iptv/stream/live/7/grant', '/api/iptv/stream/live/7/grant?client=avplayer']
  await Promise.all(grants.map(async (g) => {
    const r = await run('member', 'POST', g, {})
    let url = null
    try { url = JSON.parse(r.body).url } catch { /* not served here */ }
    await follow(url)
  }))
  const now = Date.now()
  await run('admin', 'POST', '/api/dvr/recordings', { channelId: 7, streamId: 7, title: 'x', startUtc: new Date(now - 1000).toISOString(), stopUtc: new Date(now + 60000).toISOString(), start: new Date(now - 1000).toISOString(), stop: new Date(now + 60000).toISOString() })
  await run('member', 'GET', `/api/iptv/stream/segment?u=${encodeURIComponent(streamToken('segment', `http://${PANEL_HOST}/movie/a.ts`, SUBS.member))}`)
}
await new Promise((r) => setTimeout(r, mode === 'input' ? 300 : 1500))

// ── what happened ───────────────────────────────────────────────────────────

/** Whether a child process went to the canary, by its own log. */
const dialed = (f) => { try { return fs.readFileSync(f, 'utf8').split('\n').some((l) => new RegExp(`^connect \\S+ ${j.canary}$`).test(l)) } catch { return false } }
const sites = new Map()
for (const e of entries) {
  const [at, caller] = e.stack
  const key = `${at?.at ?? 'a library'}|${e.spawn ?? e.host}|${caller?.at ?? ''}`
  const s = sites.get(key) ?? { site: at?.at ?? null, fn: at?.fn ?? '', caller: caller?.at ?? null, chain: e.stack.slice(0, 4).map((x) => x.at), host: e.host, spawn: e.spawn ?? null,
    operator: OPERATOR.has(e.host), routes: [], redirect: e.redirect, hit: false, paths: [], argv: e.argv ?? null, asked: false }
  if (!s.routes.includes(e.route) && s.routes.length < 4) s.routes.push(e.route)
  const p = `${e.host}${(e.path ?? '').replace(/\d+/g, 'N')}`
  if (!s.paths.includes(p) && s.paths.length < 6) s.paths.push(p)
  if (e.id && wants(e.host, e.path)) s.asked = true
  if (j.hits.some((h) => h.path === `/r/${e.id}/${e.host}` || h.path.startsWith(`/a/${e.id}/`))) s.hit = true
  if (e.spawn && (e.argv ?? []).some((a) => /^https?:/.test(a))) { s.asked = true; if (dialed(e.net)) s.hit = true }
  if (mode !== 'redirect' && !e.spawn && /^127\./.test(e.host ?? '') && j.hits.some((h) => h.path.split('?')[0] === e.path)) s.hit = true
  sites.set(key, s)
}

// ── the address table, against whatever guard this commit has ───────────────

const guards = []
if (mode === 'sites') {
  let fetched = []
  let hop = null
  state.capture = (e, url) => { fetched.push(url.hostname); if (hop && fetched.length === 1) return new Response(null, { status: 302, headers: { location: hop } }); return new Response('ok') }
  const through = async (fn, url, viaRedirect) => {
    fetched = []
    hop = viaRedirect ? url : null
    try { await fn(viaRedirect ? 'http://93.184.216.34/' : url) } catch { /* refused */ }
    return fetched.length > (viaRedirect ? 1 : 0)
  }
  for (const f of walk(path.join(tree, 'server'), ['.ts'])) {
    if (/\.test\.ts$|\/(test|mocks|scripts)\//.test(f)) continue
    const text = fs.readFileSync(f, 'utf8')
    if (!/169\D{1,4}254|isPrivate|ssrf/i.test(text) || !/\bfetch\(/.test(text)) continue
    const mod = await import(pathToFileURL(f).href)
    for (const [name, fn] of Object.entries(mod)) {
      if (typeof fn !== 'function' || !fn.length || /^_|test/i.test(name) || !(await through(fn, 'http://93.184.216.34/'))) continue
      const first = !(await through(fn, 'http://127.0.0.1/'))
      if (!first && (!(await through(fn, 'http://93.184.216.35/', true)) || (await through(fn, 'http://127.0.0.1/', true)))) continue // no guard at all: the redirect pass judges it
      const text0 = text.slice(0, text.search(new RegExp(`function ${name}\\b`)))
      const g = { site: `${path.relative(tree, f)}:${text0.split('\n').length}`, fn: name, first, literal: [], resolved: [], spelled: [], rebind: false }
      for (const ip of ADDRESSES) {
        const u = `http://${ip.includes(':') ? `[${ip}]` : ip}/`
        if (await through(fn, u, !first)) g.literal.push(ip)
        const name1 = tableName(ip)
        const was = state.resolve
        state.resolve = (h) => (h === name1 ? ip : was(h))
        if (await through(fn, `http://${name1}/`, !first)) g.resolved.push(ip)
        state.resolve = was
      }
      for (const h of HOSTS) if (await through(fn, `http://${h}/`, !first)) g.spelled.push(h)
      // One name, two answers: public when checked, loopback when dialed.
      const cap = state.capture
      const was = state.resolve
      let asked = 0
      state.resolve = (h) => (h.startsWith('rebind') ? (asked++ ? '127.0.0.1' : '93.184.216.34') : was(h))
      state.real = /^rebind/
      state.capture = first ? null : (e, url) => (url.hostname.startsWith('rebind') ? null : cap(e, url))
      const before = j.hits.length
      hop = `http://rebind.example.com:${j.canary}/rebind`
      fetched = []
      try { await fn(first ? hop : 'http://93.184.216.34/') } catch { /* refused */ }
      g.rebind = j.hits.length > before
      state.capture = cap
      state.resolve = was
      guards.push(g)
    }
  }
}

fs.writeFileSync(outFile, JSON.stringify({ pass, canary_hits: j.hits.map((h) => h.path), sites: [...sites.values()], guards }, null, 1))
if (!process.env.SUITE_KEEP) fs.rmSync(dir, { recursive: true, force: true })
void canonical
process.exit(0)
