#!/usr/bin/env node
// Static compatibility audit of the TV build (dist-tv/) against old TV
// engines. It cannot prove the build runs: no Chromium 53/69 binary runs
// here. It answers three narrower questions from the built files:
//
//   1. Syntax: does every script parse as ES2016, the newest edition that
//      Chromium 53 implements in full (async functions arrive in 55)?
//   2. CSS: which features of the compiled stylesheet does each target lack
//      (doiuse / caniuse data)? Are any oklch()/color-mix() values left?
//   3. DOM APIs: which APIs newer than the target does the bundle call, and
//      is each polyfilled (src/tv/legacyPolyfills.js) or feature-guarded?
//
//   npm run build:tv && npm run check:tv
//
// Writes tests/tv/results/compat-static.json (override: TV_COMPAT_OUT).

import { execFileSync } from 'node:child_process'
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import doiuse from 'doiuse'
import postcss from 'postcss'

const root = path.resolve(import.meta.dirname, '..')
const dist = path.join(root, 'dist-tv')
const out = process.env.TV_COMPAT_OUT ?? path.join(root, 'tests/tv/results/compat-static.json')
const TARGETS = ['chrome 53', 'chrome 69']

const scripts = readdirSync(path.join(dist, 'assets')).filter((f) => f.endsWith('.js'))
const js = scripts.map((f) => readFileSync(path.join(dist, 'assets', f), 'utf-8')).join('\n')
const css = readFileSync(path.join(dist, 'compat/styles.css'), 'utf-8')

// 1. Syntax ---------------------------------------------------------------
let syntax
try {
  execFileSync(
    path.join(root, 'node_modules/.bin/es-check'),
    ['es2016', path.join(dist, 'assets/*.js'), path.join(dist, 'config.js')],
    { stdio: 'pipe' },
  )
  syntax = { edition: 'es2016', files: scripts.length + 1, pass: true }
} catch (err) {
  syntax = { edition: 'es2016', files: scripts.length + 1, pass: false, output: String(err.stdout ?? err.message).slice(0, 4000) }
}
const html = readFileSync(path.join(dist, 'index.html'), 'utf-8')
const moduleScripts = (html.match(/<script[^>]*type="module"/g) ?? []).length
const absoluteUrls = (html.match(/(?:src|href)="\/[^/"]/g) ?? []).length

