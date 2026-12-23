import { hkdfSync } from 'crypto'
import { existsSync } from 'fs'
import path from 'path'
import { pathToFileURL } from 'url'
import { EncryptJWT } from 'jose'
import { test, expect, type Page, type Request } from '@playwright/test'
import { E2E_ADMIN_SUB, E2E_SESSION_SECRET } from '../e2e/helpers/session'
import { CHANNELS, DARK, NORTH, REFUSED, SOUTH, hasFfmpeg, startLiveStack, type Channel, type LiveStack } from './live-stack'
import { Remote } from './remote'

// Live TV in the INSTALLED app: dist-tv/index.html from file:// (Origin
// "null"), paired with the real gateway in front of the real iptv service,
// which dials a test-pattern provider on 127.0.0.1 (live-stack.ts). No request
// is mocked: tokens, CORS, the ffmpeg remux, slots and sessions are real.
//
//   cargo build -p gateway --bin eex-gateway && cargo build -p iptv
//   npm run build:tv
//   EEX_GATEWAY_BIN=target/debug/eex-gateway EEX_IPTV_BIN=target/debug/iptv npm run test:tv
//
// Skipped when either binary, dist-tv/ or ffmpeg is missing.

const GATEWAY = process.env.EEX_GATEWAY_BIN ? path.resolve(process.env.EEX_GATEWAY_BIN) : ''
const IPTV = process.env.EEX_IPTV_BIN ? path.resolve(process.env.EEX_IPTV_BIN) : ''
const INDEX = path.resolve('dist-tv/index.html')
const PORT = Number(process.env.TV_LIVE_PORT ?? 3145)
const SITE = 'https://exchange.example.test'

let stack: LiveStack | undefined
const API = `http://127.0.0.1:${PORT}`

test.describe.configure({ timeout: 180_000 })

test.beforeAll(async () => {
  test.skip(!GATEWAY || !existsSync(GATEWAY), 'EEX_GATEWAY_BIN is not set to a gateway binary')
  test.skip(!IPTV || !existsSync(IPTV), 'EEX_IPTV_BIN is not set to an iptv binary')
  test.skip(!existsSync(INDEX), 'dist-tv/ is not built (npm run build:tv)')
  test.skip(!hasFfmpeg(), 'ffmpeg is not installed')
  stack = await startLiveStack({ gatewayBin: GATEWAY, iptvBin: IPTV, port: PORT, site: SITE })
})
test.afterAll(async () => {
  await stack?.stop()
})

async function adminCookie(): Promise<string> {
  const key = new Uint8Array(hkdfSync('sha256', E2E_SESSION_SECRET, '', 'eex/session/v1', 32))
  const jwe = await new EncryptJWT({ sub: E2E_ADMIN_SUB, username: 'e2e-admin', role: 'admin', auth_mode: 'local' })
    .setProtectedHeader({ alg: 'dir', enc: 'A256GCM' })
    .setIssuedAt()
    .setExpirationTime('1h')
    .encrypt(key)
  return `eex.session=${jwe}`
}

const video = (page: Page) => page.getByTestId('iptv-player-video')
const player = (page: Page, channel: Channel) => page.getByRole('dialog', { name: channel.name })
const clock = (page: Page) => video(page).evaluate((v: HTMLVideoElement) => v.currentTime)

/** What the screen shows: the channel's colour (left), and a sample of the
 *  moving pattern (right). */
const picture = (page: Page) =>
  video(page).evaluate((v: HTMLVideoElement) => {
    if (!v.videoWidth) return { colour: 'none', pattern: '' }
    const c = document.createElement('canvas')
    c.width = 320
    c.height = 180
    const g = c.getContext('2d')!
    g.drawImage(v, 0, 0, 320, 180)
    const [r, green, b] = g.getImageData(60, 90, 1, 1).data
    const colour = r > 180 && green < 90 && b < 90 ? 'red' : b > 180 && r < 90 && green < 90 ? 'blue' : green > 180 && r < 90 && b < 90 ? 'lime' : `rgb(${r},${green},${b})`
    return { colour, pattern: Array.from(g.getImageData(165, 0, 150, 180).data.filter((_, i) => i % 997 === 0)).join() }
  })

