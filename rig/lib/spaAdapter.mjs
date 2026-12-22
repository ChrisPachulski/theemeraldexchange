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

const TARGETS = [
  { key: 'hls', roots: ['buildHlsConfig', 'attachHlsSource'], files: ['src/components/player/IptvPlayer.tsx', 'src/components/player/hlsConfig.ts', 'src/components/IptvPlayer.tsx'] },
  { key: 'caps', roots: ['probedCaps', 'browserCaps'], files: ['src/lib/api/media.ts', 'src/lib/api/playbackCaps.ts'] },
]

/** Build the script injected into the page. Never throws. */
export function buildSpaAdapter(repoRoot) {
  const report = { typescript: false, hls: null, caps: null }
  if (process.env.RIG_NO_SPA === '1') {
    report.hls = report.caps = 'disabled by RIG_NO_SPA=1'
    return { script: 'window.__rigSpa = {};', report }
  }
  const ts = loadTypescript(repoRoot)
  if (!ts) {
    report.hls = report.caps = 'fallback: no `typescript` module found (run `npm ci` in the checkout, or set NODE_PATH)'
    return { script: 'window.__rigSpa = {};', report }
  }
  report.typescript = ts.version
  const parts = ['window.__rigSpa = {};']
  for (const t of TARGETS) {
    let done = false
    let lastError = 'source file not found'
    for (const rel of t.files) {
      const file = join(repoRoot, rel)
      if (!existsSync(file)) continue
      let lifted
      try {
        lifted = liftDeclarations(ts, file, t.roots)
      } catch (e) {
        lifted = { error: String(e) }
      }
      if (lifted.error) {
        lastError = lifted.error
        continue
      }
      parts.push(`try { window.__rigSpa.${t.key} = (() => {\n${lifted.js}\nreturn { ${t.roots.join(', ')} };\n})(); } catch (e) { window.__rigSpa.${t.key}_error = String(e); }`)
      report[t.key] = `spa: ${t.roots.join(' + ')} lifted from ${rel} (${lifted.names.length} declarations)`
      done = true
      break
    }
    if (!done) report[t.key] = `fallback: ${lastError}`
  }
  return { script: parts.join('\n'), report }
}
