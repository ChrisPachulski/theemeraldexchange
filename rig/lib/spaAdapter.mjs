// The thin, OPTIONAL adapter to the SPA's player source.
//
// The rig must play with the configuration the SPA ships, but must also keep
// working when copied onto a commit where those files moved or changed shape.
// So instead of importing the SPA (which needs Vite, React and the whole
// module graph), this lifts a handful of named top-level declarations — and
// whatever other top-level declarations they reference — straight out of the
// TypeScript source with the compiler API, transpiles just those, and hands
// them to the page as `window.__rigSpa`. Anything that cannot be lifted
// (file missing, a referenced import, no `typescript` module) is reported and
// the page falls back to plain hls.js defaults / the rig's own caps probe.

import { existsSync, readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { join } from 'node:path'

function loadTypescript(repoRoot) {
  const bases = [join(repoRoot, 'package.json'), join(repoRoot, 'rig', '.cache', 'npm', 'package.json'), import.meta.url]
  for (const b of bases) {
    try {
      return createRequire(b)('typescript')
    } catch { /* next */ }
  }
  for (const dir of (process.env.NODE_PATH || '').split(':').filter(Boolean)) {
    try {
      return createRequire(join(dir, 'x.js'))(join(dir, 'typescript'))
    } catch { /* next */ }
  }
  return null
}

/** Lift `roots` (top-level function/const names) and their same-file
 *  dependencies out of a TS/TSX file. Returns { js } or { error }. */
export function liftDeclarations(ts, file, roots) {
  const text = readFileSync(file, 'utf8')
  const sf = ts.createSourceFile(file, text, ts.ScriptTarget.ES2022, true, file.endsWith('x') ? ts.ScriptKind.TSX : ts.ScriptKind.TS)
  const decls = new Map() // name -> statement
  const imported = new Set()
  for (const st of sf.statements) {
    if (ts.isFunctionDeclaration(st) && st.name) decls.set(st.name.text, st)
    else if (ts.isVariableStatement(st)) {
      for (const d of st.declarationList.declarations) if (ts.isIdentifier(d.name)) decls.set(d.name.text, st)
    } else if (ts.isImportDeclaration(st) && st.importClause && !st.importClause.isTypeOnly) {
      const c = st.importClause
      if (c.name) imported.add(c.name.text)
      const nb = c.namedBindings
      if (nb && ts.isNamespaceImport(nb)) imported.add(nb.name.text)
      if (nb && ts.isNamedImports(nb)) for (const e of nb.elements) if (!e.isTypeOnly) imported.add(e.name.text)
    }
  }
  const picked = new Set()
  const queue = []
  for (const r of roots) {
    if (!decls.has(r)) return { error: `no top-level declaration "${r}" in ${file}` }
    queue.push(decls.get(r))
  }
  let problem = null
  const visit = (node, locals) => {
    if (ts.isTypeNode(node) || ts.isInterfaceDeclaration(node) || ts.isTypeAliasDeclaration(node)) return
    if (ts.isIdentifier(node)) {
      const parent = node.parent
      // property names and declaration names are not references
      if (parent && ((ts.isPropertyAccessExpression(parent) && parent.name === node) || (ts.isPropertyAssignment(parent) && parent.name === node) ||
        (ts.isBindingElement(parent) && parent.propertyName === node) || (ts.isMethodDeclaration(parent) && parent.name === node))) return
      const name = node.text
      if (decls.has(name) && !picked.has(decls.get(name))) queue.push(decls.get(name))
      else if (imported.has(name) && !problem) problem = `"${name}" is imported from another module`
      return
    }
    ts.forEachChild(node, (c) => visit(c, locals))
  }
  while (queue.length) {
    const st = queue.pop()
    if (picked.has(st)) continue
    picked.add(st)
    visit(st)
  }
  if (problem) return { error: `cannot lift ${roots.join(', ')} from ${file}: ${problem}` }
  const ordered = sf.statements.filter((s) => picked.has(s))
  const src = ordered.map((s) => s.getText(sf)).join('\n\n')
  const out = ts.transpileModule(src, {
    compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext, jsx: ts.JsxEmit.Preserve, isolatedModules: true },
    fileName: file.endsWith('x') ? 'lifted.tsx' : 'lifted.ts',
  })
  const js = out.outputText.replace(/^export\s+(default\s+)?/gm, '')
  return { js, names: [...decls.keys()].filter((n) => picked.has(decls.get(n))) }
}

/** Older players build the config inline: `new Hls({ ... })` inside the
 *  component. Lift that object literal (plus the top-level declarations it
 *  references) into `buildHlsConfig(vodHls)`. Function-valued options
 *  (xhrSetup and friends) close over component state and are dropped. An
 *  identifier that is neither top-level nor `vodHls` makes the page-side
 *  call throw, which player.js turns into the hls.js-defaults fallback. */
