import { readFileSync } from 'fs'
import { test, expect, type Page } from '@playwright/test'
import { REGULAR_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'

// Choosing a subtitle track while a title direct-plays: the menu, real cues on
// a real <video>, tracks that turn up after start, and the keyboard. Same 60 s
// WebM as player-parity.spec.ts; every /api call is mocked.

const WEBM = readFileSync('tests/fixtures/webm/episode-60s.webm')
const MOVIE = { id: 9, tmdb_id: 77, imdb_id: null, title: 'Test Film', year: 2020, added_at: '2026-01-01T00:00:00Z', file_id: 9 }
const LIBRARY_MOVIE = {
  id: 1, title: 'Test Film', tmdbId: 77, year: 2020, status: 'released', images: [], hasFile: true,
  monitored: true, qualityProfileId: 1, rootFolderPath: '/movies', added: '2026-01-01T00:00:00Z', sizeOnDisk: 1,
}

const track = (key: string, over: Record<string, unknown> = {}) => ({
  key,
  url: `/api/media/stream/movie/9/subs/${key}.vtt?t=tok`,
  language: 'eng',
  title: null,
  forced: false,
  sdh: false,
  source: 'embedded',
  shifted: false,
  ...over,
})
const TRACKS = [
  track('emb-2'),
  track('emb-3', { sdh: true, title: 'English (SDH)' }),
  track('ocr-4', { language: 'spa', source: 'ocr' }),
]
const LATE = track('gen-1', { language: 'fra', source: 'generated' })

const json = (body: unknown) => ({ status: 200, contentType: 'application/json', body: JSON.stringify(body) })

/** One cue a second, each naming its track: "emb-2 at 7". */
const vtt = (key: string) =>
  'WEBVTT\n\n' +
  Array.from({ length: 60 }, (_, s) => {
    const t = String(s).padStart(2, '0')
    return `00:${t}.000 --> 00:${t}.999\n${key} at ${s}\n`
  }).join('\n')

async function mockMovie(page: Page, late: { ready: boolean }) {
  const loadedVtt: string[] = []
  let polls = 0
  await installBackgroundMocks(page)
  await mockMe(page, REGULAR_USER)
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, mediaEnabled: true })))
  await page.route('**/api/radarr/api/v3/movie', (r) => r.fulfill(json([LIBRARY_MOVIE])))
  await page.route('**/api/media/**', async (route) => {
    const p = new URL(route.request().url()).pathname
    if (p.endsWith('/playback/movie/9')) {
      return route.fulfill(json({
        delivery: 'progressive',
        url: '/api/media/stream/movie/9?t=tok',
        durationSecs: 60,
        subtitles: TRACKS,
        subtitlesUrl: '/api/media/stream/movie/9/subtitles?t=tok',
      }))
    }
    const key = /\/subs\/([a-z0-9-]+)\.vtt$/.exec(p)?.[1]
    if (key) {
      loadedVtt.push(key)
      return route.fulfill({ status: 200, contentType: 'text/vtt', body: vtt(key) })
    }
    if (p.endsWith('/movie/9/subtitles')) {
      polls += 1
      return route.fulfill(json({ subtitles: late.ready ? [...TRACKS, LATE] : TRACKS, pending: !late.ready }))
    }
    if (p.endsWith('/stream/movie/9')) {
      const range = /bytes=(\d+)-(\d*)/.exec(route.request().headers()['range'] ?? 'bytes=0-')!
      const start = Number(range[1])
      const end = range[2] ? Number(range[2]) : WEBM.length - 1
      return route.fulfill({
        status: 206,
        contentType: 'video/webm',
        headers: { 'Accept-Ranges': 'bytes', 'Content-Range': `bytes ${start}-${end}/${WEBM.length}` },
        body: WEBM.subarray(start, end + 1),
      })
    }
    if (p.endsWith('/movies')) return route.fulfill(json({ items: [MOVIE], total: 1 }))
    return route.fulfill(json({ items: [] }))
  })
  return { loadedVtt, polls: () => polls }
}

const video = (page: Page) => page.getByTestId('iptv-player-video')
const menu = (page: Page) => page.getByRole('group', { name: 'Subtitles' })
/** Text of every cue on screen now (at most one track may show). */
const cues = (page: Page) =>
  video(page).evaluate((v: HTMLVideoElement) =>
    Array.from(v.textTracks)
      .filter((t) => t.mode === 'showing')
      .flatMap((t) => Array.from(t.activeCues ?? [], (c) => (c as VTTCue).text)),
  )

