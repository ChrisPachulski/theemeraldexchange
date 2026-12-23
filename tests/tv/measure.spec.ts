import { mkdirSync, writeFileSync } from 'fs'
import { dirname } from 'path'
import { test, type Page } from '@playwright/test'
import { installTvMocks } from './fixtures'

// 10-foot measurement. For each of the 9 routes, at 1920x1080 against the
// mocked API, report:
//   - visible interactive controls at page load,
//   - how many of them a 4-arrow remote can put focus on (bounded BFS over the
//     focus graph: only ArrowUp/Down/Left/Right are pressed; no Tab, no mouse),
//   - visible text nodes and how many render under 24 px,
//   - whether each Back input returns to the previous screen, and closes the
//     top overlay without leaving the screen.
//
// The page is always opened with `?tv=1`. A tree without a TV mode ignores it,
// so the same file measures origin/main (baseline) and the TV branch.
//
//   TV_LABEL=baseline npx playwright test -c tests/tv/playwright.tv.config.ts --project=tv-measure
//
// Output: TV_RESULT (a path) or tests/tv/results/<TV_LABEL>.json.
// TV_ROUTES=home,live limits the run to those routes.
//
// Method notes (they bound what the numbers mean):
//   - "visible" = rendered with a non-zero box, not visibility:hidden, not
//     inert/disabled; it does not have to be inside the 1080p viewport.
//   - The BFS restores a state by calling element.focus() on a control the
//     walk has ALREADY reached by key presses, then presses one arrow. Enter is
//     never pressed during the walk (it would navigate away); Enter is covered
//     by the journeys in *.journey.spec.ts.
//   - Text size = computed font-size x the element's effective CSS zoom, i.e.
//     the size in 1080p pixels.
//   - The overlay opener is a scripted DOM click: the Back measurement is about
//     Back, not about how the overlay was opened.

const ROUTES = ['home', 'search', 'tv', 'movies', 'live', 'downloads', 'users', 'youtube', 'music'] as const
type RouteName = (typeof ROUTES)[number]

const LABEL = process.env.TV_LABEL ?? 'run'
const OUT = process.env.TV_RESULT ?? `tests/tv/results/${LABEL}.json`
const MAX_STATES = Number(process.env.TV_MAX_STATES ?? 500)
const WALK_BUDGET_MS = Number(process.env.TV_WALK_BUDGET_MS ?? 120_000)

/** Scripted clicks that open the route's top overlay (first selector that
 *  exists per step). Every route ends on the account menu when it has no
 *  overlay of its own. */
const OVERLAY_STEPS: Record<RouteName, string[][]> = {
  home: [['.user-menu__trigger']],
  search: [['.user-menu__trigger']],
  tv: [['.mode-toggle__option:nth-of-type(3)'], ['.media-card']],
  movies: [['.mode-toggle__option:nth-of-type(3)'], ['.media-card']],
  live: [['.epg-guide__row:first-of-type .epg-guide__prog:nth-of-type(2)', '.epg-guide__prog:nth-of-type(2)']],
  downloads: [['.user-menu__trigger']],
  users: [['.user-menu__trigger']],
  youtube: [['.library-shelf__card']],
  music: [['.user-menu__trigger']],
}

/** A screen's other views: every switch found by VIEW_SWITCH (a segmented
 *  control, a tab strip other than the letter index) is clicked in turn by
 *  script, and the walk is repeated in the view it leads to. EXTRA_VIEWS adds
 *  the drill-downs a switch does not reach. The default view is the route's
 *  own entry. */
const VIEW_SWITCH = 'main [role=tablist]:not(.alpha) [role=tab], main [role=group] > button[aria-pressed]'
const MAX_VIEWS = 8
const EXTRA_VIEWS: Partial<Record<RouteName, Array<{ name: string; steps: string[] }>>> = {
  music: [
    { name: 'albums of the first artist', steps: ['[aria-label="Artists"] button'] },
    { name: 'tracks of the first album', steps: ['[aria-label="Artists"] button', '[aria-label="Albums"] button'] },
  ],
}

