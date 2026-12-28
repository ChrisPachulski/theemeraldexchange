import { expect, test, type Page } from '@playwright/test'
import { REGULAR_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'

const OPEN = { maxContentRating: null, allowedSections: null, kid: false }
const movie = (id: number, title: string) => ({ id, title, year: 2020, content_rating: 'PG' })

async function setup(page: Page) {
  await installBackgroundMocks(page)
  await mockMe(page, REGULAR_USER)
  await page.route('**/api/limits', (r) => r.fulfill({ json: {
    mediaEnabled: true, radarrEnabled: false, sonarrEnabled: false, iptvEnabled: false, sabEnabled: false,
  } }))
  await page.route(/\/api\/media\/movies\?/, (r) => r.fulfill({ json: {
    items: [movie(1, 'Harbor'), movie(2, 'Meadow'), movie(3, 'Summit')], total: 3,
  } }))
}

test('imported movies keep their order and use catalog metadata, and a failed selection can be retried', async ({ page }) => {
  await setup(page)
  await page.route('**/api/policy', (r) => r.fulfill({ json: OPEN }))
  await page.route('**/api/media/collections', (r) => r.fulfill({ json: { items: [
    { id: 6, name: 'Weekend Movies', item_count: 4, movie_count: 2, show_count: 1 },
    { id: 7, name: 'Shows Only', item_count: 1, movie_count: 0, show_count: 1 },
  ] } }))
  let requests = 0
  await page.route('**/api/media/collections/6', (r) => {
    requests += 1
    return requests === 1 ? r.fulfill({ status: 503, json: {} }) : r.fulfill({ json: { items: [
      { media_kind: 'movie', media_id: 3, title: 'Wrong title' },
      { media_kind: 'show', media_id: 2, title: 'Also wrong' },
      { media_kind: 'movie', media_id: 99, title: 'Deleted movie' },
      { media_kind: 'movie', media_id: 1 },
    ] } })
  })

  await page.goto('/#/movies')
  const library = page.getByRole('region', { name: 'Movies', exact: true })
  const titles = library.getByRole('heading', { level: 3 })
  await expect(titles).toHaveText(['Harbor', 'Meadow', 'Summit'])
  const collections = library.getByRole('group', { name: 'Collections' })
  await expect(collections.getByRole('button', { name: 'Shows Only' })).toHaveCount(0)
  await collections.getByRole('button', { name: 'Weekend Movies' }).press('Enter')
  await expect(library.getByRole('alert')).toContainText("Couldn't load this collection.")
  await library.getByRole('button', { name: 'Try again' }).press('Enter')
  await expect(titles).toHaveText(['Summit', 'Harbor'])
  await collections.getByRole('button', { name: 'All titles' }).press('Enter')
  await expect(titles).toHaveText(['Harbor', 'Meadow', 'Summit'])
})

test('collections stay hidden while a member’s policy is pending and after a rating cap arrives', async ({ page }) => {
  await setup(page)
  let releasePolicy!: () => void
  const policyPending = new Promise<void>((resolve) => { releasePolicy = resolve })
  await page.route('**/api/policy', async (r) => {
    await policyPending
    await r.fulfill({ json: { ...OPEN, maxContentRating: 'PG' } })
  })
  let collectionReads = 0
  await page.route('**/api/media/collections', (r) => {
    collectionReads += 1
    return r.fulfill({ json: { items: [{ id: 7, name: 'Unrated collection', item_count: 1, movie_count: 1 }] } })
  })

  await page.goto('/#/movies')
  await expect(page.getByRole('heading', { name: 'Harbor' })).toBeVisible()
  expect(collectionReads).toBe(0)
  const policyReply = page.waitForResponse((response) => new URL(response.url()).pathname === '/api/policy')
  releasePolicy()
  await policyReply
  await expect(page.getByRole('group', { name: 'Collections' })).toHaveCount(0)
  expect(collectionReads).toBe(0)
})
