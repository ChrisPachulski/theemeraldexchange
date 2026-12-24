import { readFileSync } from 'fs'
import { test, expect, type Page } from '@playwright/test'
import { ADMIN_USER, REGULAR_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'
import { configureCast, openDevice, setPicker, type Device } from './helpers/fakeCast'

// Casting from the web client to the real receiver page (helpers/fakeCast.ts):
// everything is real but Google's two SDKs, the device's decoder and the API.

const WEBM = readFileSync('tests/fixtures/webm/episode-60s.webm')
const SHOW = { id: 5, tmdb_id: 900, tvdb_id: 500, title: 'Test Show', year: 2020, added_at: '2026-01-01T00:00:00Z' }
const EPISODES = [1, 2, 3].map((n) => ({ id: 100 + n, show_id: 5, season: 1, episode: n, title: `Chapter ${n}`, air_date: null, file_id: 200 + n }))
const SERIES = {
  id: 11, title: 'Test Show', tvdbId: 500, tmdbId: 900, year: 2020, status: 'ended', images: [],
  seasons: [{ seasonNumber: 1, monitored: true, statistics: { episodeCount: 3, totalEpisodeCount: 3, episodeFileCount: 3 } }],
  statistics: { seasonCount: 1, episodeCount: 3, totalEpisodeCount: 3, episodeFileCount: 3, sizeOnDisk: 0 },
  monitored: true, qualityProfileId: 1, rootFolderPath: '/tv', added: '2026-01-01T00:00:00Z',
}
const json = (body: unknown, status = 200) => ({ status, contentType: 'application/json', body: JSON.stringify(body) })
const ORIGIN = `http://localhost:${process.env.E2E_PORT ?? 5173}`

type Library = {
  /** Grants in order: `tv` for the Cast device, `here` for this browser. */
  grants: Array<{ to: 'tv' | 'here'; id: number; start: number }>
  watch: Array<{ media_id: number; position_secs: number; completed: boolean }>
  stopped: string[]
  refuse: number | null
}

async function mockLibrary(page: Page): Promise<Library> {
  const lib: Library = { grants: [], watch: [], stopped: [], refuse: null }
  await installBackgroundMocks(page)
  await mockMe(page, REGULAR_USER)
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, mediaEnabled: true })))
  await page.route('**/api/sonarr/api/v3/series', (r) => r.fulfill(json([SERIES])))
  // The transcoder is asked by both pages: this one and the receiver.
  await page.context().route('**/api/transcode/**', (route) => {
    const p = new URL(route.request().url()).pathname
    if (p.endsWith('/stop')) lib.stopped.push(p.split('/')[4])
    if (p.endsWith('.m3u8')) {
      return route.fulfill({ status: 200, contentType: 'application/vnd.apple.mpegurl', body: `#EXTM3U\n${'#EXTINF:6.0,\nseg.ts\n'.repeat(5)}` })
    }
    return route.fulfill(json({ ok: true }))
  })
  await page.route('**/api/media/**', async (route) => {
    const p = new URL(route.request().url()).pathname
    const grant = p.match(/\/playback\/episode\/(\d+)$/)
    if (grant) {
      const id = Number(grant[1])
      const body = route.request().postDataJSON() as { alt_audio?: boolean; containers: string[]; aac_max_channels?: number; start_secs?: number }
      const tv = body.alt_audio === true && body.containers.join() === 'mp4' && body.aac_max_channels === 2
      lib.grants.push({ to: tv ? 'tv' : 'here', id, start: body.start_secs ?? 0 })
      if (!tv) return route.fulfill(json({ delivery: 'progressive', url: `/api/media/stream/episode/${id}?t=here`, durationSecs: 60 }))
      if (lib.refuse) return route.fulfill(json({ error: 'refused' }, lib.refuse))
      const s = `/api/transcode/session/tv${lib.grants.length}`
      return route.fulfill(json({
        delivery: 'hls', url: `${s}/index.m3u8?t=tv`, heartbeatUrl: `${s}/heartbeat?t=tv`, stopUrl: `${s}/stop?t=tv`,
        durationSecs: 60, subtitle: { url: `${s}/sub_0.vtt?t=tv`, language: 'en', forced: false },
      }))
    }
    if (p.startsWith('/api/media/stream/')) {
      const range = /bytes=(\d+)-(\d*)/.exec(route.request().headers()['range'] ?? '')
      const start = Number(range?.[1] ?? 0)
      const end = range?.[2] ? Number(range[2]) : WEBM.length - 1
      return route.fulfill({
        status: range ? 206 : 200,
        contentType: 'video/webm',
        headers: { 'Accept-Ranges': 'bytes', ...(range ? { 'Content-Range': `bytes ${start}-${end}/${WEBM.length}` } : {}) },
        body: WEBM.subarray(start, end + 1),
      })
    }
    if (p.endsWith('/watch')) {
      if (route.request().method() === 'POST') lib.watch.push(route.request().postDataJSON() as Library['watch'][number])
      return route.fulfill(json(route.request().method() === 'GET' ? { items: [] } : { ok: true }))
    }
    if (p.endsWith('/shows/5/episodes')) return route.fulfill(json({ items: EPISODES }))
    if (p.endsWith('/shows')) return route.fulfill(json({ items: [SHOW], total: 1 }))
    return route.fulfill(json({ items: [], total: 0 }))
  })
  return lib
}

