import { createServer, type Server } from 'http'
import { existsSync, readFileSync, statSync } from 'fs'
import path from 'path'
import type { AddressInfo } from 'net'
import { test, expect, type Frame, type Page } from '@playwright/test'
import { Remote } from './remote'

// The self-contained TV demo (scripts/build-tv-demo.mjs), proven the way it
// is published: static files over http, inside an iframe of another page,
// under a strict content security policy, driven ONLY by the messages an
// on-page remote sends:
//
//   frame.contentWindow.postMessage({ type: 'eex-key', key }, '*')
//
// Nothing is typed, clicked or pressed in the frame. The test also fails on
// any request that leaves the demo's own directory and on any CSP violation.
//
//   npm run build:tv && node scripts/build-tv-demo.mjs && npm run test:tv
//   TV_DEMO_DIR=<dir> points the test at a demo built elsewhere.

const DEMO = path.resolve(process.env.TV_DEMO_DIR ?? 'dist-tv-demo')
const TYPES: Record<string, string> = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml', '.png': 'image/png', '.jpg': 'image/jpeg', '.m3u8': 'application/vnd.apple.mpegurl',
  '.mp4': 'video/mp4', '.vtt': 'text/vtt; charset=utf-8',
}
// What a strict host would send: own files only, no inline script or style,
// no eval. blob: is what Media Source playback needs (the <video> source
// and hls.js's worker), nothing else.
const CSP =
  "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; " +
  "media-src 'self' blob:; worker-src 'self' blob:; frame-ancestors 'self'; base-uri 'none'; form-action 'none'"

let server: Server
let origin = ''

