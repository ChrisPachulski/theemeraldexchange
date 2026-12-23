// Judges one checkout by today's policy and writes one report. Called by
// scripts/security-suite.sh, which makes the checkout and cleans up.
//
//   node run.mjs <tree> <out dir> <cache dir> <label>      (cargo per the environment)
import child from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { byCallers } from './common.mjs'
import { compose, nodeSites, pythonSites, rustSites } from './sites.mjs'

const [tree, out, cache, label] = process.argv.slice(2)
const here = path.dirname(new URL(import.meta.url).pathname)
const has = (p) => fs.existsSync(path.join(tree, p))
const t0 = Date.now()
const report = { revision: label, findings: [], no_policy: [], stricter: [], unproven: [], notes: [], not_run: [], parts: {} }
const skip = (what, why) => { report.not_run.push({ what, why: String(why).replace(/\s+/g, ' ').trim().slice(0, 500) }) }
const read = (f) => { try { return JSON.parse(fs.readFileSync(f, 'utf8')) } catch { return null } }
const say = (s) => process.stderr.write(`security-suite: ${s} [${((Date.now() - t0) / 1000).toFixed(0)}s]\n`)
fs.mkdirSync(out, { recursive: true })
for (const f of fs.readdirSync(out)) if (/\.(json|txt|log|done)$/.test(f)) fs.rmSync(path.join(out, f))

function run(cmd, args, { cwd = tree, env = {}, log, limit = 1800 } = {}) {
  return new Promise((resolve) => {
    const file = path.join(out, `${log}.log`)
    const fd = fs.openSync(file, 'w')
    const p = child.spawn(cmd, args, { cwd, env: { ...process.env, ...env }, stdio: ['ignore', fd, fd] })
    const timer = setTimeout(() => p.kill('SIGKILL'), limit * 1000)
    const done = (code) => { clearTimeout(timer); fs.closeSync(fd); resolve({ code, text: fs.readFileSync(file, 'utf8') }) }
    p.on('error', (e) => { fs.writeSync(fd, e.message); done(-1) })
    p.on('exit', (c) => done(c ?? -1))
  })
}
const tail = (r, n = 6) => {
  const errors = r.text.split('\n').filter((l) => /^(error|npm error)|panicked|Error:/.test(l))
  return (errors.length ? errors.slice(0, 3) : r.text.trim().split('\n').slice(-n)).join(' ')
}

// ── what the parts need ─────────────────────────────────────────────────────

// SECURITY_SUITE_PARTS=rust,node,services narrows a run; what is left out is
// reported as NOT RUN.
const parts = (process.env.SECURITY_SUITE_PARTS ?? 'rust,node,services').split(',')
const node = has('server/app.ts') && parts.includes('node')
const gateway = has('crates/gateway/Cargo.toml') && parts.includes('rust')
for (const p of ['rust', 'node', 'services']) if (!parts.includes(p)) skip(`part ${p}`, 'left out by SECURITY_SUITE_PARTS')
const target = process.env.CARGO_TARGET_DIR
const bins = path.join(out, 'bin')
fs.rmSync(bins, { recursive: true, force: true })
fs.mkdirSync(bins, { recursive: true })

