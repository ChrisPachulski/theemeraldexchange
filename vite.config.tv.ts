import { readFileSync, rmSync, writeFileSync } from 'fs'
import path from 'path'
import browserslist from 'browserslist'
import { browserslistToTargets, transform } from 'lightningcss'
import legacy from '@vitejs/plugin-legacy'
import react from '@vitejs/plugin-react'
import { defineConfig, type Plugin } from 'vite'
import { flooredFontShorthand, flooredFontSize } from './src/tv/fontFloorRule.ts'

// The TV build: `npm run build:tv` -> dist-tv/.
//
// A second, separate bundle of the same app for television browsers and
// packaged TV apps (Tizen .wgt, webOS .ipk, an Android TV WebView):
//
//   - TV mode is always on (VITE_TV_BUILD=1; src/tv/mode.ts).
//   - Relative asset paths (`base: './'`) and classic, non-module scripts
//     (plugin-legacy with renderModernChunks:false, chunks loaded by
//     SystemJS), so dist-tv/index.html opens from file:// or from inside an
//     app package. `<script type="module">` cannot load from file://.
//   - The API address is read at runtime (src/lib/api/base.ts): `?api=`,
//     the address saved on the pairing screen, or dist-tv/config.js.
//   - JS is transpiled and polyfilled for the target engine.
//   - CSS colours are made static: the stylesheets use oklch() and
//     color-mix() (Chromium 111+). Every color-mix() argument is a :root
//     token from src/styles/tokens.css, so the tokens are substituted at
//     build time and lightningcss folds each expression to an rgb value.
//   - The 24px type floor is applied to the stylesheets at build time too
//     (a file:// page may not read its own cssRules at runtime).
//
// TV_TARGET (a browserslist query) picks the engine. Default "chrome 85":
// the oldest supported sets are 2022 models, Samsung Tizen 6.5 (Chromium 85)
// and LG webOS 22 (Chromium 87). `npm run check:tv` reports what that engine
// still lacks.

const TARGET = process.env.TV_TARGET ?? 'chrome 85'
const TOKENS = path.resolve(import.meta.dirname, 'src/styles/tokens.css')

/** `--name: value` for every custom property in tokens.css (first definition
 *  wins: later ones are breakpoint overrides), with nested var() resolved. */