/** The channel's own picture is on screen, its clock runs, and it moves. */
async function expectLivePicture(page: Page, channel: Channel, timeout = 45_000) {
  await expect(video(page)).toBeVisible({ timeout })
  await expect.poll(async () => (await picture(page)).colour, { timeout }).toBe(channel.colour)
  const from = await clock(page)
  const first = (await picture(page)).pattern
  await expect.poll(() => clock(page), { timeout: 20_000 }).toBeGreaterThan(from + 3)
  expect((await picture(page)).pattern).not.toBe(first)
}

type Row = { sessionId: string; kind: string; resourceId: string }
async function sessions(bearer: string): Promise<Row[]> {
  const res = await fetch(`${API}/api/iptv/sessions`, { headers: { Authorization: `Bearer ${bearer}` } })
  return ((await res.json()) as { ours: Row[] }).ours
}
const openTo = (channel: Channel) => stack!.provider.open().filter((id) => id === channel.id).length

/** Pair the app as a person does (code on the TV, approval elsewhere) and walk
 *  to Live with the remote. */
async function pairAndOpenLive(page: Page) {
  const remote = new Remote(page)
  const seen: Request[] = []
  page.on('request', (r) => {
    if (r.url().startsWith(API)) seen.push(r)
  })
  await page.goto(`${pathToFileURL(INDEX).href}?api=${API}`)
  const code = page.getByLabel(/^Link code/)
  await expect(code).toBeVisible()
  const claim = await fetch(`${API}/api/auth/device/link/claim`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Origin: SITE, Cookie: await adminCookie() },
    body: JSON.stringify({ code: await code.getAttribute('data-code') }),
  })
  expect(claim.status).toBe(200)
  await expect(page.getByRole('button', { name: /^Account/ })).toBeVisible({ timeout: 20_000 })
  const bearer = (await page.evaluate(() => window.localStorage.getItem('eex.deviceToken')))!
  expect(bearer).toBeTruthy()
  // The first catalog sync runs at boot.
  await expect
    .poll(async () => ((await (await fetch(`${API}/api/iptv/live`, { headers: { Authorization: `Bearer ${bearer}` } })).json()) as { total?: number }).total, { timeout: 30_000 })
    .toBe(CHANNELS.length)
  await remote.goTo(page.getByRole('button', { name: 'Live', exact: true }).or(page.getByRole('tab', { name: 'Live', exact: true })).first())
  await remote.ok()
  await expect(guide(page, NORTH)).toBeVisible({ timeout: 20_000 })
  return { remote, bearer, seen }
}
const guide = (page: Page, channel: Channel) => page.locator(`button[title="Watch ${channel.name} live"]`)

/** Every media request carried the TV's own credential and was readable. */
async function expectReadable(requests: Request[], bearer: string) {
  expect(requests.length).toBeGreaterThan(0)
  for (const r of requests) {
    expect(r.headers()['authorization'], r.url()).toBe(`Bearer ${bearer}`)
    expect(r.headers()['cookie']).toBeUndefined()
    const res = await r.response()
    expect(res?.status(), r.url()).toBe(200)
    expect(res?.headers()['access-control-allow-origin'], r.url()).toBe('null')
    expect(res?.headers()['access-control-allow-credentials']).toBeUndefined()
  }
}

