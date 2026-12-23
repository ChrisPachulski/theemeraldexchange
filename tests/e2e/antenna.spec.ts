import { test, expect, type Page } from '@playwright/test'
import { REGULAR_USER } from './helpers/mockApi'
import { LOCAL_ONE, NO_LISTINGS, RULE, SERIES, mockAntenna, schedule, type AntennaState } from './helpers/antennaMock'

// Antenna TV and series recording: the admin's tuner setup, antenna channels in
// the guide, a refused tune, series rules and the Recordings screen.

const sent = (s: AntennaState, method: string, path: string) =>
  s.calls.filter((c) => c.method === method && c.path === path).map((c) => c.body)

async function openAntenna(page: Page) {
  await page.goto('/#/live')
  await page.getByRole('button', { name: 'Admin', exact: true }).click()
  await page.getByRole('button', { name: /Antenna TV/ }).click()
  return page.getByRole('dialog', { name: 'Antenna TV' })
}

async function openRecordings(page: Page) {
  await page.goto('/#/live')
  await page.getByRole('button', { name: 'Recordings' }).click()
  return page.getByRole('dialog', { name: 'Recordings' })
}

test('no tuner: says what to plug in, finds one, and explains a wrong address', async ({ page }) => {
  await mockAntenna(page, { devices: false })
  const dialog = await openAntenna(page)
  await expect(dialog).toContainText('No tuner yet. Plug an HDHomeRun into your antenna and your router')
  await expect(dialog.getByRole('button', { name: 'Add by address' })).toBeDisabled()
  await dialog.getByRole('textbox', { name: 'Tuner address' }).fill('nobody.invalid')
  await page.keyboard.press('Enter')
  await expect(dialog.getByRole('alert')).toContainText('Nothing answered at that address.')

  await dialog.getByRole('button', { name: 'Find tuners' }).click()
  await expect(dialog.getByRole('region', { name: 'Living Room Tuner' })).toContainText('SOFT-2US -- 2 tuners')
  await expect(dialog.getByRole('alert')).toHaveCount(0)
})

test('the tuner shows its signal, scans with progress, and channels switch on and off', async ({ page }) => {
  const state = await mockAntenna(page)
  const dialog = await openAntenna(page)
  await expect(dialog).toContainText('Tuner 1')
  await expect(dialog).toContainText('5.1 KEX-HD')
  await expect(dialog).toContainText('Signal 92%, quality 88%')
  await expect(dialog).toContainText('Idle')
  await expect(dialog).toContainText('3 channels were left out because they are encrypted and cannot be played.')

  await dialog.getByRole('button', { name: 'Scan for channels' }).click()
  await expect(dialog.getByRole('progressbar', { name: 'Channel scan' })).toBeVisible()
  await expect(dialog).toContainText(/Scanning, \d+% -- \d+ channels? found/)
  await expect(dialog).toContainText('Scan finished: 4 channels.', { timeout: 15_000 })
  // The lineup is fetched again: the server's own import can lag the device.
  expect(sent(state, 'POST', '/api/iptv/tuners/EMERALD1/lineup')).toHaveLength(1)

  const kraken = dialog.getByRole('switch', { name: /8\.1 KRKN-HD/ })
  await kraken.focus()
  await page.keyboard.press('Space')
  await expect(kraken).toHaveAttribute('aria-checked', 'false')
  expect(sent(state, 'PUT', `/api/iptv/tuners/EMERALD1/channels/${NO_LISTINGS.stream_id}`)).toEqual([{ enabled: false }])
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
})

test('a tuner is removed after a warning, not while it is in use', async ({ page }) => {
  const state = await mockAntenna(page, { busy: true })
  const dialog = await openAntenna(page)
  await dialog.getByRole('button', { name: 'Remove tuner' }).click()
  const ask = page.locator('dialog.confirm')
  await expect(ask).toContainText('recordings scheduled on it won’t happen')
  await ask.getByRole('button', { name: 'Remove tuner' }).click()
  await expect(ask).toContainText('The tuner is busy.')
  state.busy = false
  await ask.getByRole('button', { name: 'Remove tuner' }).click()
  await expect(dialog).toContainText('No tuner yet.')
  expect(sent(state, 'DELETE', '/api/iptv/tuners/EMERALD1')).toHaveLength(2)
})

test('members get no tuner setup', async ({ page }) => {
  const state = await mockAntenna(page, { user: REGULAR_USER })
  await page.goto('/#/live')
  await page.getByRole('button', { name: REGULAR_USER.username, exact: true }).click()
  await expect(page.getByText('Playback', { exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: /Antenna TV/ })).toHaveCount(0)
  expect(state.calls.filter((c) => c.path.includes('/tuners'))).toEqual([])
})

