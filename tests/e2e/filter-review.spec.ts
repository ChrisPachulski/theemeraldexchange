import { readFileSync } from 'fs'
import { test, expect, type Page } from '@playwright/test'
import { ADMIN_USER, REGULAR_USER, installBackgroundMocks, mockMe, type MockUser } from './helpers/mockApi'

// The admin's review of what the scene detector found (#/review): from the
// menu to a signed-off category, against a small in-memory media-core that
// keeps the statuses. The clip is the one family-filters.spec.ts describes.

const WEBM = readFileSync('tests/fixtures/webm/family-filters-30s.webm')
type Mark = {
  id: number
  category: string
  level: number
  start_ms: number
  end_ms: number
  action: string
  source: string
  confidence: number | null
  detector: string | null
  note: string | null
  status: string
}
const suggestion = (id: number, over: Partial<Mark> = {}): Mark => ({
  id, category: 'violence', level: 2, start_ms: id * 10_000, end_ms: id * 10_000 + 4_000, action: 'skip',
  source: 'detected', confidence: 0.5, detector: 'clip-zs', note: null, status: 'suggested', ...over,
})

const json = (body: unknown, status = 200) => ({ status, contentType: 'application/json', body: JSON.stringify(body) })

async function setup(page: Page, marks: Mark[], opts: { user?: MockUser; filters?: unknown; reports?: unknown[] } = {}) {
  const state = { marks, reviewed: [] as string[], writes: [] as string[], watch: 0 }
  const analysis = {
    analyzer_version: '0.1.0', analyzed_at: '2026-01-01T00:00:00Z', duration_ms: 1_200_000, analysis_secs: 1,
    checked: ['violence', 'sex', 'language', 'flashing'],
  }
  await installBackgroundMocks(page)
  await mockMe(page, opts.user ?? ADMIN_USER)
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, mediaEnabled: true })))
  await page.route('**/api/policy', (r) =>
    r.fulfill(json({ maxContentRating: null, allowedSections: null, kid: false, ...(opts.filters ? { filters: opts.filters } : {}) })),
  )
  await page.route('**/api/media/**', async (route) => {
    const req = route.request()
    const url = new URL(req.url())
    const p = url.pathname.replace('/api/media', '')
    const method = req.method()
    if (p === '/playback/movie/7') {
      return route.fulfill(json({ delivery: 'progressive', url: '/api/media/stream/movie/7?t=tok', durationSecs: 30, subtitle: null }))
    }
    if (p.startsWith('/stream/')) {
      const range = /bytes=(\d+)-(\d*)/.exec(req.headers()['range'] ?? '')
      const start = range ? Number(range[1]) : 0
      const end = range?.[2] ? Number(range[2]) : WEBM.length - 1
      return route.fulfill({
        status: range ? 206 : 200,
        contentType: 'video/webm',
        headers: { 'Accept-Ranges': 'bytes', ...(range ? { 'Content-Range': `bytes ${start}-${end}/${WEBM.length}` } : {}) },
        body: WEBM.subarray(start, end + 1),
      })
    }
    const count = (status: string) => state.marks.filter((m) => m.status === status).length
    if (p === '/content-marks/review') {
      return route.fulfill(
        url.searchParams.has('media_id')
          ? json({ title: 'Test Film', auto: ['language'], analysis: { ...analysis, reviewed: state.reviewed }, items: state.marks })
          : json({
              auto: ['language'],
              films: [
                { media_kind: 'movie', media_id: 7, title: 'Test Film', suggested: count('suggested'), approved: count('approved'), rejected: count('rejected'), checked: analysis.checked, reviewed: state.reviewed, analyzed_at: analysis.analyzed_at },
                { media_kind: 'episode', media_id: 101, title: 'Test Show S01E01 · Chapter 1', suggested: 0, approved: 3, rejected: 9, checked: analysis.checked, reviewed: ['violence', 'sex', 'flashing'], analyzed_at: analysis.analyzed_at },
              ],
            }),
      )
    }
    if (p === '/content-marks/reviewed') {
      const { categories } = req.postDataJSON() as { categories: string[] }
      if (state.marks.some((m) => m.status === 'suggested' && categories.includes(m.category))) return route.fulfill(json({ error: 'conflict' }, 409))
      state.reviewed = [...state.reviewed, ...categories]
      return route.fulfill(json({ ok: true, reviewed: state.reviewed }))
    }
    if (p === '/content-marks/manual') {
      const b = req.postDataJSON() as Mark
      const id = 1000 + state.marks.length
      state.marks = [...state.marks, { ...suggestion(id), ...b, id, source: 'manual', status: 'approved' }]
      return route.fulfill(json({ ok: true, id }))
    }
    const one = /^\/content-marks\/(\d+)$/.exec(p)
    if (one && method === 'PUT') {
      const id = Number(one[1])
      const patch = req.postDataJSON() as Partial<Mark>
      state.writes.push(`${id} ${JSON.stringify(patch)}`)
      state.marks = state.marks.map((m) => (m.id === id ? { ...m, ...patch } : m))
      return route.fulfill(json({ ok: true, mark: state.marks.find((m) => m.id === id) }))
    }
    if (p === '/content-reports') return route.fulfill(json({ missed: 0, wrong_cut: 0, items: opts.reports ?? [] }))
    if (p === '/movies') {
      return route.fulfill(json({ items: [{ id: 7, tmdb_id: 700, imdb_id: null, title: 'Test Film', year: 2020, added_at: '2026-01-01T00:00:00Z', file_id: 1 }], total: 1 }))
    }
    if (p === '/watch' && method === 'POST') state.watch += 1
    if (p === '/watch' || p === '/markers') return route.fulfill(json({ items: [] }))
    if (p === '/shows') return route.fulfill(json({ items: [], total: 0 }))
    return route.fulfill(json({}))
  })
  return state
}

