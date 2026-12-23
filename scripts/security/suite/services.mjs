// Boots a commit's own services as separate processes, inside netjail.so:
// loopback only, every address they try written down, and two listeners. The
// "world" answers for every public host; the "canary" is what no request may
// ever be talked into reaching.
import child from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { PANEL_HOST, SECRETS, SUBS, panel, principal } from './common.mjs'

const listen = (handler, port = 0, host = '127.0.0.1') => new Promise((resolve, reject) => {
  const s = http.createServer(handler)
  s.on('error', reject)
  s.listen(port, host, () => resolve(s))
})
const freePort = () => new Promise((r) => { const s = net.createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => r(port)) }) })
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

export async function jail(dir) {
  const so = path.join(dir, 'netjail.so')
  child.execFileSync('cc', ['-shared', '-fPIC', '-O1', '-o', so, new URL('netjail.c', import.meta.url).pathname, '-ldl'], { stdio: 'pipe' })
  const log = path.join(dir, 'net.log')
  fs.writeFileSync(log, '')
  const hits = [] // canary
  const seen = [] // world
  const canary = await listen((req, res) => { hits.push({ path: req.url, host: req.headers.host, at: Date.now() }); res.end('canary') })
  const port = canary.address().port
  let canary6 = null
  try { canary6 = await listen((req, res) => { hits.push({ path: req.url, host: req.headers.host, at: Date.now() }); res.end('canary') }, port, '::1') } catch { /* no v6 here */ }
  const state = { reply: null }
  const world = await listen((req, res) => {
    const host = (req.headers.host ?? '').replace(/:\d+$/, '')
    const url = new URL(req.url.startsWith('http') ? req.url : `http://${host || 'x'}${req.url}`)
    seen.push({ host: host || url.hostname, method: req.method, path: url.pathname, search: url.search, headers: req.headers })
    const a = state.reply?.(host, req.method, url) ?? defaultReply(host, req.method, url)
    res.writeHead(a.status, a.headers)
    res.end(a.body)
  })
  return {
    so, log, hits, seen, state, canary: port, world: world.address().port,
    mark: () => fs.statSync(log).size,
    since: (n) => fs.readFileSync(log, 'utf8').slice(n).split('\n').filter(Boolean).map((l) => { const [kind, to, p] = l.split(' '); return { kind, to, port: Number(p) } }),
    env: { LD_PRELOAD: so, NETJAIL_LOG: log, NETJAIL_WORLD: String(world.address().port) },
    close: () => { for (const s of [canary, canary6, world]) { s?.closeAllConnections?.(); s?.close() } },
  }
}

function defaultReply(host, method, url) {
  if (host === PANEL_HOST) return panel(url.pathname, url.searchParams)
  if (host === 'opensubtitles.example.com') {
    return { status: 200, headers: { 'content-type': 'application/json' }, body: JSON.stringify(url.pathname.endsWith('/download') ? { link: 'http://subs.example.com/x.srt' }
      : { data: [{ id: '1', attributes: { language: 'en', download_count: 9, files: [{ file_id: 1, file_name: 'x.srt' }] } }] }) }
  }
  return { status: 200, headers: { 'content-type': 'application/rss+xml' }, body: FEED }
}
export const FEED = '<?xml version="1.0"?><rss version="2.0"><channel><title>T</title><item><guid>1</guid><title>E</title><enclosure url="https://cdn.example.com/1.mp3" type="audio/mpeg"/></item></channel></rss>'
export const redirectTo = (to, status = 302) => ({ status, headers: { location: to }, body: '' })

export function insertRow(db, table, row) {
  const cols = db.prepare('SELECT name, type, "notnull" AS must, dflt_value AS dflt, pk FROM pragma_table_info(?)').all(table)
  if (!cols.length) return
  const full = { ...row }
  for (const c of cols) if (c.must && c.dflt === null && !(c.name in full)) full[c.name] = /INT|REAL/i.test(c.type) ? 7 : '2026-01-01T00:00:00.000Z'
  const use = Object.keys(full).filter((k) => cols.some((c) => c.name === k))
  db.prepare(`INSERT OR REPLACE INTO ${table} (${use}) VALUES (${use.map(() => '?')})`).run(...use.map((k) => full[k]))
}