const BACK_INPUTS = ['Escape', 'BrowserBack', 'Backspace', 'tizen10009', 'webos461', 'history.back'] as const
type BackInput = (typeof BACK_INPUTS)[number]

async function settle(page: Page, route: RouteName) {
  await page.waitForFunction((r) => location.hash.replace(/^#\/?/, '') === r, route, { timeout: 15_000 }).catch(() => {})
  // Not networkidle: several screens poll, so it never arrives.
  await page.waitForTimeout(Number(process.env.TV_SETTLE_MS ?? 1500))
}

/** Installed once per document: the control/text census helpers. */
async function installProbe(page: Page) {
  await page.evaluate(() => {
    const w = window as unknown as { __tvm?: unknown }
    if (w.__tvm) return
    const SEL =
      'a[href],button,input,select,textarea,summary,[role=button],[role=link],[role=tab],[role=menuitem],' +
      '[role=menuitemradio],[role=menuitemcheckbox],[role=option],[role=checkbox],[role=switch],[role=slider],[role=radio],[tabindex]'
    let next = 1
    const shown = (el: Element): boolean => {
      const h = el as HTMLElement
      if (h.closest('[inert],[hidden]')) return false
      const closed = h.closest('details:not([open])')
      if (closed && !(h.tagName === 'SUMMARY' && h.parentElement === closed)) return false
      if ((h as HTMLInputElement).disabled) return false
      if (h.tagName === 'INPUT' && (h as HTMLInputElement).type === 'hidden') return false
      const cs = getComputedStyle(h)
      if (cs.visibility !== 'visible' || cs.display === 'none') return false
      const r = h.getBoundingClientRect()
      return r.width > 0 && r.height > 0
    }
    const isControl = (el: Element): boolean => {
      const h = el as HTMLElement
      const native = /^(A|BUTTON|INPUT|SELECT|TEXTAREA|SUMMARY)$/.test(h.tagName) || h.hasAttribute('role')
      // A bare [tabindex] only counts when it is in the tab order.
      if (!native && !(h.tabIndex >= 0)) return false
      return shown(h)
    }
    const overlay = (): Element | null => {
      const all = Array.from(document.querySelectorAll('dialog[open],[role=dialog],[role=menu]')).filter(shown)
      return all.length ? all[all.length - 1] : null
    }
    const controls = (): HTMLElement[] => {
      const scope = overlay() ?? document
      return (Array.from(scope.querySelectorAll(SEL)) as HTMLElement[]).filter(isControl)
    }
    const stamp = (el: HTMLElement): string => {
      if (!el.dataset.tvmId) el.dataset.tvmId = String(next++)
      return el.dataset.tvmId
    }
    const label = (el: HTMLElement): string =>
      `${el.tagName.toLowerCase()}${el.className && typeof el.className === 'string' ? '.' + el.className.split(' ')[0] : ''}` +
      `:${(el.getAttribute('aria-label') || el.textContent || (el as HTMLInputElement).placeholder || '').trim().slice(0, 40)}`
    const text = () => {
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT)
      let total = 0
      let under = 0
      const small: Record<string, number> = {}
      const samples: string[] = []
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        const value = n.nodeValue ?? ''
        if (!value.trim()) continue
        const parent = n.parentElement
        if (!parent || /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE|OPTION)$/.test(parent.tagName)) continue
        if (parent.closest('[hidden]')) continue
        const cs = getComputedStyle(parent)
        if (cs.visibility !== 'visible' || cs.display === 'none') continue
        // A text node inside a display:none ancestor has no box.
        const range = document.createRange()
        range.selectNodeContents(n)
        const box = range.getBoundingClientRect()
        if (box.width === 0 || box.height === 0) continue
        // Visually-hidden (screen-reader only) text is not on screen.
        const pr = parent.getBoundingClientRect()
        if (pr.width <= 1 && pr.height <= 1) continue
        const zoom = (parent as unknown as { currentCSSZoom?: number }).currentCSSZoom ?? 1
        const px = Math.round(parseFloat(cs.fontSize) * zoom * 100) / 100
        total++
        if (px < 24) {
          under++
          small[String(px)] = (small[String(px)] ?? 0) + 1
          if (samples.length < 12) samples.push(`${px}px ${label(parent)} "${value.trim().slice(0, 30)}"`)
        }
      }
      return { total, under, small, samples }
    }
    w.__tvm = { controls, stamp, label, overlay, text, shown }
  })
}

