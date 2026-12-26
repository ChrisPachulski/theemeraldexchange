import { existsSync } from 'fs'
import path from 'path'
import { pathToFileURL } from 'url'
import { test, expect, type Page } from '@playwright/test'
import { REGULAR_USER } from '../e2e/helpers/mockApi'
import { EMPTY_TONIGHT, installTvMocks, json, liveFavorites } from './fixtures'
import { pickSubtitle, Remote } from './remote'

// Remote-only journeys through TV mode (`?tv=1`) at 1920x1080 against the
// mocked API. Every input goes through Remote (tests/tv/remote.ts): arrow
// keys, Enter and Back. The one exception is channel up/down, a real remote
// key that a keyboard spells PageUp/PageDown.

const video = (page: Page) => page.getByTestId('iptv-player-video')
const currentTime = (page: Page) => video(page).evaluate((v: HTMLVideoElement) => v.currentTime)
/** Playback has started and is advancing (past the start-up seek/autoplay). */
const playing = async (page: Page) => {
  await expect.poll(() => currentTime(page), { timeout: 20_000 }).toBeGreaterThan(0)
  const from = await currentTime(page)
  await expect.poll(() => currentTime(page), { timeout: 20_000 }).toBeGreaterThan(from + 0.5)
}
const route = (page: Page) => page.evaluate(() => window.location.hash)

test('TV mode is opt-in: off by default, on with ?tv=1 (remembered), on for a TV user agent', async ({ page, browser }) => {
  await installTvMocks(page)
  await page.goto('/#/home')
  await expect(page.getByRole('region', { name: 'Continue watching' })).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.classList.contains('tv'))).toBe(false)
  // Off: an arrow key moves no focus.
  await page.keyboard.press('ArrowDown')
  expect(await page.evaluate(() => document.activeElement === document.body)).toBe(true)

  await page.goto('/?tv=1#/home')
  await expect(page.locator('html.tv')).toHaveCount(1)
  await page.goto('/#/home') // remembered without the parameter
  await expect(page.locator('html.tv')).toHaveCount(1)
  await page.goto('/?tv=0#/home')
  await expect(page.locator('html.tv')).toHaveCount(0)

  for (const ua of [
    'Mozilla/5.0 (SMART-TV; LINUX; Tizen 5.0) AppleWebKit/537.36 (KHTML, like Gecko) Version/5.0 Chrome/69.0.3497.106 TV Safari/537.36',
    'Mozilla/5.0 (Web0S; Linux/SmartTV) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/53.0.2785.34 Safari/537.36 WebAppManager',
    'Mozilla/5.0 (Linux; Android 9; AFTMM Build/PS7233) AppleWebKit/537.36 (KHTML, like Gecko) Silk/86.3.20 like Chrome/86.0.4240.198 Safari/537.36',
    'Mozilla/5.0 (Linux; Android 11; BRAVIA 4K VH2 Build/RTT2.211207.001) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/96.0 Safari/537.36',
  ]) {
    const context = await browser.newContext({ userAgent: ua, viewport: { width: 1920, height: 1080 } })
    const tvPage = await context.newPage()
    await installTvMocks(tvPage)
    await tvPage.goto('/#/home')
    await expect(tvPage.locator('html.tv'), ua).toHaveCount(1)
    await context.close()
  }
})

