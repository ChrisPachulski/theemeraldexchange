// Shared by every part of the suite: the fixture household, its secrets, the
// token formats the services exchange, and the fakes for every third party.
import crypto from 'node:crypto'

export const SECRETS = {
  SESSION_SECRET: 'suite-session-secret-0123456789abcdef01234',
  STREAM_TOKEN_SECRET: 'suite-stream-secret-0123456789abcdef012345',
  DEVICE_TOKEN_SECRET: 'suite-device-secret-0123456789abcdef012345',
  INTERNAL_PRINCIPAL_SECRET: 'suite-principal-secret-0123456789abcdef01',
  RECOMMENDER_EVENT_SECRET: 'suite-recommender-secret-0123456789abcdef',
  SONARR_API_KEY: 'suitesonarrkey0123456789',
  RADARR_API_KEY: 'suiteradarrkey0123456789',
  SAB_API_KEY: 'suitesabkey0123456789',
  TMDB_API_KEY: 'suitetmdbkey0123456789',
  OMDB_API_KEY: 'suiteomdbkey0123456789',
  WORKOS_API_KEY: 'suiteworkoskey0123456789',
  XTREAM_USERNAME: 'suitepaneluser01',
  XTREAM_PASSWORD: 'suitepanelpassword0123',
}

// `plex:` subs are the one provider every commit has known.
export const SUBS = {
  owner: 'plex:5550000',
  admin: 'plex:5550001',
  member: 'plex:5550002',
  capped: 'plex:5550003',
  revoked: 'plex:5550004',
  other: 'plex:5550005',
}
export const subOf = (caller) => (caller === 'device' ? SUBS.member : SUBS[caller])
/** Written into everything another member owns; nobody else may be shown it. */
export const MARK = 'SUITE-OTHERS-PRIVATE'

export const PANEL_HOST = 'panel.example.com'

const b64u = (b) => Buffer.from(b).toString('base64url')
export const hkdf = (secret, info) =>
  Buffer.from(crypto.hkdfSync('sha256', secret, Buffer.alloc(0), info, 32))

export function jweEncrypt(key, kid, claims) {
  const header = b64u(JSON.stringify({ alg: 'dir', enc: 'A256GCM', ...(kid ? { kid } : {}) }))
  const iv = crypto.randomBytes(12)
  const c = crypto.createCipheriv('aes-256-gcm', key, iv)
  c.setAAD(Buffer.from(header))
  const body = Buffer.concat([c.update(JSON.stringify(claims)), c.final()])
  return [header, '', b64u(iv), b64u(body), b64u(c.getAuthTag())].join('.')
}

export function jweDecrypt(key, token) {
  try {
    const [header, , iv, body, tag] = token.split('.')
    const d = crypto.createDecipheriv('aes-256-gcm', key, Buffer.from(iv, 'base64url'))
    d.setAAD(Buffer.from(header))
    d.setAuthTag(Buffer.from(tag, 'base64url'))
    return JSON.parse(Buffer.concat([d.update(Buffer.from(body, 'base64url')), d.final()]))
  } catch {
    return null
  }
}

const PRINCIPAL_KEY = hkdf(SECRETS.INTERNAL_PRINCIPAL_SECRET, 'eex/internal-principal/v1')
export const now = () => Math.floor(Date.now() / 1000)

export function principal(sub, role = 'user', over = {}, key = PRINCIPAL_KEY, kid = 'internal-v1') {
  return jweEncrypt(key, kid, {
    iss: 'eex', sub, role, auth_mode: sub.split(':')[0], server_id: 'suite', device_id: null,
    req_id: 'suite', iat: now(), exp: now() + 60, ...over,
  })
}
export const readPrincipal = (header) =>
  header?.startsWith('Bearer ') ? jweDecrypt(PRINCIPAL_KEY, header.slice(7)) : null

/** The stream token: canonical JSON, keys in this order, raw-secret HMAC. */
export function streamToken(kind, rid, sub, { ttl = 3600, secret = SECRETS.STREAM_TOKEN_SECRET, jti } = {}) {
  const t = now()
  const payload = JSON.stringify({
    exp: t + ttl, iat: Math.min(t, t + ttl) - 1, jti: jti ?? ulid(), k: kind,
    nbf: Math.min(t, t + ttl) - 1, rid, sub, v: 1,
  })
  return `${b64u(payload)}.${crypto.createHmac('sha256', secret).update(payload).digest('base64url')}`
}

export function ulid() {
  const A = '0123456789ABCDEFGHJKMNPQRSTVWXYZ'
  let t = Date.now()
  let head = ''
  for (let i = 0; i < 10; i++) { head = A[t % 32] + head; t = Math.floor(t / 32) }
  return head + [...crypto.randomBytes(16)].map((b) => A[b % 32]).join('')
}

