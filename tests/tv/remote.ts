import { expect, type Frame, type Locator, type Page } from '@playwright/test'

// A 5-key remote for the TV journeys. The ONLY inputs it sends are
// keyboard.press of ArrowUp/ArrowDown/ArrowLeft/ArrowRight/Enter and Back
// (Escape, what Android TV / Fire TV deliver; the Tizen 10009 and webOS 461
// codes are covered by measure.spec.ts). No mouse, no Tab, no locator.click,
// no typing: text is entered on the on-screen keyboard, key by key.
//
// Reading the page (where focus is, where a target sits) is observation, not
// input: goTo() looks at both boxes and presses the arrow a viewer would.

type Box = { x: number; y: number; w: number; h: number }

export class Remote {
  presses = 0
  private view: Page | Frame
  /** `via` replaces the keyboard as the transport (the demo's postMessage
   *  remote); `view` is where focus is observed (the demo's iframe). */
  constructor(
    private page: Page,
    private via?: (key: 'ArrowUp' | 'ArrowDown' | 'ArrowLeft' | 'ArrowRight' | 'Enter' | 'Back') => Promise<void>,
    view?: Frame,
  ) {
    this.view = view ?? page
  }

  async press(key: 'ArrowUp' | 'ArrowDown' | 'ArrowLeft' | 'ArrowRight' | 'Enter', times = 1) {
    for (let i = 0; i < times; i++) {
      if (this.via) await this.via(key)
      else await this.page.keyboard.press(key)
      this.presses++
      await this.page.waitForTimeout(120)
    }
  }

  async back() {
    if (this.via) await this.via('Back')
    else await this.page.keyboard.press('Escape')
    this.presses++
    await this.page.waitForTimeout(250)
  }

  async ok() {
    await this.press('Enter')
  }

  private focusKey(): Promise<string> {
    return this.view.evaluate(() => {
      const a = document.activeElement as HTMLElement | null
      if (!a || a === document.body) return 'body'
      const r = a.getBoundingClientRect()
      // On the picture, Left/Right seek and the player's own text changes: that
      // is not the highlight having moved.
      const text = a.matches('dialog,[role=dialog]') ? '' : (a.textContent ?? '').slice(0, 30)
      return `${a.tagName}|${a.className}|${text}|${Math.round(r.left)},${Math.round(r.top)}`
    })
  }

  private activeBox(): Promise<Box | null> {
    return this.view.evaluate(() => {
      const a = document.activeElement
      if (!a || a === document.body) return null
      const r = a.getBoundingClientRect()
      return { x: r.left, y: r.top, w: r.width, h: r.height }
    })
  }

  /** Walk focus onto `target` with arrow presses only. */
  async goTo(target: Locator, maxPresses = 80) {
    await expect(target).toBeVisible()
    const tried = new Set<string>()
    let climbed = false
    for (let i = 0; i < maxPresses; i++) {
      if (await target.evaluate((el) => el === document.activeElement)) return
      const from = await this.activeBox()
      const t = await target.evaluate((el) => {
        const r = el.getBoundingClientRect()
        return { x: r.left, y: r.top, w: r.width, h: r.height }
      })
      const here = await this.focusKey()
      let order: Array<'ArrowUp' | 'ArrowDown' | 'ArrowLeft' | 'ArrowRight'>
      if (!from) {
        order = ['ArrowDown', 'ArrowRight', 'ArrowUp', 'ArrowLeft']
      } else {
        const dx = t.x + t.w / 2 - (from.x + from.w / 2)
        const dy = t.y + t.h / 2 - (from.y + from.h / 2)
        const sameRow = t.y < from.y + from.h && from.y < t.y + t.h
        const sameCol = t.x < from.x + from.w && from.x < t.x + t.w
        const horizontal: 'ArrowLeft' | 'ArrowRight' = dx > 0 ? 'ArrowRight' : 'ArrowLeft'
        const vertical: 'ArrowUp' | 'ArrowDown' = dy > 0 ? 'ArrowDown' : 'ArrowUp'
        const other = (k: string) => (k === 'ArrowLeft' ? 'ArrowRight' : k === 'ArrowRight' ? 'ArrowLeft' : k === 'ArrowUp' ? 'ArrowDown' : 'ArrowUp') as typeof horizontal | typeof vertical
        // Along the row when the target shares it, straight up/down when it
        // shares the column; otherwise line up under/over it first, as a
        // viewer does, then go vertically.
        order = sameRow ? [horizontal, vertical] : sameCol ? [vertical, horizontal] : [horizontal, vertical]
        order.push(other(order[1]), other(order[0]))
      }
      let moved = false
      for (const key of order) {
        if (tried.has(`${here}>${key}`)) continue
        tried.add(`${here}>${key}`)
        await this.press(key)
        if ((await this.focusKey()) !== here) {
          moved = true
          break
        }
      }
      if (moved) continue
      if (climbed) break
      // Lost among the rows: go up to the top of the page, as a viewer would,
      // and set out again from there, once.
      climbed = true
      tried.clear()
      for (let up = 0; up < 12; up++) {
        const before = await this.focusKey()
        await this.press('ArrowUp')
        if ((await this.focusKey()) === before) break
      }
    }
    await expect(target, 'the remote could not reach the target with arrow keys').toBeFocused()
  }

  /** Type on the on-screen keyboard: every character is an arrow walk to its
   *  key plus Enter. */
  async type(text: string) {
    const osk = this.view.getByRole('dialog', { name: /^Keyboard/ })
    await expect(osk).toBeVisible()
    for (const ch of text) {
      const key = ch === ' ' ? osk.getByRole('button', { name: 'Space', exact: true }) : osk.getByRole('button', { name: ch, exact: true })
      await this.goTo(key)
      await this.ok()
    }
  }

  async closeKeyboard() {
    const osk = this.view.getByRole('dialog', { name: /^Keyboard/ })
    await this.goTo(osk.getByRole('button', { name: 'Done', exact: true }))
    await this.ok()
    await expect(osk).toHaveCount(0)
  }
}

/** Turn on the first subtitle track from the player's menu, by remote. */
export async function pickSubtitle(remote: Remote, player: Page | Frame | Locator) {
  const button = player.getByRole('button', { name: /^Subtitles:/ })
  await remote.goTo(button)
  await remote.ok()
  const menu = player.getByRole('radiogroup', { name: 'Subtitle track' })
  await remote.goTo(menu.getByRole('radio').nth(1))
  await remote.ok()
  if (await menu.isVisible()) await remote.back()
  await expect(menu).toBeHidden()
  await expect(button).toContainText('Subtitles on')
}
