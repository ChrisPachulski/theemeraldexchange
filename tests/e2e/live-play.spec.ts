import { readFileSync } from 'fs'
import { test, expect, type Page, type Route } from '@playwright/test'
import { ADMIN_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'

// Guards the whole web live path: guide click -> grant -> IptvPlayer -> hls.js
// loadSource. From 2026-08-27 to 2026-09-29 every live channel on the web died
// between the grant and the manifest request (hls.js threw on a config that
// mixed liveSyncDurationCount with liveSyncDuration) while CI stayed green,
// because no spec ever played a live channel through the real player. The
// assertion is "the manifest is requested and the page raised no error", which
// is codec-independent and so holds on the bundled Chromium.

const FIXTURE_DIR = 'tests/fixtures/hls'
const STREAM_ID = 200158440
const CHANNEL = 'CA: Sportsnet Ontario'

test('playing a live channel requests its manifest with no page error', async ({ page }) => {
  const pageErrors: string[] = []
  page.on('pageerror', (e) => pageErrors.push(e.message))

  const now = Date.now()
  const programme = {
    channel_id: 'sportsnetontario.ca',
    start_utc: new Date(now - 30 * 60_000).toISOString(),
    stop_utc: new Date(now + 90 * 60_000).toISOString(),
    title: 'NHL Hockey',
    description: null,
  }
  const channel = {
    stream_id: STREAM_ID, num: 110, name: CHANNEL, stream_icon: null,
    epg_channel_id: 'sportsnetontario.ca', category_id: 21, tv_archive: 0, tv_archive_duration: 0,
  }
  const json = (body: unknown) => ({ status: 200, contentType: 'application/json', body: JSON.stringify(body) })

  await page.route('**/api/iptv/**', (route) => {
    const p = new URL(route.request().url()).pathname
    if (p.endsWith('/grant')) {
      return route.fulfill(json({
        url: `/api/iptv/stream/live/${STREAM_ID}/remux/index.m3u8?t=tok`,
        delivery: 'hls',
        sessionId: `live:${STREAM_ID}:plex:1:${Date.now()}`,
      }))
    }
    if (p.endsWith('index.m3u8')) {
      return route.fulfill({
        status: 200,
        contentType: 'application/vnd.apple.mpegurl',
        body: readFileSync(`${FIXTURE_DIR}/index.m3u8`, 'utf-8'),
      })
    }
    if (p.includes('seg_')) {
      return route.fulfill({ status: 200, contentType: 'video/mp2t', body: readFileSync(`${FIXTURE_DIR}/${p.split('/').pop()}`) })
    }
    if (p.endsWith('/categories')) return route.fulfill(json([{ category_id: 21, name: 'CA: Sports', parent_id: 0 }]))
    if (p.endsWith('/live')) return route.fulfill(json({ items: [channel], total: 1, limit: 100, offset: 0 }))
    if (p.endsWith('/epg/grid')) return route.fulfill(json([{ ...channel, programmes: [programme] }]))
    if (p.endsWith('/epg/now')) return route.fulfill(json([{ channel_stream_id: STREAM_ID, current: programme, next: null }]))
    if (p.endsWith('/sessions')) return route.fulfill(json({ sessions: [], max: 2 }))
    if (p.endsWith('/favorites')) return route.fulfill(json([]))
    return route.fulfill(json({}))
  })
  await page.route('**/api/limits', (route) => route.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true })))
  await installBackgroundMocks(page)
  await mockMe(page, ADMIN_USER)

  await page.goto('/#/live')
  const manifest = page.waitForRequest((r) => r.url().includes(`/live/${STREAM_ID}/remux/index.m3u8`))
  await page.getByTitle(`Watch ${CHANNEL} live`).first().click()
  await manifest
  expect(pageErrors).toEqual([])
})

type Fulfill = Parameters<Route['fulfill']>[0]
const json = (body: unknown): Fulfill => ({ status: 200, contentType: 'application/json', body: JSON.stringify(body) })

