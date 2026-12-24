import { test, expect, type Page } from '@playwright/test'
import { installTvMocks } from './fixtures'
import { pickSubtitle, Remote } from './remote'

// Player faults found by driving the demo by hand. As in the other review
// specs, nothing here walks to a control by name before the thing under
// test: the player is opened with Enter on what has focus, and movement is
// checked by pressing the arrow a viewer would.

const video = (page: Page) => page.getByTestId('iptv-player-video')
const opacity = (page: Page, selector: string) =>
  page.evaluate((s) => Number(getComputedStyle(document.querySelector(s)!).opacity), selector)
const focused = (page: Page) =>
  page.evaluate(() => {
    const a = document.activeElement as HTMLElement | null
    if (!a) return ''
    if (a.tagName === 'SELECT') return `SELECT:${a.closest('label')?.firstChild?.textContent?.trim() ?? ''}`
    return `${a.tagName}:${a.getAttribute('aria-label') ?? (a.textContent ?? '').trim()}`
  })

async function openPlayer(page: Page) {
  await page.goto('/?tv=1#/home')
  await expect(page.getByRole('region', { name: 'Continue watching' }).getByRole('button', { name: /Severance/ })).toBeFocused()
  await page.keyboard.press('Enter')
  await expect.poll(() => video(page).evaluate((v: HTMLVideoElement) => v.currentTime), { timeout: 20_000 }).toBeGreaterThan(0)
}

test('the picture fills the screen; title and controls are drawn over it and fade without a key', async ({ page }) => {
  await installTvMocks(page)
  await openPlayer(page)
  const size = page.viewportSize()!
  const box = await video(page).boundingBox()
  expect(box).toEqual({ x: 0, y: 0, width: size.width, height: size.height })
  // Drawn over the picture, inside the safe margins.
  const bar = (await page.getByRole('group', { name: 'Playback controls' }).boundingBox())!
  expect(bar.y + bar.height).toBeLessThanOrEqual(size.height - size.height * 0.02)
  expect(bar.x).toBeGreaterThanOrEqual(size.width * 0.02)
  const title = (await page.locator('.iptv-player-modal__header h2').boundingBox())!
  expect(title.y).toBeGreaterThanOrEqual(size.height * 0.02)
  expect(await opacity(page, '.media-controls')).toBe(1)

  // A few seconds without a key: only the picture.
  await expect.poll(() => opacity(page, '.media-controls'), { timeout: 8000 }).toBe(0)
  expect(await opacity(page, '.iptv-player-modal__header')).toBe(0)
  await expect(video(page)).toBeVisible()
  expect(await video(page).evaluate((v: HTMLVideoElement) => v.paused)).toBe(false)

  // Any key brings them back; Down lands on the bar.
  await page.keyboard.press('ArrowDown')
  await expect.poll(() => opacity(page, '.media-controls')).toBe(1)
  expect(await focused(page)).toBe('BUTTON:Pause')

  // Paused, they stay: the viewer is reading the screen.
  await page.keyboard.press('Enter')
  await expect.poll(() => video(page).evaluate((v: HTMLVideoElement) => v.paused)).toBe(true)
  await page.waitForTimeout(5000)
  expect(await opacity(page, '.media-controls')).toBe(1)
  // Playing again, they go again; a hidden bar holds no focus, so Enter is
  // play/pause, not whichever button was last focused.
  await page.keyboard.press('Enter')
  await expect.poll(() => opacity(page, '.media-controls'), { timeout: 8000 }).toBe(0)
  await page.keyboard.press('Enter')
  await expect.poll(() => video(page).evaluate((v: HTMLVideoElement) => v.paused)).toBe(true)
  await expect(video(page)).toHaveCount(1)
})