function readTokens(): Map<string, string> {
  const css = readFileSync(TOKENS, 'utf-8').replace(/\/\*[\s\S]*?\*\//g, '')
  const raw = new Map<string, string>()
  for (const m of css.matchAll(/(--[\w-]+)\s*:\s*([^;{}]+);/g)) {
    if (!raw.has(m[1])) raw.set(m[1], m[2].trim())
  }
  const resolve = (value: string, depth = 0): string =>
    depth > 8
      ? value
      : value.replace(/var\(\s*(--[\w-]+)\s*(?:,[^()]*)?\)/g, (all, name: string) =>
          raw.has(name) ? resolve(raw.get(name)!, depth + 1) : all,
        )
  const out = new Map<string, string>()
  for (const [name, value] of raw) out.set(name, resolve(value))
  return out
}

/** The index just past the `)` that closes the `(` at `open`. */
function closing(css: string, open: number): number {
  let depth = 0
  for (let i = open; i < css.length; i++) {
    if (css[i] === '(') depth++
    else if (css[i] === ')' && --depth === 0) return i + 1
  }
  return css.length
}

/** A literal oklch() as a legacy-syntax sRGB colour (`rgb(r, g, b)` /
 *  `rgba(r, g, b, a)`), or null when it is not a literal. Out-of-gamut
 *  values are clipped per channel. Exported for the unit test. */
export function oklchToRgb(expr: string): string | null {
  const m = /^oklch\(\s*([\d.]+%?)\s+([\d.e+-]+%?)\s+([\d.e+-]+(?:deg)?|none)\s*(?:\/\s*([\d.]+%?)\s*)?\)$/i.exec(expr.trim())
  if (!m) return null
  const num = (v: string, pct: number) => (v.endsWith('%') ? (parseFloat(v) / 100) * pct : parseFloat(v))
  const L = num(m[1], 1)
  const C = num(m[2], 0.4)
  const h = m[3] === 'none' ? 0 : (parseFloat(m[3]) * Math.PI) / 180
  const alpha = m[4] === undefined ? 1 : num(m[4], 1)
  const a = C * Math.cos(h)
  const b = C * Math.sin(h)
  const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3
  const mm = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3
  const ss = (L - 0.0894841775 * a - 1.291485548 * b) ** 3
  const linear = [
    4.0767416621 * l - 3.3077115913 * mm + 0.2309699292 * ss,
    -1.2684380046 * l + 2.6097574011 * mm - 0.3413193965 * ss,
    -0.0041960863 * l - 0.7034186147 * mm + 1.707614701 * ss,
  ]
  const [r, g, bl] = linear.map((x) => {
    const v = x <= 0.0031308 ? 12.92 * x : 1.055 * x ** (1 / 2.4) - 0.055
    return Math.round(Math.min(1, Math.max(0, v)) * 255)
  })
  return alpha >= 1 ? `rgb(${r}, ${g}, ${bl})` : `rgba(${r}, ${g}, ${bl}, ${Math.round(alpha * 1000) / 1000})`
}

export type CssCompatReport = { colorMix: number; colorMixResolved: number; colorMixDynamic: string[]; fontFloored: number }

/** Substitute tokens inside every color-mix() and floor font sizes.
 *  Exported for the unit test. */
export function tvCssSource(css: string, tokens: Map<string, string>, report: CssCompatReport): string {
  let out = ''
  let at = 0
  for (;;) {
    const start = css.indexOf('color-mix(', at)
    if (start < 0) break
    const end = closing(css, start + 'color-mix'.length)
    const expr = css.slice(start, end)
    const resolved = expr.replace(/var\(\s*(--[\w-]+)\s*(?:,[^()]*)?\)/g, (all, name: string) => tokens.get(name) ?? all)
    report.colorMix++
    if (/var\(|currentcolor/i.test(resolved)) report.colorMixDynamic.push(expr)
    else report.colorMixResolved++
    out += css.slice(at, start) + resolved
    at = end
  }
  out += css.slice(at)
  // Every literal oklch() becomes sRGB here, before lightningcss: it folds a
  // color-mix() of static colours, but inside a value that also holds a
  // var() (a layered box-shadow) it would only step oklch() down to lab().
  out = out.replace(/oklch\([^()]*\)/gi, (expr) => oklchToRgb(expr) ?? expr)
  // Dynamic viewport units (Chromium 108) do not exist on the 2022 sets,
  // where a declaration using one is dropped whole: the guide loses its
  // height and stops scrolling inside itself. A TV has no collapsing browser
  // bars, so the plain unit is the same length.
  out = out.replace(/(\d)(?:d|s|l)(vh|vw)\b/g, '$1$2')
  return out
    .replace(/(font-size\s*:\s*)([^;{}!]+)/g, (all, head: string, value: string) => {
      const next = flooredFontSize(value)
      if (!next) return all
      report.fontFloored++
      return head + next
    })
    .replace(/([;{]\s*font\s*:\s*)([^;{}!]+)/g, (all, head: string, value: string) => {
      const next = flooredFontShorthand(value)
      if (!next) return all
      report.fontFloored++
      return head + next
    })
}

function tvCss(): Plugin {
  const targets = browserslistToTargets(browserslist(TARGET))
  const tokens = readTokens()
  const report: CssCompatReport = { colorMix: 0, colorMixResolved: 0, colorMixDynamic: [], fontFloored: 0 }
  const compiled: string[] = []
  return {
    name: 'eex:tv-css',
    apply: 'build',
    // No `enforce`: runs after vite:css has inlined @imports and before
    // vite:css-post folds the stylesheet into its chunk (the legacy build
    // ships CSS inside the JS, so there is no .css asset to rewrite later).
    transform(code, id) {
      if (!/\.css(?:$|\?)/.test(id) || id.includes('node_modules')) return null
      const prepared = tvCssSource(code, tokens, report)
      const out = transform({ filename: id, code: Buffer.from(prepared), minify: false, targets }).code.toString()
      compiled.push(`/* ${path.relative(import.meta.dirname, id)} */\n${out}`)
      return { code: out, map: null }
    },
    generateBundle() {
      // Not loaded by the page (the styles ship inside the JS): the compiled
      // stylesheet, kept so `npm run check:tv` can audit it against a target.
      this.emitFile({ type: 'asset', fileName: 'compat/styles.css', source: compiled.join('\n') })
      this.info(
        `tv css (${TARGET}): ${report.colorMixResolved}/${report.colorMix} color-mix() made static, ` +
          `${report.colorMixDynamic.length} left dynamic, ${report.fontFloored} font sizes floored`,
      )
      this.emitFile({ type: 'asset', fileName: 'tv-css-report.json', source: JSON.stringify({ target: TARGET, ...report }, null, 2) })
    },
  }
}

/** dist-tv/config.js: the one file an installer edits (or regenerates) to
 *  point a packaged app at its server. Loaded before the bundle. */
function tvRuntimeConfig(): Plugin {
  const apiBase = (process.env.VITE_TV_API_BASE ?? '').replace(/\/$/, '')
  return {
    name: 'eex:tv-runtime-config',
    apply: 'build',
    transformIndexHtml: {
      order: 'pre',
      handler: (html) => ({
        // The TV entry loads the DOM polyfills ahead of the app (src/main.tv.tsx).
        html: html.replace('/src/main.tsx', '/src/main.tv.tsx'),
        tags: [{ tag: 'script', attrs: { src: './config.js' }, injectTo: 'head-prepend' }],
      }),
    },
    closeBundle() {
      // plugin-legacy marks its scripts `crossorigin`; a file:// page has an
      // opaque origin, so that attribute alone makes Chromium refuse them.
      const index = path.resolve(import.meta.dirname, 'dist-tv/index.html')
      writeFileSync(index, readFileSync(index, 'utf-8').replace(/(<script\b[^>]*?)\s+crossorigin(?:="[^"]*")?/g, '$1'))
      // TV mode shows the still frame and skips the intro clip (Kraken.tsx,
      // navTransition.tsx), so the ~18 MB of background video never plays.
      for (const name of ['kraken.mp4', 'kraken.webm', 'resting.mp4', 'resting.webm', 'nav-transition.mp4']) {
        rmSync(path.resolve(import.meta.dirname, 'dist-tv', name), { force: true })
      }
    },
    generateBundle() {
      this.emitFile({
        type: 'asset',
        fileName: 'config.js',
        source:
          '// The Emerald Exchange TV build: runtime configuration.\n' +
          '// apiBase: the address of your server, e.g. "https://api.example.com".\n' +
          '// Empty: the app asks for it on first start (or pass ?api=<address>).\n' +
          `window.__EEX_CONFIG__ = { apiBase: ${JSON.stringify(apiBase)} };\n`,
      })
    },
  }
}

export default defineConfig({
  base: './',
  define: {
    'import.meta.env.VITE_TV_BUILD': JSON.stringify('1'),
  },
  plugins: [
    react(),
    legacy({
      targets: [TARGET],
      renderModernChunks: false,
    }),
    tvCss(),
    tvRuntimeConfig(),
  ],
  build: {
    outDir: 'dist-tv',
    emptyOutDir: true,
    sourcemap: false,
  },
})