const video = (page: Page) => page.getByTestId('iptv-player-video')
const localTime = (page: Page) => video(page).evaluate((v: HTMLVideoElement) => v.currentTime)
const castButton = (page: Page) => page.getByRole('button', { name: 'Cast to a TV' })
const panel = (page: Page) => page.getByRole('dialog', { name: 'Now casting' })
const bar = (page: Page) => page.getByRole('region', { name: 'Now casting' })
const tvPosition = (page: Page) =>
  panel(page).getByRole('slider', { name: 'Seek' }).evaluate((i: HTMLInputElement) => Number(i.value))

async function openEpisode(page: Page) {
  await page.goto('/#/tv')
  await page.getByRole('tab', { name: /In library/ }).click()
  await page.getByRole('button', { name: /Test Show/ }).first().click()
  await page.getByRole('button', { name: 'Play S1E1' }).click()
}

async function playEpisode(page: Page) {
  await openEpisode(page)
  await expect(page.getByRole('group', { name: 'Playback controls' })).toBeVisible()
  await expect.poll(() => localTime(page)).toBeGreaterThan(0)
}

/** Open episode 1 at 0:30 and send it to the TV. */
async function castEpisode(page: Page): Promise<{ lib: Library; tv: Device }> {
  const lib = await mockLibrary(page)
  await configureCast(page)
  const tv = await openDevice(page.context(), ORIGIN)
  await tv.run((d) => {
    d.audio = [
      { trackId: 1, language: 'en', name: 'English' },
      { trackId: 2, language: 'fr', name: 'French' },
    ]
  })
  await page.bringToFront()
  await playEpisode(page)
  await page.getByRole('button', { name: 'Forward 30 seconds' }).click()
  await expect.poll(() => localTime(page)).toBeGreaterThanOrEqual(30)
  await castButton(page).click()
  await expect(panel(page).getByRole('status')).toHaveText('Playing on Living Room TV')
  return { lib, tv }
}

test('not configured: no Google script, no Cast button, nothing else changed', async ({ page }) => {
  await mockLibrary(page)
  const asked = await configureCast(page, { appId: null })
  const google: string[] = []
  page.on('request', (r) => {
    if (r.url().includes('gstatic.com/cv/')) google.push(r.url())
  })
  await playEpisode(page)
  await expect(castButton(page)).toHaveCount(0)
  expect(asked).toEqual([])
  expect(google).toEqual([])
  expect(await page.evaluate(() => 'cast' in window || '__onGCastApiAvailable' in window)).toBe(false)
})

test('configured: the script loads with the first player, and the button waits for a device', async ({ page }) => {
  await mockLibrary(page)
  const asked = await configureCast(page, { devices: false })
  await page.goto('/#/tv')
  await expect(page.getByRole('tab', { name: /In library/ })).toBeVisible()
  expect(asked).toEqual([])
  await playEpisode(page)
  await expect.poll(() => asked.length).toBe(1)
  await expect(castButton(page)).toHaveCount(0)
  await page.evaluate(() => (window as unknown as { __sender: { setDevices(on: boolean): void } }).__sender.setDevices(true))
  await expect(castButton(page)).toBeVisible()
})