/** node_modules for this lock file, kept in the cache and hard-linked in. */
async function modules() {
  if (!node) return 'no Node server at this commit'
  const lock = crypto.createHash('sha256').update(fs.readFileSync(path.join(tree, 'package-lock.json'))).digest('hex').slice(0, 16)
  const kept = path.join(cache, `node-${lock}`)
  if (!fs.existsSync(path.join(kept, 'ok'))) {
    say('installing node modules')
    const r = await run('npm', ['ci', '--no-audit', '--no-fund', '--ignore-scripts'], { log: 'npm' })
    if (r.code !== 0) return `npm ci failed: ${tail(r)}`
    // The one native module the server needs; its own prebuilt or a build.
    const sql = path.join(tree, 'node_modules/better-sqlite3')
    const works = () => child.spawnSync('node', ['-e', "new (require('better-sqlite3'))(':memory:')"], { cwd: tree }).status === 0
    if (fs.existsSync(sql) && !works()) {
      const headers = path.join(path.dirname(process.execPath), '..')
      await run('npm', ['rebuild', 'better-sqlite3'], { log: 'npm-sqlite', env: fs.existsSync(path.join(headers, 'include/node/node.h')) ? { npm_config_nodedir: headers } : {}, limit: 400 })
      if (!works()) shimSqlite(sql)
    }
    fs.rmSync(kept, { recursive: true, force: true })
    fs.mkdirSync(kept, { recursive: true })
    child.execFileSync('cp', ['-al', path.join(tree, 'node_modules'), kept])
    fs.writeFileSync(path.join(kept, 'ok'), '')
  } else child.execFileSync('cp', ['-al', path.join(kept, 'node_modules'), tree])
  if (!fs.existsSync(path.join(tree, 'node_modules/tsx/dist/loader.mjs'))) return 'tsx is not among its dependencies'
  return null
}

/** better-sqlite3's API over node:sqlite, for a Node its binary does not suit. */
function shimSqlite(dir) {
  report.notes.push('better-sqlite3 could not be built here; node:sqlite stands in for it')
  fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify({ name: 'better-sqlite3', version: '0.0.0', main: 'shim.cjs' }))
  fs.copyFileSync(path.join(here, 'sqlite-shim.cjs'), path.join(dir, 'shim.cjs'))
}

async function services() {
  const want = !parts.includes('services') && !gateway ? [] : ['media-core', 'transcoder', 'iptv', 'recommender'].filter((c) => has(`crates/${c}/Cargo.toml`))
  const napi = node && has('crates/emerald-contracts-napi/Cargo.toml')
  if (!want.length && !napi) return node ? 'no Rust workspace at this commit' : null
  say(`building ${want.join(', ')}${napi ? ' and the Node bindings' : ''}`)
  const packages = [...want, ...(napi ? ['emerald-contracts-napi'] : [])]
  const build = (ps, log) => run('cargo', ['build', '--lib', '--bins', ...ps.flatMap((p) => ['-p', p])], { log })
  let r = await build(packages, 'cargo-services')
  if (r.code !== 0) for (const p of packages) { r = await build([p], `cargo-${p}`); if (r.code !== 0) skip(`build of ${p}`, tail(r)) }
  for (const c of want) {
    const toml = fs.readFileSync(path.join(tree, 'crates', c, 'Cargo.toml'), 'utf8')
    const bin = toml.match(/\[\[bin\]\][^[]*?name\s*=\s*"([^"]+)"/)?.[1] ?? c
    try { fs.copyFileSync(path.join(target, 'debug', bin), path.join(bins, c)); fs.chmodSync(path.join(bins, c), 0o755) } catch { /* its part says NOT RUN */ }
  }
  if (napi) {
    const dir = path.join(tree, 'crates/emerald-contracts-napi')
    const name = fs.readFileSync(path.join(dir, 'index.js'), 'utf8').match(/'\.\/([\w-]+)\.linux-x64-gnu\.node'/)?.[1] ?? 'emerald-contracts-napi'
    const ext = process.platform === 'darwin' ? 'dylib' : 'so'
    const abi = { linux: 'gnu', darwin: '' }[process.platform] ?? ''
    try { fs.copyFileSync(path.join(target, `debug/libemerald_contracts_napi.${ext}`), path.join(dir, `${name}.${process.platform}-${process.arch}${abi && `-${abi}`}.node`)) } catch { return 'the Node bindings did not build' }
  }
  return null
}

