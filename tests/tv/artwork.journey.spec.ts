import { test, expect } from '@playwright/test'
import { REGULAR_USER } from '../e2e/helpers/mockApi'
import { installTvMocks, json } from './fixtures'
import { Remote } from './remote'

// Album covers come from /api/media/images/album/{id}, which needs the
// session cookie or a Bearer. A paired TV has only the Bearer and an <img>
// cannot send one, so TV mode fetches the cover with the token and shows it
// from a blob URL.

const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=', 'base64')

test('a paired TV loads protected album art by authenticated fetch and revokes the blob URL when it leaves', async ({ page }) => {
  await installTvMocks(page, { user: null })
  const imageRequests: Array<{ authorization: string | undefined; type: string }> = []
  await page.route('**/api/me', (r) =>
    r.request().headers()['authorization'] === 'Bearer device-token-1' ? r.fulfill(json({ user: REGULAR_USER })) : r.fulfill({ status: 401, body: '{}' }),
  )
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, maxSeasonGb: 25, mediaEnabled: true, musicEnabled: true })))
  // The server's rule: no credential, no picture.
  await page.route('**/api/media/images/album/**', (r) => {
    const authorization = r.request().headers()['authorization']
    imageRequests.push({ authorization, type: r.request().resourceType() })
    return authorization === 'Bearer device-token-1'
      ? r.fulfill({ status: 200, contentType: 'image/png', body: PNG })
      : r.fulfill({ status: 401, body: '{}' })
  })
  await page.addInitScript(() => window.localStorage.setItem('eex.deviceToken', 'device-token-1'))

  const remote = new Remote(page)
  await page.goto('/?tv=1#/music')
  await remote.goTo(page.getByRole('list', { name: 'Artists' }).getByRole('button', { name: /Boards of Canada/ }))
  await remote.ok()
  const cover = page.getByRole('list', { name: 'Albums' }).getByRole('button', { name: /Geogaddi/ }).locator('img')
  await expect(cover).toHaveAttribute('src', /^blob:/)
  await expect.poll(() => cover.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth)).toBe(1)
  expect(imageRequests).toEqual([{ authorization: 'Bearer device-token-1', type: 'fetch' }])

  // Leaving the list frees the blob.
  const blobUrl = (await cover.getAttribute('src'))!
  await remote.back()
  await expect(page.getByRole('list', { name: 'Artists' })).toBeVisible()
  await expect.poll(() => page.evaluate((u) => fetch(u).then(() => 'alive', () => 'revoked'), blobUrl)).toBe('revoked')
})

test('outside TV mode the cover is the plain image URL, as before', async ({ page }) => {
  await installTvMocks(page)
  await page.route('**/api/media/images/album/**', (r) => r.fulfill({ status: 200, contentType: 'image/png', body: PNG }))
  await page.goto('/?tv=0#/music')
  await page.getByRole('list', { name: 'Artists' }).getByRole('button', { name: /Boards of Canada/ }).click()
  const cover = page.getByRole('list', { name: 'Albums' }).getByRole('button', { name: /Geogaddi/ }).locator('img')
  await expect(cover).toHaveAttribute('src', /\/api\/media\/images\/album\/7\?w=\d+$/)
})

test('a paired TV on the same origin sees YouTube thumbnails: every protected <img> is fetched with its token', async ({ page }) => {
  await installTvMocks(page, { user: null })
  await page.route('**/api/me', (r) =>
    r.request().headers()['authorization'] === 'Bearer device-token-1' ? r.fulfill(json({ user: REGULAR_USER })) : r.fulfill({ status: 401, body: '{}' }),
  )
  const asked: Array<{ path: string; authorization: string | undefined }> = []
  await page.route('**/api/media/youtube/videos/*/thumb', (r) => {
    const authorization = r.request().headers()['authorization']
    asked.push({ path: new URL(r.request().url()).pathname, authorization })
    return authorization === 'Bearer device-token-1'
      ? r.fulfill({ status: 200, contentType: 'image/png', body: PNG })
      : r.fulfill({ status: 401, body: '{}' })
  })
  await page.addInitScript(() => window.localStorage.setItem('eex.deviceToken', 'device-token-1'))
  await page.goto('/?tv=1#/youtube')
  const thumbs = page.locator('img.library-shelf__thumb')
  await expect(thumbs.first()).toBeVisible()
  const count = await thumbs.count()
  expect(count).toBeGreaterThanOrEqual(5)
  // Lazy images below the fold load when scrolled to; all of them have a
  // picture once the viewer has been past them.
  for (let i = 0; i < count; i++) {
    await thumbs.nth(i).scrollIntoViewIfNeeded()
    await expect(thumbs.nth(i)).toHaveAttribute('src', /^blob:/)
    await expect.poll(() => thumbs.nth(i).evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0)).toBe(true)
  }
  // Each picture was fetched with the token; none was left to a bare <img> request to fail.
  expect(asked.filter((a) => a.authorization === 'Bearer device-token-1').map((a) => a.path).sort()).toEqual(
    [9, 10, 11, 12, 13].map((id) => `/api/media/youtube/videos/${id}/thumb`).sort(),
  )
})

test('a paired TV on the same origin that starts while the server is down keeps its token and recovers with Retry', async ({ page }) => {
  await installTvMocks(page, { user: null })
  let down = true
  await page.route('**/api/**', (r) => (down && new URL(r.request().url()).pathname.startsWith('/api/') ? r.abort('connectionrefused') : r.fallback()))
  await page.route('**/api/me', (r) => {
    if (down) return r.abort('connectionrefused')
    return r.request().headers()['authorization'] === 'Bearer device-token-1' ? r.fulfill(json({ user: REGULAR_USER })) : r.fulfill({ status: 401, body: '{}' })
  })
  await page.addInitScript(() => {
    if (!window.sessionStorage.getItem('seeded')) {
      window.sessionStorage.setItem('seeded', '1')
      window.localStorage.setItem('eex.deviceToken', 'device-token-1')
    }
  })
  await page.goto('/?tv=1#/home')
  // Not the pairing screen: the TV is still paired, the server is just away.
  const retry = page.getByRole('button', { name: 'Retry' })
  await expect(retry).toBeVisible({ timeout: 30_000 })
  await expect(page.getByLabel(/^Link code/)).toHaveCount(0)
  expect(await page.evaluate(() => window.localStorage.getItem('eex.deviceToken'))).toBe('device-token-1')
  // Still down: Retry keeps the token and stays put.
  await expect(retry).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(retry).toBeVisible({ timeout: 30_000 })
  expect(await page.evaluate(() => window.localStorage.getItem('eex.deviceToken'))).toBe('device-token-1')
  // The server is back: Retry, by remote, and the TV is in.
  down = false
  await expect(retry).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('region', { name: 'Continue watching' })).toBeVisible({ timeout: 30_000 })
  await expect(page.getByRole('button', { name: /^Account/ })).toBeVisible()
  expect(await page.evaluate(() => window.localStorage.getItem('eex.deviceToken'))).toBe('device-token-1')
})