type Probe = {
  controls: () => HTMLElement[]
  stamp: (el: HTMLElement) => string
  label: (el: HTMLElement) => string
  overlay: () => Element | null
  text: () => { total: number; under: number; small: Record<string, number>; samples: string[] }
}

async function focusedId(page: Page): Promise<string | null> {
  return page.evaluate(() => {
    const p = (window as unknown as { __tvm: Probe }).__tvm
    const a = document.activeElement as HTMLElement | null
    if (!a || a === document.body || a === document.documentElement) return null
    return p.stamp(a)
  })
}

async function pressFrom(page: Page, from: string | null, key: string): Promise<string | null> {
  const ok = await page.evaluate((id) => {
    if (id === null) {
      ;(document.activeElement as HTMLElement | null)?.blur?.()
      return true
    }
    const el = document.querySelector<HTMLElement>(`[data-tvm-id="${id}"]`)
    if (!el || !el.isConnected) return false
    el.focus()
    return document.activeElement === el
  }, from)
  if (!ok) return from
  await page.keyboard.press(key)
  // Focus may move a frame or two later (a scroll that mounts virtual rows).
  const deadline = Date.now() + 260
  let now = await focusedId(page)
  while (now === from && Date.now() < deadline) {
    await page.waitForTimeout(40)
    now = await focusedId(page)
  }
  return now
}

async function walk(page: Page) {
  const initial = await page.evaluate(() => {
    const p = (window as unknown as { __tvm: Probe }).__tvm
    return p.controls().map((el) => ({ id: p.stamp(el), label: p.label(el) }))
  })
  const wanted = new Map(initial.map((c) => [c.id, c.label]))
  const reached = new Set<string>()
  const seen = new Set<string | null>()
  const queue: Array<string | null> = []
  const start = await focusedId(page)
  // Focus the page set by itself at load counts as reached (zero presses).
  if (start !== null) reached.add(start)
  queue.push(null)
  seen.add(null)
  if (start !== null) {
    queue.push(start)
    seen.add(start)
  }
  let presses = 0
  const t0 = Date.now()
  let truncated = false
  while (queue.length) {
    if (seen.size > MAX_STATES || Date.now() - t0 > WALK_BUDGET_MS) {
      truncated = true
      break
    }
    const state = queue.shift() as string | null
    for (const key of ['ArrowDown', 'ArrowRight', 'ArrowUp', 'ArrowLeft']) {
      const to = await pressFrom(page, state, key)
      presses++
      if (to !== null) reached.add(to)
      if (!seen.has(to)) {
        seen.add(to)
        queue.push(to)
      }
    }
  }
  // A control that React re-mounted after load (a shelf re-sorted when a
  // second request landed) lost its stamp: the load-time node can no longer
  // be focused by anyone. It counts as reached when the node that replaced
  // it (same tag, class and label) was focused; `remounted` says how many
  // were settled that way.
  const reachedLabels = new Set(
    await page.evaluate(
      (ids) => ids.map((id) => {
        const el = document.querySelector<HTMLElement>(`[data-tvm-id="${id}"]`)
        return el ? (window as unknown as { __tvm: Probe }).__tvm.label(el) : ''
      }),
      [...reached],
    ),
  )
  const gone = new Set(
    await page.evaluate((ids) => ids.filter((id) => !document.querySelector(`[data-tvm-id="${id}"]`)), [...wanted.keys()]),
  )
  let remounted = 0
  const missed = [...wanted.entries()]
    .filter(([id, l]) => {
      if (reached.has(id)) return false
      if (gone.has(id) && reachedLabels.has(l)) {
        remounted++
        return false
      }
      return true
    })
    .map(([, l]) => l)
  return {
    controls: wanted.size,
    remounted,
    reachable: wanted.size - missed.length,
    statesVisited: seen.size,
    presses,
    truncated,
    unreached: missed.slice(0, 40),
  }
}

