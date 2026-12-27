import { test, expect, type Locator, type Page } from '@playwright/test'
import { REGULAR_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'

// Library parity with the Apple app: one-tap Resume/Play SxEy and a playable
// season browser on a show's detail, watch state on posters and the movie
// Play label, genre filter + tappable genre pills, Recently added / Rating
// sorts, Missing markers, the Browse shelves and the add dialogs' load-failure
// state. Every /api call is mocked.

const json = (body: unknown) => ({ status: 200, contentType: 'application/json', body: JSON.stringify(body) })

const DUNE = {
  id: 7, tmdbId: 438631, title: 'Dune', year: 2021, added: '2026-03-01T00:00:00Z', status: 'released',
  hasFile: true, monitored: true, qualityProfileId: 1, rootFolderPath: '/movies', images: [],
  genres: ['Science Fiction', 'Adventure'], ratings: { imdb: { value: 8.0 } }, digitalRelease: '2021-10-22',
}
const ALIEN = {
  ...DUNE, id: 8, tmdbId: 348, title: 'Alien', year: 1979, added: '2026-01-01T00:00:00Z',
  genres: ['Horror', 'Science Fiction'], ratings: { imdb: { value: 8.5 } }, digitalRelease: '2003-12-02',
}
const WANTED = {
  ...DUNE, id: 9, tmdbId: 999, title: 'Wanted', year: 2008, added: '2026-05-01T00:00:00Z',
  hasFile: false, genres: ['Action'], ratings: { tmdb: { value: 6.4 } },
}
const MOVIES = [DUNE, ALIEN, WANTED]

const SHOW = {
  id: 11, title: 'Test Show', tvdbId: 500, tmdbId: 900, year: 2020, status: 'continuing', images: [],
  genres: ['Drama', 'Mystery'], ratings: { value: 8.1 }, added: '2026-02-01T00:00:00Z',
  monitored: true, qualityProfileId: 1, rootFolderPath: '/tv',
  seasons: [
    { seasonNumber: 1, monitored: true, statistics: { episodeCount: 3, totalEpisodeCount: 3, episodeFileCount: 3 } },
    { seasonNumber: 2, monitored: true, statistics: { episodeCount: 2, totalEpisodeCount: 2, episodeFileCount: 1 } },
  ],
  statistics: { seasonCount: 2, episodeCount: 5, totalEpisodeCount: 5, episodeFileCount: 4, sizeOnDisk: 0 },
}
const EMPTY_SHOW = {
  ...SHOW, id: 12, title: 'Other Show', tvdbId: 501, tmdbId: 901, genres: ['Comedy'], ratings: { value: 6 },
  added: '2026-04-01T00:00:00Z', seasons: [],
  statistics: { seasonCount: 1, episodeCount: 4, totalEpisodeCount: 4, episodeFileCount: 0, sizeOnDisk: 0 },
}
const SONARR_EPISODES = [
  [1, 1, 'Pilot', true], [1, 2, 'Second', true], [1, 3, 'Third', true], [2, 1, 'Return', true], [2, 2, 'Later', false],
].map(([season, episode, title, hasFile], i) => ({
  id: 50 + i, seriesId: 11, seasonNumber: season, episodeNumber: episode, title, hasFile, monitored: true,
  airDate: '2020-01-0' + (i + 1), overview: `${title} synopsis.`,
}))
const MEDIA_EPISODES = [[101, 1, 1], [102, 1, 2], [103, 1, 3], [104, 2, 1]].map(([id, season, episode]) => ({
  id, show_id: 5, season, episode, title: null, air_date: null, file_id: id,
}))

type WatchRow = Record<string, unknown>
const watchRow = (kind: string, id: number, pos: number, dur: number, completed = false): WatchRow => {
  const ep = MEDIA_EPISODES.find((e) => kind === 'episode' && e.id === id)
  return {
    media_kind: kind, media_id: id, position_secs: pos, duration_secs: dur,
    watched_at: `2026-10-0${id % 9}T20:00:00Z`, completed: completed ? 1 : 0,
    title: ep ? 'Ep' : 'Movie', show_title: ep ? 'Test Show' : null, season: ep?.season, episode: ep?.episode,
  }
}

type Grant = { kind: string; id: number; body: Record<string, unknown> }

async function setup(page: Page, opts: { watch?: WatchRow[]; movies?: unknown[] } = {}): Promise<Grant[]> {
  const grants: Grant[] = []
  await installBackgroundMocks(page)
  await mockMe(page, REGULAR_USER)
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, mediaEnabled: true })))
  await page.route('**/api/radarr/api/v3/movie', (r) => r.fulfill(json(opts.movies ?? MOVIES)))
  await page.route('**/api/sonarr/api/v3/series', (r) => r.fulfill(json([SHOW, EMPTY_SHOW])))
  await page.route(/\/api\/sonarr\/api\/v3\/episode\?/, (r) => r.fulfill(json(SONARR_EPISODES)))
  await page.route('**/api/media/**', async (route) => {
    const p = new URL(route.request().url()).pathname
    const grant = p.match(/\/playback\/(movie|episode)\/(\d+)$/)
    if (grant) {
      grants.push({ kind: grant[1], id: Number(grant[2]), body: route.request().postDataJSON() as Record<string, unknown> })
      // Never resolving keeps the player on its loading state: these tests
      // assert what was granted, not playback.
      return
    }
    if (p.endsWith('/shows/5/episodes')) return route.fulfill(json({ items: MEDIA_EPISODES }))
    if (p.endsWith('/shows')) {
      return route.fulfill(json({ items: [{ id: 5, tmdb_id: 900, tvdb_id: 500, title: 'Test Show', year: 2020, added_at: '2026-01-01' }] }))
    }
    if (p.endsWith('/movies')) {
      return route.fulfill(json({
        items: [
          { id: 3, tmdb_id: 438631, imdb_id: null, title: 'Dune', year: 2021, added_at: '2026-01-01', file_id: 1 },
          { id: 4, tmdb_id: 348, imdb_id: null, title: 'Alien', year: 1979, added_at: '2026-01-01', file_id: 2 },
        ],
      }))
    }
    if (p.endsWith('/watch')) return route.fulfill(json({ items: opts.watch ?? [] }))
    return route.fulfill(json({ items: [] }))
  })
  return grants
}

