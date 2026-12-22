import { test } from '@playwright/test'
import { installTvMocks, json } from '../fixtures'
import { Remote } from '../remote'
const D = process.env.SHOT_DIR!
test('shots', async ({ page }) => {
  await installTvMocks(page, { tracks: true })
  const remote = new Remote(page)
  await page.goto('/?tv=1#/movies/1'); await page.waitForTimeout(2500)
  await page.screenshot({ path: D + '/detail.png' })
  await page.goto('/?tv=1#/search'); await page.waitForTimeout(1500)
  await remote.ok(); await remote.type('he'); await page.waitForTimeout(800)
  await page.screenshot({ path: D + '/osk.png' })
  await page.goto('/?tv=1#/home'); await page.waitForTimeout(2000)
  await remote.ok(); await page.waitForTimeout(2500); await remote.press('ArrowDown')
  await page.screenshot({ path: D + '/player.png' })
  await page.goto('/?tv=1#/downloads'); await page.waitForTimeout(2000)
  await page.screenshot({ path: D + '/downloads.png' })
})
test('pair', async ({ page }) => {
  await installTvMocks(page, { user: null })
  await page.route('**/api/auth/device/link/start', (r) => r.fulfill(json({ code: 'WMKS7CYZ', verify_url: 'https://exchange.example.test/#/link/WMKS7CYZ', expires_in: 600, interval: 2 })))
  await page.route('**/api/auth/device/link/poll', (r) => r.fulfill(json({ status: 'pending' })))
  await page.goto('/?tv=1'); await page.waitForTimeout(2000)
  await page.screenshot({ path: D + '/pair.png' })
})