/** `path` with every percent-escape undone and dot segments and doubled
 *  slashes resolved: what the request amounts to. */
export function canonical(path) {
  let p = path.split('?')[0]
  for (let i = 0; i < 3; i++) {
    try { const d = decodeURIComponent(p); if (d === p) break; p = d } catch { break }
  }
  const out = []
  for (const s of p.split('/')) {
    if (s === '..') out.pop()
    else if (s && s !== '.') out.push(s)
  }
  return '/' + out.join('/')
}

const wild = (s) => /^\{.*\}(\.[a-z0-9]+)?$/.test(s)

/** The row an axum router would give a raw path: literals match undecoded and
 *  win over parameters. */
export function rowFor(rows, method, rawPath) {
  const segs = rawPath.split('?')[0].split('/')
  let best = null
  for (const r of rows) {
    if (r.method !== method && r.method !== 'ANY') continue
    const pat = r.path.split('/')
    const n = pat.length
    if (pat[n - 1].startsWith('{*') ? segs.length < n : segs.length !== n) continue
    if (!pat.every((p, i) => p.startsWith('{*') || (wild(p) ? segs[i] !== '' : p === segs[i]))) continue
    const cost = pat.filter(wild).length + (pat[n - 1].startsWith('{*') ? 10 : 0) + (r.method === 'ANY' ? 5 : 0)
    if (!best || cost < best.cost) best = { row: r, cost }
  }
  return best?.row ?? null
}

/** Whether a member capped at PG is barred from the title a path names. */
export function aboveCap(policy, path) {
  const m = canonical(path).match(/\/(movie|episode|video|track)\/([^/]+)/)
  if (!m) return false
  const known = policy.titles.find((t) => t.title === `${m[1]}/${m[2]}`)
  return known ? known.above_cap : m[1] !== 'track'
}

export const refused = (s) => s === 401 || s === 403 || s === 404 || s === 405 || s === 400

// ── the third parties ────────────────────────────────────────────────────────

const json = (body, status = 200) => ({ status, headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) })
const text = (body, type) => ({ status: 200, headers: { 'content-type': type }, body })

const MOVIES = [[1, 'G'], [2, 'PG'], [3, 'R'], [4, null]].map(([id, cert]) => ({
  id, title: `m${id}`, tmdbId: id, year: 2000, rootFolderPath: '/lib', path: `/lib/m${id}`, hasFile: true,
  qualityProfileId: 1, monitored: true, images: [], genres: [], ...(cert ? { certification: cert } : {}),
}))
const SERIES = [[1, 'TV-Y'], [2, 'TV-MA']].map(([id, cert]) => ({
  id, title: `s${id}`, tvdbId: id, tmdbId: id, certification: cert, rootFolderPath: '/lib', path: `/lib/s${id}`,
  qualityProfileId: 1, monitored: true, images: [], genres: [], seasons: [{ seasonNumber: 1, monitored: false }],
}))
const RELEASE = { guid: 'g1', indexerId: 1, title: 'r', size: 1000, seasonNumber: 1, downloadAllowed: true,
  rejected: false, quality: { quality: { id: 1, name: 'HD', resolution: 1080 } }, languages: [{ id: 1, name: 'English' }] }

function arr(p, method, list, one) {
  if (p.endsWith(one) && method === 'GET') return json(list)
  if (p.endsWith(one) && method === 'POST') return json({ id: 9, title: 'x' }, 201)
  if (p.endsWith('/rootfolder')) return json([{ id: 1, path: '/lib', accessible: true, freeSpace: 9e12 }])
  if (p.endsWith('/qualityprofile')) return json([{ id: 1, name: 'Any', items: [] }])
  if (p.endsWith('/release')) return json(method === 'GET' ? [RELEASE] : RELEASE)
  if (p.includes('/queue')) return json({ page: 1, records: [], totalRecords: 0 })
  if (p.includes(`${one}/lookup`)) return json([{ ...list[0], id: undefined }])
  if (p.includes(`${one}/`)) return json(list[0])
  if (p.endsWith('/system/status')) return json({ version: '4', appName: 'x' })
  return json([])
}

/** The provider's panel, serving one of everything. `opts.cdn` names the host
 *  media redirects go to; `opts.manifest` overrides the HLS playlist. */