test('antenna channels carry their number and mark, and play without listings', async ({ page }) => {
  const state = await mockAntenna(page)
  await page.goto('/#/live')
  const row = page.getByRole('button', { name: /Antenna channel 8\.1 KRKN-HD/ })
  await expect(row).toBeVisible()
  await expect(page.getByRole('button', { name: '101 US News' })).toBeVisible()
  await page.getByRole('button', { name: 'No listings -- watch KRKN-HD' }).click()
  await expect(page.getByRole('dialog', { name: 'KRKN-HD' })).toBeVisible()
  expect(sent(state, 'POST', `/api/iptv/stream/live/${NO_LISTINGS.stream_id}/grant`)).toHaveLength(1)
})

test('busy tuners: who uses them, and a retry that plays', async ({ page }) => {
  const state = await mockAntenna(page, { busy: true })
  await page.goto('/#/live')
  await page.getByRole('button', { name: /watch KRKN-HD/ }).click()
  const dialog = page.getByRole('dialog', { name: 'Both antenna tuners are in use' })
  const rows = dialog.getByRole('listitem')
  await expect(rows.nth(0)).toContainText(/5\.1 KEX-HD.*Being watched since/)
  await expect(rows.nth(1)).toContainText(/11\.1 WAVE.*Recording since/)

  await dialog.getByRole('button', { name: 'Try again' }).click()
  await expect(dialog.getByRole('button', { name: 'Try again' })).toBeEnabled()
  state.busy = false
  await dialog.getByRole('button', { name: 'Try again' }).click()
  await expect(page.getByRole('dialog', { name: 'KRKN-HD' })).toBeVisible()
  await expect(dialog).toHaveCount(0)
})

test('record series from the guide, with a preview that follows the options', async ({ page }) => {
  const state = await mockAntenna(page)
  await page.goto('/#/live')
  await page.getByTitle(/^Harbor Lights · 60 min · details$/).click()
  const dialog = page.getByRole('dialog', { name: 'Harbor Lights' })
  await expect(dialog).toContainText('5.1 · KEX-HD')
  await dialog.getByRole('button', { name: 'Record series' }).click()

  const preview = dialog.getByRole('region', { name: 'What this will record' })
  await expect(preview).toContainText('Will record 2 episodes now in the guide, and 1 episode has no free tuner.')
  await expect(preview).toContainText('S2 E4 -- Low Tide -- KEX-HD')
  await expect(preview).toContainText('No tuner: loses to Championship Game')
  await dialog.getByRole('radio', { name: 'All, repeats too' }).check()
  await expect(preview).toContainText('Will record 3 episodes')
  await dialog.getByRole('radio', { name: 'Any channel' }).check()
  await dialog.getByRole('combobox', { name: 'Keep' }).selectOption({ label: 'The latest 5' })
  await dialog.getByRole('combobox', { name: 'End late' }).selectOption({ label: '10 minutes' })
  await dialog.getByRole('combobox', { name: 'Priority' }).selectOption({ label: 'High' })
  await dialog.getByRole('button', { name: 'Save series' }).click()

  await expect(dialog.getByRole('status')).toContainText('Series saved. 1 episode scheduled.')
  expect(sent(state, 'POST', '/api/dvr/rules/from-programme')).toEqual([
    {
      channel_stream_id: LOCAL_ONE.stream_id,
      channel_name: LOCAL_ONE.name,
      start_utc: SERIES.start_utc,
      new_only: false,
      any_channel: true,
      keep_last: 5,
      priority: 10,
      pad_start_secs: 60,
      pad_stop_secs: 600,
    },
  ])
  // Focus stayed in the dialog through every step.
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
})

test('recordings: conflicts first, in words, settled by priority', async ({ page }) => {
  const state = await mockAntenna(page, { recordings: schedule(), rules: [RULE] })
  const panel = await openRecordings(page)
  const conflict = panel.getByRole('article', { name: 'Garden Hour' })
  await expect(conflict).toContainText(/Lost to Championship Game at .* because both tuners are in use\./)
  await expect(panel.getByRole('region', { name: 'Conflicts' })).toBeVisible()
  await expect(panel.locator('.dvr-row').filter({ hasText: 'The Lamp Room' })).toContainText('Series: Harbor Lights')

  await conflict.getByRole('button', { name: 'Record this first' }).click()
  await page.locator('dialog.confirm').getByRole('button', { name: 'Record it first' }).click()
  await expect(panel.getByRole('status')).toHaveText('“Garden Hour” will be recorded.')
  // The one that now loses is said out loud, too.
  await expect(panel.getByRole('article', { name: 'Harbor Lights' })).toContainText('Lost to Garden Hour')
  expect(sent(state, 'PATCH', '/api/dvr/recordings/garden')).toEqual([{ priority: 11 }])
})

