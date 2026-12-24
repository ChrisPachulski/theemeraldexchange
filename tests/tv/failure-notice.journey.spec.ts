import { test, expect } from '@playwright/test'
import { installTvMocks, json, MOVIES } from './fixtures'

// The "couldn't be loaded" notice is pinned top right, where Home's Tonight row
// puts the names under "Who's watching?": it covered them, so a TV viewer could
// not see who was picked while anything on Home had failed.

test('the failure notice never covers the names under Who’s watching', async ({ page }) => {
  await installTvMocks(page)
  await page.route((url) => url.pathname.startsWith('/api/tonight'), (route) =>
    route.fulfill(json({
      source: 'recent',
      room: ['p0'],
      household: ['Ada', 'Brook', 'Cyrus', 'Dana', 'Eli', 'Farah'].map((name, i) => ({ id: `p${i}`, name })),
      items: MOVIES.slice(10, 18).map((m) => ({
        kind: 'movie', tmdbId: m.tmdbId, title: m.title, year: m.year, posterPath: null, reason: 'recently added', score: null, resume: false,
        play: { mediaKind: 'movie', mediaId: 700 + m.id, season: null, episode: null, positionSecs: 0, durationSecs: 60 },
      })),
    })))
  await page.route('**/api/suggestions/movie**', (route) => route.fulfill(json({ error: 'down' }, 500)))
  await page.goto('/?tv=1#/home')
  const who = page.getByRole('group', { name: 'Who’s watching?' })
  await expect(who).toBeVisible()
  const notice = page.locator('.tv-failed')
  await expect(notice).toBeVisible({ timeout: 30_000 })
  if (process.env.SHOT_DIR) await page.screenshot({ path: `${process.env.SHOT_DIR}/web-notice.png` })
  const a = (await who.boundingBox())!
  const b = (await notice.boundingBox())!
  const apart = a.x + a.width <= b.x || b.x + b.width <= a.x || a.y + a.height <= b.y || b.y + b.height <= a.y
  expect(apart, `names ${JSON.stringify(a)} under notice ${JSON.stringify(b)}`).toBe(true)
  // Every name is still there to press.
  for (const name of ['You', 'Brook', 'Farah']) await expect(who.getByRole('button', { name })).toBeInViewport()
})
