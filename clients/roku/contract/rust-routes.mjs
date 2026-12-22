// Reads the route tables straight out of the Rust routers (the `.route("...",
// get(...).post(...))` calls), so the contract test compares the channel's
// requests against what the server really mounts, not against prose.
import { readFileSync, readdirSync, statSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

export const REPO = join(dirname(fileURLToPath(import.meta.url)), '..', '..', '..')

const walk = (dir) =>
  readdirSync(dir).flatMap((name) => {
    const p = join(dir, name)
    return statSync(p).isDirectory() ? walk(p) : p.endsWith('.rs') ? [p] : []
  })

const TEST_FILE = /(tests?|fake|goldens|testutil|testsupport|testpanel|_test)\.rs$|\/tests\//

function routesIn(file, prefix = '') {
  let src = readFileSync(file, 'utf8')
  const cut = src.search(/#\[cfg\(test\)\]\s*(pub\s+)?mod\s+\w+\s*\{/)
  if (cut >= 0) src = src.slice(0, cut)
  const out = []
  const re = /\.route\(\s*"([^"]+)"\s*,/g
  let m
  while ((m = re.exec(src))) {
    let depth = 1
    let i = re.lastIndex
    while (i < src.length && depth > 0) {
      if (src[i] === '(') depth++
      else if (src[i] === ')') depth--
      i++
    }
    const expr = src.slice(re.lastIndex, i - 1)
    const methods = new Set()
    for (const h of expr.matchAll(/\b(get|post|put|delete|patch|any|fallback)\s*\(/g)) {
      methods.add(h[1] === 'any' || h[1] === 'fallback' ? '*' : h[1].toUpperCase())
    }
    const bare = m[1] === '/health' || m[1] === '/version' || m[1] === '/healthz'
    out.push({ path: (bare || m[1].startsWith('/api/') || m[1].startsWith('/internal/') ? '' : prefix) + m[1], methods: [...methods], file: file.slice(REPO.length + 1) })
  }
  return out
}

const crate = (name, prefix) =>
  walk(join(REPO, 'crates', name, 'src'))
    .filter((f) => !TEST_FILE.test(f))
    .flatMap((f) => routesIn(f, prefix))

/** { gateway: routes the public server mounts (auth crate + gateway crate),
 *    upstream: { media, iptv, transcode } routes behind the gateway's proxies }. */
export function rustRoutes() {
  return {
    gateway: [...crate('auth', ''), ...crate('gateway', '')],
    upstream: {
      '/api/media': crate('media-core', '/api/media'),
      '/api/iptv': crate('iptv', ''),
      '/api/dvr': crate('iptv', ''),
      '/api/transcode': crate('transcoder', '/api/transcode'),
    },
  }
}

const isCatchAll = (pattern) => /\{\*[^}]+\}/.test(pattern)

export function matches(pattern, path) {
  const ps = pattern.split('/').filter(Boolean)
  const xs = path.split('/').filter(Boolean)
  for (let i = 0; i < ps.length; i++) {
    if (/^\{\*[^}]+\}$/.test(ps[i])) return xs.length > i
    if (i >= xs.length) return false
    if (/^\{[^}]+\}$/.test(ps[i])) continue
    if (ps[i].includes('{')) {
      const re = new RegExp('^' + ps[i].replace(/[.*+?^$()|[\]\\]/g, '\\$&').replace(/\\?\{[^}]+\\?\}/g, '[^/]+') + '$')
      if (!re.test(xs[i])) return false
    } else if (ps[i] !== xs[i]) return false
  }
  return ps.length === xs.length
}

const allows = (route, method) => route.methods.includes('*') || route.methods.includes(method)

/** Most specific route for method+path: fewest parameters, never a catch-all
 *  when a concrete route matches. */
export function findRoute(routes, method, path) {
  const hits = routes.filter((r) => matches(r.path, path) && allows(r, method))
  const params = (r) => (r.path.match(/\{/g) ?? []).length + (isCatchAll(r.path) ? 100 : 0)
  return hits.sort((a, b) => params(a) - params(b))[0] ?? null
}

/** Resolve a channel request to { gateway, upstream } routes, or a reason. */
export function resolve(tables, method, path) {
  const gateway = findRoute(tables.gateway, method, path)
  if (!gateway) return { ok: false, reason: `no gateway route for ${method} ${path}` }
  if (!isCatchAll(gateway.path)) return { ok: true, gateway, upstream: null, template: gateway.path }
  const prefix = Object.keys(tables.upstream).find((p) => path === p || path.startsWith(p + '/'))
  const upstream = prefix && findRoute(tables.upstream[prefix].filter((r) => !isCatchAll(r.path)), method, path)
  if (!upstream) return { ok: false, reason: `${method} ${path} reaches the gateway proxy ${gateway.path} but no upstream service route serves it` }
  return { ok: true, gateway, upstream, template: upstream.path }
}
