import { readFileSync } from 'fs'
import { test, expect, type Page } from '@playwright/test'
import { REGULAR_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'

// Family filters in a real browser: a person's filters steer a real <video>
// past a skip cut and silence a mute cut. The jsdom tests pin the logic; this
// pins what is presented, read from requestVideoFrameCallback's mediaTime.
// The clip is 30 s, 24 fps, VP8 + Opus, generated once with lavfi only:
//   ffmpeg -f lavfi -i "testsrc2=size=160x90:rate=24:duration=30" \
//     -f lavfi -i "sine=frequency=330:duration=30" -c:v libvpx -b:v 40k -g 24 \
//     -pix_fmt yuv420p -c:a libopus -b:a 16k tests/fixtures/webm/family-filters-30s.webm

const WEBM = readFileSync('tests/fixtures/webm/family-filters-30s.webm')
const SHOW = { id: 5, tmdb_id: 900, tvdb_id: 500, title: 'Test Show', year: 2020, added_at: '2026-01-01T00:00:00Z' }
const EPISODE = { id: 101, show_id: 5, season: 1, episode: 1, title: 'Chapter 1', air_date: null, file_id: 201 }
const SERIES = {
  id: 11,
  title: 'Test Show',
  tvdbId: 500,
  tmdbId: 900,
  year: 2020,
  status: 'ended',
  images: [],
  seasons: [{ seasonNumber: 1, monitored: true, statistics: { episodeCount: 1, totalEpisodeCount: 1, episodeFileCount: 1 } }],
  statistics: { seasonCount: 1, episodeCount: 1, totalEpisodeCount: 1, episodeFileCount: 1, sizeOnDisk: 0 },
  monitored: true,
  qualityProfileId: 1,
  rootFolderPath: '/tv',
  added: '2026-01-01T00:00:00Z',
}
const SKIP = { start: 4, end: 9 }
const MUTE = { start: 11, end: 12 }
const MARKS = [
  { id: 1, category: 'violence', level: 3, start_ms: SKIP.start * 1000, end_ms: SKIP.end * 1000, action: 'skip', source: 'detected', confidence: 0.9 },
  { id: 2, category: 'language', level: 3, start_ms: MUTE.start * 1000, end_ms: MUTE.end * 1000, action: 'mute', source: 'detected', confidence: 1 },
]
const FILTERS = { violence: { action: 'skip', minLevel: 2 }, language: { action: 'mute', minLevel: 2 } }

type Presented = { t: number; muted: boolean }
type Probed = Window & { __frames: Presented[] }

const json = (body: unknown) => ({ status: 200, contentType: 'application/json', body: JSON.stringify(body) })

async function setup(page: Page, opts: { filters?: unknown; checked?: boolean } = {}) {
  const reports: unknown[] = []
  const streamUrls = new Set<string>()
  await installBackgroundMocks(page)
  await mockMe(page, REGULAR_USER)
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, mediaEnabled: true })))
  await page.route('**/api/policy', (r) =>
    r.fulfill(json({ maxContentRating: null, allowedSections: null, kid: false, ...(opts.filters ? { filters: opts.filters } : {}) })),
  )
  await page.route('**/api/sonarr/api/v3/series', (r) => r.fulfill(json([SERIES])))
  await page.route('**/api/media/**', async (route) => {
    const req = route.request()
    const p = new URL(req.url()).pathname
    if (/\/playback\/episode\/\d+$/.test(p)) {
      return route.fulfill(json({ delivery: 'progressive', url: '/api/media/stream/episode/101?t=tok', durationSecs: 30, subtitle: null }))
    }
    if (p.startsWith('/api/media/stream/')) {
      streamUrls.add(req.url())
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
    if (p.includes('/content-marks/')) {
      const checked = opts.checked !== false
      const analysis = { analyzer_version: '0.1.0', analyzed_at: '2026-01-01T00:00:00Z', duration_ms: 30000, analysis_secs: 1, checked: ['violence', 'sex', 'language', 'flashing'] }
      return route.fulfill(json({ analysis: checked ? analysis : null, items: checked ? MARKS : [] }))
    }
    if (p.endsWith('/content-reports')) {
      reports.push(req.postDataJSON())
      return route.fulfill(json({ ok: true }))
    }
    if (p.endsWith('/shows/5/episodes')) return route.fulfill(json({ items: [EPISODE] }))
    if (p.endsWith('/shows')) return route.fulfill(json({ items: [SHOW], total: 1 }))
    if (p.endsWith('/movies')) return route.fulfill(json({ items: [], total: 0 }))
    if (p.endsWith('/markers')) return route.fulfill(json({ items: [] }))
    if (p.endsWith('/watch')) return route.fulfill(json(req.method() === 'GET' ? { items: [] } : { ok: true }))
    return route.fulfill(json({}))
  })
  // Record every presented frame of the player's own element (the site's
  // animated background is video too).
  await page.addInitScript(() => {
    const w = window as unknown as Probed
    w.__frames = []
    const seen = new WeakSet<HTMLVideoElement>()
    const watch = (v: HTMLVideoElement) => {
      if (seen.has(v)) return
      seen.add(v)
      const onFrame = (_now: number, meta: { mediaTime: number }) => {
        w.__frames.push({ t: meta.mediaTime, muted: v.muted })
        v.requestVideoFrameCallback(onFrame)
      }
      v.requestVideoFrameCallback(onFrame)
    }
    new MutationObserver(() => document.querySelectorAll<HTMLVideoElement>('[data-testid="iptv-player-video"]').forEach(watch)).observe(document, { childList: true, subtree: true })
  })
  await page.goto('/#/tv')
  await page.getByRole('tab', { name: /In library/ }).click()
  await page.getByRole('button', { name: /Test Show/ }).first().click()
  await page.getByRole('button', { name: 'Play S1E1' }).click()
  await expect.poll(() => time(page)).toBeGreaterThan(0)
  return { reports, streamUrls }
}

