import { test, expect, type Page } from '@playwright/test'
import { installTvMocks } from './fixtures'
import { Remote } from './remote'

// Fourth review round: the highlight never moves by itself. Answers are
// delayed and OK is pressed at the worst moments; a frame-by-frame record of
// what was highlighted shows it was placed once.

type Seen = { t: number; name: string | null }

/** Record, every frame, which control (if any) shows the highlight. The
 *  neutral places (nothing, the screen, a sheet's own box) record as null. */
async function watchHighlight(page: Page) {
  await page.addInitScript(() => {
    const w = window as unknown as { __hl: Seen[]; __hlReset: () => void }
    type Seen = { t: number; name: string | null }
    w.__hl = []
    let last: string | null = null
    w.__hlReset = () => {
      w.__hl = []
      last = null
    }
    const tick = () => {
      const a = document.activeElement as HTMLElement | null
      const neutral = !a || a === document.body || a === document.documentElement || a.matches('main,dialog,[role=dialog],[role=menu],.iptv-player-modal')
      const name = neutral ? null : `${a.tagName}:${(a.getAttribute('aria-label') ?? a.getAttribute('title') ?? a.textContent ?? '').trim().slice(0, 50)}`
      if (name !== last) {
        last = name
        w.__hl.push({ t: Math.round(performance.now()), name })
      }
      requestAnimationFrame(tick)
    }
    requestAnimationFrame(tick)
  })
}
const highlights = (page: Page) =>
  page.evaluate(() => (window as unknown as { __hl: Seen[] }).__hl.filter((h) => h.name !== null).map((h) => h.name as string))
const resetHighlights = (page: Page) => page.evaluate(() => (window as unknown as { __hlReset: () => void }).__hlReset())

const SHELVES = /\/api\/(media\/watch|radarr|sonarr|suggestions|iptv|watchlist)/
const BOOT = /\/api\/(me|auth|limits|telemetry)\b/

/** Every list and detail answers `ms` late (the session itself does not). */
async function delayAnswers(page: Page, ms: number, only?: RegExp) {
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname
    if (route.request().method() !== 'GET' || BOOT.test(path) || (only && !only.test(path))) return route.fallback()
    await new Promise((r) => setTimeout(r, ms))
    await route.fallback()
  })
}

/** Everything the app was asked to do that is not a read. */
function writes(page: Page): string[] {
  const out: string[] = []
  page.on('request', (r) => {
    const u = new URL(r.url())
    if (u.pathname.startsWith('/api/') && r.method() !== 'GET' && !/telemetry|recommender|events/.test(u.pathname)) out.push(`${r.method()} ${u.pathname}`)
  })
  return out
}

test('Home: OK while the shelves are still loading does nothing; the highlight is placed once, on the first card', async ({ page }) => {
  await installTvMocks(page)
  await watchHighlight(page)
  const sent = writes(page)
  await delayAnswers(page, 1500, /\/api\/(media\/watch|radarr|sonarr)/)
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('button', { name: 'Search', exact: true }).first()).toBeVisible()
  // The viewer sees Search and presses OK again and again while the shelves load.
  for (let i = 0; i < 5; i++) {
    await page.waitForTimeout(250)
    expect(await highlights(page), 'nothing is highlighted while loading').toEqual([])
    await page.keyboard.press('Enter')
  }
  const first = page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()
  await expect(first).toBeFocused()
  await page.waitForTimeout(1200)
  expect(await page.evaluate(() => location.hash)).toBe('#/home')
  await expect(page.getByRole('dialog')).toHaveCount(0)
  expect(sent).toEqual([])
  const seen = await highlights(page)
  expect(seen.length, seen.join(' -> ')).toBe(1)
})

