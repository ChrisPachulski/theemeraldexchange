// Launch headless Chromium for the client scripts and checks.
//
// The repo pins its own Playwright, whose browser build is fetched by
// `npx playwright install chromium`. Some machines instead carry a global
// Playwright with its browser already in place (NODE_PATH); when the repo's
// copy has no browser, fall back to that one rather than fail.

import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

export async function launchChromium() {
  const errors = []
  try {
    const { chromium } = await import('playwright')
    return await chromium.launch()
  } catch (e) {
    errors.push(String(e.message).split('\n')[0])
  }
  try {
    // Resolved from outside the repo, so node_modules here is not on the path.
    const outside = createRequire(join(tmpdir(), 'emerald-clients-resolve.cjs'))
    return await outside('playwright').chromium.launch()
  } catch (e) {
    errors.push(String(e.message).split('\n')[0])
  }
  throw new Error(`no usable Playwright Chromium (run: npx playwright install chromium)\n  ${errors.join('\n  ')}`)
}
