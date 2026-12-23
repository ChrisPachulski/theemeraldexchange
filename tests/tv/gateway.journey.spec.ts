import { spawn, type ChildProcess } from 'child_process'
import { hkdfSync } from 'crypto'
import { existsSync } from 'fs'
import path from 'path'
import { pathToFileURL } from 'url'
import { EncryptJWT } from 'jose'
import { test, expect, type Page, type Request } from '@playwright/test'
import { E2E_ADMIN_SUB, E2E_SESSION_SECRET } from '../e2e/helpers/session'

// The packaged TV client against the REAL gateway: dist-tv/index.html opened
// from file:// (Origin "null", what a Tizen/webOS package has), talking to a
// gateway on another origin that enforces its packaged-origin rules.
//
//   EEX_GATEWAY_BIN=<path to eex-gateway> npm run build:tv && npm run test:tv
//
// Real: every auth and CORS decision, the device-link flow (start, claim as
// the test admin, poll), the session read with the device token, the
// transcode proxy that serves the HLS playlists, segments, second audio
// rendition and subtitle file (from a stub transcoder), device revocation. Stubbed at the page (the integration stubs have no media-core
// library): the one-film library and the playback grant that points the
// player at the gateway's transcode route.
//
// Skipped when EEX_GATEWAY_BIN or dist-tv/ is missing.

const BIN = process.env.EEX_GATEWAY_BIN ? path.resolve(process.env.EEX_GATEWAY_BIN) : ''
const INDEX = path.resolve('dist-tv/index.html')
const PORT = Number(process.env.TV_GATEWAY_PORT ?? 3135)
const API = `http://127.0.0.1:${PORT}`
const SITE = 'https://exchange.example.test'
const PAGE = `${pathToFileURL(INDEX).href}?api=${API}`

let server: ChildProcess | undefined

test.describe.configure({ mode: 'serial' })

test.beforeAll(async () => {
  test.skip(!BIN || !existsSync(BIN), 'EEX_GATEWAY_BIN is not set to a gateway binary')
  test.skip(!existsSync(INDEX), 'dist-tv/ is not built (npm run build:tv)')
  server = spawn('npx', ['tsx', 'tests/e2e/helpers/integrationServer.ts'], {
    env: {
      ...process.env,
      EEX_GATEWAY_BIN: BIN,
      EEX_E2E_BACKEND_PORT: String(PORT),
      EEX_E2E_STUB_PORT: String(PORT + 1),
      EEX_E2E_ALLOWED_ORIGINS: SITE,
    },
    stdio: 'ignore',
    detached: true,
  })
  let up = false
  for (let i = 0; i < 120 && !up; i++) {
    await new Promise((r) => setTimeout(r, 250))
    up = await fetch(`${API}/api/health`).then((r) => r.ok, () => false)
  }
  expect(up, 'the gateway did not start').toBe(true)
})

test.afterAll(() => {
  if (server?.pid) {
    try {
      process.kill(-server.pid, 'SIGTERM')
    } catch {
      /* already gone */
    }
  }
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

const FILM = {
  id: 7, tmdbId: 4242, title: 'Saltwater Ledger', sortTitle: 'saltwater ledger', year: 2024, added: new Date().toISOString(),
  images: [], monitored: true, hasFile: true, status: 'released', runtime: 100, overview: 'An invented film.', genres: ['Drama'],
  qualityProfileId: 1, rootFolderPath: '/movies', sizeOnDisk: 1,
}

/** The only stand-ins: a library with one film and a grant for it. They
 *  answer like the gateway would for a live token (readable from "null"). */
async function stubLibrary(page: Page) {
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': '*', 'Access-Control-Allow-Methods': '*' }
  const reply = (body: unknown) => ({ status: 200, contentType: 'application/json', headers: cors, body: JSON.stringify(body) })
  await page.route(`${API}/api/radarr/api/v3/movie`, (r) =>
    r.request().method() === 'OPTIONS' ? r.fulfill({ status: 204, headers: cors }) : r.fulfill(reply([FILM])),
  )
  await page.route(`${API}/api/media/**`, (r) => {
    const req = r.request()
    if (req.method() === 'OPTIONS') return r.fulfill({ status: 204, headers: cors })
    const p = new URL(req.url()).pathname
    if (/\/playback\/movie\/\d+$/.test(p)) {
      return r.fulfill(reply({
        delivery: 'hls',
        url: '/api/transcode/session/e2e-alt-audio/master.m3u8',
        durationSecs: 8,
        subtitle: { url: '/api/transcode/session/e2e-alt-audio/subs.vtt', language: 'eng', forced: false },
      }))
    }
    if (p.endsWith('/movies')) {
      return r.fulfill(reply({ items: [{ id: 70, tmdb_id: FILM.tmdbId, title: FILM.title, year: FILM.year, added_at: FILM.added, file_id: 1, duration_secs: 5 }], total: 1 }))
    }
    if (p.endsWith('/watch')) return r.fulfill(reply(req.method() === 'GET' ? { items: [] } : { ok: true }))
    return r.fulfill(reply({ items: [], total: 0 }))
  })
}

const token = (page: Page) => page.evaluate(() => window.localStorage.getItem('eex.deviceToken'))

test('link/poll answers an unknown code from Origin "null" readably and harmlessly', async () => {
  const res = await fetch(`${API}/api/auth/device/link/poll`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Origin: 'null' },
    body: JSON.stringify({ code: 'ZZZZZZZZ', device_id: 'probe-device-0123456789abcdef' }),
  })
  expect(res.status).toBe(200)
  expect(res.headers.get('access-control-allow-origin')).toBeTruthy()
  expect(res.headers.get('access-control-allow-credentials')).toBeNull()
  expect(await res.json()).toEqual({ status: 'denied', reason: 'unknown_code' })
  // And what the page cannot read: a signed-out session read has no CORS reply.
  const me = await fetch(`${API}/api/me`, { headers: { Origin: 'null' } })
  expect(me.headers.get('access-control-allow-origin')).toBeNull()
})

