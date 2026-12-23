#!/usr/bin/env node
// Regenerate the placeholder launcher art from public/brand/kraken-mark-192.png.
//
//   node clients/shared/make-icons.mjs
//
// Renders with the repo's Playwright Chromium. The outputs are committed, so
// packaging never needs a browser. They are PLACEHOLDERS: the mark is upscaled
// from a 192 px source; replace with real artwork before a store submission.

import { readFileSync, mkdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { launchChromium } from './browser.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const root = join(here, '../..')
const mark = readFileSync(join(root, 'public/brand/kraken-mark-192.png')).toString('base64')

// [output, width, height, mark size, wordmark?]
const TARGETS = [
  ['clients/tizen/icon.png', 512, 512, 360, false], // Samsung: 512x512 PNG
  ['clients/webos/icon.png', 80, 80, 60, false], // LG: 80x80 PNG
  ['clients/webos/largeIcon.png', 130, 130, 96, false], // LG: 130x130 PNG
  ['clients/webos/splash.png', 1920, 1080, 320, false],
  ['clients/androidtv/app/src/main/res/drawable-xhdpi/banner.png', 320, 180, 110, true], // TV banner
  ['clients/androidtv/app/src/main/res/mipmap-xxhdpi/ic_launcher.png', 144, 144, 104, false],
  ['clients/chromecast/receiver/logo.png', 512, 512, 360, false],
]

const browser = await launchChromium()
const page = await browser.newPage()
for (const [out, w, h, size, wordmark] of TARGETS) {
  await page.setViewportSize({ width: w, height: h })
  await page.setContent(`<!doctype html><body style="margin:0;width:${w}px;height:${h}px;background:#0e1612;
    display:flex;align-items:center;justify-content:center;gap:${Math.round(size / 6)}px;
    font:600 ${Math.round(size / 4.2)}px system-ui,sans-serif;color:#e8f1ec">
    <img src="data:image/png;base64,${mark}" width="${size}" height="${size}">
    ${wordmark ? '<span>Emerald<br>Exchange</span>' : ''}</body>`)
  const file = join(root, out)
  mkdirSync(dirname(file), { recursive: true })
  await page.screenshot({ path: file, type: 'png' })
  console.log(`${out} ${w}x${h}`)
}
await browser.close()
