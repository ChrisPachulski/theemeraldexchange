// Shared helpers for the contract tools: route tables, path templates and
// the docs/API.md table parser. Plain Node ESM, no dependencies.
import { readFileSync, existsSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

export const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
export const readJson = (rel) => JSON.parse(readFileSync(join(ROOT, rel), 'utf8'))
export const exists = (rel) => existsSync(join(ROOT, rel))

/** `{name}` / `:name` / `{*rest}` collapse to `{}` / `{*}` so tables written
 *  with different parameter names compare equal. */
export function normalizePath(path) {
  return path
    .split('?')[0]
    .split('/')
    .map((seg) => {
      if (/^\{\*.*\}$/.test(seg) || seg === '*') return '{*}'
      if (/^\{.*\}$/.test(seg) || /^:/.test(seg)) return '{}'
      // `:streamId.ts`-style segments (a param with a literal suffix) and
      // axum's `{file}` for the same thing.
      if (/:[A-Za-z]/.test(seg)) return '{}'
      return seg
    })
    .join('/')
}

export const key = (method, path) => `${method.toUpperCase()} ${normalizePath(path)}`

/** (METHOD, path) pairs of a walked route table; ANY is a method fallback. */
export function pairs(routes) {
  const out = []
  for (const r of routes) {
    for (const m of r.methods) out.push([m, r.path])
    if (r.fallback) out.push(['ANY', r.path])
  }
  return out
}

/** Does a concrete request path match a route template? */
export function matchTemplate(template, path) {
  const t = template.split('/')
  const p = path.split('?')[0].split('/')
  for (let i = 0; i < t.length; i++) {
    if (/^\{\*.*\}$/.test(t[i])) return p.length > i && p.slice(i).join('/') !== ''
    if (i >= p.length) return false
    if (/^\{.*\}$/.test(t[i])) {
      if (p[i] === '') return false
      continue
    }
    if (t[i] !== p[i]) return false
  }
  return t.length === p.length
}

/** Fewer params and no wildcard win, as in axum's matchit. */
export function specificity(template) {
  const segs = template.split('/')
  const wild = segs.some((s) => /^\{\*/.test(s)) ? 1 : 0
  const params = segs.filter((s) => /^\{[^*]/.test(s)).length
  return wild * 1000 + params * 10 - segs.length
}

/** Rows of docs/API.md's `| Method | Path | Auth | Purpose |` tables. */
export function parseApiDoc(markdown) {
  const rows = []
  let section = ''
  for (const line of markdown.split('\n')) {
    const h = line.match(/^## (.*)$/)
    if (h) section = h[1].trim()
    const m = line.match(/^\|\s*([A-Z]+)\s*\|\s*`([^`]+)`([^|]*)\|\s*([^|]*)\|/)
    if (!m) continue
    const [, method, rawPath, extra, auth] = m
    if (!/^(GET|POST|PUT|PATCH|DELETE|ALL|HEAD)$/.test(method)) continue
    rows.push({
      section,
      method: method === 'ALL' ? 'ANY' : method,
      path: rawPath.split('?')[0],
      rawPath: rawPath + extra.trimEnd(),
      auth: auth.trim(),
    })
  }
  return rows
}

/** The docs' prose access column reduced to the contract's auth classes. */
export function docAuthClass(text) {
  const t = text.toLowerCase()
  if (/^same$/.test(t)) return 'session'
  const token = /stream token|playlist token/.test(t)
  if (token && /or session/.test(t)) return 'stream-token-or-session'
  if (token && /session elsewhere/.test(t)) return 'stream-token-or-session'
  if (token) return 'stream-token'
  if (/shared secret/.test(t)) return 'shared-secret'
  if (/^admin\b/.test(t)) return 'admin'
  if (/^public/.test(t)) return 'public'
  if (/^session/.test(t)) return 'session'
  return 'unknown'
}