const row = (page: Page, n: number) => page.getByRole('list', { name: /marks$/ }).getByRole('listitem').nth(n)
const statusOf = (page: Page, n: number) => row(page, n).locator('.review__status')

test('from the menu to a signed-off category', async ({ page }) => {
  const state = await setup(
    page,
    [suggestion(1), suggestion(2), suggestion(3), suggestion(4), suggestion(5, { category: 'sex', level: 1 })],
    { filters: { violence: { action: 'skip', minLevel: 1 } }, reports: [{ id: 1, sub: 'plex:1', kind: 'missed', position_ms: 15_000, category: null, created_at: '2026-01-01T00:00:00Z' }] },
  )
  await page.goto('/#/home')
  await page.getByRole('button', { name: /Admin/ }).click()
  await page.getByRole('link', { name: /Review what the filters found/ }).click()
  await expect(page.getByText('1 title has suggestions waiting.')).toBeVisible()
  await page.getByRole('link', { name: /Test Film/ }).click()

  // Four violent suggestions, and the viewer's report between the first two.
  await expect(row(page, 1)).toContainText('A viewer says something was missed here')
  await expect(row(page, 0)).toBeFocused()

  // Play the first: from 5 s before, straight through the scene although this
  // admin's own filters would skip it, and without touching watch progress.
  await page.keyboard.press('Space')
  const player = page.getByRole('dialog', { name: 'Test Film' })
  await expect(player.getByText(/Violence -- Moderate -- 0:10.0 to 0:14.0/)).toBeVisible()
  const video = player.locator('video')
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime), { timeout: 20_000 }).toBeGreaterThan(4.9)
  expect(await video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeLessThan(9)
  await video.evaluate((v: HTMLVideoElement) => {
    const w = window as Window & { __jump?: number }
    let last = v.currentTime
    w.__jump = 0
    v.addEventListener('timeupdate', () => {
      w.__jump = Math.max(w.__jump!, v.currentTime - last)
      last = v.currentTime
    })
  })
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime), { timeout: 20_000 }).toBeGreaterThan(11.5)
  expect(await page.evaluate(() => (window as Window & { __jump?: number }).__jump)).toBeLessThan(1.5)

  // Decide right there; the next waiting one has the focus.
  await page.keyboard.press('a')
  await expect(player).toHaveCount(0)
  await expect(statusOf(page, 0)).toHaveText('Approved')
  await expect(row(page, 2)).toBeFocused()
  expect(state.watch).toBe(0)

  await page.keyboard.press('r')
  await expect(statusOf(page, 2)).toHaveText('Rejected')
  await page.keyboard.press('u')
  await expect(statusOf(page, 2)).toHaveText('To review')
  await expect(row(page, 2)).toBeFocused()

  // Its end was half a second late.
  await page.keyboard.press('e')
  await page.getByRole('button', { name: 'End half a second earlier' }).click()
  await expect(row(page, 2).getByRole('textbox', { name: 'End' })).toHaveValue('0:23.5')

  const done = page.getByRole('button', { name: 'Done with violence' })
  await expect(done).toBeDisabled()
  await expect(page.getByText('3 still waiting for a decision.')).toBeVisible()
  await page.getByRole('button', { name: 'Reject all' }).click()
  const confirm = page.getByRole('dialog')
  await expect(confirm.getByText('Reject all 3 suggestions in violence?')).toBeVisible()
  await confirm.getByRole('button', { name: 'Reject all' }).click()
  await expect(page.getByText('To review')).toHaveCount(0)

  // Undo works from the keyboard right after the dialog, then redo it.
  await page.keyboard.press('u')
  await expect(statusOf(page, 4)).toHaveText('To review')
  await page.getByRole('button', { name: 'Reject all' }).click()
  await page.getByRole('dialog').getByRole('button', { name: 'Reject all' }).click()

  await expect(done).toBeEnabled()
  await done.click()
  await expect(page.getByText('Violence is signed off.')).toBeVisible()
  await expect(page.getByRole('tab', { name: /^Sex/ })).toHaveAttribute('aria-selected', 'true')
  expect(state.reviewed).toEqual(['violence'])
  expect(state.marks.map((m) => m.status)).toEqual(['approved', 'rejected', 'rejected', 'rejected', 'suggested'])
  expect(state.marks[1].end_ms).toBe(23_500)

  await page.goBack()
  await expect(page.getByRole('link', { name: /Test Film/ })).toContainText('1 to review')
})

