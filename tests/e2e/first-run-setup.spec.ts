import { expect, test } from '@playwright/test'
import { ADMIN_USER, installBackgroundMocks } from './helpers/mockApi'

const json = (body: unknown, status = 200) => ({ json: body, status })

test('a newly claimed server offers the owner the setup checklist and remembers dismissal', async ({ page }) => {
  let claimed = false
  let claims = 0
  let featuresAvailable = false
  await installBackgroundMocks(page)
  await page.route('**/api/limits', (route) => route.fulfill(
    featuresAvailable
      ? json({ mediaEnabled: true, sonarrEnabled: false, radarrEnabled: true, sabEnabled: false, iptvEnabled: false })
      : json({ error: 'unavailable' }, 503),
  ))
  await page.route('**/api/setup/status', (route) => route.fulfill(json({ claimed, local: claimed })))
  await page.route('**/api/me', (route) => route.fulfill(
    claimed ? json({ user: ADMIN_USER }) : json({ error: 'server_unclaimed' }, 503),
  ))
  await page.route('**/api/setup/claim', (route) => {
    claims += 1
    claimed = true
    return route.fulfill(json({ ok: true }))
  })

  await page.goto('/')
  await page.getByLabel(/claim code/i).fill('EMER-ALD1')
  await page.getByLabel('Your name').fill('new-owner')
  await page.getByLabel('Password', { exact: true }).fill('Fixture passphrase only')
  await page.getByLabel('Password again').fill('Fixture passphrase only')
  await page.getByRole('button', { name: 'Claim this server' }).click()

  const checklist = page.getByRole('region', { name: 'Server setup checklist' })
  await expect.poll(() => claims).toBe(1)
  await expect(checklist).toBeVisible()
  await expect(checklist.getByRole('alert')).toContainText('Couldn’t check server features')
  await expect(checklist.getByText('Unknown', { exact: true })).toHaveCount(5)
  featuresAvailable = true
  await checklist.getByRole('button', { name: 'Retry' }).press('Enter')
  await expect(checklist.getByRole('link', { name: 'Movies', exact: true })).toHaveAttribute('href', '#/movies')
  await expect(checklist.getByText('Partial', { exact: true })).toBeVisible()
  await expect(checklist.getByRole('link', { name: 'Live' })).toHaveCount(0)

  await checklist.getByRole('button', { name: 'Done', exact: true }).click()
  await expect(checklist).toHaveCount(0)
  await page.reload()
  await expect(page.getByText(ADMIN_USER.username, { exact: true })).toBeVisible()
  await expect(checklist).toHaveCount(0)
  expect(claims).toBe(1)
})