async function openLibrary(page: Page, tab: 'movies' | 'tv') {
  await page.goto(`/#/${tab}`)
  await page.getByRole('tab', { name: /In library/ }).click()
}

const cardTitles = (page: Page) => page.locator('.media-card__title').allTextContents()

// The controls below have flat fills, sometimes translucent. Have Chromium
// composite their actual CSS colours into sRGB, including the oklch tokens.
async function textContrast(text: Locator) {
  return text.evaluate(async (el) => {
    // Reduced-motion transitions can still take one frame to reach the
    // hover or focus colour. Read the completed state.
    const control = el.closest('button') ?? el
    await Promise.all(control.getAnimations().map((animation) => animation.finished))
    const canvas = document.createElement('canvas')
    canvas.width = canvas.height = 1
    const ctx = canvas.getContext('2d')!
    const paint = (color: string) => {
      ctx.fillStyle = color
      ctx.fillRect(0, 0, 1, 1)
    }
    const luminance = () => {
      const [r, g, b, a] = ctx.getImageData(0, 0, 1, 1).data
      if (a !== 255) throw new Error('Contrast requires an opaque background')
      const linear = (c: number) => c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4
      return 0.2126 * linear(r / 255) + 0.7152 * linear(g / 255) + 0.0722 * linear(b / 255)
    }
    const layers: string[] = []
    for (let node: Element | null = el; node; node = node.parentElement) {
      layers.unshift(getComputedStyle(node).backgroundColor)
    }
    layers.forEach(paint)
    const bg = luminance()
    paint(getComputedStyle(el).color)
    const fg = luminance()
    return (Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05)
  })
}

