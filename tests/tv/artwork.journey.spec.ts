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
