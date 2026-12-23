// Every place a commit's source opens a connection, found by reading it, each
// with a verdict. What a pass drove is judged by what happened; only what no
// pass could drive is judged by the rules here, and marked `static`.
import fs from 'node:fs'
import path from 'node:path'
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
  const sites = []
  for (const [file, text] of texts) {
    const add = (index, via, args) => {
      const line = lineOf(text, index)
      const fn = enclosing(text, index, TS_FN)
      sites.push({ file, line, fn: fn.name, via, args, file_text: text, body: text.slice(fn.from, index + (args?.length ?? 0) + 400), language: 'ts' })
    }
    for (const m of text.matchAll(/(?<![\w.$]|function )(fetch|\w*[fF]etch\w*)\(/g)) {
      if (m[1] !== 'fetch' && !/^(fetchWithTimeout|fetchStreamWithConnectTimeout|fetchJsonWithTimeout)$/.test(m[1]) && !guarded.has(m[1])) continue
      add(m.index, m[1], balanced(text.slice(m.index + m[0].length)))
    }
    for (const m of text.matchAll(/new Anthropic\(|createRemoteJWKSet\(|(?<![\w.])https?\.(?:request|get)\(|new WebSocket\(|net\.(?:connect|createConnection)\(/g)) add(m.index, m[0].slice(0, -1), balanced(text.slice(m.index + m[0].length)))
    for (const m of text.matchAll(/(?<![\w.]|function )(spawn|execFile|exec)\(\s*([^,)]+)/g)) if (/ffmpeg|yt|bin/i.test(m[2])) add(m.index, `${m[1]} ${m[2].trim()}`, balanced(text.slice(m.index + m[1].length + 1)))
  }
  for (const s of sites) {
    const at = `${s.file}:${s.line}`
    const near = (x) => { const [f, l] = (x ?? '').split(':'); return f === s.file && Math.abs(Number(l) - s.line) <= 2 }
    const own = seen.filter((x) => near(x.site))
    const through = seen.filter((x) => x.chain.some(near))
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
    else Object.assign(s, staticTs(s, consts, guarded))
  }
  // A second call in a function already shown open is the same hole.
  for (const s of sites) if (s.verdict === 'wrapper') { const o = sites.find((x) => x.file === s.file && x.fn === s.fn && x.verdict === 'open'); if (o) Object.assign(s, { verdict: 'open', what: `${o.what} (as at line ${o.line})`, again: true }) }
  for (const s of sites) { delete s.file_text; delete s.body; delete s.args }
  const findings = []
  // A wrapper's callers are the wrapper's finding.
  for (const s of sites.filter((x) => x.verdict === 'open' && !x.again).sort((a, b) => (a.proof === 'static') - (b.proof === 'static'))) {
    if (s.proof === 'behaviour' && !seen.some((x) => x.hit && x.site && x.site.startsWith(`${s.file}:`) && Math.abs(Number(x.site.split(':')[1]) - s.line) <= 2)) continue
    if (findings.some((f) => f.where.startsWith(`${s.at} `))) continue
    const inner = s.proof === 'static' && /^fetch\w+Timeout$/.test(s.via) && findings.find((f) => f.where.endsWith(` ${s.via}`))
    if (inner) { inner.what = inner.what.replace(/\)?$/, (x) => `, ${s.what.match(/so (\S+) can/)?.[1] ?? 'a third party'} from ${s.at} by reading${x || ')'}`); continue }
    findings.push({ part: 'outbound', kind: 'site', where: `${s.at} ${s.fn}`, what: `${s.what}${s.callers.length ? ` (${s.callers.join(', ')})` : ''}`, proof: s.proof })
  }
  for (const g of guards) {
    const all = [...new Set([...g.literal, ...g.resolved])]
    const spelled = g.spelled.length ? `; also loopback spelled ${g.spelled.join(' ')}` : ''
    if (all.length || spelled) {
      const names = all.filter((a) => !g.literal.includes(a))
      const what = `the address guard lets through ${all.length} refused addresses: ${all.join(' ')}${names.length ? ` (${names.join(' ')} only when a name resolves there)` : ''}${spelled}`
      const same = findings.find((f) => f.kind === 'address' && f.what === what)
      if (same) same.where += `, ${g.site} ${g.fn}`
      else findings.push({ part: 'outbound', kind: 'address', where: `${g.site} ${g.fn}`, what, proof: 'behaviour' })
    }
    if (g.rebind) {
      const what = 'the guard checks one DNS answer and connects to another'
      const same = findings.find((f) => f.kind === 'rebind' && f.what === what)
      if (same) same.where += `, ${g.site} ${g.fn}`
      else findings.push({ part: 'outbound', kind: 'rebind', where: `${g.site} ${g.fn}`, what, proof: 'behaviour' })
    }
  }
  return { sites, findings, guards: guards.length, unused: unused.map((g) => `${g.site} ${g.fn}`) }
}

function staticTs(s, consts, guarded) {
  const args = s.args ?? ''
  const ok = (what) => ({ verdict: 'checked', proof: 'static', what })
  if (guarded.has(s.via)) return ok('goes through the guard')
  if (/redirect:\s*['"](manual|error)['"]/.test(args)) return ok('never follows a redirect itself')
  const first = args.split(',')[0].trim()
  const target = args.split(/,\s*\{/)[0]
  let dest = first
  for (let i = 0; i < 3; i++) { const m = dest.match(/^(\w+)$/) && s.body.match(new RegExp(`(?:const|let) ${dest}\\s*(?::[^=\\n]+)?=\\s*([^\\n]+)`)); if (!m) break; dest = m[1] }
  const named = [...`${dest} ${target}`.matchAll(/\b([A-Z][A-Z_]+)\b/g)].map((m) => consts[m[1]]).filter(Boolean)
  const host = (dest.match(VENDOR) ?? named.join(' ').match(VENDOR))?.[1]
  if (s.via === 'createRemoteJWKSet') return ok('the library never follows a redirect')
  if (s.via === 'new Anthropic') return { verdict: 'open', proof: 'static', what: 'the client follows redirects, so api.anthropic.com can send the request on to any address' }
  if (/^(spawn|exec)/.test(s.via)) {
    if (/ffmpeg/i.test(s.via) && /['"]-(user_agent|rw_timeout|reconnect|protocol_whitelist)['"]|spawnUpstream|UpstreamUrl|upstreamUrl/.test(s.file_text)) {
      return /http_proxy/.test(s.file_text) ? ok('ffmpeg dials through a checking proxy')
        : { verdict: 'open', proof: 'static', what: "gives ffmpeg a provider's URL, and ffmpeg follows the provider's redirects to any address" }
    }
    return ok('runs a local program on a fixed site or a local file')
  }
  if (host) return { verdict: 'open', proof: 'static', what: `follows redirects, so ${host} can send the request on to any address` }
  if (/dsn/i.test(s.file_text) && /storeUrl|dsn/i.test(dest)) return { verdict: 'operator', proof: 'static', what: "goes to the operator's own crash reporting" }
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
  // Each client a crate builds, and whether it follows redirects by itself.
  const clients = []
  for (const t of texts) {
    for (const m of t.text.matchAll(/(?:reqwest::)?(Client|ClientBuilder)::(builder|new)\(\)|reqwest::get\(/g)) {
      if (!/reqwest/.test(t.text)) continue
      const chain = t.text.slice(m.index, m.index + 900).split(/\.build\(\)/)[0]
      if (m[2] === 'builder' && !/\.build\(\)/.test(t.text.slice(m.index, m.index + 900))) continue
      const pol = m[2] === 'builder' ? chain.match(/\.redirect\(([^;]*?)\)\s*(?:\.|$)/s)?.[1] : null
      clients.push({ ...t, line: lineOf(t.text, m.index), fn: enclosing(t.text, m.index, RS_FN).name, follows: !/Policy::none|redirect::Policy::none/.test(pol ?? '') })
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
    const key = `${s.client ?? s.at}`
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
  if (!c) return ok(/guard/.test(t.text) ? 'follows no redirect itself; hops go through the guard' : 'never follows a redirect')
  s.client = `${c.file}:${c.line}`
  const operator = /transcoder_url|media_core_url|sonarr|radarr|sab_url|plex_server|recommender_url|iptv_service|config\.\w*_url/i
  const vendor = t.text.match(/"https:\/\/([a-z0-9.-]+)/)?.[1]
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
    for (const m of text.matchAll(/httpx\.(AsyncClient|Client|get|post)\(|requests\.(get|post|Session)\(|urllib\.request\.urlopen\(/g)) {
      const args = balanced(text.slice(m.index + m[0].length)) ?? ''
      const follows = m[0].startsWith('httpx') ? /follow_redirects\s*=\s*True/.test(args) : !/allow_redirects\s*=\s*False/.test(args)
      const s = { file, line: lineOf(text, m.index), at: `${file}:${lineOf(text, m.index)}`, fn: '', language: 'python', via: m[0].slice(0, -1), hosts: [], proof: 'static',
        verdict: follows ? 'open' : 'checked', what: follows ? 'follows redirects anywhere' : 'never follows a redirect' }
      sites.push(s)
      if (follows) findings.push({ part: 'outbound', kind: 'site', where: s.at, what: s.what, proof: 'static' })
    }
  }
  return { sites, findings }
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
      const mode = l.match(/(\w*INTERNAL_PRINCIPAL_MODE):\s*"?(?:\$\{\w+:-(\w*)\}|(\w+))/)
      if (mode && (mode[2] ?? mode[3]) !== 'enforce') findings.push({ part: 'sidecars', kind: 'posture', where: `${file}:${i + 1} ${service}`, what: `runs with ${mode[1]}=${(mode[2] ?? mode[3]) || 'unset'} by default: it answers callers with no valid principal`, proof: 'static' })
      const pub = l.match(/^\s*-\s*"?(?:\$\{[^}]*\}:)?(\d+\.\d+\.\d+\.\d+:)?(\d+):(8002|8003|8004|8000)"?\s*$/)
      if (pub && !/^127\./.test(pub[1] ?? '')) findings.push({ part: 'sidecars', kind: 'posture', where: `${file}:${i + 1} ${service}`, what: `publishes port ${pub[2]} on every interface`, proof: 'static' })
    })
  }
  return findings
}