for (const width of [375, 1280]) {
  test(`library and episode controls maintain text contrast at ${width}px`, async ({ page }, testInfo) => {
    await page.setViewportSize({ width, height: 812 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await setup(page, { watch: [watchRow('episode', 102, 300, 1500)] })
    await openLibrary(page, 'tv')
    const ratios: Record<string, number> = {}
    if (width === 1280) {
      const all = page.getByRole('tablist', { name: 'Filter by letter' }).getByRole('tab', { name: 'All' })
      ratios['Active alphabet'] = await textContrast(all.locator('.alpha__chip-label'))
      ratios['Active count'] = await textContrast(all.locator('.alpha__chip-count'))
    }
    await page.getByRole('button', { name: 'Test Show' }).click()
    const detail = page.getByRole('dialog', { name: 'Test Show' })
    const resume = detail.getByRole('button', { name: 'Resume S1E2' })
    await expect(resume).toBeVisible()
    await page.mouse.move(0, 0)
    await page.screenshot({ path: testInfo.outputPath('show.png'), animations: 'disabled' })
    const season = detail.getByRole('tab', { name: /Season 1/ })
    const other = detail.getByRole('tab', { name: /Season 2/ })
    const episode = detail.getByRole('button', { name: /Second/ })
    for (const [label, control, text] of [
      ['Resume', resume, resume],
      ['Selected season', season, season.locator('.detail__season-air')],
      ['Other season', other, other.locator('.detail__season-air')],
      ['Episode date', episode, episode.locator('.detail__episode-air').first()],
      ['Episode runtime', episode, episode.getByText('25 min', { exact: true })],
    ] as const) {
      ratios[label] = await textContrast(text)
      await control.hover()
      ratios[label + ' hovered'] = await textContrast(text)
      await page.mouse.move(0, 0)
      await page.keyboard.press('Tab')
      await control.focus()
      await expect(control).toBeFocused()
      await expect(control).toHaveCSS('outline-style', 'solid')
      ratios[label + ' focused'] = await textContrast(text)
      await control.blur()
    }
    await page.screenshot({ path: testInfo.outputPath('episodes.png'), animations: 'disabled' })
    await testInfo.attach('contrast', { body: JSON.stringify(ratios), contentType: 'application/json' })
    for (const [name, ratio] of Object.entries(ratios)) expect.soft(ratio, name).toBeGreaterThanOrEqual(4.5)
  })
}

test('library sorts by Recently added and by Rating', async ({ page }) => {
  await setup(page)
  await openLibrary(page, 'movies')
  await expect.poll(() => cardTitles(page)).toEqual(['Alien', 'Dune', 'Wanted'])

  await page.getByRole('combobox', { name: 'Sort library' }).selectOption('Recently added')
  await expect.poll(() => cardTitles(page)).toEqual(['Wanted', 'Dune', 'Alien'])
  // IMDb first, TMDB when IMDb is absent.
  await page.getByRole('combobox', { name: 'Sort library' }).selectOption('Rating')
  await expect.poll(() => cardTitles(page)).toEqual(['Alien', 'Dune', 'Wanted'])
})

test('genre filter narrows the grid, and a detail genre pill opens the filtered library', async ({ page }) => {
  await setup(page)
  await openLibrary(page, 'movies')
  const genre = page.getByRole('combobox', { name: 'Filter by genre' })
  await expect(genre.locator('option')).toHaveText(['All genres', 'Action', 'Adventure', 'Horror', 'Science Fiction'])
  await genre.selectOption('Horror')
  await expect.poll(() => cardTitles(page)).toEqual(['Alien'])
  await genre.selectOption('all')

  await page.getByRole('button', { name: /^Dune/ }).click()
  const detail = page.getByRole('dialog', { name: 'Dune' })
  await detail.getByRole('button', { name: 'Adventure' }).click()
  await expect(detail).toHaveCount(0)
  await expect(genre).toHaveValue('Adventure')
  await expect.poll(() => cardTitles(page)).toEqual(['Dune'])

  // A genre no visible title carries names itself in the empty state.
  await page.getByRole('combobox', { name: 'Filter by status' }).selectOption('announced')
  await expect(page.getByText('No Adventure movies match these filters.')).toBeVisible()
})

test('library posters show watch state and Missing, and a resumable movie reads Resume', async ({ page }) => {
  const grants = await setup(page, { watch: [watchRow('movie', 3, 600, 3200), watchRow('movie', 4, 7000, 7000, true)] })
  await openLibrary(page, 'movies')
  const card = (title: string) => page.getByRole('button', { name: title })
  await expect(card('Alien')).toContainText('Watched')
  await expect(card('Dune').locator('.media-card__progress > span')).toHaveAttribute('style', 'width: 19%;')
  await expect(card('Dune')).not.toContainText('Watched')
  await expect(card('Wanted')).toContainText('Missing')
  await expect(card('Dune')).not.toContainText('Missing')

  await card('Dune').click()
  await page.getByRole('dialog', { name: 'Dune' }).getByRole('button', { name: 'Resume · 43 min left' }).click()
  await page.getByRole('button', { name: 'Resume from 10:00' }).click()
  await expect.poll(() => grants.map((g) => [g.kind, g.id, g.body.start_secs])[0]).toEqual(['movie', 3, 600])

  await openLibrary(page, 'tv')
  await expect(card('Other Show')).toContainText('Missing')
  await expect(card('Test Show')).not.toContainText('Missing')
})

test('a show detail resumes in one tap and plays from its season browser', async ({ page }) => {
  const grants = await setup(page, {
    watch: [watchRow('episode', 101, 1400, 1400, true), watchRow('episode', 102, 300, 1500)],
  })
  await openLibrary(page, 'tv')
  await page.getByRole('button', { name: 'Test Show' }).click()
  const detail = page.getByRole('dialog', { name: 'Test Show' })
  await expect(detail.getByText('4 of 5', { exact: true })).toBeVisible()
  // Opens on the resume target's season, with downloaded and unwatched counts.
  await expect(detail.getByText('3 of 3 downloaded · 2 unwatched')).toBeVisible()
  const pilot = detail.getByRole('button', { name: /Pilot/ })
  await expect(pilot).toBeVisible()
  await expect(pilot).toContainText('Watched')
  await expect(pilot).toContainText('Pilot synopsis.')
  await expect(detail.getByRole('button', { name: /Second/ }).locator('.detail__episode-progress > span')).toHaveAttribute(
    'style',
    'width: 20%;',
  )

  await detail.getByRole('button', { name: 'Resume S1E2' }).click()
  // One tap: straight to the saved offset, no resume prompt.
  await expect.poll(() => grants.map((g) => [g.id, g.body.start_secs])[0]).toEqual([102, 300])
  await page.getByRole('button', { name: 'Close player' }).click()

  await page.getByRole('button', { name: 'Test Show' }).click()
  await detail.getByText('Season 2', { exact: true }).click()
  await expect(detail.getByText('1 of 2 downloaded · 1 unwatched')).toBeVisible()
  // Not downloaded locally: an info row, not a play button.
  await expect(detail.getByText('Later', { exact: true })).toBeVisible()
  await expect(detail.getByRole('button', { name: /Later/ })).toHaveCount(0)
  await detail.getByRole('button', { name: /Return/ }).click()
  await expect.poll(() => grants.map((g) => g.id)).toContain(104)
})

test('a show with nothing watched offers Play S1E1', async ({ page }) => {
  const grants = await setup(page)
  await openLibrary(page, 'tv')
  await page.getByRole('button', { name: 'Test Show' }).click()
  await page.getByRole('dialog', { name: 'Test Show' }).getByRole('button', { name: 'Play S1E1' }).click()
  await expect.poll(() => grants.map((g) => g.id)[0]).toBe(101)
})

test('Browse mode shelves the library and its genre chips open the filtered grid', async ({ page }) => {
  const sciFi = (id: number, title: string, imdb: number, added: string) => ({
    ...DUNE, id, tmdbId: id * 10, title, added, genres: ['Science Fiction'], ratings: { imdb: { value: imdb } },
    digitalRelease: undefined,
  })
  await setup(page, {
    movies: [...MOVIES, sciFi(20, 'Arrival', 7.9, '2025-06-01T00:00:00Z'), sciFi(21, 'Her', 8.0, '2025-05-01T00:00:00Z')],
    watch: [watchRow('movie', 3, 600, 3200)],
  })
  await page.goto('/#/movies')
  await page.getByRole('tab', { name: 'Browse' }).click()

  const shelf = (label: string) => page.getByRole('region', { name: label }).locator('.trending__title')
  await expect(shelf('Continue watching')).toHaveText(['Dune'])
  await expect(page.getByRole('region', { name: 'Continue watching' }).locator('.home-shelf__progress > span')).toHaveAttribute(
    'style',
    'width: 19%;',
  )
  // Released titles only, newest release first; Wanted has no file.
  await expect(shelf('Recently released')).toHaveText(['Dune', 'Alien'])
  await expect(shelf('Recently added')).toHaveText(['Dune', 'Alien', 'Arrival', 'Her'])
  await expect(shelf('Top movies in Science Fiction')).toHaveText(['Alien', 'Dune', 'Her', 'Arrival'])

  await page.getByRole('region', { name: 'Recently added' }).getByRole('button', { name: 'Arrival' }).click()
  await expect(page.getByRole('dialog', { name: 'Arrival' })).toBeVisible()
  await page.getByRole('button', { name: 'Close detail view' }).click()

  await page.getByRole('region', { name: 'Browse by genre' }).getByRole('button', { name: 'Horror' }).click()
  await expect(page.getByRole('tab', { name: /In library/ })).toHaveAttribute('aria-selected', 'true')
  await expect(page.getByRole('combobox', { name: 'Filter by genre' })).toHaveValue('Horror')
  await expect.poll(() => cardTitles(page)).toEqual(['Alien'])
})

test('Browse mode on TV resumes a show from its Continue watching card', async ({ page }) => {
  await setup(page, { watch: [watchRow('episode', 102, 300, 1500)] })
  // A real 500px-wide poster: an unsized shelf card would stretch to it. The
  // TMDB remoteUrl is served by the image route, never fetched from TMDB.
  await page.route('**/api/sonarr/api/v3/series', (r) =>
    r.fulfill(json([{ ...SHOW, images: [{ coverType: 'poster', remoteUrl: 'https://image.tmdb.org/t/p/original/testshow.jpg' }] }, EMPTY_SHOW])),
  )
  await page.route('**/api/media/images/tmdb/testshow.jpg**', (r) =>
    r.fulfill({ contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg" width="500" height="750"/>' }),
  )
  await page.goto('/#/tv')
  await page.getByRole('tab', { name: 'Browse' }).click()
  const resume = page.getByRole('region', { name: 'Continue watching' })
  await expect(resume.locator('.trending__title')).toHaveText(['Test Show'])
  await expect(resume).toContainText('S1 · E2')
  // Shelf sizing comes from Home's shelves stylesheet; posters stay poster-sized
  // here too, not stretched to the row.
  expect((await resume.locator('.trending__card-wrap').first().boundingBox())?.width).toBeLessThanOrEqual(168)
  // Other Show has nothing on disk, so only Test Show is shelved.
  await expect(page.getByRole('region', { name: 'Recently added' }).locator('.trending__title')).toHaveText(['Test Show'])
  await resume.getByRole('button', { name: 'Test Show' }).click()
  await expect(page.getByRole('dialog', { name: 'Test Show' }).getByRole('button', { name: 'Resume S1E2' })).toBeVisible()
})

for (const { kind, tab, search, lookup, title } of [
  { kind: 'radarr', tab: 'movies', search: /search movies/i, lookup: { tmdbId: 5, title: 'New Film', year: 2024, images: [] }, title: 'New Film' },
  { kind: 'sonarr', tab: 'tv', search: /search tv shows/i, lookup: { tvdbId: 6, title: 'New Series', year: 2024, images: [], seasons: [] }, title: 'New Series' },
]) {
  test(`${kind} add dialog: failed add options show Retry instead of dead selects`, async ({ page }) => {
    await setup(page)
    let healthy = false
    const opts = (body: unknown) => (route: import('@playwright/test').Route) =>
      healthy ? route.fulfill(json(body)) : route.fulfill({ status: 500, contentType: 'application/json', body: '{}' })
    await page.route(`**/api/${kind}/api/v3/qualityprofile`, opts([{ id: 1, name: 'HD' }]))
    await page.route(`**/api/${kind}/api/v3/rootfolder`, opts([{ id: 1, path: '/media' }]))
    await page.route(`**/api/${kind}/api/v3/${kind === 'radarr' ? 'movie' : 'series'}/lookup**`, (r) => r.fulfill(json([lookup])))

    await page.goto(`/#/${tab}`)
    await page.getByRole('searchbox', { name: search }).fill('New')
    await page.getByRole('button', { name: new RegExp(title) }).click()
    await page.getByRole('dialog', { name: title }).getByRole('button', { name: 'Add to library' }).click()

    const notice = page.getByRole('alert').filter({ hasText: "Couldn't load add options." })
    await expect(notice).toBeVisible()
    await expect(page.getByRole('combobox', { name: /^Quality/ })).toHaveCount(0)
    healthy = true
    await notice.getByRole('button', { name: 'Retry' }).click()
    await expect(page.getByRole('combobox', { name: /^Quality/ })).toHaveValue('1')
    await expect(page.getByRole('combobox', { name: /^Folder/ })).toHaveValue('/media')
    await expect(notice).toHaveCount(0)
  })
}

test('sparse seasons keep Specials last and opening a bonus episode sends its own ID', async ({ page }) => {
  const grants = await setup(page)
  const season = (seasonNumber: number) => ({
    seasonNumber, monitored: false, statistics: { episodeCount: 1, totalEpisodeCount: 1, episodeFileCount: 1 },
  })
  const show = { ...SHOW, seasons: [season(0), season(3), season(1)] }
  const rows = [[0, 'Behind the harbor'], [1, 'The first winter'], [3, 'The third winter']] as const
  await page.route('**/api/sonarr/api/v3/series', r => r.fulfill(json([show])))
  await page.route(/\/api\/sonarr\/api\/v3\/episode\?/, r => r.fulfill(json(rows.map(([n, title]) =>
    ({ ...SONARR_EPISODES[0], id: 20 + n, seasonNumber: n, episodeNumber: 1, title })))))
  await page.route('**/api/media/shows/5/episodes**', r => r.fulfill(json({ items: rows.map(([n, title]) =>
    ({ ...MEDIA_EPISODES[0], id: 901 + n, season: n, episode: 1, title })) })))
  await openLibrary(page, 'tv')
  await page.getByRole('button', { name: 'Test Show' }).click()
  const detail = page.getByRole('dialog', { name: 'Test Show' })
  await expect(detail.getByRole('button', { name: 'Play S1E1' })).toBeVisible()
  const tabs = detail.getByRole('tablist', { name: 'Seasons' })
  await expect(tabs.getByRole('tab')).toHaveCount(3)
  await expect(tabs.locator('.detail__season-num')).toHaveText(['Season 1', 'Season 3', 'Specials'])
  await tabs.getByRole('tab', { name: /Season 1/ }).focus()
  await page.keyboard.press('ArrowRight')
  await expect(detail.getByRole('tabpanel', { name: 'Season 3' })).toContainText('The third winter')
  await page.keyboard.press('End')
  await expect(tabs.getByRole('tab', { name: /Specials/ })).toBeFocused()
  const special = detail.getByRole('tabpanel', { name: 'Specials' })
  await expect(special).toContainText('Behind the harbor')
  expect(grants).toEqual([])
  await special.getByRole('button', { name: /Behind the harbor/ }).click()
  await expect.poll(() => grants[0]?.id).toBe(901)
})

test('a narrow screen keeps an unbroken translated movie title inside the detail', async ({ page }) => {
  const title = 'NördlicheInselnUndDieGeschichteDerLetztenLeuchtturmwärterin'
  await page.setViewportSize({ width: 375, height: 812 })
  await setup(page, { movies: [{ ...DUNE, title }] })
  await openLibrary(page, 'movies')
  await page.getByRole('button', { name: title }).click()
  const detail = page.getByRole('dialog', { name: title })
  const heading = detail.locator('.detail__title')
  await expect(heading).toBeVisible()
  expect(await heading.evaluate(el => el.scrollWidth <= el.clientWidth + 1 && el.getBoundingClientRect().right <= innerWidth)).toBe(true)
  await page.keyboard.press('Escape')
  await expect(detail).toBeHidden()
})

test('episode detail shows the actual file and never grants playback while browsing missing media', async ({ page }, testInfo) => {
  const grants = await setup(page, { watch: [watchRow('episode', 101, 1400, 1400, true), watchRow('episode', 102, 300, 1500)] })
  await page.route('**/api/media/shows/5/episodes**', r => r.fulfill(json({ items: MEDIA_EPISODES.map(ep => ({
    ...ep, file_info: ep.id === 102 ? {
      duration_secs: 2491, video_height: 1080, video_codec: 'h264', hdr_format: null,
      audio: [{ language: 'spa', codec: 'ac3', channels: 6 }, { language: 'eng', codec: 'aac', channels: 2 }],
      subtitles: [{ language: 'spa', codec: 'srt', forced: true }],
    } : undefined,
  })) })))
  await openLibrary(page, 'tv')
  await page.getByRole('button', { name: 'Test Show' }).click()
  const detail = page.getByRole('dialog', { name: 'Test Show' })
  const episode = detail.getByRole('button', { name: /Second/ })
  await episode.scrollIntoViewIfNeeded()
  await detail.getByRole('button', { name: /Pilot/ }).focus()
  await page.keyboard.press('Tab')
  await expect(episode).toBeFocused()
  await expect(episode).toHaveCSS('outline-style', 'solid')
  await page.screenshot({ path: testInfo.outputPath('episode.png') })
  await expect(episode).toContainText('Jan 2, 2020')
  await expect(episode).toContainText('42 min')
  await expect(episode).toContainText('1080p')
  await expect(episode).toContainText('English (AAC Stereo)')
  await expect(episode).toContainText('Spanish')
  await expect(episode).toContainText('37 min left')
  await expect(episode.locator('.detail__episode-progress > span')).toHaveAttribute('style', /width: 12%/)
  await expect(detail.getByRole('button', { name: /Pilot/ })).toContainText('23 min')
  await expect(detail.getByRole('button', { name: /Pilot/ })).not.toContainText('1080p')
  await detail.getByText('Season 2', { exact: true }).click()
  const unavailable = detail.getByRole('listitem').filter({ hasText: 'Later' })
  await expect(unavailable).toContainText('Not downloaded')
  await expect(unavailable.getByRole('button', { name: /Play/ })).toHaveCount(0)
  await page.screenshot({ path: testInfo.outputPath('unavailable.png') })
  expect(grants).toHaveLength(0)
  await page.setViewportSize({ width: 375, height: 812 })
  await detail.getByRole('tab', { name: /Season 1/ }).click()
  await episode.scrollIntoViewIfNeeded()
  await expect(episode).toBeVisible()
  expect(await episode.evaluate(el => el.scrollWidth <= el.clientWidth + 1)).toBe(true)
  await page.screenshot({ path: testInfo.outputPath('episode-narrow.png') })
  await episode.click()
  await expect.poll(() => grants[0]?.id).toBe(102)
})

test('one completed pilot goes to episode two on the series play action', async ({ page }) => {
  const grants = await setup(page, { watch: [watchRow('episode', 101, 1400, 1400, true)] })
  await openLibrary(page, 'tv')
  await page.getByRole('button', { name: 'Test Show' }).click()
  await page.getByRole('button', { name: 'Play S1E2', exact: true }).click({ timeout: 5500 })
  await expect.poll(() => grants[0]?.id).toBe(102)
})

test('a broken poster keeps the card and detail identifiable and playable', async ({ page }, testInfo) => {
  const movie = { ...DUNE, images: [{ coverType: 'poster', remoteUrl: 'https://image.tmdb.org/t/p/original/absent.jpg' }] }
  await setup(page, { movies: [movie] })
  await page.route('**/api/media/images/**', r => r.fulfill({ status: 404, body: '' }))
  await openLibrary(page, 'movies')
  const card = page.getByRole('button', { name: /Dune/ }).first()
  await expect(card).toBeVisible()
  await expect(card.locator('.media-card__poster-fallback')).toHaveText('Dune')
  await card.click()
  const detail = page.getByRole('dialog', { name: 'Dune' })
  await expect(detail.locator('.detail__poster--fallback')).toHaveText('Dune')
  await expect(detail.getByRole('button', { name: /Play direct|Play here|Play locally|^Play$/i }).first()).toBeEnabled()
  await page.screenshot({ path: testInfo.outputPath('missing-poster.png') })
})

test('undecodable episode art keeps the number and progress until keyboard Play', async ({ page }, testInfo) => {
  const grants = await setup(page, { watch: [watchRow('episode', 102, 300, 1500)] })
  const rows = SONARR_EPISODES.map(ep => ep.id === 51
    ? { ...ep, images: [{ coverType: 'screenshot', remoteUrl: 'https://image.tmdb.org/t/p/original/corrupt.jpg' }] }
    : ep)
  await page.route(/\/api\/sonarr\/api\/v3\/episode\?/, r => r.fulfill(json(rows)))
  let requested = false
  await page.route('**/api/media/images/**', r => {
    requested = true
    return r.fulfill({ status: 200, contentType: 'image/jpeg', body: 'invalid fixture' })
  })
  await openLibrary(page, 'tv')
  await page.getByRole('button', { name: 'Test Show' }).click()
  const episode = page.getByRole('dialog').getByRole('button', { name: /Second/ })
  await episode.scrollIntoViewIfNeeded()
  await expect.poll(() => requested).toBeTruthy()
  await expect(episode.locator('.detail__episode-thumb-num')).toHaveText('2', { timeout: 3000 })
  await expect(episode.locator('.detail__episode-progress > span')).toHaveAttribute('style', /width: 20%/)
  expect(grants).toHaveLength(0)
  await page.mouse.move(1, 1)
  await expect(episode.locator('.detail__episode-thumb-num')).toHaveCSS('opacity', '1')
  await page.screenshot({ path: testInfo.outputPath('corrupt-episode.png') })
  await episode.press('Enter')
  await expect.poll(() => grants[0]?.id).toBe(102)
})

for (const tab of ['movies', 'tv'] as const) {
  test(`${tab} narrows genre choices with search and recovers from a zero-result combination`, async ({ page }, testInfo) => {
    await setup(page)
    await openLibrary(page, tab)
    const search = page.getByLabel(tab === 'movies' ? 'Search movies' : 'Search TV shows', { exact: true })
    const genre = page.getByRole('combobox', { name: 'Filter by genre' })
    const selected = tab === 'movies' ? 'Horror' : 'Mystery'
    await genre.selectOption(selected)
    await search.fill(tab === 'movies' ? 'Dune' : 'Other')
    await expect.poll(() => cardTitles(page)).toEqual([])
    await expect(page.getByText(`No ${selected} ${tab === 'movies' ? 'movies' : 'shows'} match your search.`)).toBeVisible()
    await expect(genre).toHaveValue(selected)
    const reset = page.getByRole('button', { name: 'Clear library filters' })
    await expect(reset).toBeVisible({ timeout: 3000 })
    await page.setViewportSize({ width: 375, height: 724 })
    await expect(reset).toBeInViewport({ ratio: 1 })
    await page.screenshot({ path: testInfo.outputPath(tab + '-empty.png'), animations: 'disabled' })
    await reset.press('Enter')
    await expect(page.getByRole('combobox', { name: 'Filter by status' })).toBeFocused()
    await expect.poll(() => cardTitles(page)).toEqual(tab === 'movies' ? ['Dune'] : ['Other Show'])
    await expect(genre.locator('option')).toHaveText(tab === 'movies'
      ? ['All genres', 'Adventure', 'Science Fiction'] : ['All genres', 'Comedy'])
    await page.screenshot({ path: testInfo.outputPath(tab + '-recovered.png'), animations: 'disabled' })
    await search.clear()
    await expect.poll(async () => (await cardTitles(page)).length).toBe(tab === 'movies' ? 3 : 2)
  })
}

test('vertical library alphabet follows keyboard focus, skips gaps and wraps', async ({ page }, testInfo) => {
  await setup(page)
  await openLibrary(page, 'movies')
  const rail = page.getByRole('tablist', { name: 'Filter by letter' })
  const choice = (name: string) => rail.getByRole('tab', { name, exact: true })
  const all = choice('All')
  await all.focus()
  for (const [key, label, titles] of [
    ['ArrowDown', 'A', ['Alien']],
    ['ArrowDown', 'D', ['Dune']],
    ['End', 'W', ['Wanted']],
    ['ArrowDown', 'All', ['Alien', 'Dune', 'Wanted']],
    ['ArrowUp', 'W', ['Wanted']],
    ['Home', 'All', ['Alien', 'Dune', 'Wanted']],
  ] as const) {
    await page.keyboard.press(key)
    await expect(choice(label)).toBeFocused({ timeout: 2500 })
    await expect(choice(label)).toHaveAttribute('aria-selected', 'true')
    await expect(choice(label)).toBeInViewport()
    await expect.poll(() => cardTitles(page)).toEqual(titles)
    if (key === 'End') await page.screenshot({ path: testInfo.outputPath('letter-w.png'), animations: 'disabled' })
  }
  await expect(rail.locator('[tabindex="0"]')).toHaveCount(1)
})

test('a selected alphabet filter is still removable after narrowing the window', async ({ page }) => {
  await setup(page)
  await openLibrary(page, 'movies')
  const rail = page.getByRole('tablist', { name: 'Filter by letter' })
  await rail.getByRole('tab', { name: 'A', exact: true }).click()
  await expect.poll(() => cardTitles(page)).toEqual(['Alien'])
  await page.setViewportSize({ width: 375, height: 724 })
  await expect(rail).toBeHidden()
  const reset = page.getByRole('button', { name: 'Clear library filters' })
  await expect(reset).toBeVisible({ timeout: 2500 })
  await reset.click()
  await expect.poll(() => cardTitles(page)).toEqual(['Alien', 'Dune', 'Wanted'])
})

test('library rating normalizes a percent fallback and keeps critics separate', async ({ page }, testInfo) => {
  await setup(page, { movies: [
    { ...DUNE, ratings: { imdb: { value: 8.4 }, rottenTomatoes: { value: 66 } } },
    { ...ALIEN, ratings: { rottenTomatoes: { value: 75 } } },
    { ...WANTED, ratings: { tmdb: { value: 7.8 } } },
  ] })
  await openLibrary(page, 'movies')
  const sort = page.getByRole('combobox', { name: 'Sort library' })
  await sort.selectOption('Rating')
  await expect.poll(() => cardTitles(page), { timeout: 3000 }).toEqual(['Dune', 'Wanted', 'Alien'])
  await sort.selectOption('Critic Rating')
  await expect.poll(() => cardTitles(page)).toEqual(['Alien', 'Dune', 'Wanted'])
  await page.screenshot({ path: testInfo.outputPath('critics.png'), animations: 'disabled' })
})

test('TV browse joins a remake by ID and never guesses a legacy ambiguous show', async ({ page }) => {
  await setup(page, { watch: [
    { ...watchRow('episode', 102, 300, 1500), show_tmdb_id: 900, show_id: 5 },
    { ...watchRow('episode', 903, 100, 1500), show_title: 'Twins', season: 1, episode: 3 },
  ] })
  await page.route('**/api/sonarr/api/v3/series', r => r.fulfill(json([
    SHOW, { ...SHOW, id: 22, tmdbId: 950, tvdbId: 555, year: 1982 },
    { ...SHOW, title: 'Twins', id: 23, tmdbId: 951 }, { ...SHOW, title: 'Twins', id: 24, tmdbId: 952 },
  ])))
  await page.goto('/#/tv')
  await page.getByRole('tab', { name: 'Browse' }).click()
  const region = page.getByRole('region', { name: 'Continue watching' })
  await expect(region.locator('.trending__title')).toHaveText(['Test Show'], { timeout: 3500 })
  await region.getByText('Test Show', { exact: true }).last().click()
  await expect(page.getByRole('dialog').getByRole('button', { name: 'Resume S1E2' })).toBeVisible()
})

test('TVDB fallback resolves a local show without linking contradictory TMDB IDs', async ({ page }) => {
  const grants = await setup(page)
  await page.route('**/api/media/shows?*', r => r.fulfill(json({ items: [
    { id: 5, tmdb_id: null, tvdb_id: 500, title: 'Test Show', added_at: '2020-01-01' },
  ] })))
  await openLibrary(page, 'tv')
  await page.getByRole('button', { name: 'Test Show' }).click()
  await page.getByRole('button', { name: 'Play S1E1', exact: true }).click({ timeout: 5000 })
  await expect.poll(() => grants[0]?.id).toBe(101)
})