test('audio and subtitles sit together in the control bar, named, and arrows move as the screen reads', async ({ page }) => {
  await installTvMocks(page, { tracks: true })
  await openPlayer(page)
  await page.keyboard.press('ArrowDown')
  expect(await focused(page)).toBe('BUTTON:Pause')
  // Pause: the fixture is eight seconds long, and a paused bar stays up.
  await page.keyboard.press('Enter')
  await expect.poll(() => focused(page)).toBe('BUTTON:Play')
  const bar = page.getByRole('group', { name: 'Playback controls' })
  const audio = bar.locator('.media-controls__tracks label', { hasText: /^Audio/ }).locator('select')
  const subtitles = bar.getByRole('button', { name: /^Subtitles:/ })
  await expect(audio).toBeVisible()
  await expect(subtitles).toContainText('Subtitles off')
  // Same row as the rest of the bar, and next to each other.
  const [a, s, p] = await Promise.all([audio.boundingBox(), subtitles.boundingBox(), bar.getByRole('button', { name: 'Play', exact: true }).boundingBox()])
  const overlapY = (x: { y: number; height: number }, y: { y: number; height: number }) => x.y < y.y + y.height && y.y < x.y + x.height
  expect(overlapY(a!, p!)).toBe(true)
  expect(overlapY(s!, p!)).toBe(true)
  expect(Math.abs(s!.x - (a!.x + a!.width))).toBeLessThan(80)

  // Walking right along the bar meets Audio, then Subtitles.
  const order: string[] = []
  for (let i = 0; i < 12; i++) {
    await page.keyboard.press('ArrowRight')
    const now = await focused(page)
    if (order[order.length - 1] === now) break
    order.push(now)
  }
  const ai = order.indexOf('SELECT:Audio')
  expect(ai, order.join(' > ')).toBeGreaterThan(-1)
  expect(order[ai + 1]).toBe('BUTTON:Subtitles: Off')
  // Nothing above the bar but the title row: Up from Audio is Close, and
  // Down from the bar is the picture (there is no hidden row to fall into).
  for (let i = 0; i < 12 && (await focused(page)) !== 'SELECT:Audio'; i++) await page.keyboard.press('ArrowLeft')
  expect(await focused(page)).toBe('SELECT:Audio')
  await page.keyboard.press('ArrowUp')
  expect(await focused(page)).toBe('BUTTON:Close player')
  await page.keyboard.press('ArrowDown')
  expect(await focused(page)).toMatch(/^(SELECT:Audio|BUTTON|INPUT)/)

  // Both work from there.
  // Along the bar to Subtitles (from wherever Down landed), then Enter.
  for (let i = 0; i < 12 && (await focused(page)) !== 'SELECT:Audio'; i++) await page.keyboard.press('ArrowLeft')
  for (let i = 0; i < 12 && (await focused(page)) !== 'SELECT:Audio'; i++) await page.keyboard.press('ArrowRight')
  await page.keyboard.press('ArrowRight')
  expect(await focused(page)).toBe('BUTTON:Subtitles: Off')
  await pickSubtitle(new Remote(page), page)
  await expect.poll(() => focused(page)).toMatch(/^BUTTON:Subtitles: /)
  await page.keyboard.press('ArrowLeft')
  expect(await focused(page)).toBe('SELECT:Audio')
  await page.keyboard.press('Enter')
  const picker = page.getByRole('dialog', { name: 'Audio' })
  await expect(picker.getByRole('button', { name: 'English' })).toBeFocused()
  await page.keyboard.press('ArrowDown')
  await page.keyboard.press('Enter')
  await expect(audio).toHaveValue('1')
})

test('no Full screen or Picture-in-picture control on a TV', async ({ page }) => {
  await installTvMocks(page)
  await openPlayer(page)
  await page.keyboard.press('ArrowDown')
  const bar = page.getByRole('group', { name: 'Playback controls' })
  await expect(bar.getByRole('button', { name: 'Pause' })).toBeVisible()
  await expect(bar.getByRole('button', { name: /full screen/i })).toHaveCount(0)
  await expect(bar.getByRole('button', { name: /picture in picture/i })).toHaveCount(0)
  // Outside TV mode both are still offered.
  await page.goto('/?tv=0#/home')
  await page.getByRole('region', { name: 'Continue watching' }).getByRole('button', { name: /Severance/ }).click()
  const desktop = page.getByRole('group', { name: 'Playback controls' })
  await expect(desktop.getByRole('button', { name: 'Full screen' })).toBeVisible()
})