// 2. CSS ------------------------------------------------------------------
const cssByTarget = {}
for (const target of TARGETS) {
  const features = {}
  await postcss([
    doiuse({
      browsers: [target],
      onFeatureUsage: (u) => {
        const f = (features[u.feature] ??= { title: u.featureData.title, count: 0 })
        f.count++
      },
    }),
  ]).process(css, { from: undefined })
  cssByTarget[target] = Object.fromEntries(Object.entries(features).sort((a, b) => b[1].count - a[1].count))
}
// A declaration that still needs a modern colour function and has no static
// declaration of the same property before it in the same rule.
const colours = { oklch: 0, colorMix: 0, withoutFallback: [] }
postcss.parse(css).walkRules((rule) => {
  // lightningcss puts wide-gamut upgrades behind @supports: not a fallback gap.
  for (let p = rule.parent; p; p = p.parent) if (p.type === 'atrule' && p.name === 'supports') return
  const seenStatic = new Set()
  rule.each((node) => {
    if (node.type !== 'decl') return
    const modern = /oklch\(|oklab\(|color-mix\(|lab\(|lch\(|color\(/.test(node.value)
    if (/oklch\(/.test(node.value)) colours.oklch++
    if (/color-mix\(/.test(node.value)) colours.colorMix++
    if (!modern) seenStatic.add(node.prop)
    else if (!seenStatic.has(node.prop)) colours.withoutFallback.push(`${rule.selector} { ${node.prop}: ${node.value.slice(0, 80)} }`)
  })
})

// 3. DOM APIs -------------------------------------------------------------
// [pattern, first Chromium with it, how the build copes]
const APIS = [
  ['AbortController', /\bAbortController\b/, 66, 'polyfilled (abortcontroller-polyfill)'],
  ['AbortSignal.timeout', /AbortSignal\.timeout\b/, 103, 'polyfilled (legacyPolyfills.js)'],
  ['AbortSignal.any', /AbortSignal\.any\b/, 116, 'polyfilled (legacyPolyfills.js)'],
  ['ResizeObserver', /\bResizeObserver\b/, 64, 'polyfilled (resize-observer-polyfill)'],
  ['IntersectionObserver', /\bIntersectionObserver\b/, 51, 'native'],
  ['popover (showPopover/hidePopover)', /\b(?:showPopover|hidePopover|popoverTarget)\b/, 114, 'polyfilled (@oddbird/popover-polyfill)'],
  [':popover-open in a selector string', /:popover-open/, 114, 'UNGUARDED in MediaControls (Escape handler); TV mode handles Back before it runs'],
  ['Element.toggleAttribute', /\.toggleAttribute\(/, 69, 'polyfilled (legacyPolyfills.js)'],
  ['Intl.DisplayNames', /Intl\.DisplayNames\b/, 81, 'guarded (try/catch, falls back to the code)'],
  ['Intl.RelativeTimeFormat', /Intl\.RelativeTimeFormat\b/, 71, 'unknown'],
  ['Intl dateStyle/timeStyle', /\b(?:dateStyle|timeStyle)\s*:/, 76, 'ignored by older Intl (falls back to default format)'],
  ['navigator.mediaSession / MediaMetadata', /\bMediaMetadata\b/, 73, 'guarded on navigator.mediaSession'],
  ['navigator.mediaCapabilities', /mediaCapabilities/, 66, 'guarded (probe returns false)'],
  ['requestPictureInPicture', /requestPictureInPicture/, 70, 'guarded on document.pictureInPictureEnabled'],
  ['document.startViewTransition', /startViewTransition/, 111, 'guarded'],
  ['crypto.randomUUID', /randomUUID\(/, 92, 'unknown'],
  ['structuredClone', /\bstructuredClone\(/, 98, 'core-js'],
  ['Element.replaceChildren', /\.replaceChildren\(/, 86, 'unknown'],
  ['WebGL2 (three.js gem)', /WebGL2RenderingContext|webgl2/, 56, 'not loaded in TV mode (EmeraldMark)'],
  ['MediaSource (hls.js / mpegts.js)', /\bMediaSource\b/, 23, 'native'],
  ['fetch', /\bfetch\(/, 42, 'native'],
  ['HTMLDialogElement.showModal', /\.showModal\(/, 37, 'native'],
  ['PointerEvent', /\bonPointerDown\b|pointerdown/, 55, 'only pointer paths; the remote uses keys'],
  ['el.focus({preventScroll})', /preventScroll/, 64, 'option ignored on older engines (focus still moves)'],
  ['scrollIntoView({block,inline})', /scrollIntoView\(\{/, 61, 'try/catch falls back to scrollIntoView()'],
]
const apis = APIS.filter(([, re]) => re.test(js)).map(([name, , since, coping]) => ({ name, since, coping }))

const result = {
  generatedAt: new Date().toISOString(),
  verdict: 'static check only: unproven on a real Chromium 53/69 engine',
  buildTarget: JSON.parse(readFileSync(path.join(dist, 'tv-css-report.json'), 'utf-8')).target,
  syntax,
  html: { moduleScripts, absoluteUrls },
  colours: { ...colours, withoutFallback: colours.withoutFallback.slice(0, 40), withoutFallbackCount: colours.withoutFallback.length },
  cssUnsupported: cssByTarget,
  apisNewerThan: Object.fromEntries(TARGETS.map((t) => [t, apis.filter((a) => a.since > Number(t.split(' ')[1]))])),
}
mkdirSync(path.dirname(out), { recursive: true })
writeFileSync(out, JSON.stringify(result, null, 2) + '\n')

console.log(`syntax ${syntax.edition}: ${syntax.pass ? 'pass' : 'FAIL'} (${syntax.files} files)`)
console.log(`html: ${moduleScripts} module scripts, ${absoluteUrls} absolute urls`)
console.log(`colours: ${colours.oklch} oklch(), ${colours.colorMix} color-mix(), ${colours.withoutFallback.length} without a static fallback`)
for (const t of TARGETS) {
  const f = cssByTarget[t]
  console.log(`${t}: ${Object.keys(f).length} unsupported CSS features: ${Object.entries(f).map(([k, v]) => `${k}(${v.count})`).join(', ')}`)
  console.log(`${t}: newer DOM APIs in the bundle: ${result.apisNewerThan[t].map((a) => `${a.name}>=${a.since} [${a.coping}]`).join('; ')}`)
}
console.log(`wrote ${path.relative(root, out)}`)
