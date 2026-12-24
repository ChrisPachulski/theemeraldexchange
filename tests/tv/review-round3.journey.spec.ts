import { existsSync } from 'fs'
import path from 'path'
import { pathToFileURL } from 'url'
import { test, expect, type Page } from '@playwright/test'
import { REGULAR_USER } from '../e2e/helpers/mockApi'
import { MOVIES, installTvMocks, json } from './fixtures'
import { Remote } from './remote'

// Third review round. Every test presses only what a viewer would: arrows,
// Enter and Back (Escape), starting from whatever holds focus.

const video = (page: Page) => page.getByTestId('iptv-player-video')
const focused = (page: Page) =>
  page.evaluate(() => {
    const a = document.activeElement as HTMLElement | null
    return a ? `${a.tagName}:${(a.getAttribute('aria-label') ?? a.getAttribute('title') ?? a.textContent ?? '').trim().slice(0, 60)}` : ''
  })
const press = async (page: Page, key: string, times = 1) => {
  for (let i = 0; i < times; i++) {
    await page.keyboard.press(key)
    await page.waitForTimeout(120)
  }
}
test('confirming a destructive question works by remote: delete a scheduled recording', async ({ page }) => {
  await installTvMocks(page)
  await page.route('**/api/limits', (r) =>
    r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true, mediaEnabled: true, dvrEnabled: true, sonarrEnabled: true, radarrEnabled: true })),
  )
  const recordings = [
    {
      id: 'r1', channel_stream_id: 101, channel_name: 'US ABC', title: 'Evening Movie',
      start_utc: new Date(Date.now() + 3600e3).toISOString(), stop_utc: new Date(Date.now() + 7200e3).toISOString(),
      status: 'scheduled', file_path: null, error: null, created_at: '2026-10-09T00:00:00Z', updated_at: '2026-10-09T00:00:00Z',
    },
  ]
  const calls: string[] = []
  await page.route('**/api/dvr/**', (route) => {
    const method = route.request().method()
    const path = new URL(route.request().url()).pathname
    calls.push(`${method} ${path}`)
    if (method === 'DELETE') {
      recordings.length = 0
      return route.fulfill(json({ status: 'deleted' }))
    }
    return route.fulfill(json({ recordings }))
  })
  await page.goto('/?tv=1#/live')
  await expect(page.locator('.epg-guide__chan-play').first()).toBeFocused()

  // Getting to the trigger is not what is under test; the dialog is.
  await new Remote(page).goTo(page.getByRole('button', { name: 'Recordings' }))
  await press(page, 'Enter')
  const panel = page.getByRole('dialog', { name: 'Recordings' })
  await expect(panel).toBeVisible()
  // The panel opens on its tabs; the first recording is below them. Enter
  // opens it, then Cancel recording.
  await expect.poll(() => focused(page)).toMatch(/Upcoming/)
  await new Remote(page).goTo(panel.getByRole('button', { name: /Evening Movie/ }).first())
  await press(page, 'Enter')
  await new Remote(page).goTo(panel.getByRole('button', { name: 'Cancel recording' }))
  await press(page, 'Enter')

  const confirm = page.locator('dialog.confirm')
  await expect(confirm).toBeVisible()
  // It opens on Cancel: an impatient second Enter is harmless.
  const [cancel, act] = [confirm.getByRole('button').first(), confirm.getByRole('button').last()]
  await expect(cancel).toBeFocused()
  await press(page, 'ArrowRight')
  await expect(act).toBeFocused()
  await press(page, 'Enter')
  await expect(confirm).toBeHidden()
  expect(calls).toContain('DELETE /api/dvr/recordings/r1')
})

test('confirming works for every ConfirmModal user: remove a film; Enter on Cancel still cancels', async ({ page }) => {
  await installTvMocks(page)
  const deletes: string[] = []
  await page.route('**/api/radarr/api/v3/movie/*', (route) => {
    if (route.request().method() !== 'DELETE') return route.fallback()
    deletes.push(new URL(route.request().url()).pathname)
    return route.fulfill(json({}))
  })
  await page.goto('/?tv=1#/movies/4')
  const sheet = page.getByRole('dialog', { name: MOVIES[3].title })
  await expect(sheet.getByRole('button', { name: /Play Direct here|^Resume/ })).toBeFocused()
  await new Remote(page).goTo(sheet.getByRole('button', { name: /^Remove from library/ }))
  await press(page, 'Enter')
  const confirm = page.locator('dialog.confirm')
  await expect(confirm.getByRole('button', { name: 'Cancel' })).toBeFocused()
  // Enter on Cancel: nothing is deleted.
  await press(page, 'Enter')
  await expect(confirm).toBeHidden()
  expect(deletes).toEqual([])
  // Again, this time across to the confirming button.
  await page.goto('/?tv=1#/movies/4')
  await expect(sheet.getByRole('button', { name: /Play Direct here|^Resume/ })).toBeFocused()
  await new Remote(page).goTo(sheet.getByRole('button', { name: /^Remove from library/ }))
  await press(page, 'Enter')
  await expect(confirm.getByRole('button', { name: 'Cancel' })).toBeFocused()
  await press(page, 'ArrowRight')
  await press(page, 'Enter')
  await expect(confirm).toBeHidden()
  expect(deletes).toEqual(['/api/radarr/api/v3/movie/4'])
})

