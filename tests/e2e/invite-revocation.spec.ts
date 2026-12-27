import { test, expect, type Page } from '@playwright/test'
import { ADMIN_USER, installBackgroundMocks, mockMe } from './helpers/mockApi'
import { Remote } from '../tv/remote'

async function outstandingInvite(page: Page, label: string | null) {
  await installBackgroundMocks(page)
  await mockMe(page, ADMIN_USER)
  const invite = {
    code_hash_prefix: '1234abcd', issued_by: ADMIN_USER.sub, label, status: 'active',
    created_at: '2026-12-01T00:00:00Z', expires_at: null, max_uses: 1, used_count: 0, revoked_at: null,
  }
  const deletes: string[] = []
  await page.route('**/api/admin/members', (r) => r.fulfill({ json: { members: [] } }))
  await page.route('**/api/admin/invites', (r) =>
    r.fulfill({ json: { invites: deletes.length ? [] : [invite] } }))
  await page.route('**/api/admin/invites/*', (r) => {
    const req = r.request()
    deletes.push(req.method() + ' ' + new URL(req.url()).pathname)
    return r.fulfill({ json: { ok: true } })
  })
  const revoke = page.getByRole('region', { name: 'Outstanding invites' }).getByRole('button', { name: 'Revoke' })
  const dialog = page.getByRole('dialog')
  const cancel = dialog.getByRole('button', { name: 'Cancel' })
  const confirm = dialog.getByRole('button', { name: 'Revoke' })
  return { revoke, dialog, cancel, confirm, deletes }
}

test('an invite needs explicit confirmation and desktop Enter never revokes it', async ({ page }) => {
  const { revoke, dialog, cancel, confirm, deletes } = await outstandingInvite(page, 'Weekend visit')
  await page.goto('/#/home')
  await page.getByRole('button', { name: ADMIN_USER.username, exact: true }).click()
  await page.getByText('Invites & members').click()
  await revoke.press('Enter')
  await expect(cancel).toBeFocused()
  await expect(dialog).toContainText('Weekend visit')
  await page.keyboard.press('Enter')
  await expect(dialog).toBeHidden()
  expect(deletes).toEqual([])

  await revoke.click()
  await expect(cancel).toBeFocused()
  await page.keyboard.press('Tab')
  await expect(confirm).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(dialog).toBeVisible()
  expect(deletes).toEqual([])
  await confirm.click()
  await expect(page.getByText('No outstanding invites.')).toBeVisible()
  expect(deletes).toEqual(['DELETE /api/admin/invites/1234abcd'])
})

test('TV OK opens on Cancel and requires a move to revoke an unlabelled invite', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1080 })
  const { revoke, dialog, cancel, confirm, deletes } = await outstandingInvite(page, null)
  const remote = new Remote(page)
  await page.goto('/?tv=1#/home')
  await remote.goTo(page.getByRole('button', { name: /^Account/ }))
  await remote.ok()
  await remote.goTo(page.locator('summary').filter({ hasText: 'Invites & members' }))
  await remote.ok()
  // Approach from the full-width disclosure below the list. Down from
  // the narrow history checkbox can skip the right-aligned Revoke.
  await remote.goTo(page.locator('summary').filter({ hasText: /Paired devices/ }))
  await remote.goTo(revoke)
  await remote.ok()
  await expect(cancel).toBeFocused()
  await expect(dialog).toContainText('1234abcd')
  expect(deletes).toEqual([])
  await remote.press('ArrowRight')
  await expect(confirm).toBeFocused()
  await remote.ok()
  await expect(page.getByText('No outstanding invites.')).toBeVisible()
  expect(deletes).toEqual(['DELETE /api/admin/invites/1234abcd'])
})
