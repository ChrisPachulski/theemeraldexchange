// Usage: node contract/tools/swift-drift.mjs <EmeraldRequestBuilder.swift> contract/openapi.json
// The Swift client lives in its own repository, so CI here does not run this.
// Static drift of the Apple client's request table against contract/openapi.json.
import fs from 'fs'
const [src, contract] = process.argv.slice(2)
const t = fs.readFileSync(src, 'utf8')
const block = (name) => { const i = t.indexOf(name); let d = 0; for (let j = t.indexOf('{', i); ; j++) { if (t[j] === '{') d++; if (t[j] === '}' && --d === 0) return t.slice(i, j) } }
const cases = (b) => { const out = []; const re = /\n {8}(case|default)\b/g; const at = [...b.matchAll(re)].map((m) => m.index)
  at.forEach((a, k) => { const c = b.slice(a, at[k + 1]); let d = 0, q = false, e = 0; for (; e < c.length; e++) { const h = c[e]; if (h === '"') q = !q; if (q) continue; if (h === '(') d++; if (h === ')') d--; if (h === ':' && d === 0) break }
    out.push([[...c.slice(0, e).matchAll(/\.(\w+)/g)].map((x) => x[1]), c.slice(e + 1)]) }); return out }
const method = {}, auth = {}
for (const [n, b] of cases(block('var method: String'))) for (const x of n) method[x] = b.match(/"([A-Z]+)"/)[1]
const noAuth = new Set(cases(block('var requiresAuth: Bool')).filter(([, b]) => b.includes('false')).flatMap(([n]) => n))
const o = JSON.parse(fs.readFileSync(contract)), ops = []
for (const [p, v] of Object.entries(o.paths)) for (const [m, op] of Object.entries(v)) ops.push({ m: m.toUpperCase(), seg: p.split('/').map((s) => (s.startsWith('{') ? null : s)), p, op })
const find = (m, path) => { const s = path.split('/'); return ops.filter((x) => (!m || x.m === m) && x.seg.length === s.length && x.seg.every((a, i) => a === null || a === s[i] || s[i].includes('*'))) }
let total = 0; const bad = [], authBad = [], seen = new Set(), noPath = []
for (const [names, body] of cases(block('var path: String'))) for (const n of names) {
  seen.add(n)
  const paths = [...body.matchAll(/"(\/api\/(?:\\\((?:[^()]|\([^()]*\))*\)|[^"])*)"/g)].map((m) => m[1].replace(/\\\((?:[^()]|\([^()]*\))*\)/g, '*'))
  if (!paths.length) noPath.push(n + ': ' + body.trim().slice(0, 120))
  for (const p of paths) { total++
    const hit = find(method[n], p)
    if (!hit.length) bad.push(`${n} ${method[n]} ${p}` + (find(null, p).length ? ' (route exists, other method)' : ' (no such route)'))
    else if (noAuth.has(n) && hit.every((h) => h.op.security?.length)) authBad.push(`${n} ${method[n]} ${p}`) } }
console.log({ endpoints: Object.keys(method).length, withPath: seen.size, requestsChecked: total, notInContract: bad, sentWithoutTokenToProtectedRoute: authBad, unparsed: noPath, noPathCase: Object.keys(method).filter((n) => !seen.has(n)) })