/** The Python recommender of older commits, started by a script of its name. */
async function recommender() {
  if (!parts.includes('services') || !has('recommender/app/main.py') || has('crates/recommender/Cargo.toml')) return
  // What the commit asks for, but for the embedding model only its jobs load.
  const toml = has('recommender/pyproject.toml') ? fs.readFileSync(path.join(tree, 'recommender/pyproject.toml'), 'utf8') : ''
  const wants = [...(toml.match(/^dependencies\s*=\s*\[([\s\S]*?)\n\]/m)?.[1] ?? '').matchAll(/"([^"]+)"/g)].map((m) => m[1]).filter((d) => !/^(sentence-transformers|torch|emerald)/.test(d))
  if (!wants.length) return skip('the Python recommender', 'its dependencies could not be read')
  const venv = path.join(cache, `python-${crypto.createHash('sha256').update(wants.join()).digest('hex').slice(0, 12)}`)
  const py = path.join(venv, 'bin/python')
  if (!fs.existsSync(path.join(venv, 'ok'))) {
    say('installing the Python service')
    let r = await run('python3', ['-m', 'venv', venv], { log: 'python' })
    if (r.code === 0) r = await run(py, ['-m', 'pip', 'install', '-q', ...wants], { log: 'python' })
    if (r.code !== 0) return skip('the Python recommender', `its packages did not install: ${tail(r)}`)
    fs.writeFileSync(path.join(venv, 'ok'), '')
  }
  const lib = path.join(out, 'pylib')
  fs.mkdirSync(lib, { recursive: true })
  if (has('crates/emerald-contracts-pyo3/Cargo.toml')) {
    const r = await run('cargo', ['build', '-p', 'emerald-contracts-pyo3'], { log: 'cargo-pyo3' })
    const so = path.join(target, 'debug/libemerald_contracts.so')
    if (r.code !== 0 || !fs.existsSync(so)) return skip('the Python recommender', `its bindings did not build: ${tail(r)}`)
    fs.copyFileSync(so, path.join(lib, 'emerald_contracts.abi3.so'))
  }
  fs.writeFileSync(path.join(bins, 'recommender'), `#!/bin/sh\ncd '${tree}/recommender' && PYTHONPATH='${lib}' PYTHONDONTWRITEBYTECODE=1 exec '${py}' -m uvicorn app.main:app --host 127.0.0.1 --port "$RECOMMENDER_PORT"\n`)
  fs.chmodSync(path.join(bins, 'recommender'), 0o755)
}

// ── the parts ───────────────────────────────────────────────────────────────

const tsx = `file://${tree}/node_modules/tsx/dist/loader.mjs`
const script = (name, args, log, limit = 240) => run('node', ['--no-warnings', '--import', tsx, path.join(here, name), ...args], { log, limit, env: { TMPDIR: tmp } })
const tmp = path.join(out, 'tmp')
fs.rmSync(tmp, { recursive: true, force: true })
fs.mkdirSync(tmp, { recursive: true })
const matrixFile = path.join(out, 'node-permissions.json')

async function nodePermissions(why) {
  if (!node) return fs.writeFileSync(`${matrixFile}.done`, '')
  let r = null
  if (!why) {
    r = await script('matrix.mjs', [tree, matrixFile], 'node-permissions', 400)
    if (!read(matrixFile)) why = `it did not finish: ${tail(r)}`
  }
  fs.writeFileSync(`${matrixFile}.done`, '')
  if (why) return skip('permissions, Node gateway', why)
  say('Node permissions done')
}

/** The stories of promises.mjs, in four households: one as it is deployed,
 *  one behind no trusted proxy and with small allowances, one whose Radarr and
 *  Sonarr are down, and a new one nobody owns yet. */