// The Live tab with one channel on the air; `stream` answers the grant,
// manifest, segment and session requests of the test at hand.
async function openLiveGuide(page: Page, stream: (path: string, route: Route) => Fulfill | undefined) {
  const now = Date.now()
  const programme = {
    channel_id: 'sportsnetontario.ca',
    start_utc: new Date(now - 30 * 60_000).toISOString(),
    stop_utc: new Date(now + 90 * 60_000).toISOString(),
    title: 'NHL Hockey',
    description: null,
  }
  const channel = {
    stream_id: STREAM_ID, num: 110, name: CHANNEL, stream_icon: null,
    epg_channel_id: 'sportsnetontario.ca', category_id: 21, tv_archive: 0, tv_archive_duration: 0,
  }
  await page.route('**/api/iptv/**', (route) => {
    const p = new URL(route.request().url()).pathname
    const answer = stream(p, route)
    if (answer) return route.fulfill(answer)
    if (p.endsWith('/categories')) return route.fulfill(json([{ category_id: 21, name: 'CA: Sports', parent_id: 0 }]))
    if (p.endsWith('/live')) return route.fulfill(json({ items: [channel], total: 1, limit: 100, offset: 0 }))
    if (p.endsWith('/epg/grid')) return route.fulfill(json([{ ...channel, programmes: [programme] }]))
    if (p.endsWith('/epg/now')) return route.fulfill(json([{ channel_stream_id: STREAM_ID, current: programme, next: null }]))
    if (p.endsWith('/sessions')) return route.fulfill(json({ sessions: [], max: 2 }))
    if (p.endsWith('/favorites')) return route.fulfill(json([]))
    return route.fulfill(json({}))
  })
  await page.route('**/api/limits', (route) => route.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true })))
  await installBackgroundMocks(page)
  await mockMe(page, ADMIN_USER)
  await page.goto('/#/live')
  await page.getByTitle(`Watch ${CHANNEL} live`).first().click()
}

const fixture = (name: string): Fulfill => ({ status: 200, contentType: 'video/mp2t', body: readFileSync(`${FIXTURE_DIR}/${name}`) })
const playlist = (body: string): Fulfill => ({ status: 200, contentType: 'application/vnd.apple.mpegurl', body })

// A provider switched codec mid-stream and the server kept stream-copying:
// the playlist still promised H.264 while the segment carried MPEG-2. hls.js's
// demuxer throws on that segment (a fatal otherError), and the player sat
// destroyed until the page was left, although a fresh grant gets a fresh
// server session. The assertion is "the broken session is stopped and a
// second grant's manifest is fetched", which holds whatever the browser can
// decode.
test('a live segment the player cannot parse is answered with a fresh grant, not a dead player', async ({ page }) => {
  const pageErrors: string[] = []
  page.on('pageerror', (e) => pageErrors.push(e.message))
  let grants = 0
  const manifests = { broken: 0, fresh: 0 }
  const killed: string[] = []

  await openLiveGuide(page, (p, route) => {
    if (p.endsWith('/grant')) {
      grants += 1
      return json({
        url: `/api/iptv/stream/live/${STREAM_ID}/remux/index.m3u8?t=tok${grants}`,
        delivery: 'hls',
        sessionId: `live:${STREAM_ID}:plex:1:${grants}`,
      })
    }
    if (p.endsWith('index.m3u8')) {
      const broken = route.request().url().endsWith('tok1')
      manifests[broken ? 'broken' : 'fresh'] += 1
      return playlist(
        broken
          ? '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:2.0,\ncodec_switch.mpegts\n'
          : readFileSync(`${FIXTURE_DIR}/index.m3u8`, 'utf-8'),
      )
    }
    if (p.endsWith('.mpegts')) return fixture(p.split('/').pop() ?? '')
    if (p.includes('/sessions/')) {
      if (route.request().method() === 'DELETE') killed.push(decodeURIComponent(p.split('/').pop() ?? ''))
      return json({})
    }
    return undefined
  })

  await expect.poll(() => manifests.broken).toBeGreaterThan(0)
  // The owner's reconnect: the broken session is stopped, then a fresh grant.
  await expect.poll(() => manifests.fresh, { timeout: 20_000 }).toBeGreaterThan(0)
  expect(grants).toBeGreaterThanOrEqual(2)
  expect(killed).toContain(`live:${STREAM_ID}:plex:1:1`)
  await expect(page.getByText('Playback failed')).toHaveCount(0)
  expect(pageErrors).toEqual([])
})