test('pair by link code: a signed-out TV shows a large code, polls, and stores the device token', async ({ page }) => {
  await installTvMocks(page, { user: null })
  let claimed = false
  const starts: Array<Record<string, unknown>> = []
  const polls: Array<Record<string, unknown>> = []
  const authorized: string[] = []
  // The session exists only for the paired device's Bearer.
  await page.route('**/api/me', (r) =>
    r.request().headers()['authorization'] === 'Bearer device-token-1'
      ? r.fulfill(json({ user: REGULAR_USER }))
      : r.fulfill({ status: 401, body: '{}' }),
  )
  await page.route('**/api/limits', (r) => {
    authorized.push(r.request().headers()['authorization'] ?? '')
    return r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, mediaEnabled: true, iptvEnabled: true }))
  })
  await page.route('**/api/auth/device/link/start', (r) => {
    starts.push(r.request().postDataJSON() as Record<string, unknown>)
    return r.fulfill(json({ code: 'WMKS7CYZ', verify_url: 'https://exchange.example.test/#/link/WMKS7CYZ', expires_in: 600, interval: 1 }))
  })
  await page.route('**/api/auth/device/link/poll', (r) => {
    polls.push(r.request().postDataJSON() as Record<string, unknown>)
    return r.fulfill(json(
      claimed
        ? { status: 'authorized', token: 'device-token-1', server_id: 'srv', user: REGULAR_USER }
        : { status: 'pending' },
    ))
  })

  await page.goto('/?tv=1')
  const code = page.getByLabel(/^Link code/)
  await expect(code).toHaveText('WMKS 7CYZ')
  await expect(page.getByText('exchange.example.test/#/link')).toBeVisible()
  // Readable from the couch, and nothing on the screen asks for a keyboard.
  expect(await code.evaluate((el) => parseFloat(getComputedStyle(el).fontSize))).toBeGreaterThanOrEqual(96)
  await expect(page.locator('input, textarea')).toHaveCount(0)
  expect(starts[0]).toMatchObject({ device_name: 'TV browser', device_platform: 'web' })
  expect(String(starts[0].device_id)).toMatch(/^[0-9a-f]{32}$/)
  await expect.poll(() => polls.length).toBeGreaterThan(0)
  expect(polls[0]).toEqual({ code: 'WMKS7CYZ', device_id: starts[0].device_id })

  // Pairing replaces the screen without a hash change. Hold the lazy chunk
  // past the normal settling window, before a shelf can issue even one API call.
  let release!: () => void
  const held = new Promise<void>((resolve) => { release = resolve })
  await page.route('**/src/components/home/HomeShelves.tsx*', async (r) => {
    await held
    await r.fallback()
  })
  claimed = true // a member approves the code on their phone
  const first = page.getByRole('region', { name: 'Continue watching' }).getByRole('button').first()
  try {
    await expect(page.getByRole('navigation', { name: 'Sections' })).toBeVisible({ timeout: 15_000 })
    await page.waitForTimeout(1800)
    await expect(first).toHaveCount(0)
    await page.keyboard.press('Enter')
    expect(await page.evaluate(() => document.activeElement === document.body)).toBe(true)
  } finally {
    release()
  }
  await expect(first).toBeFocused()
  expect(await route(page)).toBe('')
  expect(await page.evaluate(() => window.localStorage.getItem('eex.deviceToken'))).toBe('device-token-1')
  expect(authorized.at(-1)).toBe('Bearer device-token-1')

  // The paired TV stays signed in across a restart, and the remote works.
  await page.reload()
  await expect(page.getByRole('region', { name: 'Continue watching' })).toBeVisible()
  const remote = new Remote(page)
  await remote.goTo(page.getByRole('region', { name: 'Recently added movies' }).getByRole('button', { name: /Arrival/ }))
})