test('never in TV mode', async ({ page }) => {
  await mockLibrary(page)
  const asked = await configureCast(page)
  await page.goto('/?tv=1#/tv')
  await expect(page.locator('html.tv')).toBeAttached()
  await page.getByRole('tab', { name: /In library/ }).click()
  await page.getByRole('button', { name: /Test Show/ }).first().click()
  await page.getByRole('button', { name: 'Play S1E1' }).click()
  await expect(video(page)).toBeAttached()
  await expect(castButton(page)).toHaveCount(0)
  expect(asked).toEqual([])
})

test('casting takes over at the same point, and the panel drives the TV', async ({ page }) => {
  const { lib, tv } = await castEpisode(page)
  // Local playback is gone; the TV got its own grant from there.
  await expect(video(page)).toHaveCount(0)
  const grant = lib.grants.at(-1)!
  expect(grant).toMatchObject({ to: 'tv', id: 101 })
  expect(grant.start).toBeGreaterThanOrEqual(30)
  await expect.poll(() => tvPosition(page)).toBeGreaterThan(grant.start)
  await expect(panel(page).getByRole('heading')).toHaveText('Test Show — S01E01 · Chapter 1')

  // Only the grant crossed: its own token, no cookie, no bearer.
  const sent = await tv.run((d) => JSON.stringify(d.loads))
  expect(sent).toContain('t=tv')
  expect(sent).not.toMatch(/t=here|bearer|cookie|plex:/i)

  await panel(page).getByRole('button', { name: 'Pause' }).click()
  await expect(panel(page).getByRole('status')).toHaveText('Paused on Living Room TV')
  expect(await tv.run((d) => d.state)).toBe('PAUSED')
  await panel(page).getByRole('button', { name: 'Play', exact: true }).click()
  await expect.poll(() => tv.run((d) => d.state)).toBe('PLAYING')

  const volume = panel(page).getByRole('slider', { name: 'TV volume' })
  await volume.focus()
  await page.keyboard.press('Home')
  await expect.poll(() => tv.run((d) => d.volume)).toBe(0)
  await panel(page).getByRole('button', { name: 'Mute the TV' }).click()
  await expect.poll(() => tv.run((d) => d.muted)).toBe(true)
  await expect(panel(page).getByRole('button', { name: 'Unmute the TV' })).toBeVisible()
  // The resume point keeps moving, from this page.
  await expect.poll(() => lib.watch.at(-1), { timeout: 15_000 }).toMatchObject({ media_id: 101, completed: false })
})

test('audio and subtitle choices reach the TV', async ({ page }) => {
  const { tv } = await castEpisode(page)
  await panel(page).getByRole('combobox', { name: 'Audio' }).selectOption({ label: 'French' })
  await expect.poll(() => tv.run((d) => d.activeAudio)).toBe(2)
  const subtitles = panel(page).getByRole('combobox', { name: 'Subtitles' })
  await expect(subtitles).toHaveValue('')
  await subtitles.selectOption({ index: 1 })
  await expect.poll(() => tv.run((d) => d.activeText.length)).toBe(1)
  expect(await tv.run((d) => d.activeAudio)).toBe(2)
  await subtitles.selectOption({ label: 'Off' })
  await expect.poll(() => tv.run((d) => d.activeText.length)).toBe(0)
})

test('seeking: within the session on the TV, before its start with a new one', async ({ page }) => {
  const { lib, tv } = await castEpisode(page)
  await panel(page).getByRole('button', { name: 'Pause' }).click()
  await panel(page).getByRole('button', { name: 'Forward 30 seconds' }).click()
  await expect.poll(() => tv.run((d) => d.time)).toBeGreaterThan(25)
  expect(lib.grants.filter((g) => g.to === 'tv')).toHaveLength(1)
  await panel(page).getByRole('slider', { name: 'Seek' }).focus()
  await page.keyboard.press('Home')
  await expect.poll(() => lib.grants.at(-1)).toMatchObject({ to: 'tv', id: 101, start: 0 })
  await expect.poll(() => tv.run((d) => d.loads.length)).toBe(2)
  await expect(panel(page).getByRole('status')).toHaveText('Playing on Living Room TV')
})