const time = (page: Page) => page.getByTestId('iptv-player-video').evaluate((v: HTMLVideoElement) => v.currentTime)
const frames = (page: Page) => page.evaluate(() => (window as unknown as Probed).__frames)

test('a filtered profile skips the violent span and mutes the swearing', async ({ page }, info) => {
  const { reports, streamUrls } = await setup(page, { filters: FILTERS })
  await expect(page.getByText(/A help, not a guarantee/).first()).toBeVisible()
  await expect.poll(() => time(page), { timeout: 25_000 }).toBeGreaterThan(MUTE.end + 1)

  const seen = await frames(page)
  const leaked = seen.filter((f) => f.t >= SKIP.start && f.t < SKIP.end - 0.05)
  const inMute = seen.filter((f) => f.t >= MUTE.start && f.t < MUTE.end - 0.05)
  const elsewhere = seen.filter((f) => f.t < SKIP.start || (f.t > SKIP.end + 0.2 && f.t < MUTE.start - 0.25) || f.t > MUTE.end + 0.25)
  info.annotations.push({ type: 'measured', description: `frames inside skip: ${leaked.length}; audible frames in mute: ${inMute.filter((f) => !f.muted).length} of ${inMute.length}` })
  console.log(info.annotations.at(-1)?.description)

  expect(leaked).toEqual([])
  expect(inMute.length).toBeGreaterThan(2)
  expect(inMute.filter((f) => !f.muted)).toEqual([])
  expect(elsewhere.filter((f) => f.muted)).toEqual([])
  // Same file, same URL throughout.
  expect(streamUrls.size).toBe(1)

  await page.mouse.move(200, 200)
  await page.getByRole('button', { name: /Family filters/ }).click()
  await page.getByRole('button', { name: /Missed one/ }).click()
  await expect.poll(() => reports.length).toBe(1)
  expect(reports[0]).toMatchObject({ media_kind: 'episode', media_id: 101, kind: 'missed' })
})

test('without filters the same film plays whole', async ({ page }) => {
  await setup(page)
  await expect.poll(() => time(page), { timeout: 25_000 }).toBeGreaterThan(6)
  const seen = await frames(page)
  expect(seen.filter((f) => f.t >= SKIP.start && f.t < 6).length).toBeGreaterThan(10)
  await expect(page.getByText(/A help, not a guarantee/)).toHaveCount(0)
})

test('a film that was never checked says so', async ({ page }) => {
  await setup(page, { filters: FILTERS, checked: false })
  await expect(page.getByText('This film has not been checked. Nothing will be skipped.').first()).toBeVisible()
})