test('browse Home, open a title, play it, and Back unwinds one layer at a time', async ({ page }) => {
  const log = await installTvMocks(page)
  const remote = new Remote(page)
  await page.goto('/?tv=1#/home')
  const shelf = page.getByRole('region', { name: 'Recently added movies' })
  await remote.goTo(shelf.getByRole('button', { name: /Heat/ }))
  await remote.ok()

  const detail = page.getByRole('dialog', { name: 'Heat' })
  await expect(detail).toBeVisible()
  await expect(page).toHaveURL(/#\/movies$/)
  // Focus is trapped in the sheet: nothing behind it can take focus.
  await remote.press('ArrowUp', 6)
  expect(await detail.evaluate((el) => el.contains(document.activeElement))).toBe(true)

  await remote.goTo(detail.getByRole('button', { name: /Play Direct here|^Resume|^Play/ }).first())
  await remote.ok()
  const player = page.getByRole('dialog', { name: /Heat/ }).filter({ has: video(page) })
  await expect(player).toBeVisible()
  await playing(page)
  expect(log.playback.at(-1)?.path).toMatch(/\/playback\/movie\/\d+$/)

  // Back closes the player, then whatever is under it, then the screen:
  // one layer per press, never out of the app.
  await remote.back()
  await expect(video(page)).toHaveCount(0)
  expect(await route(page)).toBe('#/movies')
  for (let i = 0; i < 3 && (await page.getByRole('dialog').count()) > 0; i++) await remote.back()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  // The sheet was opened from Home, so closing it lands back on Home with
  // the card that opened it highlighted, not on the Movies screen behind it.
  await expect.poll(() => route(page)).toBe('#/home')
  await expect(shelf.getByRole('button', { name: /Heat/ })).toBeFocused()
  // At the root Back does nothing harmful: still Home, still usable.
  await remote.back()
  expect(await route(page)).toBe('#/home')
  await expect(shelf).toBeVisible()
})

test('resume an episode from Continue watching with one press', async ({ page }) => {
  const log = await installTvMocks(page)
  const remote = new Remote(page)
  await page.goto('/?tv=1#/home')
  const card = page.getByRole('region', { name: 'Continue watching' }).getByRole('button', { name: /Severance/ })
  // The screen opens with focus on its first card.
  await expect(card).toBeFocused()
  await remote.ok()
  await expect(page.getByRole('group', { name: 'Playback controls' })).toBeVisible()
  await playing(page)
  const grant = log.playback.find((g) => g.path.endsWith('/playback/episode/5012'))
  expect(grant?.body.start_secs).toBe(20)
})

test('tune a live channel from the guide, surf with channel up, and leave with Back', async ({ page }) => {
  const log = await installTvMocks(page)
  const remote = new Remote(page)
  await page.goto('/?tv=1#/live')
  const nbc = page.locator('button[title="Watch US NBC live"]')
  await remote.goTo(nbc)
  // Focus fills the detail pane the way hover does for a pointer.
  await expect(page.locator('.epg-detail')).toContainText('US NBC')
  await remote.ok()

  const player = page.getByRole('dialog', { name: 'US NBC' })
  await expect(player).toBeVisible()
  await expect.poll(() => log.grants.some((g) => g.includes('/live/103/'))).toBe(true)
  await playing(page)

  // Channel up (a remote key; PageUp on a keyboard) tunes the next channel.
  await page.keyboard.press('PageUp')
  await expect(page.getByRole('dialog', { name: 'US FOX' })).toBeVisible()
  expect(log.grants.some((g) => g.includes('/live/104/'))).toBe(true)

  await remote.back()
  await expect(video(page)).toHaveCount(0)
  expect(await route(page)).toBe('#/live')
})

test('player: Enter pauses and plays, Left/Right seek, Up/Down reach the controls', async ({ page }) => {
  await installTvMocks(page)
  const remote = new Remote(page)
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('region', { name: 'Continue watching' }).getByRole('button', { name: /Severance/ })).toBeFocused()
  await remote.ok()
  await playing(page)
  const paused = () => video(page).evaluate((v: HTMLVideoElement) => v.paused)

  await remote.ok()
  await expect.poll(paused).toBe(true)
  const t0 = await currentTime(page)
  await remote.press('ArrowRight')
  await expect.poll(() => currentTime(page)).toBeGreaterThan(t0 + 4)
  const t1 = await currentTime(page)
  await remote.press('ArrowLeft')
  await expect.poll(() => currentTime(page)).toBeLessThan(t1 - 4)
  await remote.ok()
  await expect.poll(paused).toBe(false)

  // Down moves onto the control bar. The scrubber is one more stop on it,
  // not a trap: Right carries on to the controls beyond.
  await remote.press('ArrowDown')
  const controls = page.getByRole('group', { name: 'Playback controls' })
  expect(await controls.evaluate((el) => el.contains(document.activeElement))).toBe(true)
  await remote.goTo(controls.getByRole('slider', { name: 'Seek' }))
  await remote.press('ArrowRight')
  await expect(controls.getByRole('button', { name: /Mute|Unmute/ })).toBeFocused()
  // Every control in the player is on the remote's map.
  await remote.goTo(controls.getByRole('button', { name: 'Playback settings' }))
  await remote.goTo(page.getByRole('button', { name: 'Close player' }))
  await remote.ok()
  await expect(video(page)).toHaveCount(0)
})

