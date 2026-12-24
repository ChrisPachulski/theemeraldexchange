import { test, expect } from '@playwright/test'
import { REGULAR_USER } from '../e2e/helpers/mockApi'
import { installTvMocks, json } from './fixtures'
import { Remote } from './remote'

// Review regression: the account pill showed only a device label, and a
// paired TV had no way to sign out.

test('the account control says what it is; Sign out revokes the device and returns to pairing', async ({ page }) => {
  await installTvMocks(page, { user: null })
  let token: string | null = 'device-token-1'
  const revoked: string[] = []
  // The device-paired session the gateway reports: the name is a device label.
  const me = { ...REGULAR_USER, username: 'TV browser' }
  const authed = (r: { request: () => { headers: () => Record<string, string> } }) =>
    token !== null && r.request().headers()['authorization'] === `Bearer ${token}`
  await page.route('**/api/me', (r) => (authed(r) ? r.fulfill(json({ user: me })) : r.fulfill({ status: 401, body: '{}' })))
  await page.route('**/api/devices/self', (r) =>
    authed(r)
      ? r.fulfill(json({ devices: [{ jti: 'jti-other', device_name: 'Phone' }, { jti: 'jti-this-tv', device_name: 'TV browser', is_current: true }] }))
      : r.fulfill({ status: 401, body: '{}' }),
  )
  await page.route('**/api/devices/self/*', (r) => {
    if (r.request().method() !== 'DELETE' || !authed(r)) return r.fulfill({ status: 401, body: '{}' })
    revoked.push(new URL(r.request().url()).pathname.split('/').pop() ?? '')
    token = null
    return r.fulfill(json({ ok: true }))
  })
  await page.route('**/api/auth/logout', (r) => r.fulfill(json({ ok: true })))
  await page.route('**/api/auth/device/link/start', (r) =>
    r.fulfill(json({ code: 'WMKS7CYZ', verify_url: 'https://exchange.example.test/#/link/WMKS7CYZ', expires_in: 600, interval: 2 })),
  )
  await page.route('**/api/auth/device/link/poll', (r) => r.fulfill(json({ status: 'pending' })))
  await page.addInitScript(() => {
    if (!window.sessionStorage.getItem('seeded')) {
      window.localStorage.setItem('eex.deviceToken', 'device-token-1')
      window.sessionStorage.setItem('seeded', '1')
    }
  })

  const remote = new Remote(page)
  await page.goto('/?tv=1#/home')
  const account = page.getByRole('button', { name: /^Account/ })
  await expect(account).toBeVisible()
  await expect(account).toHaveAccessibleName('Account: TV browser')
  await expect(account).toContainText('Account')

  await remote.goTo(account)
  await remote.ok()
  const menu = page.getByRole('menu')
  await expect(menu).toBeVisible()
  expect(await menu.evaluate((el) => el.contains(document.activeElement))).toBe(true)
  await remote.goTo(menu.getByRole('button', { name: 'Sign out', exact: true }))
  await remote.ok()

  await expect(page.getByLabel(/^Link code/)).toHaveText('WMKS 7CYZ')
  expect(revoked).toEqual(['jti-this-tv'])
  expect(await page.evaluate(() => window.localStorage.getItem('eex.deviceToken'))).toBeNull()
})
