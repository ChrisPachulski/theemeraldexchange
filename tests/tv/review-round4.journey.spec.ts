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

/** Delay list and detail reads by a duration or until the test releases them. */
async function delayAnswers(page: Page, delay: number | Promise<void>, only?: RegExp) {
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname
    if (!path.startsWith('/api/') || route.request().method() !== 'GET' || BOOT.test(path) || (only && !only.test(path))) return route.fallback()
    if (typeof delay === 'number') await new Promise((r) => setTimeout(r, delay))
    else await delay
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
  await delayAnswers(page, 1000, /\/api\/(media\/watch|radarr|sonarr)/)
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('button', { name: 'Search', exact: true }).first()).toBeVisible()
  // The viewer sees Search and presses OK again and again while the shelves load.
  for (let i = 0; i < 5; i++) {
    await page.waitForTimeout(100)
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
  await delayAnswers(page, 9000, SHELVES)
  await page.goto('/?tv=1#/home')
  const search = page.getByRole('button', { name: 'Search', exact: true }).first()
  await expect(search).toBeVisible()
  // Nothing at first; then, the wait being over, one control that is there.
  expect(await highlights(page)).toEqual([])
  await expect.poll(() => highlights(page), { timeout: 8000 }).toHaveLength(1)
  const [settled] = await highlights(page)
  const first = page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()
  await expect(first).toBeVisible({ timeout: 15_000 })
  await page.waitForTimeout(1500)
  // The shelves landed after it; the highlight did not go to them.
  expect(await highlights(page)).toEqual([settled])
  await expect(first).not.toBeFocused()
})