test('recordings: a lost recording takes a later airing', async ({ page }) => {
  const state = await mockAntenna(page, { recordings: schedule(), rules: [RULE] })
  const panel = await openRecordings(page)
  const conflict = panel.getByRole('article', { name: 'Garden Hour' })
  await conflict.getByRole('button', { name: 'Later airings' }).click()
  // "Garden Hour Extra" is another programme.
  await expect(conflict.getByRole('listitem')).toHaveCount(2)
  await conflict.getByRole('button', { name: /on KRKN-HD instead/ }).click()
  await expect(panel.getByRole('status')).toContainText('“Garden Hour” will be recorded')
  await expect(conflict).toHaveCount(0)
  expect(sent(state, 'POST', '/api/dvr/recordings')).toHaveLength(1)
  // Cancelled, then forgotten: a one-off leaves no "Cancelled" row behind.
  expect(sent(state, 'DELETE', '/api/dvr/recordings/garden')).toHaveLength(2)
})

test('recordings: a partial one says what is missing and still plays', async ({ page }) => {
  const state = await mockAntenna(page, { recordings: schedule(), rules: [RULE], user: REGULAR_USER })
  const panel = await openRecordings(page)
  // A member reads the schedule but changes nothing.
  await expect(panel.getByRole('article', { name: 'Garden Hour' })).toContainText('Lost to')
  await expect(panel.getByRole('button', { name: /Record this first|Later airings/ })).toHaveCount(0)

  await panel.getByRole('button', { name: 'Recorded' }).click()
  const row = panel.locator('.dvr-row').filter({ hasText: 'City Marathon' })
  await expect(row).toContainText('6 minutes are missing because the signal dropped out.')
  await row.click()
  await expect(panel.getByRole('button', { name: 'Delete' })).toHaveCount(0)
  await panel.getByRole('button', { name: 'Play' }).click()
  await expect(page.getByRole('dialog', { name: 'City Marathon' })).toBeVisible()
  await expect.poll(() => sent(state, 'GET', '/api/dvr/recordings/partial/hls/0.ts').length).toBeGreaterThan(0)
})

test('series rules: edit, pause and delete, each asked about when it costs something', async ({ page }) => {
  const state = await mockAntenna(page, { recordings: schedule(), rules: [RULE] })
  const panel = await openRecordings(page)
  await panel.getByRole('button', { name: 'Series', exact: true }).click()
  const confirm = page.locator('dialog.confirm')
  await expect(panel).toContainText('New episodes -- KEX-HD -- Keep last 5')

  await panel.getByRole('button', { name: 'Edit' }).click()
  await panel.getByRole('combobox', { name: 'Keep' }).selectOption({ label: 'The latest one' })
  await panel.getByRole('button', { name: 'Save' }).click()
  await expect(confirm).toContainText('Keeping 1 deletes up to 2 of the oldest.')
  await confirm.getByRole('button', { name: 'Save and delete' }).click()
  await expect(panel).toContainText('Keep last 1')

  await panel.getByRole('button', { name: 'Pause' }).click()
  await expect(confirm).toContainText('Its 2 upcoming recordings come off the schedule until you resume.')
  await confirm.getByRole('button', { name: 'Pause' }).click()
  await expect(panel).toContainText('Paused')
  await panel.getByRole('button', { name: 'Resume' }).click()
  await expect(panel.getByRole('button', { name: 'Pause' })).toBeVisible()
  expect(sent(state, 'PATCH', '/api/dvr/rules/rule1').slice(1)).toEqual([{ enabled: false }, { enabled: true }])

  await panel.getByRole('button', { name: 'Delete' }).click()
  await confirm.getByRole('button', { name: 'Delete' }).click()
  await expect(panel).toContainText('No series yet.')
  // Focus fell back into the panel, so Escape still closes it.
  await page.keyboard.press('Escape')
  await expect(panel).toHaveCount(0)
})

test('on a phone the dialog covers the nav instead of sitting under it', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await mockAntenna(page, { recordings: schedule(), rules: [RULE] })
  const panel = await openRecordings(page)
  // Both of these are under the floating nav's band: a covered one can't be clicked.
  await panel.getByRole('button', { name: 'Recorded' }).click()
  await expect(panel.locator('.dvr-row').first()).toContainText('City Marathon')
  await panel.getByRole('button', { name: 'Close' }).click()
  await expect(panel).toHaveCount(0)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
})
