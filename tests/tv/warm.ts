import { chromium, type FullConfig } from '@playwright/test'

// Vite bundles the dependencies it first meets while a page is open, then
// reloads that page. Have it happen here, not in the middle of the first test.
export default async function warm(config: FullConfig) {
  const browser = await chromium.launch()
  const page = await browser.newPage()
  await page.goto(`${config.projects[0].use.baseURL}/?tv=1#/music`)
  await page.waitForLoadState('networkidle')
  await browser.close()
}
