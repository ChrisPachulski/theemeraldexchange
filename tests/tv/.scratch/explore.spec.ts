import { test } from '@playwright/test'
import { installTvMocks } from '../fixtures'
const ROUTES = (process.env.R ?? 'home,search,tv,movies,live,downloads,users,youtube,music').split(',')
test('explore', async ({ page }) => {
  await installTvMocks(page)
  const out = process.env.SHOT_DIR!
  page.on('pageerror', (e) => console.log('PAGEERROR', e.message))
  for (const r of ROUTES) {
    await page.goto(`/?tv=1#/${r}`)
    await page.waitForTimeout(2500)
    await page.screenshot({ path: `${out}/${r}.png` })
    const info = await page.evaluate(() => {
      const a = document.activeElement as HTMLElement
      return `${location.hash} active=${a?.tagName}.${a?.className}:${(a?.textContent ?? '').slice(0, 20)}`
    })
    console.log(r, info)
    const keys = (process.env.KEYS ?? '').split(',').filter(Boolean)
    for (const k of keys) { await page.keyboard.press(k); await page.waitForTimeout(250) }
    if (keys.length) {
      await page.waitForTimeout(800)
      await page.screenshot({ path: `${out}/${r}-keys.png` })
      console.log(r, await page.evaluate(() => { const a = document.activeElement as HTMLElement; return `${location.hash} active=${a?.tagName}.${a?.className}:${(a?.textContent ?? '').slice(0, 20)}` }))
    }
  }
})
