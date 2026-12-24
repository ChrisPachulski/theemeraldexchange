#!/usr/bin/env node
// Stage a directory of built web assets for one TV platform.
//
//   node clients/shared/stage.mjs <platform> <web-assets-dir> <out-dir>
//
// Copies the assets, then makes the three changes every package needs:
//   1. injects emerald-config.js + emerald-platform.js as the first scripts of
//      index.html (the shim documented in emerald-platform.js);
//   2. adds the first-run server form (emerald-setup.html) for Tizen/webOS;
//   3. rewrites root-absolute src/href in index.html to relative ones, because
//      a packaged app is loaded from file:// (or a sub-path on Android) where
//      "/assets/x.js" resolves to nothing. A `build:tv` bundle already uses
//      relative paths and passes through untouched; the rewrite is what lets a
//      plain `npm run build` dist/ be packaged for a smoke test.
//
// Env: EMERALD_SERVER_URL  optional build-time default server (no secret; a
//                          per-TV value entered at first run overrides it).
//      EMERALD_APP_VERSION override the version stamped into the config.

import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const PLATFORMS = ['tizen', 'webos', 'androidtv']

export function injectShim(html) {
  const tags = '<script src="emerald-config.js"></script><script src="emerald-platform.js"></script>'
  if (html.includes('emerald-platform.js')) return html
  if (/<head[^>]*>/i.test(html)) return html.replace(/<head[^>]*>/i, (m) => `${m}\n    ${tags}`)
  if (/<html[^>]*>/i.test(html)) return html.replace(/<html[^>]*>/i, (m) => `${m}<head>${tags}</head>`)
  return tags + html
}

/** src="/x" / href="/x" -> "./x" (not "//host", not "/"-only anchors). */
export function relativizeRootPaths(html) {
  let count = 0
  const out = html.replace(/\b(src|href)=(["'])\/(?!\/)([^"']+)\2/g, (_m, attr, q, rest) => {
    count += 1
    return `${attr}=${q}./${rest}${q}`
  })
  return { html: out, count }
}

export function stage({ platform, assetsDir, outDir, serverUrl = '', version }) {
  if (!PLATFORMS.includes(platform)) throw new Error(`unknown platform "${platform}" (${PLATFORMS.join(', ')})`)
  const src = resolve(assetsDir)
  const indexPath = join(src, 'index.html')
  if (!existsSync(indexPath)) throw new Error(`${src} has no index.html: build the web client first`)
  const out = resolve(outDir)
  rmSync(out, { recursive: true, force: true })
  mkdirSync(out, { recursive: true })
  cpSync(src, out, { recursive: true })

  const { html: relative, count } = relativizeRootPaths(readFileSync(indexPath, 'utf8'))
  writeFileSync(join(out, 'index.html'), injectShim(relative))

  const setupPage = platform !== 'androidtv'
  const build = { platform, version, defaultServerUrl: serverUrl, setupPage }
  writeFileSync(join(out, 'emerald-config.js'), `window.__EMERALD_BUILD__ = ${JSON.stringify(build)};\n`)
  cpSync(join(here, 'emerald-platform.js'), join(out, 'emerald-platform.js'))
  if (setupPage) cpSync(join(here, 'emerald-setup.html'), join(out, 'emerald-setup.html'))
  return { out, rewrittenPaths: count }
}

function repoVersion() {
  return JSON.parse(readFileSync(join(here, '../../package.json'), 'utf8')).version
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [platform, assetsDir, outDir] = process.argv.slice(2)
  if (!platform || !assetsDir || !outDir) {
    console.error('usage: stage.mjs <tizen|webos|androidtv> <web-assets-dir> <out-dir>')
    process.exit(2)
  }
  try {
    const r = stage({
      platform,
      assetsDir,
      outDir,
      serverUrl: process.env.EMERALD_SERVER_URL ?? '',
      version: process.env.EMERALD_APP_VERSION ?? repoVersion(),
    })
    if (r.rewrittenPaths > 0) {
      console.error(`[stage] ${platform}: rewrote ${r.rewrittenPaths} root-absolute path(s) in index.html to relative`)
    }
    console.log(r.out)
  } catch (e) {
    console.error(`[stage] ${e.message}`)
    process.exit(1)
  }
}