test('a file:// TV pairs against the real gateway, plays HLS with its token, survives an outage, and returns to pairing when revoked', async ({ page }) => {
  await stubLibrary(page)
  const seen: Request[] = []
  page.on('request', (r) => {
    if (r.url().startsWith(API)) seen.push(r)
  })
  const errors: string[] = []
  page.on('pageerror', (e) => errors.push(e.message))

  // a. Unpaired: straight to pairing, asking the server for nothing else.
  await page.goto(PAGE)
  const code = page.getByLabel(/^Link code/)
  await expect(code).toBeVisible()
  const linkCode = (await code.getAttribute('data-code')) ?? ''
  expect(linkCode).toMatch(/^[A-Z2-9]{8}$/)
  await page.waitForTimeout(800)
  const before = [...new Set(seen.map((r) => new URL(r.url()).pathname))]
  expect(before.filter((p) => !p.startsWith('/api/auth/device/link/'))).toEqual([])

  // A member approves the code on the hosted site.
  const claim = await fetch(`${API}/api/auth/device/link/claim`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Origin: SITE, Cookie: await adminCookie() },
    body: JSON.stringify({ code: linkCode, typed: true }),
  })
  expect(claim.status).toBe(200)

  // Signed-in Home, with the real session read done by Bearer.
  const shelf = page.getByRole('region', { name: 'Recently added movies' })
  await expect(shelf).toBeVisible({ timeout: 20_000 })
  const bearer = await token(page)
  expect(bearer).toBeTruthy()
  const me = seen.filter((r) => new URL(r.url()).pathname === '/api/me').at(-1)
  expect(me?.headers()['authorization']).toBe(`Bearer ${bearer}`)
  expect((await me?.response())?.status()).toBe(200)

  // c. Play: Enter on what has focus opens the film, Enter on its play
  // action starts the player; the playlist and segments carry the token.
  await expect(shelf.getByRole('button', { name: /Saltwater Ledger/ })).toBeFocused()
  await page.keyboard.press('Enter')
  const sheet = page.getByRole('dialog', { name: 'Saltwater Ledger' })
  await expect(sheet.getByRole('button', { name: /Play Direct here/ })).toBeFocused()
  await page.keyboard.press('Enter')
  const video = page.getByTestId('iptv-player-video')
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime), { timeout: 20_000 }).toBeGreaterThan(0.5)
  // Pause (the fixture is eight seconds long); the bar stays up while paused.
  await page.keyboard.press('ArrowDown')
  await page.keyboard.press('Enter')
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.paused)).toBe(true)
  const bar = page.getByRole('group', { name: 'Playback controls' })
  const audio = bar.locator('.media-controls__tracks label', { hasText: /^Audio/ }).locator('select')
  const walkTo = async (isThere: () => Promise<boolean>) => {
    for (let i = 0; i < 14 && !(await isThere()); i++) await page.keyboard.press('ArrowRight')
    for (let i = 0; i < 14 && !(await isThere()); i++) await page.keyboard.press('ArrowLeft')
    expect(await isThere()).toBe(true)
  }
  // The audio track switches: the other rendition is fetched through the gateway.
  await walkTo(() => audio.evaluate((el) => el === document.activeElement))
  await page.keyboard.press('Enter')
  const picker = page.getByRole('dialog', { name: 'Audio' })
  await expect(picker.getByRole('button', { name: 'English' })).toBeFocused()
  await page.keyboard.press('ArrowDown')
  await page.keyboard.press('Enter')
  await expect(audio).toHaveValue('1')
  // A subtitle cue shows: the sidecar came through the gateway too.
  const cc = bar.getByRole('button', { name: 'Turn on subtitles' })
  await walkTo(() => cc.evaluate((el) => el === document.activeElement))
  await page.keyboard.press('Enter')
  await expect
    .poll(() =>
      video.evaluate((v: HTMLVideoElement) =>
        Array.from(v.textTracks).flatMap((t) => (t.mode === 'showing' ? Array.from(t.activeCues ?? []).map((c) => (c as VTTCue).text) : [])),
      ),
    )
    .toEqual(['Hello from the sidecar'])
  // Play on with the new track: the picture and French audio both advance.
  await walkTo(() => bar.getByRole('button', { name: 'Play', exact: true }).evaluate((el) => el === document.activeElement))
  const pausedAt = await video.evaluate((v: HTMLVideoElement) => v.currentTime)
  await page.keyboard.press('Enter')
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime), { timeout: 20_000 }).toBeGreaterThan(pausedAt + 0.5)

  const media = seen.filter((r) => new URL(r.url()).pathname.startsWith('/api/transcode/') && r.method() === 'GET')
  const playlist = media.find((r) => r.url().includes('master.m3u8'))
  const segment = media.find((r) => /\/0_\d+\.mpegts/.test(r.url()))
  const french = media.find((r) => /French_\d+\.mpegts/.test(r.url()))
  const subs = media.find((r) => r.url().includes('subs.vtt'))
  expect(playlist, 'playlist request').toBeTruthy()
  expect(segment, 'video segment request').toBeTruthy()
  expect(french, 'second audio rendition request').toBeTruthy()
  expect(subs, 'subtitle request').toBeTruthy()
  for (const r of [playlist!, segment!, french!, subs!]) {
    expect(r.headers()['authorization'], r.url()).toBe(`Bearer ${bearer}`)
    const res = await r.response()
    expect(res?.status()).toBe(200)
    expect(res?.headers()['access-control-allow-origin']).toBeTruthy()
  }
  // The token went to the configured server only.
  const leaked: string[] = []
  page.on('request', (r) => {
    if (r.headers()['authorization'] && !r.url().startsWith(API)) leaked.push(r.url())
  })

  // b. Server unreachable: the token is kept and the TV offers Retry.
  await page.route(`${API}/**`, (r) => r.abort('connectionrefused'))
  await page.reload()
  await expect(page.getByRole('heading', { name: 'Session unavailable' })).toBeVisible({ timeout: 30_000 })
  await expect(page.getByRole('button', { name: 'Retry' })).toBeVisible()
  expect(await token(page)).toBe(bearer)
  await page.unroute(`${API}/**`)
  await stubLibrary(page)
  // Retry, by remote: Enter on the focused button.
  await expect(page.getByRole('button', { name: 'Retry' })).toBeFocused()
  await page.keyboard.press('Enter')
  // Signed in again, on the screen it was on (Movies, where the film opened).
  await expect(page.getByRole('button', { name: /^Account/ })).toBeVisible({ timeout: 20_000 })

  // b. Token revoked on the server: back to pairing, and the TV says why.
  const devices = (await (await fetch(`${API}/api/devices/self`, { headers: { Authorization: `Bearer ${bearer}` } })).json()) as {
    devices: Array<{ jti: string; is_current?: boolean }>
  }
  const current = devices.devices.find((d) => d.is_current)
  expect(current).toBeTruthy()
  const gone = await fetch(`${API}/api/devices/self/${current!.jti}`, { method: 'DELETE', headers: { Authorization: `Bearer ${bearer}` } })
  expect(gone.ok).toBe(true)
  await page.reload()
  await expect(page.getByLabel(/^Link code/)).toBeVisible({ timeout: 30_000 })
  await expect(page.getByRole('alert')).toContainText('This TV was signed out')
  expect(await token(page)).toBeNull()

  expect(leaked).toEqual([])
  expect(errors).toEqual([])
})