test('Live: OK cannot open the toolbar while the first channel is still loading', async ({ page }) => {
  await installTvMocks(page)
  await watchHighlight(page)
  let release!: () => void
  const held = new Promise<void>((resolve) => { release = resolve })
  await page.route('**/api/iptv/epg/grid**', async (r) => {
    await held
    await r.fallback()
  })
  await page.goto('/?tv=1#/live')
  try {
    await expect(page.getByText('Loading guide…')).toBeVisible()
    await page.waitForTimeout(1800)
    await page.keyboard.press('Enter')
    expect(await highlights(page)).toEqual([])
  } finally {
    release()
  }
  await expect(page.locator('.epg-guide__chan-play').first()).toBeFocused()
  await expect(page).toHaveURL(/#\/live$/)
  await expect(page.getByRole('dialog')).toHaveCount(0)
})

test('every screen: with late answers the highlight appears once, and OK before that does nothing', async ({ page }) => {
  test.setTimeout(180_000)
  await installTvMocks(page)
  await watchHighlight(page)
  const sent = writes(page)
  await delayAnswers(page, 1000)
  for (const route of ['home', 'search', 'tv', 'movies', 'live', 'downloads', 'users', 'youtube', 'music']) {
    await page.goto(`/?tv=1#/${route}`)
    await resetHighlights(page)
    // OK, twice, while nothing is highlighted yet. (A screen with nothing to
    // wait for, such as Search's field, may already show its highlight: OK
    // there is the viewer's own choice, not what is under test.)
    for (const pause of [700, 500]) {
      await page.waitForTimeout(pause)
      if ((await highlights(page)).length === 0) await page.keyboard.press('Enter')
    }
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
  await new Remote(page).goTo(page.getByRole('main').getByRole('button', { name: 'Downloads', exact: true }))
  await delayAnswers(page, 1500)
  await resetHighlights(page)
  await page.keyboard.press('Enter')
  await expect(page).toHaveURL(/#\/downloads$/)
  for (let i = 0; i < 4; i++) {
    await page.waitForTimeout(250)
    await page.keyboard.press('Enter')
  }
  await page.waitForTimeout(3500)
  const seen = (await highlights(page)).filter((n) => !/Downloads/.test(n))
  expect(seen.length, seen.join(' -> ')).toBe(1)
  expect(sent).toEqual([])
  await expect(page).toHaveURL(/#\/downloads$/)
})

test('sheets and dialogs: nothing is highlighted until the sheet has its content, then one control, once', async ({ page }) => {
  const start = Date.now()
  await page.clock.install({ time: start })
  await installTvMocks(page)
  await watchHighlight(page)
  const sent = writes(page)
  await page.goto('/?tv=1#/home')
  const card = page.getByRole('region', { name: 'Recently added movies' }).getByRole('button', { name: /Heat/ })
  await new Remote(page).goTo(card)
  // A real-time wait can expire during locator polling. Keep the responses
  // pending and the four presses inside the first second of the TV clock.
  await page.clock.pauseAt(start + 60_000)
  let release!: () => void
  const held = new Promise<void>((resolve) => { release = resolve })
  await delayAnswers(page, held)
  const sheet = page.getByRole('dialog', { name: 'Heat' })
  try {
    await resetHighlights(page)
    await page.keyboard.press('Enter')
    // The route is lazy. Tick through the loading screen until the sheet mounts.
    await expect.poll(async () => {
      await page.clock.runFor(50)
      return sheet.isVisible()
    }, { intervals: [25] }).toBe(true)
    for (let i = 0; i < 4; i++) {
      await page.clock.runFor(250)
      expect((await highlights(page)).filter((n) => !n.includes('Heat')), 'no control in the sheet is highlighted while it loads').toEqual([])
      await page.keyboard.press('Enter')
    }
    await expect(sheet).toBeVisible()
    await expect(page.getByTestId('iptv-player-video')).toHaveCount(0)
    expect(sent).toEqual([])
  } finally {
    release()
    await page.clock.resume()
  }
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

test('Live, Channels view: the guide button and the star drawn on a channel card are reachable, and the row still runs card to card', async ({ page }) => {
  await installTvMocks(page)
  await page.goto('/?tv=1#/live')
  const remote = new Remote(page)
  await remote.goTo(page.getByRole('button', { name: 'Channels', exact: true }))
  await remote.ok()
  const cards = page.locator('button[aria-label^="Watch "][aria-label$=" live"]')
  await expect(cards.first()).toBeVisible()
  await remote.goTo(cards.first())
  const name = ((await cards.first().getAttribute('aria-label')) ?? '').replace(/^Watch | live$/g, '')
  // Right runs along the row of cards, not into the first card's corners.
  await page.keyboard.press('ArrowRight')
  await expect(cards.nth(1)).toBeFocused()
  await page.keyboard.press('ArrowLeft')
  await expect(cards.first()).toBeFocused()
  await remote.goTo(page.getByRole('button', { name: `Open guide for ${name}` }))
  await remote.goTo(cards.first())
  await remote.goTo(page.getByRole('button', { name: new RegExp(`^(Favorite|Unfavorite) ${name}$`) }))
  await remote.goTo(cards.first())
})

// ── Failed answers are said out loud, with Retry ──────────────────────────

/** `path` answers 500 until the returned function is called. */
async function failing(page: Page, path: string | RegExp) {
  let broken = true
  await page.route('**/api/**', (route) => {
    const p = new URL(route.request().url()).pathname
    const hit = typeof path === 'string' ? p === path : path.test(p)
    if (broken && hit && route.request().method() === 'GET') return route.fulfill({ status: 500, contentType: 'application/json', body: '{"error":"boom"}' })
    return route.fallback()
  })
  return () => {
    broken = false
  }
}

test('a show whose episodes fail to load says so with Retry, and never claims Plex-only', async ({ page }) => {
  await installTvMocks(page)
  const mend = await failing(page, /^\/api\/media\/shows\/\d+\/episodes$/)
  await page.goto('/?tv=1#/tv/2')
  const sheet = page.getByRole('dialog').filter({ hasText: 'Breaking Bad' }).first()
  await expect(sheet).toBeVisible()
  const notice = sheet.getByRole('alert').filter({ hasText: 'couldn’t be loaded' })
  await expect(notice).toBeVisible({ timeout: 15_000 })
  await expect(sheet.getByText(/Plays in Plex only/)).toHaveCount(0)
  await expect(sheet.getByText('Couldn’t check what can be played here.')).toBeVisible()
  await expect(sheet.getByRole('button', { name: /^(Play|Resume) S\d+E\d+/ })).toHaveCount(0)
  // The server recovers; Retry, by remote, brings the play action.
  mend()
  await new Remote(page).goTo(notice.getByRole('button', { name: 'Retry' }))
  await page.keyboard.press('Enter')
  await expect(sheet.getByRole('button', { name: /^(Play|Resume) S\d+E\d+/ })).toBeVisible({ timeout: 15_000 })
  await expect(notice).toHaveCount(0)
  await expect(sheet.getByText('Couldn’t check what can be played here.')).toHaveCount(0)
})

test('a film whose library check fails does not claim Plex-only either', async ({ page }) => {
  await installTvMocks(page)
  await page.route('**/api/plex/library-links', (r) =>
    r.fulfill({ contentType: 'application/json', body: JSON.stringify({ movie: { byTmdb: { '604': '40004' }, byTvdb: {}, byImdb: {} }, tv: { byTmdb: {}, byTvdb: {}, byImdb: {} } }) }),
  )
  await page.route('**/api/plex/server-id', (r) => r.fulfill({ contentType: 'application/json', body: '{"serverId":"srv-1"}' }))
  const mend = await failing(page, '/api/media/movies')
  await page.goto('/?tv=1#/movies/4')
  const sheet = page.getByRole('dialog').first()
  await expect(sheet).toBeVisible()
  const notice = sheet.getByRole('alert').filter({ hasText: 'couldn’t be loaded' })
  await expect(notice).toBeVisible({ timeout: 15_000 })
  await expect(sheet.getByText(/Plays in Plex only/)).toHaveCount(0)
  mend()
  await new Remote(page).goTo(notice.getByRole('button', { name: 'Retry' }))
  await page.keyboard.press('Enter')
  await expect(sheet.getByRole('button', { name: /Play Direct here|^Resume/ })).toBeVisible({ timeout: 15_000 })
  await expect(notice).toHaveCount(0)
})

const SECTIONS: Array<[string, string]> = [
  ['home', '/api/iptv/favorites'],
  ['home', '/api/suggestions/tv'],
  ['home', '/api/radarr/api/v3/movie'],
  ['home', '/api/sonarr/api/v3/series'],
  ['home', '/api/watchlist'],
  ['home', '/api/iptv/epg/now'],
  ['search', '/api/radarr/api/v3/movie'],
  ['tv', '/api/sonarr/api/v3/series'],
  ['tv', '/api/media/shows'],
  ['tv', '/api/media/watch'],
  ['movies', '/api/radarr/api/v3/movie'],
  ['movies', '/api/media/movies'],
  ['movies', '/api/suggestions/movie'],
  ['live', '/api/iptv/live'],
  ['live', '/api/iptv/categories'],
  ['live', '/api/iptv/favorites'],
  ['live', '/api/iptv/epg/grid'],
  ['downloads', '/api/sab/api'],
  ['downloads', '/api/sonarr/api/v3/queue'],
  ['downloads', '/api/radarr/api/v3/queue'],
  ['downloads', '/api/grabs/recent'],
  ['users', '/api/users'],
  ['youtube', '/api/media/youtube/videos'],
  ['music', '/api/media/music/artists'],
  ['tv/2', '/api/sonarr/api/v3/episode'],
  ['tv/2', '/api/tmdb/credits'],
  ['tv/2', '/api/tmdb/related'],
  ['movies/4', '/api/tmdb/credits'],
  ['movies/4', '/api/tmdb/videos'],
]

for (const [screen, path] of SECTIONS) {
  test(`failed answer is said with Retry: ${screen} ${path}`, async ({ page }) => {
    await installTvMocks(page)
    const mend = await failing(page, path)
    await page.goto(`/?tv=1#/${screen}`)
    const notice = page.getByRole('alert').filter({ hasText: 'couldn’t be loaded' })
    await expect(notice).toBeVisible({ timeout: 15_000 })
    const retry = notice.getByRole('button', { name: 'Retry' })
    // The notice sits under the account control (under Close in a sheet).
    await expect(page.locator(':focus')).toHaveCount(1)
    await new Remote(page).goTo(retry)
    // The server recovers; Retry asks again.
    mend()
    await page.keyboard.press('Enter')
    await expect(notice).toHaveCount(0, { timeout: 15_000 })
  })
}

// ── The highlight ring is never cut off ───────────────────────────────────

/** Every control on screen, focused in turn the way the remote focuses
 *  (centred in its scroller): the ring (outline + offset) must fit inside
 *  every box that clips its content. Returns the offenders. */
async function clippedRings(page: Page): Promise<string[]> {
  return page.evaluate(async () => {
    const SEL = 'a[href],button,input,select,textarea,summary,[role=button],[role=tab],[role=option],[role=checkbox],[role=switch],[tabindex]'
    const overlay = Array.from(document.querySelectorAll<HTMLElement>('dialog[open],[role=dialog]')).pop()
    const out = new Set<string>()
    const controls = Array.from((overlay ?? document).querySelectorAll<HTMLElement>(SEL)).filter((el) => {
      const r = el.getBoundingClientRect()
      return r.width > 0 && r.height > 0 && !el.closest('[inert],[hidden]') && !(el as HTMLButtonElement).disabled && getComputedStyle(el).visibility === 'visible' && el.tabIndex >= 0
    })
    for (const el of controls.slice(0, 160)) {
      el.focus({ preventScroll: true })
      if (document.activeElement !== el) continue
      el.scrollIntoView({ block: 'center', inline: 'center' })
      await new Promise((r) => requestAnimationFrame(() => r(null)))
      const cs = getComputedStyle(el)
      if (cs.outlineStyle === 'none') continue
      const ring = parseFloat(cs.outlineWidth) + parseFloat(cs.outlineOffset)
      const r = el.getBoundingClientRect()
      for (let p = el.parentElement; p && p !== document.documentElement; p = p.parentElement) {
        const ps = getComputedStyle(p)
        const clipsX = ps.overflowX !== 'visible'
        const clipsY = ps.overflowY !== 'visible'
        if (!clipsX && !clipsY) continue
        const b = p.getBoundingClientRect()
        const box = { left: b.left + p.clientLeft, top: b.top + p.clientTop, right: b.left + p.clientLeft + p.clientWidth, bottom: b.top + p.clientTop + p.clientHeight }
        // An element itself cut by a scroller has more to scroll; only a
        // fully shown element with a cut ring is the fault.
        const sides: string[] = []
        if (clipsX && r.left >= box.left - 0.5 && r.left - ring < box.left - 0.5) sides.push('left')
        if (clipsX && r.right <= box.right + 0.5 && r.right + ring > box.right + 0.5) sides.push('right')
        if (clipsY && r.top >= box.top - 0.5 && r.top - ring < box.top - 0.5) sides.push('top')
        if (clipsY && r.bottom <= box.bottom + 0.5 && r.bottom + ring > box.bottom + 0.5) sides.push('bottom')
        if (sides.length) out.add(`${el.tagName.toLowerCase()}.${String(el.className).split(' ')[0]} ${sides.join('+')} by .${String(p.className).split(' ')[0] || p.tagName.toLowerCase()}`)
      }
    }
    return [...out]
  })
}

test('the highlight ring is never clipped: every row and grid on every screen, its other views, and the sheets', async ({ page }) => {
  test.setTimeout(240_000)
  await installTvMocks(page)
  const faults: string[] = []
  const check = async (where: string) => {
    await page.waitForTimeout(1500)
    // Measure the ring at rest, not part-way through its transition.
    await page.addStyleTag({ content: '*, *::before, *::after { transition: none !important; }' })
    for (const f of await clippedRings(page)) faults.push(`${where}: ${f}`)
  }
  for (const route of ['home', 'search', 'tv', 'movies', 'live', 'downloads', 'users', 'youtube', 'music', 'tv/2', 'movies/4']) {
    await page.goto(`/?tv=1#/${route}`)
    await check(route)
    // The screen's other views (segmented switches, tab strips).
    const switches = page.locator('main [role=tablist]:not(.alpha) [role=tab], main [role=group] > button[aria-pressed]')
    const n = Math.min(await switches.count(), 6)
    for (let i = 0; i < n; i++) {
      if ((await page.getByRole('dialog').count()) > 0) break
      const name = ((await switches.nth(i).textContent()) ?? '').trim()
      await switches.nth(i).evaluate((el: HTMLElement) => el.click())
      await check(`${route} / ${name}`)
    }
  }
  await page.goto('/?tv=1#/music')
  await page.getByRole('list', { name: 'Artists' }).getByRole('button').first().evaluate((el: HTMLElement) => el.click())
  await check('music / albums')
  expect(faults).toEqual([])
})