test('Home: after the bounded wait the highlight settles on what is there and stays when late shelves land', async ({ page }) => {
  await installTvMocks(page)
  await watchHighlight(page)
  await delayAnswers(page, 6000, SHELVES)
  await page.goto('/?tv=1#/home')
  const search = page.getByRole('button', { name: 'Search', exact: true }).first()
  await expect(search).toBeFocused({ timeout: 6000 })
  const first = page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()
  await expect(first).toBeVisible({ timeout: 10_000 })
  await page.waitForTimeout(1000)
  await expect(search).toBeFocused()
  const seen = await highlights(page)
  expect(seen.length, seen.join(' -> ')).toBe(1)
  // And OK now does what the highlight says.
  await page.keyboard.press('Enter')
  await expect(page).toHaveURL(/#\/search$/)
})

test('every screen: with late answers the highlight appears once, and OK before that does nothing', async ({ page }) => {
  test.setTimeout(180_000)
  await installTvMocks(page)
  await watchHighlight(page)
  const sent = writes(page)
  await delayAnswers(page, 1400)
  for (const route of ['home', 'search', 'tv', 'movies', 'live', 'downloads', 'users', 'youtube', 'music']) {
    await page.goto(`/?tv=1#/${route}`)
    await resetHighlights(page)
    await page.waitForTimeout(700)
    expect(await highlights(page), `${route}: nothing highlighted while loading`).toEqual([])
    await page.keyboard.press('Enter')
    await page.waitForTimeout(500)
    await page.keyboard.press('Enter')
    // Long enough for the answers, the highlight, and any second thoughts.
    await page.waitForTimeout(4300)
    const seen = await highlights(page)
    expect(seen.length, `${route}: ${seen.join(' -> ')}`).toBe(1)
    expect(await page.evaluate(() => location.hash), route).toBe(`#/${route}`)
    await expect(page.locator('dialog[open],[role=dialog],.iptv-player-modal'), route).toHaveCount(0)
  }
  expect(sent).toEqual([])
})

test('a screen reached from another: the pressed button stops being the highlight at once, the new one is placed once', async ({ page }) => {
  await installTvMocks(page)
  await watchHighlight(page)
  const sent = writes(page)
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()).toBeFocused()
  await new Remote(page).goTo(page.getByRole('main').getByRole('button', { name: 'Downloader', exact: true }))
  await delayAnswers(page, 1500)
  await resetHighlights(page)
  await page.keyboard.press('Enter')
  await expect(page).toHaveURL(/#\/downloads$/)
  for (let i = 0; i < 4; i++) {
    await page.waitForTimeout(250)
    await page.keyboard.press('Enter')
  }
  await page.waitForTimeout(3500)
  const seen = (await highlights(page)).filter((n) => !/Downloader/.test(n))
  expect(seen.length, seen.join(' -> ')).toBe(1)
  expect(sent).toEqual([])
  await expect(page).toHaveURL(/#\/downloads$/)
})

test('sheets and dialogs: nothing is highlighted until the sheet has its content, then one control, once', async ({ page }) => {
  await installTvMocks(page)
  await watchHighlight(page)
  const sent = writes(page)
  await page.goto('/?tv=1#/home')
  const card = page.getByRole('region', { name: 'Recently added movies' }).getByRole('button', { name: /Heat/ })
  await new Remote(page).goTo(card)
  await delayAnswers(page, 1500)
  await resetHighlights(page)
  await page.keyboard.press('Enter')
  const sheet = page.getByRole('dialog', { name: 'Heat' })
  await expect(sheet).toBeVisible()
  for (let i = 0; i < 4; i++) {
    await page.waitForTimeout(250)
    expect((await highlights(page)).filter((n) => !n.includes('Heat')), 'no control in the sheet is highlighted while it loads').toEqual([])
    await page.keyboard.press('Enter')
  }
  await expect(sheet).toBeVisible()
  await expect(page.getByTestId('iptv-player-video')).toHaveCount(0)
  await page.waitForTimeout(3500)
  await expect(sheet).toBeVisible()
  let seen = (await highlights(page)).filter((n) => !n.includes('Heat'))
  expect(seen.length, seen.join(' -> ')).toBe(1)
  expect(sent).toEqual([])

  // A dialog over the sheet (a destructive question): one highlight, once.
  await new Remote(page).goTo(sheet.getByRole('button', { name: /^Remove from library/ }))
  await resetHighlights(page)
  await page.keyboard.press('Enter')
  const confirm = page.getByRole('alertdialog').or(page.getByRole('dialog').filter({ hasText: /Remove/ })).last()
  await expect(confirm).toBeVisible()
  await page.waitForTimeout(2500)
  seen = (await highlights(page)).filter((n) => !/Remove from library/.test(n))
  expect(seen.length, seen.join(' -> ')).toBe(1)
  expect(sent).toEqual([])
  await page.keyboard.press('Escape')
  await page.keyboard.press('Escape')

  // The account menu.
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await new Remote(page).goTo(page.getByRole('button', { name: /^Account/ }))
  await resetHighlights(page)
  await page.keyboard.press('Enter')
  await page.waitForTimeout(2500)
  seen = (await highlights(page)).filter((n) => !/^BUTTON:Account/.test(n))
  expect(seen.length, seen.join(' -> ')).toBe(1)
})