async function promises(kind, env = {}) {
  const phases = await Promise.all(['main', 'strict', 'outage', 'unclaimed'].map(async (phase) => {
    const f = path.join(out, `promises-${kind}-${phase}.json`)
    const args = [tree, f, kind, phase]
    const log = `promises-${kind}-${phase}`
    const r = kind === 'node' ? await script('promises.mjs', args, log)
      : await run('node', ['--no-warnings', path.join(here, 'promises.mjs'), ...args], { log, limit: 240, env: { TMPDIR: tmp, ...env } })
    const j = read(f)
    if (!j) skip(`promises (${phase}), ${kind === 'node' ? 'Node' : 'Rust'} gateway`, `it did not finish: ${tail(r)}`)
    return j
  }))
  const f = path.join(out, `promises-${kind}-settings.json`)
  const r = await run('node', ['--no-warnings', path.join(here, 'settings.mjs'), tree, f, kind, ...(kind === 'node' ? ['--import', tsx] : [])], { log: `promises-${kind}-settings`, limit: 300, env: { TMPDIR: tmp, ...env } })
  if (read(f)) phases.push(read(f))
  else skip(`settings, ${kind === 'node' ? 'Node' : 'Rust'} gateway`, `it did not finish: ${tail(r)}`)
  say(`${kind === 'node' ? 'Node' : 'Rust'} promises done`)
  const got = phases.filter(Boolean)
  return got.length ? { gateway: kind, findings: got.flatMap((x) => x.findings), asked: got.flatMap((x) => x.asked), not_asked: got.flatMap((x) => x.not_asked) } : null
}

/** The Rust gateway's own router, served on loopback for the stories. */
async function rustPromises() {
  const file = path.join(tree, 'crates/gateway/tests/security_promises.rs')
  const build = () => run('cargo', ['test', '-p', 'gateway', '--test', 'security_promises', '--no-run'], { log: 'cargo-promises' })
  let r = await build()
  for (let i = 0; r.code !== 0 && process.env.SUITE_OVERLAID === '1' && i < 6; i++) {
    // Each seam is one line; what this commit does not have goes.
    const at = new Set([...r.text.matchAll(/--> .*?security_promises\.rs:(\d+)/g)].map((m) => Number(m[1])))
    const lines = fs.readFileSync(file, 'utf8').split('\n')
    const cut = [...at].filter((n) => /^ {4}[cs]\./.test(lines[n - 1] ?? ''))
    if (!cut.length) break
    report.notes.push(`Rust promises: this commit has no seam for ${cut.map((n) => lines[n - 1].trim().split(' ')[0]).join(', ')}`)
    fs.writeFileSync(file, lines.filter((_, n) => !cut.includes(n + 1)).join('\n'))
    r = await build()
  }
  const bin = r.text.match(/Executable .*?security_promises\.rs \(([^)]+)\)/)?.[1]
  if (r.code !== 0 || !bin) { skip('promises, Rust gateway', `its server does not build here: ${tail(r)}`); return null }
  return promises('rust', { SUITE_GATEWAY: path.resolve(tree, bin) })
}

