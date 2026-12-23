// The routes the server really mounts, from contract/parts/*.json. Those are
// walked out of the running Rust routers, and `cargo test` fails when one is
// stale, so the channel's requests are compared with the server, not prose.
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

export const REPO = join(dirname(fileURLToPath(import.meta.url)), '..', '..', '..')

/** One service's walked routes: [{ path, methods, file }]; `*` is any method. */
function walked(service) {
  const file = `contract/parts/${service}.json`
  return JSON.parse(readFileSync(join(REPO, file), 'utf8')).routes.map(({ path, methods, fallback }) => ({
    path,
    methods: fallback || methods.includes('ANY') ? ['*'] : methods,
    file,
  }))
}

/** { gateway: routes the public server mounts (auth and gateway),
 *    upstream: the routes behind each of the gateway's proxies }. */
export function rustRoutes() {
  const iptv = walked('iptv')
  return {
    gateway: [...walked('auth'), ...walked('gateway')],
    upstream: {
      '/api/media': walked('media-core'),
      '/api/iptv': iptv,
      '/api/dvr': iptv,
      '/api/transcode': walked('transcoder'),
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
