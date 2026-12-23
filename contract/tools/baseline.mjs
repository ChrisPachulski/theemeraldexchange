// Step 1 measurement: what the routers register vs what docs/API.md says vs
// what the web client calls. Reads the walked route tables
// (contract/baseline/routes-*.json, written by
// `CONTRACT_BASELINE=1 cargo test ... contract_part`) and the client call
// list (contract/baseline/client-calls.json, written by
// `UPDATE_CONTRACT=1 npx vitest run tests/contracts/clientApiSurface.test.ts`).
//
//   node contract/tools/baseline.mjs          # writes contract/baseline.json
import { readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { ROOT, exists, key, matchTemplate, pairs, parseApiDoc, readJson, specificity } from './lib.mjs'

const SERVICES = ['gateway', 'auth', 'media-core', 'iptv', 'transcoder', 'recommender']
const routes = Object.fromEntries(SERVICES.map((s) => [s, readJson(`contract/baseline/routes-${s}.json`)]))
const count = (rs) => pairs(rs).length

// The gateway's wildcard proxies and what they hand to.
const PROXIES = [
  { prefix: '/api/media', service: 'media-core', blocked: [] },
  { prefix: '/api/transcode', service: 'transcoder', blocked: ['/api/transcode/grant', '/api/transcode/warm'] },
  { prefix: '/api/iptv', service: 'iptv', blocked: [] },
]
const isProxyRoute = (path) =>
  PROXIES.some((p) => path === p.prefix || path.startsWith(`${p.prefix}/{*`)) ||
  path === '/api/iptv/stream/{*rest}'

const gatewayPairs = pairs(routes.gateway)
const explicit = gatewayPairs.filter(([m, p]) => !(isProxyRoute(p) || m === 'ANY'))
const wildcard = gatewayPairs.filter(([m, p]) => isProxyRoute(p) || m === 'ANY')

// Sidecar routes reachable through a wildcard, minus those the gateway also
// registers explicitly (the explicit route wins in the router).
const explicitKeys = new Set(explicit.map(([m, p]) => key(m, p)))
const proxied = []
const internal = []
for (const p of PROXIES) {
  for (const [m, path] of pairs(routes[p.service])) {
    const reachable = path.startsWith(`${p.prefix}/`) && !p.blocked.includes(path)
    if (!reachable) internal.push({ service: p.service, method: m, path })
    else if (!explicitKeys.has(key(m, path))) proxied.push({ service: p.service, method: m, path })
  }
}
for (const [m, path] of pairs(routes.recommender)) internal.push({ service: 'recommender', method: m, path })
// iptv's /api/dvr routes are reached through the gateway's explicit /api/dvr routes.
const dvrViaGateway = internal.filter((r) => r.service === 'iptv' && r.path.startsWith('/api/dvr/'))
const trulyInternal = internal.filter((r) => !dvrViaGateway.includes(r))

const served = [
  ...explicit.map(([method, path]) => ({ method, path, via: 'gateway' })),
  ...proxied.map((r) => ({ method: r.method, path: r.path, via: `gateway proxy -> ${r.service}` })),
]
const servedKeys = new Map(served.map((r) => [key(r.method, r.path), r]))

// --- docs/API.md ---------------------------------------------------------
const doc = parseApiDoc(readFileSync(join(ROOT, 'docs/API.md'), 'utf8'))
const docKeys = new Map()
for (const row of doc) docKeys.set(key(row.method, row.path), row)
const docCatchAll = doc.filter((r) => r.method === 'ANY' || r.path.includes('*'))
const docConcrete = doc.filter((r) => !docCatchAll.includes(r))
const coveredByCatchAllOnly = (r) =>
  docCatchAll.some((c) => c.method === 'ANY' && r.path.startsWith(c.path.replace(/\/?\*.*$/, '') + '/'))

const servedUndocumented = served.filter((r) => !docKeys.has(key(r.method, r.path)))
const documentedNotServed = docConcrete.filter((r) => !servedKeys.has(key(r.method, r.path)))

// --- the web client ------------------------------------------------------------
let client = null
if (exists('contract/baseline/client-calls.json')) {
  const calls = readJson('contract/baseline/client-calls.json').calls
  const templates = served.map((r) => r.path)
  const uniq = [...new Set(templates)].sort((a, b) => specificity(a) - specificity(b))
  const noRoute = []
  const wrongMethod = []
  let ok = 0
  for (const c of calls) {
    const t = uniq.find((tpl) => matchTemplate(tpl, c.path))
    if (!t) {
      noRoute.push(c)
      continue
    }
    const methods = served.filter((r) => r.path === t).map((r) => r.method)
    if (c.method === 'URL' || methods.includes(c.method)) ok++
    else wrongMethod.push({ ...c, template: t, served_methods: methods })
  }
  client = { calls: calls.length, matched: ok, no_such_route: noRoute, wrong_method: wrongMethod }
}

const out = {
  generated_by: 'node contract/tools/baseline.mjs',
  note: 'Snapshot taken before any contract existed. Route tables come from walking the real axum routers (api_contract::walk), not from grep.',
  registered: {
    grep_route_call_sites: 281,
    by_router: Object.fromEntries(SERVICES.map((s) => [s, { paths: routes[s].length, method_paths: count(routes[s]) }])),
    gateway_router_method_paths: gatewayPairs.length,
    gateway_explicit_method_paths: explicit.length,
    gateway_wildcard_or_fallback_registrations: wildcard.map(([m, p]) => `${m} ${p}`),
    reachable_through_gateway_proxies: proxied.length,
    served_to_clients_total: served.length,
    sidecar_internal_only: trulyInternal.length,
    all_routers_method_paths_deduplicated:
      SERVICES.filter((s) => s !== 'auth').reduce((n, s) => n + count(routes[s]), 0),
  },
  documented: {
    rows: doc.length,
    concrete_rows: docConcrete.length,
    catch_all_rows: docCatchAll.map((r) => `${r.method} ${r.path}`),
  },
  drift: {
    served_but_undocumented: servedUndocumented.length,
    served_but_undocumented_only_under_a_documented_catch_all: servedUndocumented.filter(coveredByCatchAllOnly).length,
    served_but_undocumented_list: servedUndocumented.map((r) => ({
      op: `${r.method} ${r.path}`,
      via: r.via,
      under_documented_catch_all: coveredByCatchAllOnly(r),
    })),
    documented_but_not_served: documentedNotServed.length,
    documented_but_not_served_list: documentedNotServed.map((r) => `${r.method} ${r.rawPath} (${r.section})`),
    auth_class_mismatches: 'see contract/drift.json (needs the probe-derived auth classes of Step 2)',
  },
  internal_only: trulyInternal.map((r) => `${r.service}: ${r.method} ${r.path}`),
  web_client: client,
}
writeFileSync(join(ROOT, 'contract/baseline.json'), JSON.stringify(out, null, 2) + '\n')
console.log(JSON.stringify({ registered: { ...out.registered, gateway_wildcard_or_fallback_registrations: wildcard.length }, documented: out.documented, drift: { served_but_undocumented: out.drift.served_but_undocumented, of_which_under_catch_all: out.drift.served_but_undocumented_only_under_a_documented_catch_all, documented_but_not_served: out.drift.documented_but_not_served_list }, client: client && { calls: client.calls, matched: client.matched, no_such_route: client.no_such_route.length, wrong_method: client.wrong_method.length } }, null, 2))