test('a hundred suggestions go as fast as the keys', async ({ page }) => {
  test.slow() // a software-rendered backdrop repaints on every key
  const state = await setup(page, Array.from({ length: 100 }, (_, i) => suggestion(i + 1)))
  await page.goto('/#/review/movie/7')
  await expect(row(page, 0)).toBeFocused()
  const started = Date.now()
  for (let i = 0; i < 100; i++) await page.keyboard.press(i % 3 === 0 ? 'a' : 'r')
  await expect(page.getByText('No suggestions are waiting.')).toBeVisible()
  test.info().annotations.push({ type: 'measured', description: `100 decisions in ${Date.now() - started} ms` })
  console.log(test.info().annotations.at(-1)?.description)
  await expect.poll(() => state.writes.length).toBe(100)
  expect(state.marks.filter((m) => m.status === 'approved')).toHaveLength(34)
})

test('an admin adds a mark by hand from the player, and it is in the list', async ({ page }) => {
  await setup(page, [suggestion(1)])
  await page.goto('/#/review/movie/7')
  await row(page, 0).getByRole('button', { name: /Play from before/ }).click()
  const player = page.getByRole('dialog', { name: 'Test Film' })
  await expect.poll(() => player.locator('video').evaluate((v: HTMLVideoElement) => v.currentTime), { timeout: 20_000 }).toBeGreaterThan(5)
  await page.mouse.move(200, 200)
  await player.getByRole('button', { name: 'Family filters' }).click()
  const start = player.getByRole('textbox', { name: 'Start' })
  await start.fill('0:20')
  await start.press('Enter')
  await player.getByRole('button', { name: 'Add mark' }).click()
  await expect(player.getByText(/Added for everyone/)).toBeVisible()
  // Escape closes the panel, then the player.
  await page.keyboard.press('Escape')
  await page.keyboard.press('Escape')
  await expect(player).toHaveCount(0)
  await expect(row(page, 1)).toContainText('Added by hand')
  await expect(row(page, 1)).toContainText('0:20.0')
})

test('a film’s own page links to its review; a member gets neither', async ({ page, browser }) => {
  const movie = {
    id: 3, title: 'Test Film', tmdbId: 700, year: 2020, status: 'released', images: [], monitored: true, hasFile: true, isAvailable: true,
    qualityProfileId: 1, rootFolderPath: '/movies', added: '2026-01-01T00:00:00Z', sizeOnDisk: 1,
  }
  await setup(page, [suggestion(1)])
  await page.route('**/api/radarr/api/v3/movie', (r) => r.fulfill(json([movie])))
  await page.goto('/#/movies/3')
  await page.getByRole('link', { name: 'Review family filters' }).click()
  await expect(page).toHaveURL(/#\/review\/movie\/7$/)
  await expect(row(page, 0)).toBeVisible()

  const member = await (await browser.newContext({ baseURL: test.info().project.use.baseURL })).newPage()
  await setup(member, [suggestion(1)], { user: REGULAR_USER })
  await member.route('**/api/radarr/api/v3/movie', (r) => r.fulfill(json([movie])))
  await member.goto('/#/review/movie/7')
  await expect(member).toHaveURL(/#\/home$/)
  await member.goto('/#/movies/3')
  await expect(member.getByRole('dialog', { name: 'Test Film' })).toBeVisible()
  await expect(member.getByRole('link', { name: 'Review family filters' })).toHaveCount(0)
})