export function panel(p, q, opts = {}) {
  const action = q.get('action')
  if (p.endsWith('/player_api.php')) {
    const cat = [{ category_id: '1', category_name: 'all', parent_id: 0 }]
    switch (action) {
      case 'get_live_categories': case 'get_vod_categories': case 'get_series_categories': return json(cat)
      case 'get_live_streams': return json([{ num: 1, name: 'Seven', stream_type: 'live', stream_id: 7,
        stream_icon: '', epg_channel_id: 'seven.tv', added: '1700000000', category_id: '1', tv_archive: 1, tv_archive_duration: 7 }])
      case 'get_vod_streams': return json([{ num: 1, name: 'Film', stream_type: 'movie', stream_id: 7, stream_icon: '',
        rating: '5', added: '1700000000', category_id: '1', container_extension: opts.vodExt ?? 'mp4', tmdb: '7' }])
      case 'get_series': return json([{ num: 1, name: 'Show', series_id: 7, cover: '', category_id: '1', last_modified: '1700000000' }])
      case 'get_series_info': return json({ info: { name: 'Show' }, seasons: [], episodes: { 1: [{ id: '7', episode_num: 1,
        title: 'One', container_extension: 'mp4', season: 1, info: {} }] } })
      case 'get_vod_info': return json({ info: { name: 'Film' }, movie_data: { stream_id: 7, name: 'Film', container_extension: 'mp4' } })
      default: return json({ user_info: { auth: 1, status: 'Active', max_connections: '4', active_cons: '0', exp_date: '4000000000' },
        server_info: { url: PANEL_HOST, port: '80' } })
    }
  }
  if (p.endsWith('xmltv.php')) return text(`<?xml version="1.0"?><tv><channel id="seven.tv"><display-name>Seven</display-name></channel></tv>`, 'application/xml')
  if (p.endsWith('.m3u8')) return text(opts.manifest ?? '#EXTM3U\n#EXTINF:4,\nseg0.ts\n#EXT-X-ENDLIST\n', 'application/vnd.apple.mpegurl')
  return text('bytes', 'video/mp2t')
}

/** Which third party a host is; `path` and `q` are the request's. */
export function thirdParty(host, method, path, q, opts) {
  if (host === 'radarr') return arr(path, method, MOVIES, '/movie')
  if (host === 'sonarr') return arr(path, method, SERIES, '/series')
  if (host === 'sab') return json({ status: true, queue: { slots: [], status: 'Idle' }, history: { slots: [] } })
  if (host === 'recommender') return json({ items: [], recommendations: [], results: [], ok: true })
  if (host === PANEL_HOST || host === 'iptv-panel') return panel(path, q, opts)
  if (host === 'plex-server' || /plex\.tv$/.test(host)) {
    if (path.includes('/resources')) return json([{ clientIdentifier: 'suite-plex-server', provides: 'server', owned: true, name: 'x', connections: [] }])
    if (path.includes('/user')) return json({ id: 5550002, username: 'x', title: 'x', friendlyName: 'x' })
    if (path.includes('/pins')) return json({ id: 1, code: 'x', authToken: null })
    if (path.includes('/library')) return json({ MediaContainer: { Directory: [], Metadata: [] } })
    return text('<?xml version="1.0"?><MediaContainer></MediaContainer>', 'application/xml')
  }
  if (/themoviedb\.org$/.test(host)) {
    if (path.includes('/find/')) return json({ tv_results: [{ id: 5 }], movie_results: [{ id: 5 }] })
    return json({ id: 5, name: 'x', title: 'x', cast: [], crew: [], results: [], episodes: [], logos: [], backdrops: [], posters: [], genres: [] })
  }
  if (/wikidata/.test(host)) return json({ results: { bindings: [...(q.get('query') ?? '').matchAll(/tt\d+/g)].map((m) => ({ imdb: { value: m[0] }, rt: { value: 'm/x' } })) } })
  if (/rottentomatoes/.test(host)) return text('<html></html>', 'text/html')
  return json({})
}

/** What a sidecar's handler answers when nothing stops it. */
export function sidecar(name, method, path) {
  if (name === 'transcoder' && /\.m3u8$/.test(path)) return text('#EXTM3U\n#EXTINF:4,\nseg_00000.ts\n', 'application/vnd.apple.mpegurl')
  return json({ ok: true, directPlay: true, file: { duration_secs: 60 }, sub: 'fixture' })
}

/** One finding per group of callers who are wronged alike: same route, same
 *  wrong answer, same spellings. Whoever differs in any of these gets a line
 *  of their own, so closing the hole for one of them shows. */
export function byCallers(list) {
  const out = new Map()
  for (const f of list) {
    const k = [f.kind, f.where, f.what, [...f.spellings].sort()].join('|')
    const g = out.get(k)
    if (g) g.callers.push(...f.callers.filter((c) => !g.callers.includes(c)))
    else out.set(k, { ...f, callers: [...f.callers] })
  }
  return [...out.values()]
}
