// The sidecars' routes, read from their source at any commit: every `.route(`
// under its `.nest(` prefix, and the route tables of newer commits. The
// JavaScript twin of crates/gateway/tests/security_matrix/inventory.rs.
import fs from 'node:fs'
import path from 'node:path'

const METHODS = ['get', 'post', 'put', 'delete', 'patch', 'head', 'options', 'any']
export const SIDECARS = { 'media-core': 'MEDIA_ROUTES', transcoder: 'TRANSCODE_ROUTES', iptv: 'IPTV_ROUTES' }

export function walk(dir, ext, out = []) {
  let entries = []
  try { entries = fs.readdirSync(dir, { withFileTypes: true }) } catch { return out }
  for (const e of entries) {
    const p = path.join(dir, e.name)
    if (e.isDirectory()) {
      if (!['node_modules', 'target', 'dist', '.git'].includes(e.name)) walk(p, ext, out)
    } else if (ext.some((x) => e.name.endsWith(x))) out.push(p)
  }
  return out
}

export const isRustTest = (p) => /\/(tests|testsupport)\//.test(p) ||
  /(^|\/)(tests|testutil|testsupport|testpanel|fake|test_seams)\.rs$|goldens\.rs$|_tests?\.rs$/.test(p)

/** Source up to its first inline `#[cfg(test)] mod x {`. */
export function production(text) {
  const m = text.match(/#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{/)
  return m ? text.slice(0, m.index) : text
}

/** The text up to the bracket closing one already open. */
export function balanced(s, open = '(', close = ')') {
  let depth = 1
  for (let i = 0; i < s.length; i++) {
    if (s[i] === '"') {
      for (i++; i < s.length && s[i] !== '"'; i++) if (s[i] === '\\') i++
    } else if (s[i] === open) depth++
    else if (s[i] === close && --depth === 0) return s.slice(0, i)
  }
  return null
}

function topCalls(s) {
  const out = []
  let depth = 0
  let ident = ''
  for (const c of s) {
    if (c === '(') { if (!depth && ident) out.push(ident); ident = ''; depth++ }
    else if (c === ')') depth--
    else if (!depth) ident = /\w/.test(c) ? ident + c : ''
  }
  return out
}

export const lineOf = (text, at) => text.slice(0, at).split('\n').length

export function sidecarRoutes(root, name) {
  const out = []
  const problems = []
  const add = (method, p, file, line) => {
    if (!out.some((r) => r.method === method && r.path === p)) out.push({ surface: name, method, path: p, file, line })
  }
  try {
    const file = 'crates/emerald-contracts/src/routes.rs'
    const text = production(fs.readFileSync(path.join(root, file), 'utf8'))
    const at = text.indexOf(`, ${SIDECARS[name]} {`)
    if (at >= 0) {
      const lines = text.slice(at).split('\n').slice(1)
      for (const [i, l] of lines.entries()) {
        if (l.trim().startsWith('}')) break
        const m = l.match(/=\s*(\w+)\s+"([^"]+)"/)
        if (m) add(m[1].toUpperCase(), m[2], file, lineOf(text, at) + 1 + i)
      }
    }
  } catch { /* older commits have no table */ }
  for (const f of walk(path.join(root, 'crates', name, 'src'), ['.rs'])) {
    if (isRustTest(f)) continue
    const text = production(fs.readFileSync(f, 'utf8'))
    if (!text.includes('.route(')) continue
    const rel = path.relative(root, f)
    const alias = Object.fromEntries([...text.matchAll(/let (\w+) = \|\|\s*(\w+)\(/g)].map((m) => [m[1], m[2]]))
    const nest = text.match(/\.nest\(\s*"([^"]+)"/)
    const from = nest ? text.lastIndexOf('Router::new()', nest.index) : -1
    const to = nest ? text.indexOf(';', nest.index) : -1
    for (const m of text.matchAll(/\.route\(/g)) {
      const args = balanced(text.slice(m.index + 7))
      const line = lineOf(text, m.index)
      const lit = args?.match(/^\s*"([^"]+)"\s*,/)
      if (!lit) {
        if (!args?.trim().startsWith('r.path')) problems.push(`${rel}:${line}: route path is not a literal`)
        continue
      }
      const inChain = nest && m.index > from && m.index < to
      const p = nest && !inChain ? nest[1] + lit[1] : lit[1]
      const names = topCalls(args.slice(lit[0].length)).map((n) => alias[n] ?? n)
      for (const n of names) {
        if (METHODS.includes(n)) add(n.toUpperCase(), p, rel, line)
        else if (n !== 'layer' && n !== 'route_layer' && n !== 'fallback') problems.push(`${rel}:${line}: unknown method builder ${n}`)
      }
    }
  }
  return { routes: out, problems }
}
