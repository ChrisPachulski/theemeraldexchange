import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { expect, test } from '@playwright/test'
import { serveWithPolicy } from './helpers/cspServer'
import { ADMIN_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'

// The production bundle under the full content security policy, ENFORCED by a
// real response header. Built as Netlify builds it: the API on another origin
// (a stand-in the policy names in place of the real one) and Apple sign-in on.

const API = 'https://api.csp.test'
const json = (body: unknown) => ({ status: 200, contentType: 'application/json', body: JSON.stringify(body) })

let out: string
let site: Awaited<ReturnType<typeof serveWithPolicy>>

test.describe.configure({ mode: 'serial' })

test.beforeAll(async () => {
  test.setTimeout(120_000)
  out = mkdtempSync(path.join(tmpdir(), 'eex-csp-'))
  execFileSync('npx', ['vite', 'build', '--outDir', out, '--logLevel', 'error'], {
    env: { ...process.env, VITE_API_BASE_URL: API, VITE_APPLE_CLIENT_ID: 'com.example.web' },
    stdio: 'inherit',
  })
  site = await serveWithPolicy(out, 0, API)
})

test.afterAll(async () => {
  await site?.close()
  if (out) rmSync(out, { recursive: true, force: true })
})

test.beforeEach(async ({ page }) => {
  site.violations.length = 0
  // Nothing leaves the machine: only what a test routes below is answered.
  await page.route(/^https?:\/\/(?!localhost)/, (r) => r.abort())
  await page.route('https://fonts.googleapis.com/**', (r) =>
    r.fulfill({
      contentType: 'text/css',
      body: "@font-face{font-family:'Space Grotesk';src:url(https://fonts.gstatic.com/s/x.woff2) format('woff2')}",
    }),
  )
})

test('the policy is live: inline and foreign scripts are blocked and reported', async ({ page }) => {
  await page.goto(`${site.url}/privacy.html`)
  const ran = await page.evaluate(() => {
    const w = window as unknown as { inlineRan?: boolean }
    const s = document.createElement('script')
    s.textContent = 'window.inlineRan = true'
    document.head.append(s)
    const b = document.createElement('button')
    b.setAttribute('onclick', 'window.inlineRan = true')
    document.body.append(b)
    b.click()
    const other = document.createElement('script')
    other.src = 'https://evil.example/x.js'
    document.head.append(other)
    return w.inlineRan === true
  })
  expect(ran).toBe(false)
  await expect
    .poll(() => site.violations.map((v) => `${v.directive} ${v.blocked}`).sort())
    .toEqual(['script-src-attr inline', 'script-src-elem https://evil.example/x.js', 'script-src-elem inline'])
})

test('the signed-out page, Apple sign-in and the static pages stay inside the policy', async ({ page }) => {
  await installBackgroundMocks(page)
  await page.route('**/api/auth/methods', (r) => r.fulfill(json({ plex: true, apple: true, google: true, workos: true })))
  await mockMe(page, null)
  let sdk = 0
  await page.route('https://appleid.cdn-apple.com/**', (r) => {
    sdk++
    return r.fulfill({ contentType: 'text/javascript', body: 'window.AppleID={auth:{init(){},signIn:async()=>({})}}' })
  })
  await page.goto(site.url)
  await page.getByRole('button', { name: /apple/i }).first().click()
  await expect.poll(() => sdk).toBeGreaterThan(0)
  await expect.poll(() => page.evaluate(() => 'AppleID' in window)).toBe(true)
  for (const p of ['privacy', 'support']) await page.goto(`${site.url}/${p}.html`)
  expect(site.violations).toEqual([])
})

test('Plex sign-in reaches plex.tv from the browser', async ({ page }) => {
  await installBackgroundMocks(page)
  await page.route('**/api/auth/**', (r) => r.fulfill(json({ plex: true, clientId: 'c', product: 'p' })))
  await mockMe(page, null)
  await page.goto(site.url)
  await page.route('https://plex.tv/**', (r) => r.fulfill(json({ id: 1, code: 'x' })))
  const status = await page.evaluate(() => fetch('https://plex.tv/api/v2/pins?strong=true', { method: 'POST' }).then((r) => r.status))
  expect(status).toBe(200)
  expect(site.violations).toEqual([])
})

test('every signed-in screen and both live players stay inside the policy', async ({ page }) => {
  test.setTimeout(90_000)
  const errors: string[] = []
  page.on('pageerror', (e) => errors.push(e.message))
  const now = Date.now()
  const channel = (id: number, name: string) => ({
    stream_id: id, num: id, name, stream_icon: 'http://logos.example/a.png',
    epg_channel_id: `c${id}`, category_id: 21, tv_archive: 0, tv_archive_duration: 0,
  })
  const channels = [channel(1, 'HLS One'), channel(2, 'Raw Two')]
  const segment = readFileSync('tests/fixtures/hls/seg_00000.mpegts')
  const media: string[] = []
  await page.route('**/api/iptv/**', (route) => {
    const p = new URL(route.request().url()).pathname
    if (p.includes('/stream/')) media.push(p.split('/').pop() ?? '')
    if (p.endsWith('/grant')) {
      const raw = p.includes('/2/') || (route.request().postData() ?? '').includes('2')
      return route.fulfill(
        json(raw
          ? { url: `${API}/api/iptv/stream/live/2.ts?t=tok`, delivery: 'mpegts', sessionId: 's2' }
          : { url: `${API}/api/iptv/stream/live/1/remux/index.m3u8?t=tok`, delivery: 'hls', sessionId: 's1' }),
      )
    }
    if (p.endsWith('index.m3u8')) {
      return route.fulfill({ contentType: 'application/vnd.apple.mpegurl', body: readFileSync('tests/fixtures/hls/index.m3u8', 'utf8') })
    }
    if (/\.(ts|mpegts)$/.test(p)) return route.fulfill({ contentType: 'video/mp2t', body: segment })
    if (p.endsWith('/categories')) return route.fulfill(json([{ category_id: 21, name: 'CA: Sports', parent_id: 0 }]))
    if (p.endsWith('/live')) return route.fulfill(json({ items: channels, total: 2, limit: 100, offset: 0 }))
    if (p.endsWith('/epg/grid')) {
      return route.fulfill(json(channels.map((c) => ({
        ...c,
        programmes: [{
          channel_id: c.epg_channel_id, title: `On ${c.name}`, description: null,
          start_utc: new Date(now - 30 * 60_000).toISOString(), stop_utc: new Date(now + 90 * 60_000).toISOString(),
        }],
      }))))
    }
    if (p.endsWith('/epg/now')) return route.fulfill(json([]))
    if (p.endsWith('/sessions')) return route.fulfill(json({ sessions: [], max: 2 }))
    if (p.endsWith('/favorites')) return route.fulfill(json([]))
    return route.fulfill(json({}))
  })
  await page.route('**/api/media/**', (route) => {
    const p = new URL(route.request().url()).pathname
    return route.fulfill(json(p.endsWith('/channels') || p.endsWith('/artists') ? { items: [{ name: 'A' }] } : { items: [], total: 0 }))
  })
  await installBackgroundMocks(page)
  await page.route('**/api/limits', (r) =>
    r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true, mediaEnabled: true, youtubeEnabled: true, musicEnabled: true })))
  await mockMe(page, ADMIN_USER)

  await page.goto(site.url)
  const screens = {
    home: null, movies: 'Movies', tv: 'TV Shows', search: 'Search', youtube: 'YouTube',
    music: 'Music', downloads: 'Downloads', users: 'Users', live: 'Live',
  }
  for (const [tab, label] of Object.entries(screens)) {
    await page.evaluate((t) => { location.hash = `#/${t}` }, tab)
    await expect(page).toHaveURL(new RegExp(`#/${tab}$`))
    // A hash change precedes the React commit. The fixed loading indicator
    // leaves main at zero height while the route chunk is still in flight.
    if (label) await expect(page.locator('.top-nav__here')).toHaveText(label)
    await page.locator('main:not(:has(> .loading-pulse))').waitFor({ state: 'visible' })
    await expect(page.getByRole('main')).toBeVisible()
    await page.waitForLoadState('networkidle')
  }

  // The bundled Chromium has no H.264, so both engines would decline to start.
  // Claiming support gets them as far as fetching and demuxing, which is what
  // the policy decides; decoding is the playback tier's job.
  await page.addInitScript(() => {
    MediaSource.isTypeSupported = () => true
  })
  const workers: string[] = []
  page.on('worker', (w) => workers.push(w.url()))
  for (const c of channels) {
    // A distinct document per engine runs the init script and reapplies
    // the response policy. Avoid reloading the just-started stream again.
    await page.goto(`${site.url}/?engine=${c.stream_id}#/live`)
    await page.getByTitle(`Watch ${c.name} live`).first().click()
    const first = c.stream_id === 1 ? 'seg_00000.mpegts' : '2.ts'
    await expect.poll(() => media).toContain(first)
    // mpegts.js demuxes in a worker built from a blob: URL (hls.js's ES build
    // carries no worker and demuxes inline).
    if (c.stream_id === 2) await expect.poll(() => workers.some((u) => u.startsWith('blob:'))).toBe(true)
    expect(site.violations).toEqual([])
  }
  expect(errors).toEqual([])
  expect(site.violations).toEqual([])
})