const SPEC = {
  'media-core': { port: 'MEDIA_CORE_PORT', ready: '/health' },
  transcoder: { port: 'TRANSCODER_PORT', ready: '/health' },
  iptv: { port: 'IPTV_PORT', ready: '/healthz' },
  recommender: { port: 'RECOMMENDER_PORT', ready: '/health' },
}

/** A library of one of everything, on both sides of the root. */
export function library(dir) {
  const root = path.join(dir, 'media')
  for (const d of ['movies', 'photos', 'music']) fs.mkdirSync(path.join(root, d), { recursive: true })
  const outside = path.join(dir, 'outside')
  fs.mkdirSync(outside, { recursive: true })
  fs.writeFileSync(path.join(outside, 'secret.txt'), 'SUITE-OUTSIDE-THE-LIBRARY')
  const clip = path.join(root, 'movies/clip.mkv')
  try {
    child.execFileSync('ffmpeg', ['-v', 'error', '-y', '-f', 'lavfi', '-i', 'testsrc=size=64x64:rate=10:duration=2', '-f', 'lavfi', '-i', 'sine=duration=2',
      '-c:v', 'libx264', '-c:a', 'aac', clip], { stdio: 'pipe', timeout: 20000 })
  } catch { fs.writeFileSync(clip, 'not really a film') }
  fs.copyFileSync(clip, path.join(outside, 'film.mkv'))
  fs.symlinkSync(path.join(outside, 'film.mkv'), path.join(root, 'movies/link.mkv'))
  return { root, outside, clip, secret: path.join(outside, 'secret.txt') }
}

/** ffmpeg, noting each command line, then the real one. */
function ffmpegShim(dir, log) {
  const bin = path.join(dir, 'bin')
  fs.mkdirSync(bin, { recursive: true })
  for (const name of ['ffmpeg', 'ffprobe']) {
    let real = ''
    try { real = child.execFileSync('which', [name], { encoding: 'utf8' }).trim() } catch { /* absent */ }
    const f = path.join(bin, name)
    fs.writeFileSync(f, `#!/bin/sh\nprintf '%s' ${name} >>"${log}"\nfor a in "$@"; do printf '\\t%s' "$a" >>"${log}"; done\nprintf '\\n' >>"${log}"\n${real ? `exec ${real} "$@"` : 'exit 1'}\n`)
    fs.chmodSync(f, 0o755)
  }
  return bin
}