test('pick a subtitle and switch the audio track with the remote', async ({ page }) => {
  await installTvMocks(page, { tracks: true })
  const audioRequests: string[] = []
  page.on('request', (r) => {
    if (/\/api\/transcode\/.*(English|French)/.test(r.url())) audioRequests.push(r.url())
  })
  const remote = new Remote(page)
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('region', { name: 'Continue watching' }).getByRole('button', { name: /Severance/ })).toBeFocused()
  await remote.ok()
  await playing(page)
  const player = page.getByRole('dialog').filter({ has: video(page) })

  // Subtitles: the CC control.
  await pickSubtitle(remote, player)
  await expect
    .poll(() => video(page).evaluate((v: HTMLVideoElement) => Array.from(v.textTracks).some((t) => t.mode === 'showing')))
    .toBe(true)

  // Audio: the track menu opens as a list the remote can walk.
  const audio = player.locator('.media-controls__tracks label', { hasText: /^Audio/ }).locator('select')
  await expect(audio).toHaveValue('0')
  await remote.goTo(audio)
  await remote.ok()
  const picker = page.getByRole('dialog', { name: 'Audio' })
  await expect(picker.getByRole('button')).toHaveText(['English', 'French'])
  await expect(picker.getByRole('button', { name: 'English' })).toBeFocused()
  await remote.goTo(picker.getByRole('button', { name: 'French' }))
  await remote.ok()
  await expect(picker).toHaveCount(0)
  await expect(audio).toHaveValue('1')
  await expect(audio).toBeFocused()
  await expect.poll(() => audioRequests.some((u) => u.includes('French'))).toBe(true)

  // The subtitle preferences (mode, language, size) are reachable too.
  await remote.goTo(player.getByRole('button', { name: 'Playback settings' }))
  await remote.ok()
  const settings = page.getByRole('group', { name: 'Playback settings' })
  await expect(settings).toBeVisible()
  await remote.goTo(settings.getByLabel('Subtitle size'))
  await remote.back()
  await expect(settings).toBeHidden()
  await expect(video(page)).toHaveCount(1) // Back closed the popover, not the player
})

test('search by remote: the on-screen keyboard types, results open', async ({ page }) => {
  await installTvMocks(page)
  const remote = new Remote(page)
  await page.goto('/?tv=1#/search')
  const field = page.getByRole('searchbox').or(page.getByRole('textbox', { name: /Search everything/ })).first()
  await expect(field).toBeFocused()
  await remote.ok()
  await remote.type('heat')
  await expect(field).toHaveValue('heat')
  await remote.closeKeyboard()
  await expect(field).toBeFocused()

  const hit = page.getByRole('main').getByRole('button', { name: /Heat/ }).first()
  await remote.goTo(hit)
  await remote.ok()
  await expect(page.getByRole('dialog', { name: 'Heat' })).toBeVisible()
  // Arrows can leave the field again after typing.
  await remote.back()
  await remote.goTo(field)
  await remote.press('ArrowUp')
  await expect(field).not.toBeFocused()
})