async function nodeOutbound(why) {
  if (!node) return []
  if (why) { skip('outbound requests of the Node gateway, by behaviour', why); return [] }
  const pass = async (name, file) => {
    const f = path.join(out, `node-outbound-${file}.json`)
    const r = await script('outbound.mjs', [tree, f, name], `node-outbound-${file}`, 120)
    const j = read(f)
    if (!j) skip(`outbound pass "${name}"`, tail(r))
    return j
  }
  const passes = (await Promise.all([pass('sites', 'sites'), pass('redirect', 'redirect')])).concat(await Promise.all([pass('answer', 'answer'), pass('input', 'input')])).filter(Boolean)
  // Third parties only reached once another has answered normally.
  const asked = new Set(passes.flatMap((p) => p.sites.filter((s) => s.asked).map((s) => `${s.site}|${s.host}|${s.caller}`)))
  const left = new Set()
  for (const s of passes.flatMap((p) => p.sites)) {
    if (!s.operator && !s.spawn && s.host && !/^(127\.|\[)/.test(s.host) && !asked.has(`${s.site}|${s.host}|${s.caller}`)) left.add(s.paths[0])
  }
  const more = [...left].slice(0, 6)
  for (let i = 0; i < more.length; i += 3) passes.push(...(await Promise.all(more.slice(i, i + 3).map((p, k) => pass(`redirect:${p}`, `redirect-${i + k}`)))).filter(Boolean))
  say('Node outbound done')
  return passes
}

async function sidecars() {
  if (!parts.includes('services')) return null
  const f = path.join(out, 'services.json')
  if (process.platform !== 'linux') { skip('services, by behaviour', 'needs Linux (a preloaded library keeps them off the network)'); return null }
  if (child.spawnSync('cc', ['--version']).status !== 0) { skip('services, by behaviour', 'needs a C compiler'); return null }
  if (!fs.readdirSync(bins).length) { skip('services, by behaviour', 'none of them was built'); return null }
  const r = await run('node', ['--no-warnings', path.join(here, 'sidecars.mjs'), tree, bins, matrixFile, f], { log: 'services', limit: 900, env: { TMPDIR: tmp } })
  const j = read(f)
  if (!j) skip('services, by behaviour', `it did not finish: ${tail(r)}`)
  say('services done')
  return j
}

async function rustPermissions() {
  if (!gateway) return null
  const dir = path.join(out, 'rust-matrix')
  fs.mkdirSync(dir, { recursive: true })
  const env = { SECURITY_MATRIX_REPORT: '1', SECURITY_MATRIX_OUT: dir, SECURITY_MATRIX_BINS: bins }
  const suite = path.join(tree, 'crates/gateway/tests/security_matrix')
  const test = (more, log) => run('cargo', ['test', '-p', 'gateway', '--test', 'security_matrix', ...more], { env, log })
  say('building the Rust matrix')
  let r = await test(['--no-run'], 'cargo-matrix')
  // Older commits lack what the suite is written against. overlay.mjs swaps
  // in the fallbacks the compiler's complaints call for.
  if (r.code !== 0 && process.env.SUITE_OVERLAID === '1') {
    const { adapt } = await import('./overlay.mjs')
    for (let i = 0; r.code !== 0 && i < 6; i++) {
      const did = adapt(tree, suite, r.text)
      if (!did) break
      report.notes.push(`Rust matrix: ${did}`)
      r = await test(['--no-run'], 'cargo-matrix')
    }
  }
  if (r.code !== 0) return skip('permissions, Rust gateway', `the suite does not build here: ${tail(r)}`)
  r = await test(['--', '--nocapture'], 'rust-matrix')
  const summary = read(path.join(dir, 'summary.json'))
  if (r.code !== 0 || !summary) return skip('permissions, Rust gateway', `the suite did not finish: ${tail(r)}`)
  say('Rust permissions done')
  for (const m of r.text.matchAll(/^UNREADABLE (.*)$/gm)) skip('part of the route inventory', m[1])
  return { summary, failures: read(path.join(dir, 'failures.json')) ?? [] }
}

const installed = modules()
const built = services().then(async (no) => { await recommender(); return no })
const [noModules, noServices] = await Promise.all([installed, built])
const why = noModules ?? (node && noServices) ?? null
const rust = rustPermissions().then(async (m) => [m, gateway ? await rustPromises() : null])
const [, passes, svc, nodeKept] = await Promise.all([nodePermissions(why), nodeOutbound(why), sidecars(), node && !why ? promises('node') : null])
const [matrix, rustKept] = await rust

// ── one report ──────────────────────────────────────────────────────────────

const add = (f) => report.findings.push(f)
const both = node && gateway
const nodeSide = read(matrixFile)
if (nodeSide) {
  report.parts.node_permissions = { routes: nodeSide.routes, rows: nodeSide.rows, requests: nodeSide.requests, callers: nodeSide.callers }
  report.absent = nodeSide.absent
  for (const f of nodeSide.findings) (f.kind === 'no-policy' ? report.no_policy : report.findings).push({ ...f, gateway: 'node' })
  report.unproven.push(...nodeSide.unproven)
  for (const n of nodeSide.not_run) skip(`permissions, Node gateway: ${n.what}`, n.why)
  report.notes.push(...nodeSide.notes)
}
if (matrix) {
  report.parts.rust_permissions = matrix.summary
  const group = new Map()
  for (const c of matrix.failures) {
    // One hole per route and way of being wrong, not one per cell.
    const how = c.got.replace(/^\d+(, ran .*)?/, (m) => m.replace(/ \(its handler answered \d+\)/g, ''))
    const k = `${c.route}|${c.check ?? ''}|${how}|${c.caller}`
    const g = group.get(k) ?? { part: 'permissions', kind: c.check ?? 'cell', gateway: 'rust', where: `${c.route}${c.source ? ` (${c.source})` : ''}`, what: `expected ${c.expected}, got ${how}`, callers: [], spellings: [], proof: 'behaviour' }
    g.callers = [c.caller]
    if (!g.spellings.includes(c.spelling)) g.spellings.push(c.spelling)
    group.set(k, g)
  }
  report.findings.push(...byCallers([...group.values()]))
  for (const r of matrix.summary.routes_without_policy) report.no_policy.push({ part: 'permissions', kind: 'no-policy', gateway: 'rust', where: r, what: "today's policy has no such route", callers: [], spellings: [], proof: 'behaviour' })
  report.absent ??= matrix.summary.policy_rows_absent_here
  if (!matrix.summary.sidecars_in_process) skip('permissions, Rust gateway: cells the services decide', 'not every service could be built at this commit, so stand-ins that refuse nothing took their place')
}
for (const p of [nodeKept, rustKept]) if (p) {
  const name = p.gateway === 'node' ? 'Node' : 'Rust'
  report.parts[`${p.gateway}_promises`] = { asked: p.asked, not_asked: p.not_asked }
  report.findings.push(...p.findings.map((f) => ({ ...f, gateway: p.gateway })))
  if (p.not_asked.length) report.notes.push(`${name} gateway: ${p.not_asked.length} promises could not be asked about: ${p.not_asked.map((n) => `${n.promise} (${n.why})`).join('; ')}`)
}
if (!node && !gateway) skip('permissions', 'this commit has neither server/app.ts nor crates/gateway')

const routeKey = (w) => w.replace(/^(edge|media-core|transcoder|iptv) /, '').replace(/ \(.*$/, '')
if (svc) {
  report.parts.services = svc.covered
  for (const n of svc.not_run) skip(n.what, n.why)
  report.unproven.push(...svc.unproven)
  const passed = new Set(report.findings.filter((f) => f.part === 'permissions').map((f) => routeKey(f.where)))
  for (const f of svc.findings) if (f.part === 'permissions') passed.add(routeKey(f.where))
  const judged = nodeSide || matrix?.summary.sidecars_in_process
  const already = new Set(report.findings.filter((x) => x.part === 'permissions' && x.gateway === 'node' && x.kind === 'reached').map((x) => routeKey(x.where)))
  for (const f of svc.findings) {
    if (f.kind === 'no-policy') { if (!report.no_policy.some((x) => routeKey(x.where).endsWith(routeKey(f.where)))) report.no_policy.push(f) }
    else if (f.part === 'permissions') {
      if (!already.has(f.where)) add({ ...f, gateway: 'node' })
    } else if (f.kind === 'privilege' && judged) {
      // The service does not check, so all rests on the gateway. Where the
      // gateway lets it through, the permission finding above says so.
      report.notes.push(`${routeKey(f.where)}: ${passed.has(routeKey(f.where)) ? 'the service itself does not refuse a member either' : 'only the gateway stops a member; the service itself does not'}`)
    } else add(f)
  }
}

const ts = nodeSites(tree, passes)
const rs = rustSites(tree, svc?.driven ?? [])
const py = pythonSites(tree)
const sites = [...(ts?.sites ?? []), ...(rs?.sites ?? []), ...py.sites]
for (const x of [ts, rs, py]) for (const f of x?.findings ?? []) add(f)
if (ts?.unused.length) report.notes.push(`nothing calls ${ts.unused.join(', ')} at this commit, so its gaps are not counted`)
else if (ts && !ts.guards && passes.length) report.notes.push('the Node gateway has no address guard at this commit: the address table had nothing to run against')
for (const f of compose(tree)) add(f)
// Turning away someone today's policy lets in is a promise broken, not a hole.
const strict = (f) => f.kind === 'refused' || (f.gateway === 'rust' && /^expected 2\d\d.*, got 40[13]$/.test(f.what))
report.stricter = report.findings.filter(strict)
report.findings = report.findings.filter((f) => !strict(f))
const count = (v) => sites.filter((s) => s.verdict === v).length
report.parts.outbound = { sites: sites.length, open: count('open'), checked: count('checked'), operator: count('operator'), wrapper: count('wrapper'), unjudged: count('unjudged'),
  by_behaviour: sites.filter((s) => s.proof === 'behaviour').length, passes: passes.map((p) => p.pass) }
fs.writeFileSync(path.join(out, 'sites.json'), JSON.stringify(sites, null, 1))
for (const s of sites.filter((x) => x.verdict === 'unjudged')) report.unproven.push({ where: `${s.at} ${s.fn}`, why: s.what, callers: [] })

// One cause behind many routes (an origin check gone, say) is one finding.
const causes = new Map()
for (const f of report.findings) if (f.part === 'permissions') {
  const k = `${f.gateway}|${f.kind}|${f.what.replace(/\d{3}|\{[^}]*\}/g, '')}|${[...f.callers].sort()}|${[...f.spellings].sort()}`
  causes.set(k, [...(causes.get(k) ?? []), f])
}
for (const fs of causes.values()) if (fs.length >= 8) {
  const merged = { ...fs[0], where: `${fs.length} routes: ${fs.map((f) => f.where.replace(/ \([^)]*\)$/, '')).join(', ')}`, callers: [...new Set(fs.flatMap((f) => f.callers))], spellings: [...new Set(fs.flatMap((f) => f.spellings))] }
  report.findings = [merged, ...report.findings.filter((f) => !fs.includes(f))]
}

report.seconds = Math.round((Date.now() - t0) / 1000)
const rank = { permissions: 0, sidecars: 1, outbound: 2 }
report.findings.sort((a, b) => rank[a.part] - rank[b.part] || a.where.localeCompare(b.where))
const nothing = !nodeSide && !matrix && !svc && !nodeKept && !rustKept
const line = (f) => ['FINDING', f.part + (both && f.gateway ? `/${f.gateway}` : ''), f.where, [f.what, f.callers?.length ? `callers: ${f.callers.join(', ')}` : '', f.spellings?.some((s) => s !== 'plain') ? `spelled: ${f.spellings.join(', ')}` : ''].filter(Boolean).join('; '), f.proof].join(' | ')
const lines = [...new Set(report.findings.map(line))]
report.counts = { findings: lines.length, no_policy: report.no_policy.length, stricter: report.stricter.length, unproven: report.unproven.length, not_run: report.not_run.length }
const text = [
  `security-suite: ${label}`, ...lines,
  ...report.no_policy.map((f) => `NO POLICY | ${f.where} | ${f.what}`),
  ...report.stricter.map((f) => `STRICTER | ${f.where} | ${f.what} (${f.callers.join(', ')})`),
  ...report.unproven.map((u) => `UNPROVEN | ${u.where} | ${u.why}${u.callers?.length ? ` (${u.callers.join(', ')})` : ''}`),
  ...report.notes.map((n) => `NOTE | ${n}`),
  ...report.not_run.map((n) => `NOT RUN | ${n.what} | ${n.why}`),
  `${report.absent?.length ?? 0} policy rows name routes this commit does not have (summary.json lists them)`,
  `${lines.length} findings, ${report.no_policy.length} routes without a policy, ${report.stricter.length} stricter than today, ${report.unproven.length} unproven, ${report.not_run.length} not run; ${report.seconds} s; ${out}`,
].join('\n')
fs.writeFileSync(path.join(out, 'findings.txt'), `${text}\n`)
fs.writeFileSync(path.join(out, 'summary.json'), `${JSON.stringify(report, null, 1)}\n`)
fs.rmSync(tmp, { recursive: true, force: true })
for (const d of [bins, path.join(out, 'pylib')]) fs.rmSync(d, { recursive: true, force: true })
console.log(text)
process.exit(nothing ? 2 : lines.length || report.no_policy.length ? 1 : 0)