test.beforeAll(async () => {
  test.skip(!existsSync(path.join(DEMO, 'index.html')), `no demo at ${DEMO} (node scripts/build-tv-demo.mjs)`)
  server = createServer((req, res) => {
    const url = new URL(req.url ?? '/', 'http://x')
    if (url.pathname === '/') {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' })
      res.end('<!doctype html><title>host page</title><body style="margin:0;background:#111"><iframe id="tv" src="/embed/tv/index.html" style="border:0;width:1920px;height:1080px" allow="autoplay"></iframe>')
      return
    }
    const rel = decodeURIComponent(url.pathname.replace(/^\/embed\/tv\//, ''))
    const file = path.join(DEMO, rel)
    if (!url.pathname.startsWith('/embed/tv/') || !file.startsWith(DEMO) || !existsSync(file) || !statSync(file).isFile()) {
      res.writeHead(404)
      res.end('not found')
      return
    }
    const body = readFileSync(file)
    const headers: Record<string, string> = {
      'Content-Type': TYPES[path.extname(file)] ?? 'application/octet-stream',
      'Content-Security-Policy': CSP,
      'Accept-Ranges': 'bytes',
    }
    const range = /bytes=(\d+)-(\d*)/.exec(req.headers.range ?? '')
    if (range) {
      const start = Number(range[1])
      const end = range[2] ? Number(range[2]) : body.length - 1
      res.writeHead(206, { ...headers, 'Content-Range': `bytes ${start}-${end}/${body.length}` })
      res.end(body.subarray(start, end + 1))
      return
    }
    res.writeHead(200, headers)
    res.end(body)
  })
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`
})

test.afterAll(async () => {
  await new Promise((resolve) => (server ? server.close(resolve) : resolve(null)))
})

type Watch = { outside: string[]; notFound: string[]; violations: string[]; errors: string[] }

async function open(page: Page): Promise<{ frame: Frame; remote: Remote; watch: Watch }> {
  const watch: Watch = { outside: [], notFound: [], violations: [], errors: [] }
  page.on('request', (r) => {
    const u = r.url()
    if (/^(data|blob|about):/.test(u)) return
    if (u !== `${origin}/` && !u.startsWith(`${origin}/embed/tv/`)) watch.outside.push(u)
  })
  page.on('response', (r) => {
    if (r.status() >= 400) watch.notFound.push(`${r.status()} ${r.url()}`)
  })
  page.on('console', (m) => {
    if (/Content Security Policy|Refused to/i.test(m.text())) watch.violations.push(m.text().slice(0, 300))
  })
  page.on('pageerror', (e) => watch.errors.push(e.message))
  if (process.env.TV_DEMO_DEBUG) page.on('console', (m) => console.log('[console]', m.type(), m.text().slice(0, 300)))
  await page.goto(`${origin}/`)
  const frame = page.frames().find((f) => f.url().includes('/embed/tv/')) ?? (await page.waitForEvent('frameattached'))
  // The whole input channel: a message from the embedding page.
  const send = async (key: string) => {
    await page.evaluate((k) => {
      const tv = document.getElementById('tv') as HTMLIFrameElement
      tv.contentWindow!.postMessage({ type: 'eex-key', key: k }, '*')
    }, key)
  }
  return { frame, remote: new Remote(page, send, frame), watch }
}

const video = (frame: Frame) => frame.getByTestId('iptv-player-video')
const time = (frame: Frame) => video(frame).evaluate((v: HTMLVideoElement) => v.currentTime)
async function playing(frame: Frame) {
  await expect.poll(() => time(frame), { timeout: 20_000 }).toBeGreaterThan(0)
  const from = await time(frame)
  await expect.poll(() => time(frame), { timeout: 20_000 }).toBeGreaterThan(from + 0.5)
}
/** The screen the demo is on (it opens on Home with no hash at all). */
const hash = (frame: Frame) => frame.evaluate(() => `#/${window.location.hash.replace(/^#\/?/, '').split('/')[0] || 'home'}`)

test('the demo, embedded and driven by posted keys: pair, open a title, play, subtitles, audio, a live channel, Back to Home', async ({ page }) => {
  const { frame, remote, watch } = await open(page)

  // Signed out: the pairing screen, which completes by itself.
  await expect(frame.getByLabel(/^Link code/)).toHaveText('EMRD 2468')
  const shownAt = Date.now()
  const shelf = frame.getByRole('region', { name: 'Recently added movies' })
  await expect(shelf).toBeVisible({ timeout: 15_000 })
  expect(Date.now() - shownAt).toBeGreaterThan(2500)
  expect(Date.now() - shownAt).toBeLessThan(9000)
  // Generated artwork, from the demo's own directory.
  await expect(shelf.locator('img').first()).toHaveAttribute('src', /\/embed\/tv\/demo\/art\/[a-z0-9]+\.svg$/)
  expect(await shelf.locator('img').first().evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0)).toBe(true)

  // Open a title.
  await remote.goTo(shelf.getByRole('button', { name: /Paper Comets/ }))
  await remote.ok()
  const detail = frame.getByRole('dialog', { name: 'Paper Comets' })
  await expect(detail).toBeVisible()

  // Play it.
  await remote.goTo(detail.getByRole('button', { name: /Play Direct here|^Resume|^Play/ }).first())
  await remote.ok()
  // Partway through this one: the player asks, with the answer focused.
  const resume = frame.getByRole('button', { name: /^Resume from/ })
  await expect(resume).toBeFocused()
  await remote.ok()
  await playing(frame)
  const player = frame.getByRole('dialog').filter({ has: video(frame) })

  // Pick a subtitle, then the other audio track.
  await remote.press('ArrowDown') // from the picture onto the control bar
  await remote.goTo(player.getByRole('button', { name: 'Turn on subtitles' }))
  await remote.ok()
  await expect(player.getByRole('button', { name: 'Turn off subtitles' })).toHaveAttribute('aria-pressed', 'true')
  await expect
    .poll(() => video(frame).evaluate((v: HTMLVideoElement) => Array.from(v.textTracks).some((t) => t.mode === 'showing' && (t.cues?.length ?? 0) > 0)))
    .toBe(true)
  const audio = player.locator('.media-controls__tracks label', { hasText: /^Audio/ }).locator('select')
  await remote.goTo(audio)
  await remote.ok()
  const picker = frame.getByRole('dialog', { name: 'Audio' })
  await expect(picker.getByRole('button')).toHaveText(['English', 'Français'])
  await remote.goTo(picker.getByRole('button', { name: 'Français' }))
  await remote.ok()
  await expect(audio).toHaveValue('1')

  // Back out to Home, one layer per press.
  for (let i = 0; i < 6 && (await hash(frame)) !== '#/home'; i++) await remote.back()
  expect(await hash(frame)).toBe('#/home')
  await expect(video(frame)).toHaveCount(0)

  // Tune a live channel from the guide.
  await remote.goTo(frame.getByRole('main').getByRole('button', { name: 'Live', exact: true }))
  await remote.ok()
  await expect.poll(() => hash(frame)).toBe('#/live')
  await remote.goTo(frame.locator('button[title="Watch Kelp Sports live"]'))
  await remote.ok()
  await expect(frame.getByRole('dialog', { name: 'Kelp Sports' })).toBeVisible()
  await playing(frame)
  // The looping live playlist keeps going past one pass of its segments.
  const t0 = await time(frame)
  await expect.poll(() => time(frame), { timeout: 15_000 }).toBeGreaterThan(t0 + 3)

  // Back to Home.
  await remote.back()
  await expect(video(frame)).toHaveCount(0)
  await remote.back()
  expect(await hash(frame)).toBe('#/home')
  await expect(frame.getByRole('region', { name: 'Continue watching' })).toBeVisible()

  expect(watch.outside, 'requests outside the demo directory').toEqual([])
  expect(watch.notFound, 'failed requests').toEqual([])
  expect(watch.violations, 'CSP violations').toEqual([])
  expect(watch.errors, 'page errors').toEqual([])
})

test('the demo still pairs when storage throws', async ({ page }) => {
  await page.addInitScript(() => {
    for (const name of ['localStorage', 'sessionStorage']) {
      Object.defineProperty(window, name, {
        configurable: true,
        get() {
          throw new DOMException('The operation is insecure.', 'SecurityError')
        },
      })
    }
  })
  const { frame, watch } = await open(page)
  await expect(frame.getByLabel(/^Link code/)).toHaveText('EMRD 2468')
  await expect(frame.getByRole('region', { name: 'Recently added movies' })).toBeVisible({ timeout: 15_000 })
  expect(watch.errors).toEqual([])
})

test('the other demo screens have content: a show with episodes, search, users, downloads, music', async ({ page }) => {
  const { frame, remote, watch } = await open(page)
  await expect(frame.getByRole('region', { name: 'Continue watching' })).toBeVisible({ timeout: 15_000 })
  // Resume the episode in progress with one press.
  await expect(frame.getByRole('region', { name: 'Continue watching' }).getByRole('button', { name: /Emberline/ })).toBeFocused()
  await remote.ok()
  await playing(frame)
  await remote.back()
  for (const [route, probe] of [
    ['tv', /Emberline/],
    ['users', /Brook/],
    ['downloads', /Glass\.Orchard/],
    ['music', /The Brine Choir/],
    ['search', null],
  ] as const) {
    await frame.evaluate((r) => {
      window.location.hash = `#/${r}`
    }, route)
    if (probe) await expect(frame.getByRole('main').getByText(probe).first()).toBeAttached()
  }
  // Album covers (protected artwork on a real server) load from the demo's
  // own files too, with nothing a strict img-src would refuse.
  await frame.evaluate(() => {
    window.location.hash = '#/music'
  })
  await remote.goTo(frame.getByRole('list', { name: 'Artists' }).getByRole('button', { name: /The Brine Choir/ }))
  await remote.ok()
  const cover = frame.getByRole('list', { name: 'Albums' }).locator('img').first()
  await expect(cover).toHaveAttribute('src', /\/embed\/tv\/demo\/art\/album1\.svg$/)
  await expect.poll(() => cover.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0)).toBe(true)
  await frame.evaluate(() => {
    window.location.hash = '#/search'
  })
  // Search with the on-screen keyboard.
  const field = frame.getByRole('searchbox').or(frame.getByRole('textbox', { name: /Search everything/ })).first()
  await remote.goTo(field)
  await remote.ok()
  await remote.type('tide')
  await remote.closeKeyboard()
  await expect(frame.getByRole('main').getByText(/Low Tide Protocol|Tidewatch/).first()).toBeVisible()
  expect(watch.violations, 'CSP violations').toEqual([])
  expect(watch.errors, 'page errors').toEqual([])
})