test('HLS remux: tune from the guide, channel up, and an off-air channel', async ({ page }) => {
  const errors: string[] = []
  page.on('pageerror', (e) => errors.push(e.message))
  const { remote, bearer, seen } = await pairAndOpenLive(page)

  await remote.goTo(guide(page, NORTH))
  await remote.ok()
  await expect(player(page, NORTH)).toBeVisible()
  await expectLivePicture(page, NORTH)
  const first = (await sessions(bearer)).find((s) => s.resourceId === String(NORTH.id))
  expect(first).toMatchObject({ kind: 'remux' })
  expect(openTo(NORTH)).toBe(1)
  const media = seen.filter((r) => /\/remux\//.test(r.url()) && r.method() === 'GET')
  expect(media.some((r) => r.url().includes('index.m3u8'))).toBe(true)
  // The last one may still be in flight.
  await expectReadable(media.slice(0, -1), bearer)

  // Channel up, a remote key: the next channel's own picture, in the same player.
  await page.keyboard.press('PageUp')
  await expect(player(page, SOUTH)).toBeVisible()
  await expectLivePicture(page, SOUTH)
  // The first channel is let go everywhere: the member's slot and the provider's socket.
  await expect.poll(async () => (await sessions(bearer)).map((s) => s.resourceId)).toEqual([String(SOUTH.id)])
  expect((await sessions(bearer)).some((s) => s.sessionId === first!.sessionId)).toBe(false)
  await expect.poll(() => openTo(NORTH), { timeout: 15_000 }).toBe(0)
  expect(openTo(SOUTH)).toBe(1)

  // Channel up again: nothing is on the air there, and the app says so.
  await page.keyboard.press('PageUp')
  await expect(player(page, DARK)).toBeVisible()
  await expect(page.getByRole('alert').filter({ hasText: 'Channel offline' })).toBeVisible({ timeout: 90_000 })
  await expect(page.getByRole('button', { name: 'Open guide' })).toBeVisible()
  await expect.poll(() => openTo(SOUTH), { timeout: 15_000 }).toBe(0)

  // Not a dead end: channel down brings the picture back.
  await page.keyboard.press('PageDown')
  await expect(player(page, SOUTH)).toBeVisible()
  await expectLivePicture(page, SOUTH)

  // Back leaves the player and the provider.
  await remote.back()
  await expect(video(page)).toHaveCount(0)
  await expect.poll(() => stack!.provider.open(), { timeout: 15_000 }).toEqual([])
  await expect.poll(async () => (await sessions(bearer)).length).toBe(0)
  expect(stack!.provider.peak()).toBeLessThanOrEqual(2)
  expect(errors).toEqual([])
})

/** Play a slate channel to its end until the service calls it off the air. */
async function knownOffAir(channel: Channel, bearer: string) {
  const headers = { Authorization: `Bearer ${bearer}` }
  await expect
    .poll(
      async () => {
        const grant = (await (await fetch(`${API}/api/iptv/stream/live/${channel.id}/grant`, { method: 'POST', headers })).json()) as { url: string }
        const res = await fetch(API + grant.url, { headers })
        return [res.status, res.status === 200 ? (await res.arrayBuffer(), '') : await res.text()].join(' ')
      },
      { timeout: 30_000 },
    )
    .toContain('channel_offline_upstream')
}

/** Have the app play a channel's raw delivery. It always asks for the remux
 *  (iptv.ts grantLive); raw is what a client gets without `client=avplayer`.
 *  Only that is taken off, and only off a channel's first grant: the server
 *  answers with its real raw grant, the app plays it, and may still escalate
 *  to the remux as built. */
async function firstGrantRaw(page: Page) {
  const asked = new Set<string>()
  await page.route('**/api/iptv/stream/live/*/grant?*', (route) => {
    const url = route.request().url().replace(/\?.*/, '')
    if (route.request().method() !== 'POST' || asked.has(url)) return route.continue()
    asked.add(url)
    return route.continue({ url })
  })
}

test('raw MPEG-TS: mpegts.js plays, surfs and reports an off-air channel', async ({ page }) => {
  const errors: string[] = []
  page.on('pageerror', (e) => errors.push(e.message))
  await firstGrantRaw(page)
  const { remote, bearer, seen } = await pairAndOpenLive(page)
  const raw = (channel: Channel) => seen.filter((r) => new URL(r.url()).pathname === `/api/iptv/stream/live/${channel.id}.ts`)

  // Once the service has seen a channel end twice at once it knows it is off
  // the air, and answers its raw request 503 without dialing.
  await knownOffAir(DARK, bearer)
  await remote.goTo(guide(page, NORTH))
  await remote.ok()
  await expectLivePicture(page, NORTH)
  expect(await sessions(bearer)).toMatchObject([{ kind: 'live', resourceId: String(NORTH.id) }])
  await expectReadable(raw(NORTH), bearer)
  expect(seen.some((r) => r.url().includes('/remux/'))).toBe(false)

  await page.keyboard.press('PageUp')
  await expect(player(page, SOUTH)).toBeVisible()
  await expectLivePicture(page, SOUTH)
  await expectReadable(raw(SOUTH), bearer)
  await expect.poll(async () => (await sessions(bearer)).map((s) => s.resourceId)).toEqual([String(SOUTH.id)])
  await expect.poll(() => openTo(NORTH), { timeout: 15_000 }).toBe(0)

  await page.keyboard.press('PageUp')
  await expect(player(page, DARK)).toBeVisible()
  await expect(page.getByRole('alert').filter({ hasText: 'Channel offline' })).toBeVisible({ timeout: 60_000 })
  expect(raw(DARK).length).toBeGreaterThan(0)
  await remote.back()
  await expect.poll(() => stack!.provider.open(), { timeout: 15_000 }).toEqual([])
  // The mpegts.js branch leaves player.play()'s promise unhandled, so changing
  // channel while it starts raises this one (harmless; IptvPlayer.tsx).
  expect(errors.filter((e) => !e.startsWith('The play() request was interrupted'))).toEqual([])
})

test('catch-up: an earlier programme plays through mpegts.js, reached by remote', async ({ page }) => {
  const { remote, bearer, seen } = await pairAndOpenLive(page)
  const earlier = page.locator(`button[title^="${NORTH.name}"][title$="catch up"]`).last()
  await remote.goTo(earlier)
  await remote.ok()
  // Its own colour: neither channel's live picture.
  await expectLivePicture(page, { ...NORTH, colour: 'lime' })
  await expectReadable(seen.filter((r) => r.url().includes('/stream/catchup/') && r.method() === 'GET'), bearer)
  await remote.back()
  await expect(video(page)).toHaveCount(0)
})

test('a token opens its own channel only', async () => {
  const cookie = await adminCookie()
  const grant = async (channel: Channel, query = '') => {
    const res = await fetch(`${API}/api/iptv/stream/live/${channel.id}/grant${query}`, { method: 'POST', headers: { Cookie: cookie, Origin: SITE } })
    expect(res.status).toBe(200)
    return (await res.json()) as { url: string; sessionId: string }
  }
  const status = async (url: string) => {
    const abort = new AbortController()
    const res = await fetch(API + url, { headers: { Origin: 'null' }, signal: abort.signal })
    const answer = { status: res.status, readable: res.headers.get('access-control-allow-origin') }
    abort.abort()
    return answer
  }
  const dialsBefore = stack!.provider.dials.filter((d) => d.id === SOUTH.id).length

  const remux = await grant(NORTH, '?client=avplayer')
  expect(await status(remux.url)).toEqual({ status: 200, readable: 'null' })
  expect(await status(remux.url.replace(`/${NORTH.id}/`, `/${SOUTH.id}/`))).toEqual({ status: 401, readable: null })
  // Nor does a remux token open the raw stream, of either channel.
  const t = new URL(API + remux.url).searchParams.get('t')
  expect((await status(`/api/iptv/stream/live/${NORTH.id}.ts?t=${t}`)).status).toBe(401)
  // A segment link names its channel and session too.
  const playlist = await (await fetch(API + remux.url)).text()
  const segment = playlist.split('\n').find((l) => l && !l.startsWith('#'))!
  const segmentUrl = new URL(segment, API + remux.url)
  const path_ = segmentUrl.pathname + segmentUrl.search
  expect((await status(path_)).status).toBe(200)
  expect((await status(path_.replace(`/${NORTH.id}/`, `/${SOUTH.id}/`))).status).toBeGreaterThanOrEqual(400)

  const raw = await grant(NORTH)
  expect(await status(raw.url.replace(`/${NORTH.id}.ts`, `/${SOUTH.id}.ts`))).toEqual({ status: 401, readable: null })
  expect(await status(raw.url)).toEqual({ status: 200, readable: 'null' })
  // The provider was never dialed for the refused channel.
  expect(stack!.provider.dials.filter((d) => d.id === SOUTH.id)).toHaveLength(dialsBefore)
  await fetch(`${API}/api/iptv/sessions/${encodeURIComponent(raw.sessionId)}`, { method: 'DELETE', headers: { Cookie: cookie, Origin: SITE } })
  await expect.poll(() => stack!.provider.open(), { timeout: 15_000 }).toEqual([])
})

// ── Known gaps ────────────────────────────────────────────────────────────
// Each one is set up with ordinary assertions; only the last, marked by
// test.fail(), is expected not to hold today. When it does, Playwright reports
// "expected to fail, but passed": delete the test.fail() line.

test('known gap: a channel the provider refuses (404) says so within a minute', async ({ page }) => {
  const { remote, seen } = await pairAndOpenLive(page)
  await remote.goTo(guide(page, REFUSED))
  await remote.ok()
  await expect(player(page, REFUSED)).toBeVisible()
  await expect.poll(() => stack!.provider.dials.some((d) => d.id === REFUSED.id), { timeout: 15_000 }).toBe(true)
  await expect.poll(() => seen.some((r) => r.url().includes(`/${REFUSED.id}/remux/`))).toBe(true)
  // The service answers 503 remux_warming for as long as it is asked, never
  // channel_offline_upstream; the app shows a bare spinner for about 2 minutes,
  // then "Reconnecting… (1 of 5)".
  test.fail()
  await expect(page.locator('.iptv-live-cover, .iptv-player__error')).toBeVisible({ timeout: 60_000 })
})

test('known gap: a raw feed that ends cleanly is not left on its last frame', async ({ page }) => {
  await firstGrantRaw(page)
  const { remote, bearer } = await pairAndOpenLive(page)
  // A fresh dial, not the remembered 503: SOUTH plays, then its provider ends it.
  await remote.goTo(guide(page, SOUTH))
  await remote.ok()
  await expectLivePicture(page, SOUTH)
  expect(await sessions(bearer)).toMatchObject([{ kind: 'live' }])
  stack!.provider.end(SOUTH)
  await expect.poll(() => video(page).evaluate((v: HTMLVideoElement) => v.ended), { timeout: 40_000 }).toBe(true)
  // mpegts.js reports a clean end, not an error: nothing reconnects or speaks.
  test.fail()
  await expect(page.locator('.iptv-live-cover, .iptv-player__error')).toBeVisible({ timeout: 20_000 })
})

test('known gap: the Channels view\u2019s own "Open guide" button can be reached by remote', async ({ page }) => {
  const { remote } = await pairAndOpenLive(page)
  await remote.goTo(page.getByRole('button', { name: 'Channels', exact: true }))
  await remote.ok()
  await remote.goTo(page.getByRole('button', { name: `Watch ${NORTH.name} live` }))
  // The card's play button covers the whole card, and the guide and favourite
  // buttons lie inside its box: no arrow leads from one to the other.
  test.fail()
  await remote.goTo(page.getByRole('button', { name: `Open guide for ${NORTH.name}` }))
})
