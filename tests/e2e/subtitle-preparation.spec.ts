import { test, expect, type Page } from '@playwright/test'
import {
  ADMIN_USER,
  REGULAR_USER,
  installBackgroundMocks,
  mockMe,
  type MockUser,
} from './helpers/mockApi'

const json = (body: unknown, status = 200) => ({
  status,
  contentType: 'application/json',
  body: JSON.stringify(body),
})

const SAMPLE_COVERAGE = {
  files: 42,
  text_track: 20,
  image_only: 9,
  no_track: 13,
  prepared: 30,
  with_full_track: 24,
  awaiting_generation: 3,
  failed: 3,
  offered_by_source: { embedded: 17, ocr: 7 },
  files_by_language: { eng: 24 },
  tracks_by_sync: { verified: 21, shifted: 3 },
  offset_ms_median: 15,
  offset_ms_worst: 210,
}

async function signedIn(page: Page, user: MockUser, limits: Record<string, unknown> = {}) {
  await installBackgroundMocks(page)
  await page.route('**/api/limits', (route) =>
    route.fulfill(json({ maxMovieGb: 10, mediaEnabled: true, ...limits })),
  )
  await page.route('**/api/admin/updates', (route) =>
    route.fulfill(json({ version: 'v1.0.0', updates: null })),
  )
  await mockMe(page, user)
}

async function openPlaybackMenu(page: Page, user: MockUser) {
  await page.goto('/')
  await page.getByRole('button', { name: new RegExp(user.username) }).click()
  const menu = page.getByRole('menu')
  await menu.getByText('Playback', { exact: true }).click()
  return menu
}

test('admin owner can inspect subtitle status, build cross-midnight .env lines, handle clipboard denial, and lose access under View as user', async ({
  page,
}) => {
  await signedIn(page, ADMIN_USER)
  let coverageRequests = 0
  await page.route('**/api/media/subtitles/coverage', (route) => {
    coverageRequests += 1
    return route.fulfill(json(SAMPLE_COVERAGE))
  })

  const menu = await openPlaybackMenu(page, ADMIN_USER)
  const prep = menu.locator('.subtitle-prep')
  const trigger = prep.locator('.subtitle-prep__summary')
  await expect(trigger).toBeVisible()
  expect(coverageRequests).toBe(0)

  await trigger.click()
  await expect.poll(() => coverageRequests).toBe(1)

  const statValue = (label: string) =>
    prep
      .locator('.subtitle-prep__stat')
      .filter({ has: page.locator('dt', { hasText: new RegExp(`^${label}$`) }) })
      .locator('dd')

  await expect(statValue('Library files')).toHaveText('42')
  await expect(statValue('Picture-only tracks')).toHaveText('9')
  await expect(statValue('Checked')).toHaveText('30')
  await expect(statValue('Full subtitles ready')).toHaveText('24')
  await expect(statValue('Failed')).toHaveText('3')

  await prep.getByLabel('Start time').selectOption('02:00')
  await prep.getByLabel('End time').selectOption('02:00')
  await expect(prep.getByText('Start and end times must be different.', { exact: true })).toBeVisible()
  await expect(prep.getByRole('button', { name: 'Copy .env lines' })).toBeDisabled()

  await prep.getByLabel('Start time').selectOption('23:30')
  await prep.getByLabel('End time').selectOption('06:00')
  await prep.getByLabel('OCR workers').selectOption('2')
  await prep.getByLabel('Subtitle cache limit').selectOption('8192')

  const expected =
    'MEDIA_SUBTITLE_WINDOW=23:30-06:00\nTRANSCODER_OCR_THREADS=2\nTRANSCODER_SUBCACHE_MAX_MB=8192'
  await expect(prep.getByLabel('Suggested .env lines')).toHaveValue(expected)
  await expect(prep.getByText(/Runs overnight across midnight/i)).toBeVisible()

  await page.evaluate(() => {
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText: () => Promise.reject(new DOMException('Denied', 'NotAllowedError')) },
    })
  })
  await prep.getByRole('button', { name: 'Copy .env lines' }).click()
  await expect(
    prep.getByText(
      'Clipboard access was blocked. The lines are selected so you can copy them manually.',
      { exact: true },
    ),
  ).toBeVisible()

  // Toggle View as user and reopen the menu/disclosure if the toggle closed it.
  await menu.getByRole('switch', { name: 'View as user' }).click()
  if (!(await menu.isVisible())) {
    await page.getByRole('button', { name: new RegExp(ADMIN_USER.username) }).click()
  }
  const playback = menu.locator('.playback-settings')
  if (!(await playback.evaluate((el) => el.hasAttribute('open')))) {
    await menu.getByText('Playback', { exact: true }).click()
  }
  await expect(menu.getByText('Autoplay next episode', { exact: true })).toBeVisible()
  await expect(menu.locator('.subtitle-prep')).toHaveCount(0)
  expect(coverageRequests).toBe(1)
})

test('regular users never see Subtitle preparation or trigger coverage requests', async ({
  page,
}) => {
  await signedIn(page, REGULAR_USER)
  let coverageRequests = 0
  await page.route('**/api/media/subtitles/coverage', (route) => {
    coverageRequests += 1
    return route.fulfill(json(SAMPLE_COVERAGE))
  })

  const menu = await openPlaybackMenu(page, REGULAR_USER)
  await expect(menu.getByText('Autoplay next episode', { exact: true })).toBeVisible()
  await expect(menu.locator('.subtitle-prep')).toHaveCount(0)
  expect(coverageRequests).toBe(0)
})

test('mobile 375px drawer recovers on Retry and keeps lines selectable without widening the menu', async ({
  page,
}) => {
  await page.setViewportSize({ width: 375, height: 812 })
  await signedIn(page, ADMIN_USER)
  let attempts = 0
  await page.route('**/api/media/subtitles/coverage', (route) => {
    attempts += 1
    return attempts === 1
      ? route.fulfill(json({ error: 'unavailable' }, 503))
      : route.fulfill(json(SAMPLE_COVERAGE))
  })

  const menu = await openPlaybackMenu(page, ADMIN_USER)
  const prep = menu.locator('.subtitle-prep')
  const summary = prep.locator('.subtitle-prep__summary')
  await summary.click()

  await expect(prep.getByText('Subtitle status is unavailable right now.', { exact: true })).toBeVisible()
  await prep.getByRole('button', { name: 'Retry' }).click()
  await expect(
    prep.locator('.subtitle-prep__stat').filter({ has: page.locator('dt', { hasText: /^Library files$/ }) }).locator('dd'),
  ).toHaveText('42')
  expect(attempts).toBe(2)

  await summary.scrollIntoViewIfNeeded()
  const summaryBox = (await summary.boundingBox())!
  expect(summaryBox.height).toBeLessThan(48)

  const snippet = prep.getByLabel('Suggested .env lines')
  await snippet.scrollIntoViewIfNeeded()
  const snippetBox = (await snippet.boundingBox())!
  expect(snippetBox.x).toBeGreaterThanOrEqual(0)
  expect(snippetBox.x + snippetBox.width).toBeLessThanOrEqual(375)

  const overflow = await page.locator('.user-menu__dropdown').evaluate((el) => ({
    scrollWidth: el.scrollWidth,
    clientWidth: el.clientWidth,
  }))
  expect(overflow.scrollWidth).toBeLessThanOrEqual(overflow.clientWidth + 1)
})
