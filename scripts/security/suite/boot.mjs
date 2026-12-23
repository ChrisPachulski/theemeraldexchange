// Loads a commit's own Node server into this process, with every way out of it
// replaced: fetch, child processes and DNS. Nothing here can reach a network.
//
// `mode: 'record'` answers every request from the fakes in memory and notes
// it against the inbound request that caused it. `mode: 'loopback'` really
// sends each request, to the listener that stands in for its host, so a
// redirect is followed or refused by the server's own code.
import { AsyncLocalStorage } from 'node:async_hooks'
import child from 'node:child_process'
import dns from 'node:dns'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import { createRequire, syncBuiltinESMExports } from 'node:module'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import util from 'node:util'
import { MARK, PANEL_HOST, SECRETS, SUBS, readPrincipal, sidecar, thirdParty } from './common.mjs'

export const als = new AsyncLocalStorage()
export const strays = [] // what was sent outside any inbound request
export const state = { panel: {}, onFetch: null, resolve: null, serviceHas: null, reply: null, said: null }

const SIDECAR_HOSTS = { 'media-core': 'media-core', transcoder: 'transcoder', iptv: 'iptv' }

export function environment(dir, over = {}) {
  const p = (n) => path.join(dir, n)
  return {
    NODE_ENV: 'production',
    ...SECRETS,
    ALLOWED_ORIGINS: 'http://gw.test',
    TRUST_CLIENT_IP_HEADERS: '1',
    SERVE_SPA: '0',
    ADMIN_SUBS: SUBS.owner,
    ADMINS: 'suite-admin', // before roles were kept with the members, admins were named here
    PLEX_CLIENT_ID: '00000000-0000-4000-a000-000000000000',
    ALLOW_UNSCOPED_PLEX_LOGIN: '1',
    PLEX_SERVER_URL: 'http://plex-server:32400',
    SONARR_URL: 'http://sonarr:8989', RADARR_URL: 'http://radarr:7878', SAB_URL: 'http://sab:8080',
    USE_LOCAL_RECOMMENDER: '1', RECOMMENDER_URL: 'http://recommender:8000',
    USE_MEDIA_CORE: '1', MEDIA_CORE_URL: 'http://media-core:8002', MEDIA_TRANSCODER_URL: 'http://transcoder:8003',
    TRANSCODER_URL: 'http://transcoder:8003', IPTV_SERVICE_URL: 'http://iptv:8004',
    XTREAM_HOST: `http://${PANEL_HOST}`,
    DVR_ENABLED: '1', IPTV_FEED_CHECK: '0', IPTV_MAX_CONCURRENT_STREAMS: '100000', IPTV_MAX_UPSTREAM_CONNECTIONS: '100000',
    DEFAULT_ROOT_FOLDER_PATH: '/lib', DEFAULT_SONARR_ROOT_FOLDER_PATH: '/lib', DEFAULT_RADARR_ROOT_FOLDER_PATH: '/lib',
    DEFAULT_PROFILE_NAME: 'any',
    MUSIC_LIBRARY_PATHS: '/music', YOUTUBE_LIBRARY_PATHS: '/youtube',
    ARR_MUTATE_RATE_CAPACITY: '1000000', ARR_MUTATE_RATE_REFILL: '1000000',
    EEX_TELEMETRY_DSN: 'http://suitepublic@glitchtip:8000/1',
    APPLE_CLIENT_ID: 'suite.apple', GOOGLE_CLIENT_ID: 'suite.google',
    WORKOS_CLIENT_ID: 'suiteworkosclient', WORKOS_REDIRECT_URI: 'http://gw.test/api/auth/workos/callback',
    SERVER_DB_PATH: p('server.db'), IPTV_DB_PATH: p('iptv.db'), MEDIA_DB_PATH: p('media.db'),
    RECOMMENDER_DB_PATH: p('exchange.db'), DB_BACKUP_DIR: p('backups'),
    USER_FEEDBACK_PATH: p('feedback.json'), REJECTIONS_PATH: p('rejections.json'),
    USER_WATCHLIST_PATH: p('watchlist.json'), USER_POLICIES_PATH: p('policies.json'),
    USAGE_LOG_PATH: p('usage.jsonl'), GRAB_LOG_PATH: p('grabs.jsonl'), RECENTLY_SHOWN_PATH: p('shown.json'),
    DVR_DIR: p('dvr'), IPTV_REMUX_TMP_DIR: p('remux'), YTMUX_DIR: p('mux'), TRAILER_CACHE_DIR: p('mux'),
    ...over,
  }
}