export async function start(name, bin, dir, j, lib, over = {}) {
  const port = await freePort()
  const home = path.join(dir, name)
  fs.mkdirSync(home, { recursive: true })
  const spawned = path.join(home, 'spawned.log')
  fs.writeFileSync(spawned, '')
  const shim = ffmpegShim(home, spawned)
  const p = (n) => path.join(home, n)
  const env = {
    PATH: `${shim}:${process.env.PATH}`, HOME: home, TMPDIR: home, RUST_LOG: 'warn', NODE_ENV: 'production', ...j.env, ...SECRETS,
    MEDIA_INTERNAL_PRINCIPAL_MODE: 'enforce', RECOMMENDER_INTERNAL_PRINCIPAL_MODE: 'enforce',
    [SPEC[name].port]: String(port), NETJAIL_BIND: String(port),
    MEDIA_CORE_HOST: '127.0.0.1', TRANSCODER_HOST: '127.0.0.1', IPTV_HOST: '127.0.0.1', RECOMMENDER_HOST: '127.0.0.1',
    MEDIA_DB_PATH: p('media.db'), IPTV_DB_PATH: p('iptv.db'), RECOMMENDER_DB_PATH: p('exchange.db'),
    MEDIA_LIBRARY_PATHS: path.join(lib.root, 'movies'), PHOTO_LIBRARY_PATHS: path.join(lib.root, 'photos'), MUSIC_LIBRARY_PATHS: path.join(lib.root, 'music'),
    MEDIA_BOOT_SCAN: '0', MEDIA_SCAN_INTERVAL_SECS: '0', MEDIA_TRANSCODER_URL: 'http://127.0.0.1:9',
    TMDB_API_KEY: '', WHISPER_BIN: '/bin/true', OPENSUBTITLES_API_KEY: 'suiteopensubtitles0123', OPENSUBTITLES_API_URL: 'http://opensubtitles.example.com',
    TRANSCODER_MEDIA_ROOT: lib.root, TRANSCODER_TMP_DIR: p('scratch'), TRANSCODER_FFMPEG_BIN: path.join(shim, 'ffmpeg'), TRANSCODER_KEYFRAME_WARM: '0',
    XTREAM_HOST: `http://${PANEL_HOST}`, IPTV_FFMPEG_BIN: path.join(shim, 'ffmpeg'), IPTV_REMUX_TMP_DIR: p('remux'), IPTV_FEED_CHECK: '0',
    IPTV_EXTERNAL_EPG_URLS: 'http://epg.example.com/feed.xml', IPTV_LIST_TIMEOUT_MS: '4000', DVR_ENABLED: '1', DVR_DIR: p('dvr'), DB_BACKUP_DIR: p('backups'),
    ARR_MUTATE_RATE_CAPACITY: '1000000', ARR_MUTATE_RATE_REFILL: '1000000', RECOMMENDER_URL: 'http://127.0.0.1:9', IPTV_MAX_UPSTREAM_CONNECTIONS: '50', IPTV_MAX_CONCURRENT_STREAMS: '50',
    ...over,
  }
  const out = fs.openSync(p('out.log'), 'a')
  const proc = child.spawn(bin, [], { env, cwd: home, stdio: ['ignore', out, out] })
  let dead = null
  proc.on('exit', (c, s) => { dead = `exited (${s ?? c})` })
  const svc = {
    name, port, home, spawned: () => fs.readFileSync(spawned, 'utf8').split('\n').filter(Boolean).map((l) => l.split('\t')),
    output: () => fs.readFileSync(p('out.log'), 'utf8'),
    stop: () => { proc.kill('SIGKILL') },
    ask: (method, raw, o = {}) => ask(port, method, raw, o),
    as: (who, method, raw, body, headers = {}) => ask(port, method, raw, { body, headers: { authorization: `Bearer ${principal(SUBS[who] ?? who, who === 'admin' ? 'admin' : 'user')}`, ...headers } }),
    db: (fn) => { const d = new DatabaseSync(p(name === 'media-core' ? 'media.db' : name === 'iptv' ? 'iptv.db' : 'exchange.db')); d.exec('PRAGMA busy_timeout = 5000'); try { return fn(d) } finally { d.close() } },
  }
  for (let i = 0; i < 200; i++) {
    if (dead) throw new Error(`${name} ${dead}: ${svc.output().trim().split('\n').slice(-3).join(' ').slice(0, 400)}`)
    const r = await ask(port, 'GET', SPEC[name].ready, { limit: 1000 })
    if (r.status === 200) return svc
    await sleep(100)
  }
  proc.kill('SIGKILL')
  throw new Error(`${name} never answered ${SPEC[name].ready}`)
}

const agent = new http.Agent({ keepAlive: true, maxSockets: 32 })
export function ask(port, method, raw, { headers = {}, body = null, limit = 6000 } = {}) {
  const text = body === null || body === undefined ? null : typeof body === 'string' ? body : JSON.stringify(body)
  return new Promise((resolve) => {
    const out = { status: 0, headers: {}, body: '' }
    let req
    const timer = setTimeout(() => { out.timeout = true; req?.destroy(); resolve(out) }, limit)
    const done = () => { clearTimeout(timer); resolve(out) }
    try {
      req = http.request({ host: '127.0.0.1', port, method, path: raw, agent, headers: { host: 'svc', ...(text !== null ? { 'content-type': 'application/json', 'content-length': Buffer.byteLength(text) } : {}), ...headers } }, (res) => {
        out.status = res.statusCode
        out.headers = res.headers
        const chunks = []
        let n = 0
        res.on('data', (c) => { if ((n += c.length) < 1 << 20) chunks.push(c); else { out.body = Buffer.concat(chunks).toString('latin1'); req.destroy(); done() } })
        res.on('end', () => { out.body = Buffer.concat(chunks).toString('latin1'); done() })
        res.on('error', done)
      })
      req.on('error', () => { out.status ||= -1; done() })
      req.end(text ?? undefined)
    } catch { out.status = -1; done() }
  })
}