async function play(page: Page) {
  await page.goto('/#/movies')
  await page.getByRole('tab', { name: /In library/ }).click()
  await page.getByRole('button', { name: /Test Film/ }).first().click()
  await page.getByRole('button', { name: /^Play/ }).first().click()
  await expect.poll(() => video(page).evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(0)
  // Anything that reloads, stalls or rewinds the picture from here on is a bug.
  await video(page).evaluate((v: HTMLVideoElement) => {
    const w = window as unknown as { __events: string[]; __video: HTMLVideoElement }
    w.__events = []
    w.__video = v
    for (const e of ['emptied', 'loadstart', 'waiting', 'seeking', 'pause', 'error']) {
      v.addEventListener(e, () => w.__events.push(e))
    }
  })
}

const disturbances = (page: Page) =>
  video(page).evaluate((v: HTMLVideoElement) => {
    const w = window as unknown as { __events: string[]; __video: HTMLVideoElement }
    return w.__video === v ? w.__events : ['video element replaced']
  })

test('switching tracks changes the cues while the video plays on', async ({ page }) => {
  const { loadedVtt } = await mockMovie(page, { ready: true })
  await play(page)
  expect(await cues(page)).toEqual([])
  expect(loadedVtt).toEqual([])

  let last = await video(page).evaluate((v: HTMLVideoElement) => v.currentTime)
  for (const [label, key] of [['English', 'emb-2'], ['English · SDH', 'emb-3'], ['Spanish', 'ocr-4']]) {
    await page.getByRole('button', { name: /^Subtitles:/ }).click()
    await menu(page).getByText(label, { exact: true }).click()
    // A tap closes the menu.
    await expect(menu(page)).toBeHidden()
    await expect.poll(() => cues(page)).toEqual([expect.stringMatching(new RegExp(`^${key} at \\d+$`))])
    await expect(page.getByRole('button', { name: `Subtitles: ${label}` })).toBeVisible()
    const now = await video(page).evaluate((v: HTMLVideoElement) => v.currentTime)
    expect(now).toBeGreaterThan(last)
    last = now
  }
  // The cue belongs to the second being played.
  const [text, time] = await video(page).evaluate((v: HTMLVideoElement) => {
    const shown = Array.from(v.textTracks).find((t) => t.mode === 'showing')
    return [(shown?.activeCues?.[0] as VTTCue | undefined)?.text ?? '', v.currentTime] as const
  })
  expect(Math.abs(Number(text.split(' at ')[1]) - Math.floor(time))).toBeLessThanOrEqual(1)

  await page.getByRole('button', { name: /^Subtitles:/ }).click()
  await menu(page).getByText('Off', { exact: true }).click()
  await expect.poll(() => cues(page)).toEqual([])
  expect(await disturbances(page)).toEqual([])
  // Only chosen files were fetched.
  expect(new Set(loadedVtt)).toEqual(new Set(['emb-2', 'emb-3', 'ocr-4']))
})

test('a track that becomes ready later joins the menu without touching playback', async ({ page }) => {
  const late = { ready: false }
  const { polls } = await mockMovie(page, late)
  await play(page)
  await page.getByRole('button', { name: 'Subtitles: Off' }).click()
  await menu(page).getByText('English', { exact: true }).click()
  await expect.poll(() => cues(page)).toEqual([expect.stringMatching(/^emb-2 at/)])

  await page.getByRole('button', { name: 'Subtitles: English' }).click()
  await expect(menu(page)).toContainText('Preparing more subtitles…')
  late.ready = true
  const option = menu(page).getByRole('radio', { name: 'French Auto-generated' })
  await expect(option).toBeVisible({ timeout: 15_000 })
  await expect(menu(page)).not.toContainText('Preparing more subtitles…')
  // The viewer's track stayed on, and the picture never flinched.
  expect(await cues(page)).toEqual([expect.stringMatching(/^emb-2 at/)])
  expect(await disturbances(page)).toEqual([])
  await menu(page).getByText('French', { exact: true }).click()
  await expect.poll(() => cues(page)).toEqual([expect.stringMatching(/^gen-1 at/)])
  // Complete: no more asking.
  const settled = polls()
  await page.waitForTimeout(5000)
  expect(polls()).toBe(settled)
})

test('the menu works from the keyboard and fits a phone', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await mockMovie(page, { ready: true })
  await play(page)
  const button = page.getByRole('button', { name: 'Subtitles: Off' })
  await button.focus()
  await page.keyboard.press('Enter')
  await expect(menu(page).getByRole('radio', { name: 'Off' })).toBeFocused()

  const volume = await video(page).evaluate((v: HTMLVideoElement) => v.volume)
  await page.keyboard.press('ArrowDown')
  await expect(menu(page).getByRole('radio', { name: 'English', exact: true })).toBeChecked()
  await page.keyboard.press('ArrowDown')
  await expect(menu(page).getByRole('radio', { name: 'English · SDH' })).toBeChecked()
  // The player's own arrow keys (volume, seek) stay out of it.
  expect(await video(page).evaluate((v: HTMLVideoElement) => v.volume)).toBe(volume)
  await expect.poll(() => cues(page)).toEqual([expect.stringMatching(/^emb-3 at/)])

  for (const row of await menu(page).locator('label').all()) {
    const box = (await row.boundingBox())!
    expect(box.height).toBeGreaterThanOrEqual(44)
    expect(box.x).toBeGreaterThanOrEqual(0)
    expect(box.x + box.width).toBeLessThanOrEqual(390)
  }
  // Escape closes the menu, not the player, and gives focus back.
  await page.keyboard.press('Escape')
  await expect(menu(page)).toBeHidden()
  await expect(page.getByRole('button', { name: 'Subtitles: English · SDH' })).toBeFocused()
})