test('browsing with the bar, then Stop casting plays on here from there', async ({ page }) => {
  const { lib, tv } = await castEpisode(page)
  await page.keyboard.press('Escape')
  await expect(panel(page)).toHaveCount(0)
  await expect(bar(page)).toContainText('Test Show')
  await expect(bar(page)).toContainText('Playing on Living Room TV')
  await page.goto('/#/movies')
  await expect(bar(page)).toBeVisible()
  await bar(page).getByRole('button', { name: 'Pause' }).click()
  await expect.poll(() => tv.run((d) => d.state)).toBe('PAUSED')
  await bar(page).getByRole('button', { name: /Open casting controls/ }).click()
  const at = await tvPosition(page)
  await panel(page).getByRole('button', { name: 'Stop casting' }).click()

  await expect(panel(page)).toHaveCount(0)
  await expect(bar(page)).toHaveCount(0)
  await expect(page.getByRole('dialog', { name: /S01E01/ })).toBeVisible()
  await expect.poll(() => localTime(page)).toBeGreaterThanOrEqual(at)
  expect(await tv.run((d) => d.state)).toBe('IDLE')
  expect(lib.stopped).toHaveLength(1)
  // And the show goes on from here, with its neighbours.
  await expect(page.getByRole('button', { name: 'Next episode' })).toBeEnabled()
})

test('a page reload keeps the cast', async ({ page }) => {
  const { lib, tv } = await castEpisode(page)
  await expect.poll(() => tvPosition(page)).toBeGreaterThan(31)
  await page.reload()
  await expect(bar(page)).toContainText('Playing on Living Room TV')
  await bar(page).getByRole('button', { name: /Open casting controls/ }).click()
  await expect(panel(page).getByRole('heading')).toHaveText('Test Show — S01E01 · Chapter 1')
  expect(await tvPosition(page)).toBeGreaterThan(30)
  await expect(panel(page).getByRole('combobox', { name: 'Audio' })).toBeVisible()
  await expect(panel(page).getByRole('button', { name: 'Next episode' })).toBeEnabled()
  expect(await tv.run((d) => d.loads.length)).toBe(1)
  expect(lib.grants.filter((g) => g.to === 'tv')).toHaveLength(1)
})

test('the next episode follows on the TV, and by button', async ({ page }) => {
  const { lib, tv } = await castEpisode(page)
  await tv.run((d) => d.end('FINISHED'))
  await expect(panel(page).getByRole('heading')).toHaveText('Test Show — S01E02 · Chapter 2')
  expect(lib.watch).toContainEqual(expect.objectContaining({ media_id: 101, completed: true }))
  await panel(page).getByRole('button', { name: 'Next episode' }).click()
  await expect(panel(page).getByRole('heading')).toHaveText('Test Show — S01E03 · Chapter 3')
  await expect(panel(page).getByRole('button', { name: 'Next episode' })).toBeDisabled()
  expect(lib.grants.filter((g) => g.to === 'tv').map((g) => g.id)).toEqual([101, 102, 103])
})

test('a title picked while casting plays on the TV, not here', async ({ page }) => {
  const { lib, tv } = await castEpisode(page)
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: /Test Show/ }).first().click()
  await page.getByRole('button', { name: 'Play S1E1' }).click()
  await expect.poll(() => lib.grants.at(-1)).toMatchObject({ to: 'tv', id: 101, start: 0 })
  await expect(panel(page).getByRole('status')).toHaveText('Playing on Living Room TV')
  await expect(video(page)).toHaveCount(0)
  await expect.poll(() => tv.run((d) => d.loads.length)).toBe(2)
})

test('errors: a closed picker, a refused title, a lost device', async ({ page }) => {
  const lib = await mockLibrary(page)
  await configureCast(page)
  const tv = await openDevice(page.context(), ORIGIN)
  await page.bringToFront()
  await playEpisode(page)

  await expect(castButton(page)).toBeVisible()
  await setPicker(page, 'cancel')
  await castButton(page).click()
  await expect(castButton(page)).toBeEnabled()
  await expect(video(page)).toBeVisible()
  await setPicker(page, 'timeout')
  await castButton(page).click()
  await expect(page.getByRole('alert')).toHaveText(/Couldn’t connect/)

  await setPicker(page, 'device')
  lib.refuse = 403
  await castButton(page).click()
  await expect(panel(page).getByRole('alert')).toHaveText('Your account can’t play this title.')
  lib.refuse = null
  await panel(page).getByRole('button', { name: 'Try again' }).click()
  await expect(panel(page).getByRole('status')).toHaveText('Playing on Living Room TV')

  await tv.run((d) => d.shutdown())
  await expect(bar(page)).toContainText('Living Room TV stopped casting')
  await bar(page).getByRole('button', { name: 'Play here' }).click()
  await expect(video(page)).toBeVisible()
  await expect(bar(page)).toHaveCount(0)
})