/** The first frame of the server's own source on the stack: `server/x.ts:9`. */
function site(tree) {
  const own = []
  for (const line of (new Error().stack ?? '').split('\n')) {
    const m = line.match(/(?:at (?:async )?(\S+) \()?(?:file:\/\/)?([^\s()]+\/server\/[^\s():]+\.ts)(?:\?[^:]*)?:(\d+)/)
    if (m && m[2].startsWith(tree)) own.push({ at: `${path.relative(tree, m[2])}:${m[3]}`, fn: m[1] ?? '' })
  }
  return own
}

let entries = 0
function patch(tree, mode, listeners) {
  const realFetch = globalThis.fetch
  const note = (entry) => {
    const rec = als.getStore()
    if (rec) rec.reached.push(entry)
    else strays.push(entry)
    state.onFetch?.(entry)
    return entry
  }
  globalThis.fetch = async function (input, init = {}) {
    const req = input instanceof Request ? input : null
    const url = new URL(req ? req.url : String(input))
    const method = (init.method ?? req?.method ?? 'GET').toUpperCase()
    const headers = Object.fromEntries(new Headers(init.headers ?? req?.headers ?? {}))
    let body = init.body ?? (req && method !== 'GET' ? await req.arrayBuffer() : null)
    const entry = note({
      host: url.hostname, svc: SIDECAR_HOSTS[url.hostname] ?? null, method,
      path: url.pathname, search: url.search, protocol: url.protocol, headers,
      claims: readPrincipal(headers.authorization), redirect: init.redirect ?? req?.redirect ?? 'follow',
      body: typeof body === 'string' ? body : body instanceof ArrayBuffer ? Buffer.from(body).toString() : body ? String(body) : null,
      stack: site(tree),
    })
    if (mode === 'loopback') {
      const synthetic = state.capture?.(entry, url)
      if (synthetic) return synthetic
      // Literal addresses are real; every name is a listener.
      entry.id = String(++entries)
      const to = state.real?.test(url.hostname) || /^(127\.|\[|\d+$|localhost$)/.test(url.hostname) ? url.toString()
        : `http://127.0.0.1:${listeners.names}/@${entry.id}@${url.hostname}${url.pathname}${url.search}`
      const { dispatcher, ...rest } = init
      const real = { ...rest, method, headers, ...(body != null ? { body, duplex: 'half' } : {}) }
      if (!dispatcher) return realFetch(to, real)
      // A dispatcher may check or pin the address it dials, so it dials every
      // real one: a literal, a name that turns, and wherever a redirect leads.
      if (to === url.toString()) return realFetch(to, { ...real, dispatcher })
      const hop = await realFetch(to, { ...real, redirect: 'manual' })
      if (rest.redirect === 'manual' || hop.status < 300 || hop.status > 399 || !hop.headers.get('location')) return hop
      if (rest.redirect === 'error') throw new TypeError('fetch failed')
      return realFetch(new URL(hop.headers.get('location'), url), { ...rest, headers, dispatcher })
    }
    const a = state.reply?.(url, method, headers, entry.body) ?? (entry.svc && state.serviceHas && !state.serviceHas(entry.svc, method, url.pathname)
      ? { status: 404, headers: {}, body: '' } // no such route in that service
      : entry.svc ? sidecar(entry.svc, method, url.pathname)
      : thirdParty(url.hostname, method, url.pathname, url.searchParams, state.panel))
    const res = new Response([204, 304].includes(a.status) ? null : a.body, { status: a.status, headers: a.headers })
    Object.defineProperty(res, 'url', { value: url.toString() })
    return res
  }
  for (const mod of [http, https]) {
    const real = mod.request
    mod.request = function (...args) {
      if (args[0]?.suite) { delete args[0].suite; return real.apply(this, args) }
      const u = typeof args[0] === 'string' || args[0] instanceof URL ? new URL(String(args[0])) : null
      note({ host: u?.hostname ?? args[0]?.hostname ?? args[0]?.host, svc: null, method: args[0]?.method ?? 'GET',
        path: u?.pathname ?? args[0]?.path, search: '', headers: {}, claims: null, redirect: 'manual', stack: site(tree) })
      const req = real({ host: '127.0.0.1', port: 9 })
      return req
    }
    mod.get = (...a) => { const r = mod.request(...a); r.end(); return r }
  }

  // Whoever dials, and through whatever resolver: this machine or nowhere.
  const dial = net.Socket.prototype.connect
  net.Socket.prototype.connect = function (...args) {
    const o = Array.isArray(args[0]) ? args[0][0] : args[0]
    const host = o && typeof o === 'object' ? o.host : typeof args[1] === 'string' ? args[1] : null
    const local = (a) => /^(127\.|::1$|0\.0\.0\.0$|::$|localhost$|::ffff:127\.)/.test(a)
    if (!host || o?.path || local(host)) return dial.apply(this, args)
    const cb = Array.isArray(args[0]) ? args[0][1] : args.find((a) => typeof a === 'function')
    ;(o?.lookup ?? dns.lookup)(host, { all: false }, (err, a) => {
      const to = Array.isArray(a) ? a[0]?.address : a
      if (err || !to || !local(to)) return this.destroy(err ?? Object.assign(new Error(`suite: ${host} is not here`), { code: 'ECONNREFUSED' }))
      dial.call(this, { ...o, port: o?.port ?? args[0], host: to, lookup: undefined }, cb)
    })
    return this
  }

  const real = { ...child }
  const ran = (kind, args) => {
    const file = args[0]
    const argv = Array.isArray(args[1]) ? args[1] : []
    const entry = note({ spawn: file, argv: argv.map(String), env: (args.find((a) => a && !Array.isArray(a) && typeof a === 'object')?.env) ?? null,
      host: null, svc: null, method: 'SPAWN', path: file, headers: {}, claims: null, stack: site(tree) })
    return { entry, opts: args.find((a) => a && !Array.isArray(a) && typeof a === 'object') ?? {}, cb: args.find((a) => typeof a === 'function') }
  }
  child.spawn = (...a) => {
    const { opts, entry } = ran('spawn', a)
    if (listeners.ffmpeg && /ffmpeg$/.test(a[0])) {
      // Its own log of what it dialed, so one site's child is not another's.
      entry.net = `${listeners.ffmpeg.NETJAIL_LOG}.${++entries}`
      return real.spawn('ffmpeg', a[1], { ...opts, env: { ...(opts.env ?? process.env), ...listeners.ffmpeg, NETJAIL_LOG: entry.net } })
    }
    return real.spawn('/bin/false', [], { stdio: opts.stdio })
  }
  child.execFile = (...a) => { const { opts, cb } = ran('execFile', a); return real.execFile('/bin/false', [], { timeout: 1000, encoding: opts.encoding }, cb) }
  child.execFile[util.promisify.custom] = (...a) => { ran('execFile', a); return Promise.reject(Object.assign(new Error('suite: not run'), { code: 1, stdout: '', stderr: '' })) }
  child.exec = (...a) => { const { cb } = ran('exec', a); return real.execFile('/bin/false', [], {}, cb) }
  for (const k of ['execFileSync', 'execSync']) child[k] = (...a) => { ran(k, a); throw new Error('suite: not run') }
  child.spawnSync = (...a) => { ran('spawnSync', a); return { status: 1, stdout: '', stderr: '', error: new Error('suite: not run') } }

  const answer = (host) => state.resolve?.(host) ?? (/(^|\.)localhost\.?$/.test(host) ? '127.0.0.1' : null) ?? (/^[\d.]+$|:/.test(host) ? host : '93.184.216.34')
  dns.promises.lookup = async (host, opts) => {
    const address = answer(host)
    if (address === null) throw Object.assign(new Error(`getaddrinfo ENOTFOUND ${host}`), { code: 'ENOTFOUND' })
    const one = { address, family: address.includes(':') ? 6 : 4 }
    return opts?.all ? [one] : one
  }
  dns.lookup = (host, opts, cb) => {
    if (typeof opts === 'function') [opts, cb] = [{}, opts]
    const address = answer(host)
    const family = address.includes(':') ? 6 : 4
    process.nextTick(() => (opts?.all ? cb(null, [{ address, family }]) : cb(null, address, family)))
  }
  dns.promises.resolve4 = async (h) => [answer(h)]
  dns.promises.resolve6 = async () => []
  syncBuiltinESMExports()
}

/** media.db by the commit's own migrations, with a title on each side of PG. */
export function mediaDb(tree, Database, file, more = []) {
  const dir = path.join(tree, 'crates/media-core/migrations')
  const db = new Database(file)
  for (const f of fs.readdirSync(dir).filter((f) => f.endsWith('.sql')).sort()) {
    try { db.exec(fs.readFileSync(path.join(dir, f), 'utf8')) } catch { /* one odd migration loses its own tables only */ }
  }
  const rows = (n) => Array.from({ length: n }, (_, i) => i + 1)
  for (const id of rows(6)) insert(db, 'media_files', { id, path: `/lib/${id}.mp4`, size_bytes: 4, mtime: '0', container: 'mp4',
    duration_secs: 60, video_codec: 'h264', video_height: 1080, audio_tracks_json: '[]', subtitle_tracks_json: '[]', scanned_at: '0' })
  for (const id of rows(4)) insert(db, 'movies', { id, tmdb_id: id, title: `m${id}`, added_at: '0', file_id: id })
  for (const id of more) {
    insert(db, 'media_files', { id, path: `/lib/${id}.mp4`, size_bytes: 4, mtime: '0', container: 'mp4', duration_secs: 60, video_codec: 'h264', video_height: 1080, audio_tracks_json: '[]', subtitle_tracks_json: '[]', scanned_at: '0' })
    insert(db, 'movies', { id, tmdb_id: id, title: `m${id}`, added_at: '0', file_id: id })
  }
  for (const id of rows(2)) {
    insert(db, 'shows', { id, tmdb_id: id, tvdb_id: id, title: `s${id}`, added_at: '0' })
    insert(db, 'episodes', { id, show_id: id, season: 1, episode: 1, file_id: id + 4 })
  }
  db.close()
}

export const columns = (db, table) => db.prepare(`SELECT name FROM pragma_table_info(?)`).all(table).map((r) => r.name)

/** Insert whichever of `row`'s columns the table has at this commit. */
export function insert(db, table, row) {
  const have = columns(db, table)
  if (!have.length) return false
  row = { ...row }
  for (const c of db.prepare('SELECT name, type, "notnull" AS must, dflt_value AS dflt, pk FROM pragma_table_info(?)').all(table)) {
    if (c.must && c.dflt === null && !(c.name in row)) row[c.name] = /INT|REAL/i.test(c.type) ? 7 : '2026-01-01T00:00:00.000Z'
  }
  const use = Object.keys(row).filter((k) => have.includes(k))
  db.prepare(`INSERT OR REPLACE INTO ${table} (${use}) VALUES (${use.map(() => '?')})`).run(...use.map((k) => row[k]))
  return true
}

export async function boot(tree, dir, { mode = 'record', listeners = {}, over = {}, titles = [] } = {}) {
  Object.assign(process.env, environment(dir, over))
  fs.mkdirSync(dir, { recursive: true })
  fs.mkdirSync(path.join(dir, 'mux'), { recursive: true })
  fs.writeFileSync(path.join(dir, 'mux/abcdefghijk.mp4'), 'mp4')
  fs.writeFileSync(path.join(dir, 'policies.json'), JSON.stringify({ [SUBS.capped]: { maxContentRating: 'PG' } }))
  process.chdir(tree)
  if (process.env.SUITE_VERBOSE !== '1') for (const k of ['log', 'info', 'warn', 'error', 'debug']) console[k] = (...a) => { state.said?.push(util.format(...a)) }
  const need = createRequire(path.join(tree, 'package.json'))
  const Database = need('better-sqlite3')
  mediaDb(tree, Database, process.env.MEDIA_DB_PATH, titles)
  patch(tree, mode, listeners)
  const load = (rel) => import(pathToFileURL(path.join(tree, rel)).href)
  const optional = async (rel) => { try { return await load(rel) } catch { return {} } }
  const { app } = await load('server/app.ts')
  const { getRequestListener } = await import(pathToFileURL(need.resolve('@hono/node-server')).href)
  const listener = getRequestListener(app.fetch)
  const server = http.createServer((req, res) => {
    const rec = pending.get(req.headers['x-suite-id'])
    delete req.headers['x-suite-id']
    als.run(rec, () => listener(req, res))
  })
  await new Promise((r) => server.listen(0, '127.0.0.1', r))
  return { app, load, optional, Database, port: server.address().port, close: () => server.close() }
}

const pending = new Map()
let ids = 0
const agent = new http.Agent({ keepAlive: true, maxSockets: 64 })

/** Send `raw` exactly as spelled; resolves to the reply and what it reached. */
export function send(port, method, raw, headers = {}, body = null, limit = 3000) {
  const id = String(++ids)
  const rec = { reached: [], status: 0, headers: {}, body: '' }
  pending.set(id, rec)
  return new Promise((resolve) => {
    const done = () => { pending.delete(id); clearTimeout(timer); resolve(rec) }
    let req
    const timer = setTimeout(() => { rec.timeout = true; req?.destroy(); done() }, limit)
    try {
      req = http.request({
        suite: true, host: '127.0.0.1', port, method, path: raw, agent, headers: {
          host: 'gw.test', 'x-suite-id': id, 'cf-connecting-ip': `10.${(ids >> 16) & 255}.${(ids >> 8) & 255}.${ids & 255}`,
          ...(body !== null ? { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) } : {}), ...headers,
        },
      }, (res) => {
        rec.status = res.statusCode
        rec.headers = res.headers
        const chunks = []
        let size = 0
        res.on('data', (c) => { if ((size += c.length) < 1 << 20) chunks.push(c) })
        res.on('end', () => { rec.body = Buffer.concat(chunks).toString(); done() })
        res.on('error', done)
      })
      req.on('error', () => { rec.status ||= -1; done() })
      req.end(body ?? undefined)
    } catch { rec.status = -1; done() } // a path Node's own client will not send
  })
}
export { MARK }
