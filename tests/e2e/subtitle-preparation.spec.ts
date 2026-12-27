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

type ScheduleRecord = {
  mode: 'off' | 'inherit' | 'window'
  window: string | null
  timezone: string
  available: boolean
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

test('admin owner can manage live subtitle schedule, retry failed saves, reopen persisted state, copy .env lines, and lose access under View as user', async ({
  page,
}) => {
  await signedIn(page, ADMIN_USER)
  let coverageRequests = 0
  let scheduleGets = 0
  let schedulePuts = 0
  const putPayloads: unknown[] = []
  let schedule: ScheduleRecord = {
    mode: 'inherit',
    window: null,
    timezone: 'UTC+00:00',
    available: true,
  }

  await page.route('**/api/media/subtitles/coverage', (route) => {
    coverageRequests += 1
    return route.fulfill(json(SAMPLE_COVERAGE))
  })
  await page.route('**/api/media/subtitles/schedule', (route) => {
    if (route.request().method() === 'PUT') {
      schedulePuts += 1
      const body = route.request().postDataJSON() as Record<string, unknown>
      putPayloads.push(body)
      if (schedulePuts === 1) {
        return route.fulfill(json({ error: 'save_failed' }, 500))
      }
      if (body.mode === 'window') {
        schedule = { mode: 'window', window: String(body.window), timezone: 'UTC+00:00', available: true }
      } else if (body.mode === 'off') {
        schedule = { mode: 'off', window: null, timezone: 'UTC+00:00', available: true }
      } else {
        schedule = { mode: 'inherit', window: '02:00-06:00', timezone: 'UTC+00:00', available: true }
      }
      return route.fulfill(json(schedule))
    }
    scheduleGets += 1
    return route.fulfill(json(schedule))
  })

  const menu = await openPlaybackMenu(page, ADMIN_USER)
  const prep = menu.locator('.subtitle-prep')
  const trigger = prep.locator('.subtitle-prep__summary')
  await expect(trigger).toBeVisible()
  expect(coverageRequests).toBe(0)
  expect(scheduleGets).toBe(0)

  await trigger.click()
  await expect.poll(() => coverageRequests).toBe(1)
  await expect.poll(() => scheduleGets).toBe(1)

  const statValue = (label: string) =>
    prep
      .locator('.subtitle-prep__stat')
      .filter({ has: page.locator('dt', { hasText: new RegExp(`^${label}$`) }) })
      .locator('dd')

  await expect(statValue('Active schedule')).toHaveText('Disabled (server default)')
  await expect(statValue('Server clock')).toHaveText('UTC+00:00')
  await expect(statValue('Library files')).toHaveText('42')
  await expect(statValue('Picture-only tracks')).toHaveText('9')
  await expect(statValue('Checked')).toHaveText('30')
  await expect(statValue('Full subtitles ready')).toHaveText('24')
  await expect(statValue('Failed')).toHaveText('3')

  // Guard equal times.
  await prep.getByLabel('Start time').fill('02:00')
  await prep.getByLabel('End time').fill('02:00')
  await expect(prep.getByText('Start and end times must be different.', { exact: true })).toBeVisible()
  await expect(prep.getByRole('button', { name: 'Save' })).toBeDisabled()

  // Set minute-precision overnight draft; confirmed server state stays unchanged until save succeeds.
  await prep.getByLabel('Start time').fill('23:17')
  await prep.getByLabel('End time').fill('06:01')
  await expect(statValue('Active schedule')).toHaveText('Disabled (server default)')
  await expect(prep.getByText(/Runs overnight across midnight on the server clock \(UTC\+00:00\)/i)).toBeVisible()

  // First PUT fails: honest error shown, confirmed state unchanged, draft preserved.
  await prep.getByRole('button', { name: 'Save' }).click()
  await expect(prep.getByText('Could not save the subtitle schedule right now.', { exact: true })).toBeVisible()
  await expect(statValue('Active schedule')).toHaveText('Disabled (server default)')
  await expect(prep.getByLabel('Start time')).toHaveValue('23:17')
  await expect(prep.getByLabel('End time')).toHaveValue('06:01')

  // Retry succeeds and updates confirmed server state.
  await prep.getByRole('button', { name: 'Retry save' }).click()
  await expect(statValue('Active schedule')).toHaveText('23:17-06:01 (custom)')
  await expect(prep.getByText('Saved custom window 23:17-06:01 (UTC+00:00).', { exact: true })).toBeVisible()

  // Close and reopen to confirm persisted server state reloads via fresh GET.
  await trigger.click()
  await expect(prep.locator('.subtitle-prep__body')).toHaveCount(0)
  await trigger.click()
  await expect.poll(() => scheduleGets).toBe(2)
  await expect(statValue('Active schedule')).toHaveText('23:17-06:01 (custom)')
  await expect(prep.getByLabel('Start time')).toHaveValue('23:17')
  await expect(prep.getByLabel('End time')).toHaveValue('06:01')

  // Disable and reset to server default.
  await prep.getByRole('button', { name: 'Disable' }).click()
  await expect(statValue('Active schedule')).toHaveText('Disabled')
  await prep.getByRole('button', { name: 'Use server default' }).click()
  await expect(statValue('Active schedule')).toHaveText('02:00-06:00 (server default)')

  expect(putPayloads).toEqual([
    { mode: 'window', window: '23:17-06:01' },
    { mode: 'window', window: '23:17-06:01' },
    { mode: 'off' },
    { mode: 'inherit' },
  ])

  // Optional advanced .env copy and clipboard denial fallback.
  await prep.getByLabel('Start time').fill('23:17')
  await prep.getByLabel('End time').fill('06:01')
  await prep.getByText('Advanced startup settings (.env)', { exact: true }).click()
  await prep.getByLabel('OCR workers').selectOption('2')
  await prep.getByLabel('Subtitle cache limit').selectOption('8192')

  const expected =
    'MEDIA_SUBTITLE_WINDOW=23:17-06:01\nTRANSCODER_OCR_THREADS=2\nTRANSCODER_SUBCACHE_MAX_MB=8192'
  await expect(prep.getByLabel('Suggested .env lines')).toHaveValue(expected)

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
  expect(coverageRequests).toBe(2)
  expect(scheduleGets).toBe(2)
})

test('regular users never see Subtitle preparation or trigger coverage or schedule requests', async ({
  page,
}) => {
  await signedIn(page, REGULAR_USER)
  let coverageRequests = 0
  let scheduleRequests = 0
  await page.route('**/api/media/subtitles/coverage', (route) => {
    coverageRequests += 1
    return route.fulfill(json(SAMPLE_COVERAGE))
  })
  await page.route('**/api/media/subtitles/schedule', (route) => {
    scheduleRequests += 1
    return route.fulfill(json({ mode: 'inherit', window: null, timezone: 'UTC+00:00', available: true }))
  })

  const menu = await openPlaybackMenu(page, REGULAR_USER)
  await expect(menu.getByText('Autoplay next episode', { exact: true })).toBeVisible()
  await expect(menu.locator('.subtitle-prep')).toHaveCount(0)
  expect(coverageRequests).toBe(0)
  expect(scheduleRequests).toBe(0)
})

test('mobile 375px drawer saves, retries failed PUT, reopens persisted schedule, recovers coverage, and avoids overflow', async ({
  page,
}) => {
  await page.setViewportSize({ width: 375, height: 812 })
  await signedIn(page, ADMIN_USER)
  let coverageAttempts = 0
  let scheduleGets = 0
  let schedulePuts = 0
  let schedule: ScheduleRecord = {
    mode: 'inherit',
    window: null,
    timezone: 'America/Los_Angeles',
    available: true,
  }

  await page.route('**/api/media/subtitles/coverage', (route) => {
    coverageAttempts += 1
    return coverageAttempts === 1
      ? route.fulfill(json({ error: 'unavailable' }, 503))
      : route.fulfill(json(SAMPLE_COVERAGE))
  })
  await page.route('**/api/media/subtitles/schedule', (route) => {
    if (route.request().method() === 'PUT') {
      schedulePuts += 1
      if (schedulePuts === 1) {
        return route.fulfill(json({ error: 'unavailable' }, 503))
      }
      const body = route.request().postDataJSON() as { mode: 'window'; window: string }
      schedule = { mode: 'window', window: body.window, timezone: 'America/Los_Angeles', available: true }
      return route.fulfill(json(schedule))
    }
    scheduleGets += 1
    return route.fulfill(json(schedule))
  })

  const menu = await openPlaybackMenu(page, ADMIN_USER)
  const prep = menu.locator('.subtitle-prep')
  const summary = prep.locator('.subtitle-prep__summary')
  await summary.click()

  await expect(prep.getByText('Subtitle status is unavailable right now.', { exact: true })).toBeVisible()
  await prep.getByRole('button', { name: 'Retry' }).click()

  const statValue = (label: string) =>
    prep
      .locator('.subtitle-prep__stat')
      .filter({ has: page.locator('dt', { hasText: new RegExp(`^${label}$`) }) })
      .locator('dd')

  await expect(statValue('Library files')).toHaveText('42')
  expect(coverageAttempts).toBe(2)

  // Save overnight minute-precision window, fail once, then retry and reopen.
  await prep.getByLabel('Start time').fill('23:17')
  await prep.getByLabel('End time').fill('06:01')
  await prep.getByRole('button', { name: 'Save' }).click()
  await expect(prep.getByText('Could not save the subtitle schedule right now.', { exact: true })).toBeVisible()
  await prep.getByRole('button', { name: 'Retry save' }).click()
  await expect(statValue('Active schedule')).toHaveText('23:17-06:01 (custom)')

  await summary.click()
  await expect(prep.locator('.subtitle-prep__body')).toHaveCount(0)
  await summary.click()
  await expect.poll(() => scheduleGets).toBe(2)
  await expect(statValue('Active schedule')).toHaveText('23:17-06:01 (custom)')
  await expect(statValue('Server clock')).toHaveText('America/Los_Angeles')

  await summary.scrollIntoViewIfNeeded()
  const summaryBox = (await summary.boundingBox())!
  expect(summaryBox.height).toBeLessThan(48)

  await prep.getByText('Advanced startup settings (.env)', { exact: true }).click()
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