test('the panel is a dialog: focus moves in, stays in, and Escape leaves the bar', async ({ page }) => {
  await castEpisode(page)
  const inside = () => page.evaluate(() => !!document.activeElement?.closest('[role="dialog"][aria-label="Now casting"]'))
  await expect.poll(inside).toBe(true)
  for (let i = 0; i < 25; i++) {
    await page.keyboard.press('Tab')
    expect(await inside()).toBe(true)
  }
  await page.keyboard.press('Escape')
  await expect(bar(page)).toBeVisible()
})

test('live: a channel moves to the TV, changes there, and comes back', async ({ page }) => {
  const now = Date.now()
  const programme = {
    channel_id: 'c', title: 'The News', description: null,
    start_utc: new Date(now - 30 * 60_000).toISOString(),
    stop_utc: new Date(now + 90 * 60_000).toISOString(),
  }
  const channel = (stream_id: number, name: string) => ({ stream_id, num: stream_id, name, stream_icon: null, epg_channel_id: 'c', category_id: 21, tv_archive: 0, tv_archive_duration: 0 })
  const channels = [channel(9, 'CA: News'), channel(10, 'CA: Sports One')]
  const tuned: string[] = []
  await page.context().route('**/api/iptv/stream/**', (route) => {
    const p = new URL(route.request().url()).pathname
    if (!p.endsWith('/grant')) return route.fulfill({ status: 200, contentType: 'application/vnd.apple.mpegurl', body: '#EXTM3U\n#EXTINF:4,\nseg.ts\n' })
    const id = p.split('/').at(-2)!
    tuned.push(`grant ${id}`)
    return route.fulfill(json({ url: `/api/iptv/stream/live/${id}/remux/index.m3u8?t=tok`, delivery: 'hls', sessionId: `live-${id}-${tuned.length}` }))
  })
  await page.route(/\/api\/iptv\/(?!stream)/, (route) => {
    const p = new URL(route.request().url()).pathname
    if (route.request().method() === 'DELETE') {
      tuned.push(`free ${p.split('/').at(-1)!.split('-')[1]}`)
      return route.fulfill(json({ ok: true }))
    }
    if (p.endsWith('/categories')) return route.fulfill(json([{ category_id: 21, name: 'CA: Sports', parent_id: 0 }]))
    if (p.endsWith('/live')) return route.fulfill(json({ items: channels, total: 2, limit: 100, offset: 0 }))
    if (p.endsWith('/epg/grid')) return route.fulfill(json(channels.map((c) => ({ ...c, programmes: [programme] }))))
    if (p.endsWith('/epg/now')) return route.fulfill(json(channels.map((c) => ({ channel_stream_id: c.stream_id, current: programme, next: null }))))
    if (p.endsWith('/sessions')) return route.fulfill(json({ sessions: [], max: 2 }))
    return route.fulfill(json([]))
  })
  await installBackgroundMocks(page)
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true })))
  await mockMe(page, ADMIN_USER)
  await configureCast(page)
  const tv = await openDevice(page.context(), ORIGIN)
  await page.bringToFront()

  await page.goto('/#/live')
  await page.getByTitle('Watch CA: News live').first().click()
  await castButton(page).click()
  await expect(panel(page).getByRole('status')).toHaveText('Playing on Living Room TV')
  await expect(panel(page).getByRole('heading', { level: 2 })).toHaveText('CA: News')
  await expect(panel(page).getByRole('slider', { name: 'Seek' })).toHaveCount(0)
  // The local tuner was free before the TV's was asked for.
  expect(tuned.indexOf('free 9')).toBeGreaterThan(0)
  expect(tuned.indexOf('free 9')).toBeLessThan(tuned.lastIndexOf('grant 9'))

  await panel(page).getByRole('button', { name: 'Change channel' }).click()
  await panel(page).getByTitle('Switch to CA: Sports One').click()
  await expect(panel(page).getByRole('heading', { level: 2 })).toHaveText('CA: Sports One')
  await expect.poll(() => tv.run((d) => d.media?.contentUrl)).toContain('/live/10/')

  await panel(page).getByRole('button', { name: 'Stop casting' }).click()
  await expect(page.getByRole('dialog', { name: 'CA: Sports One' })).toBeVisible()
  await expect.poll(() => tuned.at(-1)).toBe('grant 10')
  expect(await tv.run((d) => d.state)).toBe('IDLE')
})
