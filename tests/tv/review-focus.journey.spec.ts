import { test, expect, type Page } from '@playwright/test'
import { MOVIES, SERIES, installTvMocks, json } from './fixtures'

// Regressions an independent review of the TV build found. The earlier
// journeys missed them because their helper walked straight to a named
// control; these press Enter on whatever holds focus when a screen opens,
// which is what a viewer does.

const video = (page: Page) => page.getByTestId('iptv-player-video')
const focusedName = (page: Page) =>
  page.evaluate(() => {
    const a = document.activeElement as HTMLElement | null
    return a ? `${a.tagName}:${(a.getAttribute('aria-label') ?? a.textContent ?? '').trim()}` : ''
  })

/** Plex knows every library title, like a household that still has Plex. */
async function withPlex(page: Page) {
  const byTmdb = Object.fromEntries([...MOVIES, ...SERIES].map((t) => [String(t.tmdbId), String(40000 + t.id)]))
  const byTvdb = Object.fromEntries(SERIES.map((t) => [String(t.tvdbId), String(40000 + t.id)]))
  await page.route('**/api/plex/library-links', (r) =>
    r.fulfill(json({ movie: { byTmdb, byTvdb: {}, byImdb: {} }, tv: { byTmdb, byTvdb, byImdb: {} } })),
  )
  await page.route('**/api/plex/server-id', (r) => r.fulfill(json({ serverId: 'srv-1' })))
}

test('a movie sheet opens on its play action even when that arrives late; Enter plays', async ({ page }) => {
  await installTvMocks(page)
  await withPlex(page)
  // The local library (what makes "Play Direct here" exist) answers late,
  // after the sheet has opened and the dialog has focused something else.
  let release: () => void = () => {}
  const held = new Promise<void>((resolve) => (release = resolve))
  await page.route('**/api/media/movies**', async (route) => {
    await held
    await route.fallback()
  })
  await page.goto('/?tv=1#/movies/4')
  const sheet = page.getByRole('dialog', { name: MOVIES[3].title })
  await expect(sheet).toBeVisible()
  await page.waitForTimeout(700) // focus has settled on what exists so far
  await expect(sheet.getByRole('button', { name: /Play Direct here|^Resume/ })).toHaveCount(0)
  release()
  const play = sheet.getByRole('button', { name: /Play Direct here|^Resume/ })
  await expect(play).toBeFocused()
  // No hand-off to an app a TV cannot open, and no dead button in its place.
  await expect(sheet.getByText(/Play in Plex/)).toHaveCount(0)
  await expect(sheet.getByText(/Plays in Plex only/)).toHaveCount(0)
  await expect(page.locator('a[target="_blank"]:visible')).toHaveCount(0)

  await page.keyboard.press('Enter')
  await expect(video(page)).toHaveCount(1)
  await expect.poll(() => video(page).evaluate((v: HTMLVideoElement) => v.currentTime), { timeout: 20_000 }).toBeGreaterThan(0)
})

test('once the viewer has moved, a late play action does not pull focus back', async ({ page }) => {
  await installTvMocks(page)
  let release: () => void = () => {}
  const held = new Promise<void>((resolve) => (release = resolve))
  await page.route('**/api/media/movies**', async (route) => {
    await held
    await route.fallback()
  })
  await page.goto('/?tv=1#/movies/4')
  const sheet = page.getByRole('dialog', { name: MOVIES[3].title })
  await expect(sheet).toBeVisible()
  await page.waitForTimeout(1500) // the sheet's other sections have rendered
  await page.keyboard.press('ArrowDown')
  const chosen = await focusedName(page)
  release()
  await expect(sheet.getByRole('button', { name: /Play Direct here|^Resume/ })).toBeVisible()
  await page.waitForTimeout(600)
  expect(await focusedName(page)).toBe(chosen)
})

test('a show sheet opens on its play action; Enter plays an episode', async ({ page }) => {
  const log = await installTvMocks(page)
  await withPlex(page)
  await page.goto('/?tv=1#/tv/2')
  const sheet = page.getByRole('dialog', { name: SERIES[1].title })
  await expect(sheet).toBeVisible()
  await expect.poll(() => focusedName(page)).toMatch(/^BUTTON:(Play|Resume|Start|Watch)/)
  await expect(sheet.getByText(/Play in Plex/)).toHaveCount(0)
  await page.keyboard.press('Enter')
  await expect(video(page)).toHaveCount(1)
  expect(log.playback.at(-1)?.path).toMatch(/\/playback\/episode\/\d+$/)
})

test('a title only Plex can play says so in words instead of a dead button', async ({ page }) => {
  await installTvMocks(page)
  await withPlex(page)
  // No local library: nothing can be played in the app.
  await page.route('**/api/limits', (r) =>
    r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true, mediaEnabled: false, sonarrEnabled: true, radarrEnabled: true, sabEnabled: true })),
  )
  await page.goto('/?tv=1#/movies/4')
  const sheet = page.getByRole('dialog', { name: MOVIES[3].title })
  await expect(sheet.getByRole('status').filter({ hasText: 'Plays in Plex only' })).toBeVisible()
  await expect(sheet.getByRole('link')).toHaveCount(0)
  await expect(sheet.getByRole('button', { name: /Play/ })).toHaveCount(0)
  // Outside TV mode the link is still there.
  await page.goto('/?tv=0#/movies/4')
  await expect(page.getByRole('dialog', { name: MOVIES[3].title }).getByRole('link', { name: /Play in Plex/ })).toBeVisible()
})

test('Home opens on the first card however late the shelves arrive, unless the viewer has pressed a key', async ({ page }) => {
  await installTvMocks(page)
  // Every shelf source answers after eight seconds.
  let release: () => void = () => {}
  const held = new Promise<void>((resolve) => (release = resolve))
  for (const pattern of ['**/api/media/watch', '**/api/radarr/api/v3/movie', '**/api/sonarr/api/v3/series', '**/api/suggestions/**', '**/api/iptv/**']) {
    await page.route(pattern, async (route) => {
      await held
      await route.fallback()
    })
  }
  await page.goto('/?tv=1#/home')
  // With no shelf yet, the only controls are the top bar's.
  await expect.poll(() => focusedName(page)).toBe('BUTTON:Search')
  await page.waitForTimeout(8000)
  release()
  const first = page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()
  await expect(first).toBeFocused()

  // A viewer who already moved keeps their place when the shelves land.
  let release2: () => void = () => {}
  const held2 = new Promise<void>((resolve) => (release2 = resolve))
  for (const pattern of ['**/api/media/watch', '**/api/radarr/api/v3/movie', '**/api/sonarr/api/v3/series', '**/api/suggestions/**', '**/api/iptv/**']) {
    await page.route(pattern, async (route) => {
      await held2
      await route.fallback()
    })
  }
  await page.reload()
  await expect.poll(() => focusedName(page)).toMatch(/^BUTTON:/)
  await page.keyboard.press('ArrowUp')
  await page.keyboard.press('ArrowRight')
  const chosen = await focusedName(page)
  release2()
  await expect(page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()).toBeVisible()
  await page.waitForTimeout(500)
  expect(await focusedName(page)).toBe(chosen)
})