async function pressBack(page: Page, input: BackInput) {
  if (input === 'history.back') {
    await page.evaluate(() => history.back())
  } else if (input === 'tizen10009' || input === 'webos461' || input === 'BrowserBack') {
    // Keys a desktop keyboard does not have: dispatched as the events the
    // platform delivers (Tizen 10009, webOS 461, Android TV's BrowserBack).
    const init =
      input === 'tizen10009' ? { keyCode: 10009 } : input === 'webos461' ? { keyCode: 461 } : { keyCode: 166, key: 'BrowserBack' }
    await page.evaluate((spec) => {
      const target = document.activeElement ?? document.body
      for (const type of ['keydown', 'keyup']) {
        target.dispatchEvent(
          new KeyboardEvent(type, { bubbles: true, cancelable: true, ...spec, which: spec.keyCode } as KeyboardEventInit),
        )
      }
    }, init)
  } else {
    // Focus sits on a text field on some screens at load; a remote's Back is
    // never typed into a field, so leave it first (Backspace would edit).
    if (input === 'Backspace') await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur?.())
    await page.keyboard.press(input)
  }
  await page.waitForTimeout(600)
}

async function backToPrevious(page: Page, route: RouteName, input: BackInput): Promise<boolean> {
  const prev: RouteName = route === 'home' ? 'search' : 'home'
  await page.goto(`/?tv=1#/${prev}`)
  await settle(page, prev)
  await page.evaluate((r) => {
    window.location.hash = `#/${r}`
  }, route)
  await settle(page, route)
  const landed = await page.evaluate(() => location.hash.replace(/^#\/?/, ''))
  if (landed !== route) return false
  await pressBack(page, input)
  return page.evaluate((p) => location.hash.replace(/^#\/?/, '') === p, prev)
}

async function backClosesOverlay(page: Page, route: RouteName, input: BackInput): Promise<boolean | 'no-overlay'> {
  await page.goto(`/?tv=1#/${route}`)
  await settle(page, route)
  await installProbe(page)
  for (const step of OVERLAY_STEPS[route]) {
    const clicked = await page.evaluate((selectors) => {
      for (const s of selectors) {
        const el = document.querySelector<HTMLElement>(s)
        if (el) {
          el.click()
          return true
        }
      }
      return false
    }, step)
    if (!clicked) return 'no-overlay'
    await page.waitForTimeout(900)
  }
  if (!(await page.evaluate(() => (window as unknown as { __tvm: Probe }).__tvm.overlay() !== null))) return 'no-overlay'
  await pressBack(page, input)
  return page.evaluate((r) => (window as unknown as { __tvm: Probe }).__tvm.overlay() === null && location.hash.replace(/^#\/?/, '') === r, route)
}

test('measure the 9 routes with a 5-key remote', async ({ page }) => {
  await installTvMocks(page)
  const result: Record<string, unknown> = {
    label: LABEL,
    viewport: page.viewportSize(),
    url: '/?tv=1#/<route>',
    generatedAt: new Date().toISOString(),
    routes: {} as Record<string, unknown>,
  }
  const routes = result.routes as Record<string, unknown>
  const only = (process.env.TV_ROUTES ?? '').split(',').filter(Boolean)
  for (const route of ROUTES) {
    if (only.length && !only.includes(route)) continue
    await page.goto(`/?tv=1#/${route}`)
    await settle(page, route)
    await installProbe(page)
    const landed = await page.evaluate(() => location.hash.replace(/^#\/?/, ''))
    const tvMode = await page.evaluate(() => document.documentElement.classList.contains('tv'))
    const text = await page.evaluate(() => (window as unknown as { __tvm: Probe }).__tvm.text())
    const nav = await walk(page)
    // The other views of the same screen.
    const views: Record<string, { controls: number; reachable: number; unreached: string[] }> = {}
    const switches = await page.evaluate(
      (sel) => Array.from(document.querySelectorAll<HTMLElement>(sel)).map((el) => (el.getAttribute('aria-label') ?? el.textContent ?? '').trim()),
      VIEW_SWITCH,
    )
    const plans: Array<{ name: string; run: () => Promise<boolean> }> = switches.slice(0, MAX_VIEWS).map((name, i) => ({
      name: `switch: ${name}`,
      run: () =>
        page.evaluate(
          ([sel, index]) => {
            const el = document.querySelectorAll<HTMLElement>(sel as string)[index as number]
            if (!el) return false
            el.click()
            return true
          },
          [VIEW_SWITCH, i] as const,
        ),
    }))
    for (const extra of EXTRA_VIEWS[route] ?? []) {
      plans.push({
        name: extra.name,
        run: async () => {
          for (const step of extra.steps) {
            const ok = await page.evaluate((sel) => {
              const el = document.querySelector<HTMLElement>(sel)
              if (!el) return false
              el.click()
              return true
            }, step)
            if (!ok) return false
            await page.waitForTimeout(900)
          }
          return true
        },
      })
    }
    for (const plan of plans) {
      await page.goto(`/?tv=1#/${route}`)
      await settle(page, route)
      await installProbe(page)
      if (!(await plan.run())) continue
      await settle(page, route)
      const v = await walk(page)
      views[plan.name] = { controls: v.controls, reachable: v.reachable, unreached: v.unreached }
      console.log(`${route} / ${plan.name}: controls=${v.controls} reachable=${v.reachable}`)
    }
    const back: Record<string, { previousScreen: boolean; closesOverlay: boolean | 'no-overlay' }> = {}
    for (const input of BACK_INPUTS) {
      back[input] = {
        previousScreen: await backToPrevious(page, route, input),
        closesOverlay: await backClosesOverlay(page, route, input),
      }
    }
    routes[route] = {
      landed,
      tvMode,
      controls: nav.controls,
      reachable: nav.reachable,
      reachablePct: nav.controls ? Math.round((nav.reachable / nav.controls) * 1000) / 10 : 0,
      walk: { statesVisited: nav.statesVisited, presses: nav.presses, truncated: nav.truncated, remounted: nav.remounted },
      unreached: nav.unreached,
      views,
      viewsAllReachable: Object.values(views).every((v) => v.reachable === v.controls),
      textNodes: text.total,
      textUnder24: text.under,
      textUnder24BySize: text.small,
      textUnder24Samples: text.samples,
      back,
      backPasses: Object.values(back).every((b) => b.previousScreen && b.closesOverlay !== false),
    }
    console.log(
      `${route}: controls=${nav.controls} reachable=${nav.reachable} text=${text.total} under24=${text.under} ` +
        `back=${JSON.stringify(Object.fromEntries(Object.entries(back).map(([k, v]) => [k, `${v.previousScreen ? 'P' : 'p'}${v.closesOverlay === true ? 'O' : v.closesOverlay === false ? 'o' : '-'}`])))}`,
    )
  }
  mkdirSync(dirname(OUT), { recursive: true })
  writeFileSync(OUT, JSON.stringify(result, null, 2) + '\n')
})