test('music: Enter drills in, Back climbs out one level at a time', async ({ page }) => {
  await installTvMocks(page)
  const remote = new Remote(page)
  await page.goto('/?tv=1#/home')
  await remote.goTo(page.getByRole('main').getByRole('button', { name: 'Music', exact: true }))
  await remote.ok()
  await expect(page).toHaveURL(/#\/music$/)
  await remote.goTo(page.getByRole('list', { name: 'Artists' }).getByRole('button', { name: /Boards of Canada/ }))
  await remote.ok()
  await remote.goTo(page.getByRole('list', { name: 'Albums' }).getByRole('button', { name: /Geogaddi/ }))
  await remote.ok()
  await expect(page.getByRole('list', { name: 'Tracks' })).toBeVisible()
  await remote.back()
  await expect(page.getByRole('list', { name: 'Albums' })).toBeVisible()
  await remote.back()
  await expect(page.getByRole('list', { name: 'Artists' })).toBeVisible()
  await remote.back()
  expect(await route(page)).toBe('#/home')
})

test('the TV build boots from file:// and pairs against a server it is not same-origin with', async ({ page }) => {
  const index = path.resolve('dist-tv/index.html')
  test.skip(!existsSync(index), 'dist-tv/ is not built (npm run build:tv)')
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': '*', 'Access-Control-Allow-Methods': '*' }
  const errors: string[] = []
  page.on('pageerror', (e) => errors.push(e.message))
  let claimed = false
  await page.route('http://tv-api.test/**', (r) => {
    const req = r.request()
    const p = new URL(req.url()).pathname
    if (req.method() === 'OPTIONS') return r.fulfill({ status: 204, headers: cors })
    const reply = (body: unknown, status = 200) =>
      r.fulfill({ status, contentType: 'application/json', headers: cors, body: JSON.stringify(body) })
    if (p === '/api/me') {
      return req.headers()['authorization'] === 'Bearer packaged-token' ? reply({ user: REGULAR_USER }) : reply({}, 401)
    }
    if (p === '/api/auth/device/link/start') {
      return reply({ code: 'ABCD2345', verify_url: 'http://tv-api.test/#/link/ABCD2345', expires_in: 600, interval: 1 })
    }
    if (p === '/api/auth/device/link/poll') {
      return reply(claimed ? { status: 'authorized', token: 'packaged-token', server_id: 's', user: REGULAR_USER } : { status: 'pending' })
    }
    if (p === '/api/limits') return reply({ maxMovieGb: 10, maxSeasonGb: 25 })
    if (p === '/api/iptv/favorites') return reply(liveFavorites([]))
    if (p === '/api/tonight') return reply(EMPTY_TONIGHT)
    if (p.endsWith('/queue')) return reply({ page: 1, pageSize: 200, totalRecords: 0, records: [] })
    if (p.includes('/api/v3/')) return reply([])
    return reply({ items: [] })
  })

  // No server configured: the app asks for it instead of failing.
  await page.goto(pathToFileURL(index).href)
  await expect(page.locator('html.tv')).toHaveCount(1)
  await expect(page.getByRole('heading', { name: 'Where is your server?' })).toBeVisible()

  await page.goto(`${pathToFileURL(index).href}?api=http://tv-api.test`)
  await expect(page.getByLabel(/^Link code/)).toHaveText('ABCD 2345')
  claimed = true
  await expect(page.getByRole('navigation', { name: 'Sections' }).or(page.getByRole('main')).first()).toBeVisible()
  // Paired: the packaged client reloads itself with the token in place.
  await expect(page.getByLabel(/^Link code/)).toHaveCount(0, { timeout: 15_000 })
  await expect(page.getByRole('button', { name: /^Account/ })).toBeVisible()
  // The header appears before the lazy shelves. Wait for the responses to
  // render so a malformed Tonight or favorites reply cannot escape this test.
  await expect(page.getByText('Nothing to jump back into yet')).toBeVisible()
  await expect(page.getByRole('region', { name: 'On now' }).getByRole('button', { name: 'Channel guide' })).toBeFocused()
  expect(await page.evaluate(() => window.localStorage.getItem('eex.deviceToken'))).toBe('packaged-token')
  // The bundle is the legacy (SystemJS, non-module) one and its colours are static.
  expect(await page.evaluate(() => document.querySelectorAll('script[type=module]').length)).toBe(0)
  expect(await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--surface').trim())).toMatch(/^(#|rgb|lab)/)
  expect(errors).toEqual([])
})
