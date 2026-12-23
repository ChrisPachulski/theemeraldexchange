// What a call is really given, read from the source: the option that decides,
// followed through named objects, spreads, wrappers and helpers to its value.
// A site is judged by that value, whatever the code around it is called.
import { balanced } from './inventory.mjs'

const NAME = /^[A-Za-z_$][\w$]*$/
const FN = (n) => new RegExp(`(?:function\\*?\\s+${n}\\s*(?:<[^>(]*>)?\\(|(?:const|let|var)\\s+${n}\\s*(?::[^=\\n]+)?=\\s*(?:async\\s*)?(?:function\\s*)?\\()`)

/** `s` cut at its top-level commas. */
export function split(s) {
  const out = []
  let depth = 0
  let from = 0
  let quote = ''
  for (let i = 0; i < s.length; i++) {
    const c = s[i]
    if (quote) { if (c === '\\') i++; else if (c === quote) quote = '' } else if ('"\'`'.includes(c)) quote = c
    else if ('([{'.includes(c)) depth++
    else if (')]}'.includes(c)) depth--
    else if (c === ',' && depth === 0) { out.push(s.slice(from, i).trim()); from = i + 1 }
  }
  out.push(s.slice(from).trim())
  return out.filter(Boolean)
}

/** Where `name` is given its value, nearest above `at`: the expression. */
export function defined(text, name, at = text.length) {
  let best = null
  for (const m of text.matchAll(new RegExp(`(?:const|let|var)\\s+${name.replace(/\$/g, '\\$')}\\s*(?::[^=]+?)?=(?![=>])\\s*`, 'g'))) if (!best || m.index < at) best = m
  if (!best) return null
  const from = best.index + best[0].length
  let depth = 0
  let quote = ''
  for (let i = from; i < text.length; i++) {
    const c = text[i]
    if (quote) { if (c === '\\') i++; else if (c === quote) quote = '' } else if ('"\'`'.includes(c)) quote = c
    else if ('([{'.includes(c)) depth++
    else if (')]}'.includes(c)) { if (depth-- === 0) return text.slice(from, i) } else if (depth === 0 && (c === ';' || (c === '\n' && !/^\s*[.?:&|+]/.test(text.slice(i + 1)) && !/[=?:&|+({[,]\s*$/.test(text.slice(from, i))))) return text.slice(from, i).trim()
  }
  return text.slice(from)
}

/** A named function's parameters and body. */
export function fnOf(text, name) {
  const m = NAME.test(name) && text.match(FN(name.replace(/\$/g, '\\$')))
  if (!m) return null
  const open = m.index + m[0].length
  const params = balanced(text.slice(open))
  if (params === null) return null
  const rest = text.slice(open + params.length + 1)
  const short = rest.match(/^\s*(?::[^=]*)?=>\s*(?=[^\s{])/)
  if (short) return { params: split(params).map((p) => p.match(/^[\w$]+/)?.[0] ?? '{}'), body: defined(`const it = ${rest.slice(short[0].length)}`, 'it') ?? '', from: open + params.length + 1 + short[0].length }
  const brace = rest.match(/^[^;{]*?(?:=>\s*)?\{/)
  // A return type may hold braces of its own; the body is what follows them.
  let at = open + params.length + 1 + (brace ? brace[0].length : 0)
  let body = brace ? balanced(text.slice(at), '{', '}') : rest.split('\n')[0]
  for (let i = 0; brace && body !== null && i < 3 && /^\s*(?:>\s*)?(?:\|[^{]*)?\{/.test(text.slice(at + body.length + 1)); i++) { at = text.indexOf('{', at + body.length + 1) + 1; body = balanced(text.slice(at), '{', '}') }
  return { params: split(params).map((p) => p.replace(/^\.\.\./, '').match(/^[\w$]+/)?.[0] ?? '{}'), body: body ?? '', from: at }
}

/** The properties an options expression ends up with, in order:
 *  [name, value] pairs, and ['...', expression] for a spread not followed. */
function props(expr, scope, depth = 0) {
  expr = expr?.trim().replace(/\s+as\s+[\w<>[\].' |]+$/, '').replace(/^\((.*)\)$/s, '$1').trim() ?? ''
  if (depth > 5 || !expr) return []
  if (expr[0] === '{') {
    return split(balanced(expr.slice(1), '{', '}') ?? '').flatMap((p) => {
      if (p.startsWith('...')) { const inner = p.slice(3).trim(); const got = props(inner, scope, depth + 1); return got.length ? got : [['...', inner]] }
      const m = p.match(/^['"]?([\w$-]+)['"]?\s*(?::\s*([\s\S]*))?$/)
      return m ? [[m[1], m[2] ?? m[1]]] : /^(?:async\s+)?[\w$]+\s*\(/.test(p) ? [[p.match(/([\w$]+)\s*\(/)[1], p]] : []
    })
  }
  if (NAME.test(expr)) {
    const def = scope.param?.(expr) ? null : defined(scope.text, expr, scope.at) ?? scope.other?.(expr)
    const own = def ? props(def, scope, depth + 1) : [['...', expr]]
    // Set afterwards: `init.redirect = 'manual'`.
    for (const m of scope.near.matchAll(new RegExp(`\\b${expr}\\.([\\w$]+)\\s*=(?!=)\\s*([^\\n;]+)`, 'g'))) own.push([m[1], m[2]])
    return own
  }
  if (/^Object\.assign\(/.test(expr)) return split(balanced(expr.slice(14)) ?? '').flatMap((e) => props(e, scope, depth + 1))
  // A helper that makes the options.
  const call = expr.match(/^(?:await\s+)?([A-Za-z_$][\w$]*)\(/)
  const f = call && (fnOf(scope.text, call[1]) ?? scope.fn?.(call[1]))
  const made = f && (f.body.match(/return\s+([\s\S]+)$/)?.[1] ?? (/^\s*\(?\{/.test(f.body) ? f.body : null))
  return made ? props(made.trim().startsWith('{') ? made.trim() : made, scope, depth + 1) : [['...', expr]]
}

/** Whether every value an expression can take satisfies `good`. */
function always(expr, scope, good, depth = 0) {
  expr = expr.trim().replace(/\s+as\s+(const|[\w'"| ]+)$/, '')
  const lit = expr.match(/^['"`]([^'"`]*)['"`]$/)
  if (lit) return good(lit[1])
  const tern = expr.match(/^[^?]+\?(?![.?])([\s\S]+?):([\s\S]+)$/)
  if (tern) return always(tern[1], scope, good, depth + 1) && always(tern[2], scope, good, depth + 1)
  const alt = expr.match(/^[\s\S]+?\?\?([\s\S]+)$/)
  if (alt) return always(alt[1], scope, good, depth + 1) && null
  if (NAME.test(expr) && depth < 4) { const d = defined(scope.text, expr, scope.at) ?? scope.other?.(expr); if (d) return always(d, scope, good, depth + 1) }
  return null
}

/**
 * What decides whether a fetch follows a redirect by itself:
 *  'never'   it is told not to
 *  'follows' it is left to, or told to
 *  { param } its caller decides, through that parameter
 */
export function redirectOf(init, scope, otherwise = 'follows') {
  if (!init) return otherwise
  let said = otherwise
  for (const [k, v] of props(init, scope)) {
    const asked = k === 'redirect' && v.match(/^(\w+)\??\.redirect\s*(?:\?\?|\|\|)\s*([\s\S]+)$/)
    if (asked && scope.param?.(asked[1])) said = { param: asked[1], otherwise: always(asked[2], scope, (x) => x !== 'follow') ? 'never' : 'follows' }
    else if (k === 'redirect') said = always(v, scope, (x) => x === 'manual' || x === 'error') ? 'never' : 'follows'
    else if (k === '...' && NAME.test(v) && scope.param?.(v)) said = { param: v, otherwise: said }
  }
  return said
}
export const option = (init, name, scope) => props(init, scope).filter(([k]) => k === name).pop()?.[1] ?? null

/** `expr` with every name in it that this file defines, defined. */
export function unfolded(expr, scope, depth = 3) {
  const seen = new Set()
  let out = expr
  let look = expr
  for (let i = 0; i < depth; i++) {
    const more = []
    for (const [n] of look.matchAll(/(?<![\w$.'"])[A-Za-z_$][\w$]*(?!\s*:)/g)) {
      if (seen.has(n)) continue
      seen.add(n)
      const d = fnOf(scope.text, n)?.body ?? defined(scope.text, n, scope.at)
      if (d) more.push(d)
      for (const m of scope.near.matchAll(new RegExp(`\\b${n.replace(/\$/g, '\\$')}(?:\\.push\\(|\\.\\w+\\s*=(?!=)\\s*|\\[['"]\\w+['"]\\]\\s*=(?!=)\\s*)[^\\n]*`, 'g'))) more.push(m[0])
    }
    look = more.join('\n')
    out += `\n${look}`
  }
  return out
}

/** What ffmpeg is given to read and how it may reach the network. */
export function ffmpegGiven(args, scope) {
  const all = unfolded(args, scope)
  const inputs = [...all.matchAll(/['"]-i['"]\s*,\s*([^,\])\n]+)/g)].map((m) => m[1].trim())
  const piped = inputs.length > 0 && inputs.every((i) => /^['"](pipe:(0)?|-)['"]$/.test(i))
  const proxied = /['"]?-?https?_proxy['"]?\s*[:,\]=]/i.test(all)
  // An option only the network protocols take means a URL is what it reads.
  const url = /['"]-(user_agent|rw_timeout|timeout|reconnect\w*|http_proxy|headers|referer|cookies|multiple_requests)['"]/.test(all) || inputs.some((i) => /url|href|https?:/i.test(i) || /https?:/.test(unfolded(i, scope, 1)))
  const lists = [...all.matchAll(/['"]-protocol_whitelist['"]\s*,\s*['"]([^'"]+)['"]/g)].map((m) => m[1].split(','))
  const local = lists.length > 0 && lists.every((l) => !l.some((p) => /^(https?|tcp|tls|udp|rtp|rtmp\w*|ftp|crypto)$/.test(p) && p !== 'crypto'))
  return { url: url && !piped, piped, proxied, local }
}

/** Whether a reqwest client follows a redirect nobody looked at, from its
 *  builder's text and the crate it is in. */
export function rustPolicy(chain, crate) {
  const calls = [...chain.matchAll(/\.redirect\(/g)]
  if (!calls.length) return 'follows'
  let given = balanced(chain.slice(calls.at(-1).index + calls.at(-1)[0].length)) ?? ''
  for (let i = 0; i < 4; i++) {
    if (/\bPolicy::none\(\)/.test(given) || /\bPolicy::limited\(\s*0\s*\)/.test(given)) return 'never'
    if (/\bPolicy::custom\(/.test(given)) {
      const inner = given + [...given.matchAll(/\b([a-z_]\w*)\b/g)].map((m) => rustFn(crate, m[1]) ?? '').join('\n')
      // It must be able to stop, and on account of where the hop goes.
      return /\.(stop|error)\(/.test(inner) && /\.url\(\)|\.previous\(\)/.test(inner) && !/^[^{]*\{?\s*\w+\.follow\(\)\s*\}?\s*\)?$/.test(given.replace(/^[\s\S]*?\|[^|]*\|/, '')) ? 'checks' : /\.(stop|error)\(/.test(inner) && !/\.follow\(/.test(inner) ? 'never' : 'follows'
    }
    if (/\bPolicy::(limited|default)\(/.test(given)) return 'follows'
    const name = given.match(/(\w+)\s*(?:\(|$)/)?.[1]
    const next = name && (rustFn(crate, name) ?? crate.match(new RegExp(`(?:let|const|static)\\s+(?:mut\\s+)?${name}\\b[^=]*=\\s*([^;]+);`))?.[1])
    if (!next) return 'unknown'
    given = next
  }
  return 'unknown'
}
export function rustFn(text, name) {
  const m = text.match(new RegExp(`\\bfn\\s+${name}\\b`))
  if (!m) return null
  const open = text.indexOf('{', m.index)
  return open < 0 ? null : balanced(text.slice(open + 1), '{', '}')
}

/** `${X:-value}` as the value it has when nobody sets X; null when unset. */
export function composeDefault(v) {
  let out = v.trim().replace(/^["']|["']$/g, '')
  for (let i = 0; i < 4 && /\$\{/.test(out); i++) out = out.replace(/\$\{\w+(?::?-([^${}]*)|:?\?[^{}]*|)\}/g, (m, d) => (/:?\?/.test(m) ? 'MUST-BE-SET' : d ?? ''))
  return out
}
