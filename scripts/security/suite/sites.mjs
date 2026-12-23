// Every place a commit's source opens a connection, found by reading it, each
// with a verdict. What a pass drove is judged by what happened; only what no
// pass could drive is judged by the rules here, and marked `static`.
import fs from 'node:fs'
import path from 'node:path'
import { composeDefault, defined, ffmpegGiven, fnOf, option, redirectOf, rustPolicy, split, unfolded } from './given.mjs'
import { balanced, isRustTest, lineOf, production, walk } from './inventory.mjs'

const VENDOR = /['"`]https:\/\/([a-z0-9.-]+)/i
const stripComments = (t) => t.replace(/\/\*[\s\S]*?\*\//g, (m) => m.replace(/[^\n]/g, ' ')).replace(/(^|[^:'"`])\/\/[^\n]*/g, (m, a) => a + ' '.repeat(m.length - a.length))

/** The innermost function, or route handler, whose braces hold an offset. */
function enclosing(text, at, re) {
  let last = null
  for (const m of text.slice(0, at).matchAll(re)) {
    // The first brace may belong to a parameter or a return type.
    let open = text.indexOf('{', m.index + m[0].length)
    for (let i = 0; i < 4 && open >= 0 && open < at; i++) {
      const inner = balanced(text.slice(open + 1), '{', '}')
      if (inner === null || open + 1 + inner.length >= at) { last = m; break }
      const next = text.indexOf('{', open + 1 + inner.length)
      if (next < 0 || /;|\n\S*(function|const|export)\b/.test(text.slice(open + 1 + inner.length, next))) break
      open = next
    }
  }
  return last ? { name: last[1] ?? last[2] ?? last[3], from: last.index } : { name: 'top level', from: 0 }
}
const TS_FN = /(?:function\*?\s+(\w+)|(?:const|let)\s+(\w+)\s*(?::[^=\n]+)?=\s*(?:async\s*)?\([^)]*\)\s*(?::[^=\n]+)?=>|\b\w+\.(?:get|post|put|patch|delete|all)\(\s*['"](\/[^'"]*)['"])/g
const RS_FN = /\bfn\s+(\w+)/g

// ── the Node server ─────────────────────────────────────────────────────────

const near = (s, at) => { const [f, l] = (at ?? '').split(':'); return f === s.file && Math.abs(Number(l) - s.line) <= 2 }

/** Every function that hands one of its own parameters to fetch, however
 *  deep: name -> what its own code says about redirects. */
function wrapping(texts) {
  const found = new Map()
  for (let round = 0; round < 4; round++) {
    const before = found.size
    for (const [file, text] of texts) for (const m of text.matchAll(/(?:function\*?\s+|(?:const|let)\s+)([A-Za-z_$][\w$]*)\s*(?:<[^>(]*>)?\s*(?:\(|(?::[^=\n]+)?=\s*(?:async\s*)?\()/g)) {
      const f = !found.has(m[1]) && fnOf(text.slice(m.index), m[1])
      if (!f) continue
      for (const c of f.body.matchAll(/(?<![\w.$])([A-Za-z_$][\w$]*)\(/g)) {
        if (c[1] !== 'fetch' && !found.has(c[1])) continue
        const args = split(balanced(f.body.slice(c.index + c[0].length)) ?? '')
        const first = args[0]?.match(/^[\w$]+/)?.[0]
        if (!f.params.includes(first) || !/url|uri|input|href|endpoint|target|link|path|req/i.test(first) || !/^[\w$]+(\.(toString\(\)|href))?$/.test(args[0])) continue
        const inner = found.get(c[1])
        const scope = { text, at: m.index + f.from + c.index, near: f.body, param: (n) => f.params.includes(n) }
        let said = redirectOf(args[inner ? inner.init : 1], scope, inner?.said?.otherwise)
        if (inner?.said === 'never') said = 'never'
        const init = typeof said === 'object' ? f.params.indexOf(said.param) : f.params.findIndex((p) => /init|opt/i.test(p))
        found.set(m[1], { file, said, init: init < 0 ? 1 : init })
        break
      }
    }
    if (found.size === before) break
  }
  return found
}

/** `passes`: what outbound.mjs saw. Returns { sites, findings }. */
export function nodeSites(tree, passes) {
  const files = walk(path.join(tree, 'server'), ['.ts']).filter((f) => !/\.test\.ts$|\/(test|mocks|scripts|__fixtures__)\//.test(f))
  if (!files.length) return null
  let guards = passes.flatMap((p) => p.guards ?? [])
  const guarded = new Set(guards.map((g) => g.fn))
  const seen = passes.flatMap((p) => p.sites.map((s) => ({ ...s, pass: p.pass })))
  const texts = new Map(files.map((f) => [path.relative(tree, f), stripComments(fs.readFileSync(f, 'utf8'))]))
  // A guard nothing calls any more protects nothing and endangers nothing.
  const unused = guards.filter((g) => ![...texts].some(([f, t]) => f !== g.site.split(':')[0] && new RegExp(`\\b${g.fn}\\(`).test(t)))
  guards = guards.filter((g) => !unused.includes(g))
  const consts = {}
  for (const t of texts.values()) for (const m of t.matchAll(/const (\w+)\s*(?::[^=\n]+)?=\s*(?:new URL\(\s*)?(['"`]https?:\/\/[^'"`]+)/g)) consts[m[1]] = m[2]
  const wrappers = wrapping(texts)
  const sites = []
  for (const [file, text] of texts) {
    const add = (index, via, args) => {
      const line = lineOf(text, index)
      const fn = enclosing(text, index, TS_FN)
      sites.push({ file, line, fn: fn.name, via, args, index, from: fn.from, body: text.slice(fn.from, index + (args?.length ?? 0) + 400), language: 'ts' })
    }
    for (const m of text.matchAll(/(?<![\w.$]|function )([A-Za-z_$][\w$]*)(?:<[\w<>[\]{}:;,'"| ]*>)?\(/g)) {
      if (m[1] !== 'fetch' && !wrappers.has(m[1]) && !guarded.has(m[1])) continue
      if (/(function|async)\s*$/.test(text.slice(Math.max(0, m.index - 12), m.index)) && fnOf(text.slice(m.index - 12), m[1])) continue
      add(m.index, m[1], balanced(text.slice(m.index + m[0].length)))
    }
    for (const m of text.matchAll(/new Anthropic\(|createRemoteJWKSet\(|(?<![\w.])https?\.(?:request|get)\(|new WebSocket\(|net\.(?:connect|createConnection)\(/g)) add(m.index, m[0].slice(0, -1), balanced(text.slice(m.index + m[0].length)))
    for (const m of text.matchAll(/(?<![\w.]|function )(spawn|execFile|exec)\(\s*([^,)]+)/g)) if (/ffmpeg|yt|bin/i.test(m[2])) add(m.index, `${m[1]} ${m[2].trim()}`, balanced(text.slice(m.index + m[1].length + 1)))
  }
  for (const s of sites) {
    const at = `${s.file}:${s.line}`
    // A library sends on its own time, with none of this code on the stack:
    // what it sent is its one client's.
    const kit = s.via === 'new Anthropic' && sites.filter((x) => x.via === s.via).length === 1
    if (kit) for (const x of seen) if (!x.site && /(^|\.)anthropic\.com$/.test(x.host ?? '')) x.site = s.site = `${s.file}:${s.line}`
    const own = seen.filter((x) => near(s, x.site))
    const through = seen.filter((x) => x.chain.some((c) => near(s, c)))
    const all = own.length ? own : through
    s.at = at
    s.hosts = [...new Set(all.map((x) => x.spawn ?? x.host))]
    s.callers = [...new Set(own.filter((x) => x.hit).map((x) => `${x.host ?? 'a stream'}${x.caller ? ` from ${x.caller}` : ''}`))]
    const hit = all.filter((x) => x.hit)
    if (hit.length) {
      const how = [...new Set(hit.map((x) => x.pass.split(':')[0]))]
      const what = how.map((h) => ({ redirect: 'follows a third party\'s redirect to any address, loopback included', answer: "connects to a loopback address a third party's answer names", input: 'connects to a loopback address a member names', sites: 'reached the canary' })[h])
      Object.assign(s, { verdict: 'open', proof: 'behaviour', what: what.join('; ') })
    } else if (all.some((x) => x.asked)) Object.assign(s, { verdict: 'checked', proof: 'behaviour', what: 'offered a redirect to loopback and refused it' })
    else if (all.length && all.every((x) => x.operator)) Object.assign(s, { verdict: 'operator', proof: 'behaviour', what: "goes only to the operator's own services" })
    else Object.assign(s, staticTs(s, { consts, guarded, wrappers, texts, probed: new Set(passes.flatMap((p) => p.guards ?? []).map((g) => g.site.split(':')[0])) }))
  }
  // A second call in a function already shown open is the same hole.
  for (const s of sites) if (s.verdict === 'wrapper') { const o = sites.find((x) => x.file === s.file && x.fn === s.fn && x.verdict === 'open'); if (o) Object.assign(s, { verdict: 'open', what: `${o.what} (as at line ${o.line})`, again: true }) }
  for (const s of sites) { delete s.body; delete s.args; delete s.index; delete s.from }
  const findings = []
  // One line per site, and for a function that fetches what its caller names
  // one per caller: each is repaired, or not, on its own.
  const say = (f) => { if (!findings.some((x) => x.where === f.where && x.what === f.what)) findings.push({ part: 'outbound', kind: 'site', ...f }) }
  for (const s of sites.filter((x) => x.verdict === 'open' && !x.again)) {
    if (s.proof === 'static') { say({ where: `${s.at} ${s.fn}`, what: s.what, proof: 'static' }); continue }
    const own = seen.filter((x) => x.hit && near(s, x.site))
    if (!wrappers.has(s.fn)) { if (own.length) say({ where: `${s.at} ${s.fn}`, what: `${s.what}${s.callers.length ? ` (${s.callers.join(', ')})` : ''}`, proof: 'behaviour' }); continue }
    for (const x of own) {
      const [file, line] = (x.caller ?? '').split(':')
      const c = sites.find((o) => o.file === file && Math.abs(o.line - Number(line)) <= 2)
      say({ where: `${x.caller ?? s.at} ${c?.fn ?? ''}`.trim(), what: `${s.what} (${x.host ?? 'a stream'}, through ${s.fn} at ${s.at})`, proof: 'behaviour' })
    }
  }
  for (const g of guards) {
    const all = [...new Set([...g.literal, ...g.resolved])]
    const spelled = g.spelled.length ? `; also loopback spelled ${g.spelled.join(' ')}` : ''
    if (all.length || spelled) {
      const names = all.filter((a) => !g.literal.includes(a))
      const what = `the address guard lets through ${all.length} refused addresses: ${all.join(' ')}${names.length ? ` (${names.join(' ')} only when a name resolves there)` : ''}${spelled}`
      findings.push({ part: 'outbound', kind: 'address', where: `${g.site} ${g.fn}`, what, proof: 'behaviour' })
    }
    if (g.rebind) {
      const what = 'the guard checks one DNS answer and connects to another'
      findings.push({ part: 'outbound', kind: 'rebind', where: `${g.site} ${g.fn}`, what, proof: 'behaviour' })
    }
  }
  return { sites, findings, guards: guards.length, unused: unused.map((g) => `${g.site} ${g.fn}`) }
}

function staticTs(s, { consts, guarded, wrappers, texts, probed }) {
  const args = s.args ?? ''
  const ok = (what) => ({ verdict: 'checked', proof: 'static', what })
  const text = texts.get(s.file)
  const elsewhere = (n) => { for (const [f, t] of texts) if (f !== s.file && new RegExp(`export (?:const|function|async function) ${n.replace(/\$/g, '\\$')}\\b`).test(t)) return t; return null }
  const scope = { text, at: s.index, near: s.body, other: (n) => { const t = elsewhere(n); return t && defined(t, n) }, fn: (n) => { const t = elsewhere(n); return t && fnOf(t, n) } }
  const list = split(args)
  /** How a function used in place of fetch treats a redirect. */
  const standIn = (expr) => {
    const name = expr.match(/^[\w$]+$/)?.[0]
    if (name && guarded.has(name)) return 'never'
    if (name && wrappers.has(name)) return wrappers.get(name).said
    const f = name ? fnOf(text, name) ?? scope.fn(name) : { body: expr, params: [...(expr.match(/^(?:async\s*)?\(?([^)=]*)\)?\s*=>/)?.[1] ?? '').matchAll(/[\w$]+/g)].map((m) => m[0]) }
    if (!f) return 'unknown'
    const calls = [...f.body.matchAll(/(?<![\w.$])([A-Za-z_$][\w$]*)\(/g)].filter((c) => c[1] === 'fetch' || wrappers.has(c[1]) || guarded.has(c[1]))
    if (!calls.length) return 'unknown'
    return calls.every((c) => guarded.has(c[1]) || wrappers.get(c[1])?.said === 'never' || redirectOf(split(balanced(f.body.slice(c.index + c[0].length)) ?? '')[wrappers.get(c[1])?.init ?? 1], { ...scope, near: f.body, param: (n) => f.params.includes(n) }, wrappers.get(c[1])?.said?.otherwise) === 'never') ? 'never' : 'follows'
  }
  if (guarded.has(s.via)) return ok('goes through the guard')
  if (s.via === 'createRemoteJWKSet') return ok('the library never follows a redirect')
  if (s.via === 'new Anthropic') {
    const own = option(list[0], 'fetch', scope)
    const how = own ? standIn(own) : null
    const opts = option(list[0], 'fetchOptions', scope)
    if (how === 'never' || (opts && how !== 'follows' && redirectOf(opts, scope) === 'never')) return ok('its client is told never to follow a redirect')
    if (how === 'unknown') return { verdict: 'unjudged', proof: 'static', what: 'its client is given a fetch of its own that could not be read' }
    return { verdict: 'open', proof: 'static', what: 'the client follows redirects, so api.anthropic.com can send the request on to any address' }
  }
  if (/^(spawn|exec)/.test(s.via)) {
    const g = /ffmpeg/i.test(s.via) ? ffmpegGiven(args, scope) : { url: false }
    if (!g.url) return ok(g.piped ? 'ffmpeg reads only what it is piped' : 'runs a local program on a fixed site or a local file')
    if (g.proxied) return ok('ffmpeg dials through a checking proxy')
    if (g.local) return ok('ffmpeg may open no network protocol')
    return { verdict: 'open', proof: 'static', what: "gives ffmpeg a provider's URL, and ffmpeg follows the provider's redirects to any address" }
  }
  const w = wrappers.get(s.via)
  const enclosing = fnOf(text.slice(s.from), s.fn)
  const said = w?.said === 'never' ? 'never' : redirectOf(list[w ? w.init : 1], { ...scope, param: (n) => enclosing?.params.includes(n) }, w?.said?.otherwise)
  if (said === 'never') {
    // Told not to, so whoever follows is this code. A guard that was probed
    // has shown what it does; anything else nobody drove is not known.
    const byHand = /headers\.get\(\s*['"]location['"]/i.test(enclosing?.body ?? s.body)
    return byHand && !probed.has(s.file) ? { verdict: 'unjudged', proof: 'static', what: 'follows redirects by its own code, which nothing here could drive' } : ok('never follows a redirect itself')
  }
  if (option(list[w ? w.init : 1], 'dispatcher', scope)) return { verdict: 'unjudged', proof: 'static', what: 'dials through an agent of its own, which nothing here could drive' }
  const first = list[0] ?? ''
  let dest = first
  for (let i = 0; i < 3; i++) { const m = dest.match(/^(\w+)$/) && s.body.match(new RegExp(`(?:const|let) ${dest}\\s*(?::[^=\\n]+)?=\\s*([^\\n]+)`)); if (!m) break; dest = m[1] }
  const named = [...`${dest} ${first}`.matchAll(/\b([A-Z][A-Z_]+)\b/g)].map((m) => consts[m[1]]).filter(Boolean)
  const host = (dest.match(VENDOR) ?? named.join(' ').match(VENDOR))?.[1]
  if (host) return { verdict: 'open', proof: 'static', what: `follows redirects, so ${host} can send the request on to any address` }
  if (/\b(creds|panel|xtream)\b/i.test(unfolded(dest, scope, 2))) return { verdict: 'open', proof: 'static', what: 'follows redirects, so the IPTV provider can send the request on to any address' }
  if (/dsn/i.test(unfolded(dest, scope, 3)) || (/dsn/i.test(text) && /storeUrl/.test(dest))) return { verdict: 'operator', proof: 'static', what: "goes to the operator's own crash reporting" }
  if (enclosing?.params.includes(first.match(/^\w+/)?.[0]) && wrappers.has(s.fn)) return { verdict: 'wrapper', proof: 'static', what: 'fetches what its caller names; see the callers' }
  if (/env\.\w*(url|host|dsn)/i.test(dest) || /\benv\.\w*(Url|URL|HOST)\b/.test(s.body)) return { verdict: 'operator', proof: 'static', what: "goes to the operator's own service" }
  if (/^(url|input|currentUrl|requestUrl|initialUrl)$/.test(first)) return { verdict: 'wrapper', proof: 'static', what: 'fetches what its caller names; see the callers' }
  return { verdict: 'unjudged', proof: 'static', what: `destination not understood: ${dest.slice(0, 60)}` }
}

// ── the Rust crates ─────────────────────────────────────────────────────────

/** `driven`: what sidecars.mjs made the services do. */
export function rustSites(tree, driven) {
  const files = walk(path.join(tree, 'crates'), ['.rs']).filter((f) => /\/src\//.test(f) && !isRustTest(f) && !/\/crates\/fetch\//.test(f))
  if (!files.length) return null
  const fetchCrate = fs.existsSync(path.join(tree, 'crates/fetch'))
  const sites = []
  const texts = files.map((f) => ({ file: path.relative(tree, f), crate: path.relative(path.join(tree, 'crates'), f).split('/')[0], text: stripComments(production(fs.readFileSync(f, 'utf8'))) }))
  const crateText = (c) => texts.filter((t) => t.crate === c).map((t) => t.text).join('\n')
  // Each client a crate builds, and whether it follows redirects by itself.
  const clients = []
  for (const t of texts) {
    for (const m of t.text.matchAll(/(?:reqwest::)?(Client|ClientBuilder)::(builder|new)\(\)|reqwest::get\(/g)) {
      if (!/reqwest/.test(t.text)) continue
      const chain = t.text.slice(m.index, m.index + 900).split(/\.build\(\)/)[0]
      if (m[2] === 'builder' && !/\.build\(\)/.test(t.text.slice(m.index, m.index + 900))) continue
      const policy = rustPolicy(chain, crateText(t.crate))
      clients.push({ ...t, line: lineOf(t.text, m.index), fn: enclosing(t.text, m.index, RS_FN).name, policy, follows: policy === 'follows' })
    }
  }
  for (const t of texts) {
    for (const m of t.text.matchAll(/\.send\(\)\s*(?:\.await|,|\))|\.execute\(\w+\)\s*\.await|TcpStream::connect\(|reqwest::get\(/g)) {
      const http = m[0].startsWith('.')
      const fn = enclosing(t.text, m.index, RS_FN)
      const end = t.text.indexOf('\n}', m.index)
      const body = t.text.slice(fn.from, end < 0 ? m.index + 800 : end)
      if (m[0].startsWith('.execute') && !/reqwest|client|http/i.test(body)) continue
      if (http && !/reqwest|Client|http|client|fetch|upstream/i.test(t.text)) continue
      const s = { file: t.file, line: lineOf(t.text, m.index), fn: fn.name, language: 'rust', via: http ? 'reqwest' : m[0].slice(0, -1), hosts: [] }
      s.at = `${s.file}:${s.line}`
      const d = driven.filter((x) => x.sent && x.site.startsWith(`${t.file}:`) && (x.site.includes(` ${fn.name}`) || body.includes(x.site.match(/ (\w+)/)?.[1] ?? '\0')))
      if (d.length) Object.assign(s, d.some((x) => x.took.length) ? { verdict: 'open', proof: 'behaviour', what: d.flatMap((x) => x.took).join('; '), reported: true } : { verdict: 'checked', proof: 'behaviour', what: 'offered a redirect to loopback and refused it' })
      else Object.assign(s, staticRust(s, t, body, clients.filter((c) => c.crate === t.crate), fetchCrate))
      sites.push(s)
    }
  }
  const findings = []
  for (const s of sites.filter((x) => x.verdict === 'open' && !x.reported)) {
    const key = `${s.client ?? s.at} ${s.fn}`
    const same = findings.find((f) => f.key === key)
    if (same) { same.lines.push(s.line); continue }
    findings.push({ key, lines: [s.line], file: s.file, part: 'outbound', kind: 'site', what: s.what, proof: 'static', fn: s.fn })
  }
  for (const f of findings) { f.where = `${f.file}:${f.lines.join(',')} ${f.fn}`; delete f.key; delete f.lines; delete f.file; delete f.fn }
  return { sites, findings }
}

function staticRust(s, t, body, clients, fetchCrate) {
  const ok = (what, verdict = 'checked') => ({ verdict, proof: 'static', what })
  if (fetchCrate && !clients.length && s.via === 'reqwest') return ok("the fetch crate checks every hop")
  if (/TcpStream::connect/.test(s.via)) return /guard|allowed|check/.test(t.text) ? ok('dials only what the guard allowed; see the address table') : { verdict: 'unjudged', proof: 'static', what: 'opens a raw socket' }
  // Which client: one built in this function, one whose accessor it calls,
  // one built in this file, or any of the crate's.
  const pick = clients.filter((c) => c.file === t.file && c.fn === s.fn)
  const byName = pick.length ? pick : clients.filter((c) => new RegExp(`\\b${c.fn}\\(`).test(body) && c.fn !== 'new')
  const inFile = byName.length ? byName : clients.filter((c) => c.file === t.file)
  const use = inFile.length ? inFile : clients
  if (!use.length) return { verdict: 'unjudged', proof: 'static', what: 'its client was not found' }
  const c = use.find((x) => x.follows)
  if (!c && use.some((x) => x.policy === 'unknown')) return { verdict: 'unjudged', proof: 'static', what: "its client's redirect policy could not be read" }
  if (!c) return ok(use.every((x) => x.policy === 'checks') ? 'its client checks where each redirect goes' : /\bLOCATION\b/.test(body) ? 'follows no redirect itself; its own code looks at each hop' : 'never follows a redirect')
  s.client = `${c.file}:${c.line}`
  const operator = /transcoder_url|media_core_url|sonarr|radarr|sab_url|plex_server|recommender_url|iptv_service|config\.\w*_url/i
  const vendor = body.match(/"https:\/\/([a-z0-9.-]+)/)?.[1] ?? [...body.matchAll(/\b([A-Z][A-Z_]{3,})\b/g)].map((m) => t.text.match(new RegExp(`const ${m[1]}\\b[^=]*=\\s*"https://([a-z0-9.-]+)`))?.[1]).find(Boolean) ?? t.text.match(/"https:\/\/([a-z0-9.-]+)/)?.[1]
  if (operator.test(body) && !VENDOR.test(body)) return ok("goes to the operator's own service", 'operator')
  if (vendor) return { verdict: 'open', proof: 'static', what: `the client built at ${c.file}:${c.line} follows redirects, so ${vendor} can send the request on to any address` }
  return ok("goes to the operator's own service", 'operator')
}

// ── deployment and the Python service ───────────────────────────────────────

export function pythonSites(tree) {
  const sites = []
  const findings = []
  for (const f of walk(path.join(tree, 'recommender'), ['.py'])) {
    if (/\/(tests|eval|research)\//.test(f)) continue
    const text = fs.readFileSync(f, 'utf8')
    const file = path.relative(tree, f)
    for (const m of text.matchAll(/\b(?:httpx\.(?:AsyncClient|Client|get|post|request|stream)|requests\.(?:get|post|request|Session)|aiohttp\.ClientSession|urllib\.request\.urlopen)\(/g)) {
      const args = balanced(text.slice(m.index + m[0].length)) ?? ''
      const lib = m[0].match(/^\w+/)[0]
      // A client's own calls may say otherwise than it does.
      const client = /Client|Session/.test(m[0]) && (text.slice(0, m.index).match(/([\w.]+)\s*(?::[^=\n]+)?=\s*(?:await\s+)?$/)?.[1] ?? text.slice(m.index + m[0].length + args.length).match(/^\)\s+as\s+(\w+)/)?.[1])
      const calls = client ? [...text.matchAll(new RegExp(`(?<![\\w.])${client.replace(/\./g, '\\.')}\\.(?:get|post|put|request|stream|send)\\(`, 'g'))].map((c) => balanced(text.slice(c.index + c[0].length)) ?? '') : []
      const word = lib === 'httpx' ? 'follow_redirects' : 'allow_redirects'
      const says = (a) => (pyTrue(a, word, text) ?? null)
      const byDefault = says(args) ?? lib !== 'httpx'
      const capped = client && new RegExp(`${client.replace(/\./g, '\\.')}\\.max_redirects\\s*=\\s*0\\b`).test(text)
      const follows = !capped && (calls.length ? calls.some((a) => says(a) ?? byDefault) : byDefault)
      const s = { file, line: lineOf(text, m.index), at: `${file}:${lineOf(text, m.index)}`, fn: '', language: 'python', via: m[0].slice(0, -1), hosts: [], proof: 'static',
        verdict: follows ? 'open' : 'checked', what: follows ? 'follows redirects anywhere' : 'never follows a redirect' }
      sites.push(s)
      if (follows) findings.push({ part: 'outbound', kind: 'site', where: s.at, what: s.what, proof: 'static' })
    }
  }
  return { sites, findings }
}

/** Whether a keyword argument is true; undefined when it is not given. */
function pyTrue(args, word, text) {
  const v = args.match(new RegExp(`\\b${word}\\s*=\\s*(\\w+)`))?.[1]
  if (v === undefined) return undefined
  if (/^(True|False)$/.test(v)) return v === 'True'
  return text.match(new RegExp(`^\\s*${v}\\s*(?::[^=\\n]+)?=\\s*(True|False)`, 'm'))?.[1] !== 'False'
}

/** ARCHITECTURE.md section 3: the compose defaults enforce the principal, and
 *  no service but the gateway is published beyond loopback. */
export function compose(tree) {
  const findings = []
  for (const file of ['docker-compose.yml', 'selfhost/docker-compose.yml', 'docker-compose.selfhost.yml']) {
    let text
    try { text = fs.readFileSync(path.join(tree, file), 'utf8') } catch { continue }
    let service = ''
    text.split('\n').forEach((l, i) => {
      const s = l.match(/^ {2}([\w-]+):\s*$/)
      if (s) service = s[1]
      if (/^\s*#/.test(l)) return
      const mode = l.match(/^\s*(?:-\s*)?["']?(\w*INTERNAL_PRINCIPAL_MODE)\s*[:=]\s*(.*?)["']?\s*(?:#.*)?$/)
      const value = mode && composeDefault(mode[2])
      if (mode && !/^(enforce|MUST-BE-SET)$/.test(value)) findings.push({ part: 'sidecars', kind: 'posture', where: `${file}:${i + 1} ${service}`, what: `runs with ${mode[1]}=${value || 'unset'} by default: it answers callers with no valid principal`, proof: 'static' })
      const pub = l.match(/^\s*-\s*(["']?[\d.${}:?\w-]+["']?)\s*(?:#.*)?$/)
      const port = pub && composeDefault(pub[1]).match(/^(?:(\[?[\w.:]*\]?):)?(\d+):(8000|8002|8003|8004)(?:\/tcp)?$/)
      if (port && !/^(127\.|localhost|\[?::1)/.test(port[1] ?? '')) findings.push({ part: 'sidecars', kind: 'posture', where: `${file}:${i + 1} ${service}`, what: `publishes port ${port[2]} on every interface`, proof: 'static' })
    })
  }
  return findings
}
