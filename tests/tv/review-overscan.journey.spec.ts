import { test, expect } from '@playwright/test'
import { installTvMocks } from './fixtures'

// Review regression: Home showed a vertical seam at x=48 and x=1872, because
// the overscan margin was padding on <main>, which boxed its backgrounds.

test('overscan is a margin, not a box: backgrounds and rows reach the screen edge', async ({ page }) => {
  await installTvMocks(page)
  await page.goto('/?tv=1#/home')
  const row = page.getByRole('region', { name: 'Recently added movies' })
  await expect(row.getByRole('button').first()).toBeVisible()
  const m = await page.evaluate(() => {
    const vw = window.innerWidth
    const main = document.querySelector('main')!.getBoundingClientRect()
    const cs = getComputedStyle(document.querySelector('main')!)
    // Anything that paints (a background or a clip) across most of the
    // screen but stops short of its edges is the seam.
    const boxed: string[] = []
    document.querySelectorAll<HTMLElement>('main, main *').forEach((el) => {
      const r = el.getBoundingClientRect()
      if (r.width < vw * 0.8 || r.height < 200) return
      const s = getComputedStyle(el)
      const paints = s.backgroundImage !== 'none' || (s.backgroundColor !== 'rgba(0, 0, 0, 0)' && s.backgroundColor !== 'transparent')
      const clips = s.overflowX !== 'visible'
      if ((paints || clips) && (r.left > 1 || r.right < vw - 1)) boxed.push(`${el.tagName}.${el.className} [${Math.round(r.left)},${Math.round(r.right)}]`)
    })
    const cards = Array.from(document.querySelectorAll('section[aria-label="Recently added movies"] button'))
    const firstLeft = cards[0].getBoundingClientRect().left
    const heading = document.querySelector('section[aria-label="Recently added movies"] h2, section[aria-label="Recently added movies"] h3')
    return {
      vw, mainLeft: main.left, mainRight: main.right, padL: cs.paddingLeft, padR: cs.paddingRight, boxed,
      scroller: (() => { const r = cards[0].closest('.trending__row')!.getBoundingClientRect(); return [Math.round(r.left), Math.round(r.right)] })(), firstLeft, headingLeft: heading ? heading.getBoundingClientRect().left : null,
    }
  })
  expect(m.mainLeft).toBe(0)
  expect(m.mainRight).toBe(m.vw)
  expect(m.padL).toBe('0px')
  expect(m.padR).toBe('0px')
  expect(m.boxed).toEqual([])
  // The row scrolls from edge to edge of the picture, not inside a column.
  expect(m.scroller).toEqual([0, m.vw])
  // Text and the first card still start inside the safe margin (2.5vw).
  expect(m.firstLeft).toBeGreaterThanOrEqual(m.vw * 0.025)
})