test('the confirm dialog keeps its text and buttons inside the panel', async ({ page }) => {
  await installTvMocks(page)
  await page.goto('/?tv=1#/movies/4')
  const sheet = page.getByRole('dialog', { name: MOVIES[3].title })
  await expect(sheet.getByRole('button', { name: /Play Direct here|^Resume/ })).toBeFocused()
  await new Remote(page).goTo(sheet.getByRole('button', { name: /^Remove from library/ }))
  await press(page, 'Enter')
  await expect(page.locator('dialog.confirm')).toBeVisible()
  const m = await page.evaluate(() => {
    const panel = document.querySelector('.confirm__panel')!.getBoundingClientRect()
    const inner = Array.from(document.querySelectorAll('.confirm__title, .confirm__body, .confirm__actions button')).map((e) => e.getBoundingClientRect())
    return {
      padRight: Math.min(...inner.map((r) => panel.right - r.right)),
      padLeft: Math.min(...inner.map((r) => r.left - panel.left)),
      oneLine: Array.from(document.querySelectorAll('.confirm__actions button')).every((b) => b.getBoundingClientRect().height < 90),
    }
  })
  expect(m.padRight).toBeGreaterThanOrEqual(24)
  expect(m.padLeft).toBeGreaterThanOrEqual(24)
  expect(m.oneLine).toBe(true)
})

test('Back while a film is still loading returns to its sheet, on Play', async ({ page }) => {
  await installTvMocks(page)
  // The playback request never answers.
  await page.route('**/api/media/playback/**', () => new Promise(() => {}))
  await page.goto('/?tv=1#/movies')
  await page.evaluate(() => {
    window.location.hash = '#/movies/4'
  })
  const sheet = page.getByRole('dialog', { name: MOVIES[3].title })
  const play = sheet.getByRole('button', { name: /Play Direct here|^Resume/ })
  await expect(play).toBeFocused()
  await press(page, 'Enter')
  await expect(page.getByText('Starting playback')).toBeVisible()
  await press(page, 'Escape')
  await expect(page.getByText('Starting playback')).toHaveCount(0)
  await expect(sheet).toBeVisible()
  await expect(play).toBeFocused()
})

test('Back while an episode is still loading returns to the show sheet, on Play', async ({ page }) => {
  await installTvMocks(page)
  await page.route('**/api/media/playback/**', () => new Promise(() => {}))
  await page.goto('/?tv=1#/tv/2')
  const sheet = page.getByRole('dialog').filter({ hasText: 'Breaking Bad' }).first()
  await expect.poll(() => focused(page)).toMatch(/^BUTTON:.*(Play|Resume)/)
  const chosen = await focused(page)
  await press(page, 'Enter')
  await expect(page.getByText('Starting playback')).toBeVisible()
  await press(page, 'Escape')
  await expect(sheet).toBeVisible()
  await expect.poll(() => focused(page)).toBe(chosen)
})

test('Back while a channel is still tuning stays on the guide, on that channel', async ({ page }) => {
  const log = await installTvMocks(page)
  let release: () => void = () => {}
  const held = new Promise<void>((resolve) => (release = resolve))
  await page.route('**/api/iptv/stream/live/*/grant*', async (route) => {
    await held
    await route.fallback()
  })
  await page.goto('/?tv=1#/home')
  await page.evaluate(() => {
    window.location.hash = '#/live'
  })
  await expect(page.locator('.epg-guide__chan-play').first()).toBeFocused()
  await press(page, 'ArrowDown', 2)
  const channel = await focused(page)
  expect(channel).toMatch(/Watch US NBC live/)
  await press(page, 'Enter')
  await expect(page.locator('.iptv-tab[aria-busy="true"]')).toHaveCount(1)
  await press(page, 'Escape')
  await expect(page.locator('.iptv-tab[aria-busy="true"]')).toHaveCount(0)
  expect(await page.evaluate(() => window.location.hash)).toBe('#/live')
  expect(await focused(page)).toBe(channel)
  // The late grant does not open a player behind the viewer's back.
  release()
  await page.waitForTimeout(600)
  await expect(video(page)).toHaveCount(0)
  expect(log.grants.length).toBeGreaterThan(0)
})