export function liftInlineHlsConfig(ts, file) {
  const text = readFileSync(file, 'utf8')
  const sf = ts.createSourceFile(file, text, ts.ScriptTarget.ES2022, true, file.endsWith('x') ? ts.ScriptKind.TSX : ts.ScriptKind.TS)
  let literal = null
  const find = (node) => {
    if (!literal && ts.isNewExpression(node) && /^Hls(Ctor|Class)?$/.test(node.expression.getText(sf)) && node.arguments?.[0] && ts.isObjectLiteralExpression(node.arguments[0])) {
      literal = node.arguments[0]
      return
    }
    ts.forEachChild(node, find)
  }
  find(sf)
  if (!literal) return { error: `no \`new Hls({…})\` object literal in ${file}` }
  const decls = new Map()
  for (const st of sf.statements) {
    if (ts.isFunctionDeclaration(st) && st.name) decls.set(st.name.text, st)
    else if (ts.isVariableStatement(st)) for (const d of st.declarationList.declarations) if (ts.isIdentifier(d.name)) decls.set(d.name.text, st)
  }
  const picked = new Set()
  const queue = []
  const visit = (node) => {
    if (ts.isTypeNode(node)) return
    if (ts.isIdentifier(node)) {
      const parent = node.parent
      if (parent && ((ts.isPropertyAccessExpression(parent) && parent.name === node) || (ts.isPropertyAssignment(parent) && parent.name === node))) return
      if (decls.has(node.text) && !picked.has(decls.get(node.text))) queue.push(decls.get(node.text))
      return
    }
    ts.forEachChild(node, visit)
  }
  visit(literal)
  while (queue.length) {
    const st = queue.pop()
    if (picked.has(st)) continue
    picked.add(st)
    visit(st)
  }
  const src = [
    ...sf.statements.filter((s) => picked.has(s)).map((s) => s.getText(sf)),
    `function buildHlsConfig(vodHls: boolean) {\n  const cfg: Record<string, unknown> = ${literal.getText(sf)}\n  for (const k of Object.keys(cfg)) if (typeof cfg[k] === 'function') delete cfg[k]\n  return cfg\n}`,
  ].join('\n\n')
  const out = ts.transpileModule(src, { compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext, jsx: ts.JsxEmit.Preserve, isolatedModules: true }, fileName: 'lifted.ts' })
  return { js: out.outputText.replace(/^export\s+(default\s+)?/gm, ''), names: ['buildHlsConfig (from the inline new Hls({…}) literal)'] }
}

// Each entry: the page-side name, the declaration to lift, where to look, and
// (optionally) a second way to get it.
const TARGETS = [
  { key: 'hls', name: 'buildHlsConfig', files: ['src/components/player/IptvPlayer.tsx', 'src/components/player/hlsConfig.ts', 'src/components/IptvPlayer.tsx'], alt: liftInlineHlsConfig },
  { key: 'hls', name: 'attachHlsSource', files: ['src/components/player/IptvPlayer.tsx', 'src/components/player/hlsConfig.ts', 'src/components/IptvPlayer.tsx'] },
  { key: 'caps', name: 'probedCaps', files: ['src/lib/api/media.ts', 'src/lib/api/playbackCaps.ts'] },
  { key: 'caps', name: 'browserCaps', files: ['src/lib/api/media.ts', 'src/lib/api/playbackCaps.ts'] },
  // Subtitles (present once the player lists tracks itself): which track
  // opens by itself, how often the late-track list is asked for, and how cue
  // times are moved onto a resumed session's clock.
  { key: 'subs', name: 'startupSubtitleIndex', files: ['src/lib/playbackPrefs.ts'] },
  { key: 'subs', name: 'DEFAULT_PLAYBACK_PREFS', files: ['src/lib/playbackPrefs.ts'] },
  { key: 'subs', name: 'subtitlePollDelayMs', files: ['src/lib/subtitleTracks.ts'] },
  { key: 'subs', name: 'shiftCues', files: ['src/components/player/IptvPlayer.tsx'] },
]

/** Build the script injected into the page. Never throws. */
export function buildSpaAdapter(repoRoot) {
  const report = { typescript: false, hls: null, caps: null, subs: null }
  if (process.env.RIG_NO_SPA === '1') {
    report.hls = report.caps = report.subs = 'disabled by RIG_NO_SPA=1'
    return { script: 'window.__rigSpa = {};', report }
  }
  const ts = loadTypescript(repoRoot)
  if (!ts) {
    report.hls = report.caps = report.subs = 'fallback: no `typescript` module found (run `npm ci` in the checkout, or set NODE_PATH)'
    return { script: 'window.__rigSpa = {};', report }
  }
  report.typescript = ts.version
  const parts = ['window.__rigSpa = { hls: {}, caps: {}, subs: {} };']
  const notes = { hls: [], caps: [], subs: [] }
  for (const t of TARGETS) {
    let done = false
    let lastError = 'source file not found'
    for (const rel of t.files) {
      const file = join(repoRoot, rel)
      if (!existsSync(file)) continue
      let lifted
      try {
        lifted = liftDeclarations(ts, file, [t.name])
        if (lifted.error && t.alt) {
          const second = t.alt(ts, file)
          if (!second.error) lifted = { ...second, how: 'inline literal' }
          else lifted = { error: `${lifted.error}; ${second.error}` }
        }
      } catch (e) {
        lifted = { error: String(e) }
      }
      if (lifted.error) {
        lastError = lifted.error
        continue
      }
      parts.push(`try { window.__rigSpa.${t.key}.${t.name} = (() => {\n${lifted.js}\nreturn ${t.name};\n})(); } catch (e) { window.__rigSpa.${t.key}_error = String(e); }`)
      notes[t.key].push(`${t.name} from ${rel}${lifted.how ? ` (${lifted.how}: the object passed to new Hls)` : ''}`)
      done = true
      break
    }
    if (!done) notes[t.key].push(`${t.name}: fallback (${lastError.replace(repoRoot + '/', '')})`)
  }
  report.hls = `spa: ${notes.hls.join('; ')}`
  report.caps = `spa: ${notes.caps.join('; ')}`
  report.subs = `spa: ${notes.subs.join('; ')}`
  return { script: parts.join('\n'), report }
}