// The player reads an error response's body for the server's reason. A
// segment is requested as an arraybuffer, whose responseText throws when
// read, so every refused segment (a window that moved on, a swept session)
// raised an uncaught page error.
test('a refused live segment raises no page error', async ({ page }) => {
  const pageErrors: string[] = []
  page.on('pageerror', (e) => pageErrors.push(e.message))
  let refused = 0

  await openLiveGuide(page, (p) => {
    if (p.endsWith('/grant')) {
      return json({ url: `/api/iptv/stream/live/${STREAM_ID}/remux/index.m3u8?t=tok`, delivery: 'hls', sessionId: 'live:1' })
    }
    if (p.endsWith('index.m3u8')) return playlist(readFileSync(`${FIXTURE_DIR}/index.m3u8`, 'utf-8'))
    if (p.endsWith('.mpegts')) {
      refused += 1
      return { status: 404, contentType: 'application/json', body: '{"error":"not_found"}' }
    }
    return undefined
  })

  // The second request is hls.js retrying after it handled the first refusal.
  await expect.poll(() => refused, { timeout: 20_000 }).toBeGreaterThanOrEqual(2)
  expect(pageErrors).toEqual([])
})

test('a programme search finds the channel airing it and tunes that channel', async ({ page }) => {
  const now = Date.now()
  const hitChannel = { stream_id: 300001, name: 'CA: TSN 4' }
  const json = (body: unknown) => ({ status: 200, contentType: 'application/json', body: JSON.stringify(body) })
  const searches: string[] = []

  await page.route('**/api/iptv/**', (route) => {
    const url = new URL(route.request().url())
    const p = url.pathname
    if (p.endsWith('/epg/search')) {
      searches.push(url.searchParams.get('q') ?? '')
      // The same game on the channel and its HD copy: one card, two feeds.
      const airing = (streamId: number, channelName: string) => ({
        streamId,
        channelName,
        categoryId: 21,
        programIndex: 0,
        programme: {
          channel_id: `tsn4-${streamId}.ca`,
          start_utc: new Date(now - 20 * 60_000).toISOString(),
          stop_utc: new Date(now + 100 * 60_000).toISOString(),
          title: 'NHL Hockey : Toronto Maple Leafs at Boston Bruins',
          description: null,
        },
      })
      return route.fulfill(json({
        total: 2,
        hits: [airing(hitChannel.stream_id, hitChannel.name), airing(300002, 'CA: TSN 4 HD')],
      }))
    }
    if (p.endsWith('/grant')) {
      return route.fulfill(json({ url: `/api/iptv/stream/live/${hitChannel.stream_id}/remux/index.m3u8?t=tok`, delivery: 'hls' }))
    }
    if (p.endsWith('/categories')) return route.fulfill(json([{ category_id: 21, name: 'CA: Sports', parent_id: 0 }]))
    if (p.endsWith('/live')) return route.fulfill(json({ items: [], total: 0, limit: 100, offset: 0 }))
    if (p.endsWith('/epg/grid')) return route.fulfill(json([]))
    if (p.endsWith('/sessions')) return route.fulfill(json({ sessions: [], max: 2 }))
    if (p.endsWith('/favorites')) return route.fulfill(json([]))
    return route.fulfill(json({}))
  })
  await page.route('**/api/limits', (route) => route.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true })))
  await installBackgroundMocks(page)
  await mockMe(page, ADMIN_USER)

  await page.goto('/#/live')
  await page.getByPlaceholder('Search channels and programs…').fill('maple leafs')
  const cards = page.getByRole('region', { name: 'Matching programs' }).getByRole('listitem')
  await expect(cards).toHaveCount(1)
  await expect(cards).toContainText('Toronto Maple Leafs at Boston Bruins')
  await expect(cards).toContainText(/live/i)
  await expect(cards.getByRole('button', { name: 'Watch CA: TSN 4 HD live' })).toBeVisible()
  const hit = cards.getByRole('button', { name: `Watch ${hitChannel.name} live` })
  expect(searches).toContain('maple leafs')

  const grant = page.waitForRequest((r) => r.url().includes(`/stream/live/${hitChannel.stream_id}/grant`))
  await hit.click()
  await grant
})