test('a sheet opened from a Home card goes Back to Home, on that card', async ({ page }) => {
  await installTvMocks(page)
  await page.route('**/api/media/playback/**', () => new Promise(() => {}))
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()).toBeFocused()
  // Down to Recently added movies, three cards along.
  await press(page, 'ArrowDown')
  await press(page, 'ArrowRight', 3)
  const card = await focused(page)
  expect(card).toMatch(/Stalker/)
  await press(page, 'Enter')
  const sheet = page.getByRole('dialog', { name: 'Stalker' })
  const play = sheet.getByRole('button', { name: /Play Direct here|^Resume/ })
  await expect(play).toBeFocused()
  // Start it, change your mind while it loads: back on the sheet.
  await press(page, 'Enter')
  await expect(page.getByText('Starting playback')).toBeVisible()
  await press(page, 'Escape')
  await expect(play).toBeFocused()
  // Back from the sheet: Home, on the card it was opened from.
  await press(page, 'Escape')
  await expect(sheet).toHaveCount(0)
  await expect.poll(() => page.evaluate(() => window.location.hash)).toBe('#/home')
  await expect.poll(() => focused(page)).toBe(card)
})

test('access withdrawn while in use on the same origin: pairing explains itself and has a focused control', async ({ page }) => {
  await installTvMocks(page, { user: null })
  let valid = true
  await page.route('**/api/me', (r) =>
    valid && r.request().headers()['authorization'] === 'Bearer device-token-1' ? r.fulfill(json({ user: REGULAR_USER })) : r.fulfill({ status: 401, body: '{}' }),
  )
  await page.route('**/api/auth/device/link/start', (r) =>
    r.fulfill(json({ code: 'WMKS7CYZ', verify_url: 'https://exchange.example.test/#/link/WMKS7CYZ', expires_in: 600, interval: 2 })),
  )
  let starts = 0
  page.on('request', (r) => {
    if (r.url().includes('/link/start')) starts++
  })
  await page.route('**/api/auth/device/link/poll', (r) => r.fulfill(json({ status: 'pending' })))
  await page.addInitScript(() => {
    if (!window.sessionStorage.getItem('seeded')) {
      window.localStorage.setItem('eex.deviceToken', 'device-token-1')
      window.sessionStorage.setItem('seeded', '1')
    }
  })
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('region', { name: 'Continue watching' })).toBeVisible()

  // An admin revokes this TV. The next start (a TV waking up) finds out.
  valid = false
  await page.reload()
  await expect(page.getByLabel(/^Link code/)).toHaveText('WMKS 7CYZ')
  await expect(page.getByRole('alert')).toContainText('This TV was signed out')
  // One control, focused, so there is always a highlight; Enter asks again.
  const again = page.getByRole('button', { name: 'Get a new code' })
  await expect(again).toBeFocused()
  const before = starts
  await press(page, 'Enter')
  await expect.poll(() => starts).toBeGreaterThan(before)
  await expect(again).toBeFocused()
})

test('1920x1080 layout: the pinned top band never collides with the screen under it', async ({ page }) => {
  await installTvMocks(page)
  for (const route of ['home', 'search', 'tv', 'movies', 'live', 'downloads', 'users', 'youtube', 'music']) {
    await page.goto(`/?tv=1#/${route}`)
    await page.waitForTimeout(1200)
    // Scroll the screen as focus would, so content passes under the band.
    await press(page, 'ArrowDown', 4)
    const m = await page.evaluate(() => {
      const box = (el: Element) => el.getBoundingClientRect()
      const pinned = Array.from(document.querySelectorAll('.top-nav__brand, .top-nav__here, .top-nav__tab, .home-nav__brand, .home__entry, .user-menu__trigger')).filter(
        (el) => box(el).width > 0,
      )
      const overlaps = (a: DOMRect, b: DOMRect) => a.left < b.right - 1 && b.left < a.right - 1 && a.top < b.bottom - 1 && b.top < a.bottom - 1
      // 1. The section buttons keep clear of the brand and of the account
      // control (at least 16px), and nothing pinned overlaps anything else.
      const touching: string[] = []
      const ends = pinned.filter((el) => /brand|user-menu/.test(el.className))
      for (const end of ends) {
        for (const other of pinned) {
          if (other === end || end.contains(other) || other.contains(end)) continue
          const a = box(end)
          const grown = new DOMRect(a.left - 16, a.top, a.width + 32, a.height)
          if (overlaps(grown, box(other))) touching.push(`${(end.textContent ?? '').trim()} / ${(other.textContent ?? '').trim()}`)
        }
      }
      for (let i = 0; i < pinned.length; i++) {
        for (let j = i + 1; j < pinned.length; j++) {
          if (pinned[i].contains(pinned[j]) || pinned[j].contains(pinned[i])) continue
          if (overlaps(box(pinned[i]), box(pinned[j]))) touching.push(`overlap: ${(pinned[i].textContent ?? '').trim()} / ${(pinned[j].textContent ?? '').trim()}`)
        }
      }
      // 2. Behind each pinned label there is the band's scrim, not legible
      // content: whatever lies under the label's centre, other than the
      // label itself, is covered by the band (the element stack at that
      // point holds no text-bearing content above the scrim).
      const band = getComputedStyle(document.querySelector('main')!, '::before')
      const bandBottom = parseFloat(band.height)
      const lowest = Math.max(...pinned.map((el) => box(el).bottom))
      // The band is solid (not translucent) down to here, in px.
      const solid = Math.max(0, ...Array.from(band.backgroundImage.matchAll(/rgb\(9, 15, 12\) ([\d.]+)px/g)).map((s) => parseFloat(s[1])))
      return { touching, bandBottom, lowest, solid, bandPosition: band.position, bandBackground: band.backgroundImage.slice(0, 15) }
    })
    expect(m.touching, route).toEqual([])
    expect(m.bandPosition, route).toBe('fixed')
    expect(m.bandBackground, route).toBe('linear-gradient')
    // The band reaches below every pinned label.
    expect(m.bandBottom, route).toBeGreaterThan(m.lowest)
    // ...and is opaque behind all of them, so scrolled text cannot show through.
    expect(m.solid, route).toBeGreaterThanOrEqual(m.lowest)
  }
})

test('server address: Connect never dead-ends in the browser; a bare address works, https first', async ({ page }) => {
  const index = path.resolve('dist-tv/index.html')
  test.skip(!existsSync(index), 'dist-tv/ is not built (npm run build:tv)')
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': '*', 'Access-Control-Allow-Methods': '*' }
  const seen: string[] = []
  const serve = (origin: string) =>
    page.route(`${origin}/**`, (r) => {
      const p = new URL(r.request().url()).pathname
      seen.push(`${origin}${p}`)
      if (r.request().method() === 'OPTIONS') return r.fulfill({ status: 204, headers: cors })
      const reply = (body: unknown, status = 200) => r.fulfill({ status, contentType: 'application/json', headers: cors, body: JSON.stringify(body) })
      if (p === '/api/auth/device/link/start') return reply({ code: 'ABCD2345', verify_url: `${origin}/#/link/ABCD2345`, expires_in: 600, interval: 5 })
      if (p === '/api/auth/device/link/poll') return reply({ status: 'pending' })
      if (p === '/api/health') return reply({ ok: true })
      return reply({}, 401)
    })
  // A household box that only speaks http, and a public one on https.
  await page.route('https://nas.local/**', (r) => r.abort('connectionrefused'))
  await serve('http://nas.local')
  await serve('https://home.example.test')
  await page.route('https://nowhere.example.test/**', (r) => r.abort('namenotresolved'))

  const field = page.getByLabel('Server address')
  const alert = page.getByRole('alert')
  const connect = async () => {
    // The field holds the highlight; Connect is beside it.
    await new Remote(page).goTo(page.getByRole('button', { name: 'Connect' }))
    await press(page, 'Enter')
  }
  // 1. Straight to Connect with the prefilled "https://": our message, and
  // the browser's own validation bubble never takes over.
  await page.goto(`${pathToFileURL(index).href}?ime=native`)
  await expect(field).toBeFocused()
  await connect()
  await expect(alert).toContainText('not a server address')
  expect(await field.evaluate((el: HTMLInputElement) => el.form?.noValidate)).toBe(true)

  // 2. Something that is no address at all.
  await field.fill('ftp://files.example.test')
  await connect()
  await expect(alert).toContainText('not a server address')

  // 3. A bare address nothing answers on: said plainly, nothing saved.
  await field.fill('nowhere.example.test')
  await connect()
  await expect(alert).toContainText('Nothing answered at nowhere.example.test')
  expect(await page.evaluate(() => window.localStorage.getItem('eex.apiBase'))).toBeNull()

  // 4. A bare public address: https.
  await field.fill('home.example.test')
  await connect()
  await expect(page.getByLabel(/^Link code/)).toHaveText('ABCD 2345')
  expect(await page.evaluate(() => window.localStorage.getItem('eex.apiBase'))).toBe('https://home.example.test')
  expect(seen.some((u) => u.startsWith('http://home.example.test'))).toBe(false)

  // 5. A bare private-network address whose https is refused: http.
  await page.evaluate(() => window.localStorage.clear())
  await page.goto(`${pathToFileURL(index).href}?ime=native`)
  await page.getByLabel('Server address').fill('nas.local')
  await connect()
  await expect(page.getByLabel(/^Link code/)).toHaveText('ABCD 2345')
  expect(await page.evaluate(() => window.localStorage.getItem('eex.apiBase'))).toBe('http://nas.local')
})
