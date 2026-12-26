// The remote controller: everything a 5-key remote (arrows, Enter, Back) plus
// media keys does in TV mode. Installed once from main.tsx when TV mode is on;
// nothing here runs otherwise.
//
//   arrows  spatial focus movement inside the top layer (overlay, else page)
//   Enter   activates; on a text field opens the on-screen keyboard, on a
//           <select> opens an option list
//   Back    closes the top layer, else goes to the previous screen, else (at
//           the root) asks the host to exit
//   player  Enter = play/pause, Left/Right = seek, Up/Down = move to controls
//
// Components opt in to nothing. Three attributes exist for the rare screen
// that needs a hint: [data-tv-autofocus] (preferred first focus),
// [data-tv-back] (Back clicks it, e.g. a drill-down's parent crumb) and
// [data-tv-skip] (never focused).

import { isBackspace, registerPlatformKeys, remoteKey, type RemoteKey } from './keys'
import { dropOrphanLayers, isTvLayer, openOsk, openPicker, type TvLayer } from './layers'
import { prefersNativeIme } from './mode'
import { apiQuiet, installPendingTracker } from './pending'
import { OFF_AXIS, score, type Box, type Direction } from './spatial'

const CONTROL_SEL =
  'a[href],button,input,select,textarea,summary,[role=button],[role=link],[role=tab],[role=menuitem],' +
  '[role=menuitemradio],[role=menuitemcheckbox],[role=option],[role=checkbox],[role=switch],[role=slider],[role=radio],[tabindex]'
const OVERLAY_SEL = '[data-tv-layer],dialog[open],[role=dialog],[role=menu],[popover]'
const PLAYER_SEL = '.iptv-player-modal'
const NOTICE_SEL = '.tv-failed'
const SHELF_ROW_SEL = '.trending__row'
const TEXT_TYPES = /^(text|search|email|url|tel|password|number|)$/

let nativeIme = false
let synthesizing = false
// Where the viewer was on each screen, as words rather than a node: a
// screen left and come back to is rendered afresh, so the element is gone
// but "the Heat card in Recently added movies" can be found again.
type Place = { group: string; label: string }
const lastFocus = new Map<string, Place>()
const GROUP_SEL = 'section[aria-label],[role=region][aria-label],nav[aria-label],ul[aria-label],ol[aria-label],[role=list][aria-label]'

function labelOf(el: Element): string {
  return (el.getAttribute('aria-label') ?? el.getAttribute('title') ?? el.textContent ?? '').trim().slice(0, 80)
}

function placeOf(el: Element): Place {
  return { group: el.closest(GROUP_SEL)?.getAttribute('aria-label') ?? '', label: labelOf(el) }
}

function findPlace(place: Place, root: ParentNode): HTMLElement | null {
  if (!place.label) return null
  for (const el of controlsIn(root)) {
    if (labelOf(el) === place.label && (el.closest(GROUP_SEL)?.getAttribute('aria-label') ?? '') === place.group) return el
  }
  return null
}

// ── DOM queries ──────────────────────────────────────────────────────────

function shown(el: Element): boolean {
  const h = el as HTMLElement
  if (h.closest('[inert],[hidden],[data-tv-skip]')) return false
  // Inside a closed <details> only its <summary> exists for the viewer
  // (newer engines keep boxes for the hidden content).
  const closed = h.closest('details:not([open])')
  if (closed && !(h.tagName === 'SUMMARY' && h.parentElement === closed)) return false
  if ((h as HTMLButtonElement).disabled) return false
  if (h.tagName === 'INPUT' && (h as HTMLInputElement).type === 'hidden') return false
  const r = h.getBoundingClientRect()
  if (r.width <= 0 || r.height <= 0) return false
  return getComputedStyle(h).visibility === 'visible'
}

function isControl(el: Element): boolean {
  const h = el as HTMLElement
  const native = /^(A|BUTTON|INPUT|SELECT|TEXTAREA|SUMMARY)$/.test(h.tagName) || h.hasAttribute('role')
  if (!native && !(h.tabIndex >= 0)) return false
  return shown(h)
}

function overlays(): HTMLElement[] {
  return (Array.from(document.querySelectorAll(OVERLAY_SEL)) as HTMLElement[]).filter(shown)
}

function topOverlay(): HTMLElement | null {
  const all = overlays()
  return all.length ? all[all.length - 1] : null
}

function controlsIn(scope: ParentNode): HTMLElement[] {
  return (Array.from(scope.querySelectorAll(CONTROL_SEL)) as HTMLElement[]).filter(isControl)
}

function isTextField(el: Element | null): el is HTMLInputElement | HTMLTextAreaElement {
  if (!el) return false
  if (el.tagName === 'TEXTAREA') return true
  return el.tagName === 'INPUT' && TEXT_TYPES.test((el as HTMLInputElement).type)
}

function routeKey(): string {
  return window.location.hash.replace(/^#\/?/, '').split('/')[0] || 'home'
}

function box(el: Element): Box {
  const r = el.getBoundingClientRect()
  return { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

// ── focus ────────────────────────────────────────────────────────────────

let ownFocus = false

/** Whether all of it is on screen with room for its ring. */
function comfortablyVisible(el: Element): boolean {
  const r = el.getBoundingClientRect()
  return r.height > 0 && r.top >= 60 && r.bottom <= window.innerHeight - 60 && r.left >= 40 && r.right <= window.innerWidth - 40
}

function focusEl(el: HTMLElement, record = true) {
  // A text field is parked read-only while it merely holds focus, so a TV's
  // own keyboard does not pop up on every pass over it; Enter opens ours.
  if (isTextField(el) && !nativeIme && !el.readOnly) {
    el.readOnly = true
    el.setAttribute('data-tv-parked', '')
  }
  ownFocus = true
  try {
    el.focus({ preventScroll: true })
  } finally {
    ownFocus = false
  }
  // A sheet opens at its top, title first: it is only scrolled for its opening
  // highlight if that would otherwise be out of sight.
  if (record || !topOverlay() || !comfortablyVisible(el)) {
    try {
      el.scrollIntoView({ block: 'center', inline: 'center' })
    } catch {
      el.scrollIntoView()
    }
  }
  // Only where the viewer went, never where the app put the highlight.
  if (record && userActed && !topOverlay()) lastFocus.set(routeKey(), placeOf(el))
}

/** The control nearest the top-left of a screen's content: where a viewer
 *  looks first. Top counts for more than left, so a wide row's first card
 *  beats a button floating at the right edge above it. */
function firstByPosition(root: ParentNode): HTMLElement | null {
  let best: HTMLElement | null = null
  let bestScore = Infinity
  for (const el of controlsIn(root)) {
    const r = el.getBoundingClientRect()
    let s = r.top + r.left * 0.3
    // The screen's own content comes before chrome pinned over it (a bar of
    // section buttons), as long as that content is on screen.
    if (fixedLayer(el) || el.closest(NOTICE_SEL) || r.top >= window.innerHeight || r.bottom <= 0) s += 100_000
    if (s < bestScore) {
      bestScore = s
      best = el
    }
  }
  return best
}

function isCloseButton(el: Element): boolean {
  return /^close\b/i.test(el.getAttribute('aria-label') ?? '') || /(^|[\s_-])close($|[\s_-])/i.test(el.className && typeof el.className === 'string' ? el.className : '')
}

/** The action a sheet exists for: an explicit [data-tv-autofocus], else its
 *  primary button (Play, Add to library). Links are never primary on a TV. */
function primaryIn(scope: HTMLElement): HTMLElement | null {
  const marked = scope.querySelectorAll<HTMLElement>('[data-tv-autofocus],button.detail__btn--primary')
  for (let i = 0; i < marked.length; i++) if (isControl(marked[i])) return marked[i]
  return null
}

function initialTarget(scope: HTMLElement | null): HTMLElement | null {
  if (scope) {
    if (scope.matches(PLAYER_SEL)) return scope
    const primary = primaryIn(scope)
    if (primary) return primary
    const preferred = scope.querySelector<HTMLElement>('[autofocus]')
    if (preferred && shown(preferred)) return preferred
    const all = controlsIn(scope).filter((el) => !el.closest(NOTICE_SEL))
    return all.filter((el) => !isCloseButton(el))[0] ?? all[0] ?? scope
  }
  const place = lastFocus.get(routeKey())
  const remembered = place ? findPlace(place, document) : null
  if (remembered) return remembered
  const preferred = document.querySelector<HTMLElement>('main [data-tv-autofocus]')
  if (preferred && shown(preferred)) return preferred
  const main = document.querySelector('main')
  return (main && firstByPosition(main)) ?? controlsIn(document)[0] ?? null
}

/** Put focus somewhere sensible when it is nowhere (page load, a route
 *  change, an overlay opening, the focused element unmounting). */
function ensureFocus() {
  const scope = topOverlay()
  const active = document.activeElement as HTMLElement | null
  const root: ParentNode = scope ?? document
  if (active && active !== document.body && root.contains(active) && (active === scope || shown(active))) return
  const target = initialTarget(scope)
  if (!target) return
  if (target === scope) focusScope(scope)
  else focusEl(target, false)
}

function focusScope(scope: HTMLElement) {
  if (!scope.hasAttribute('tabindex')) scope.tabIndex = -1
  ownFocus = true
  try {
    scope.focus({ preventScroll: true })
  } finally {
    ownFocus = false
  }
}

function scrollParent(el: Element, horizontal: boolean): Element | null {
  for (let p = el.parentElement; p; p = p.parentElement) {
    const cs = getComputedStyle(p)
    const o = horizontal ? cs.overflowX : cs.overflowY
    const room = horizontal ? p.scrollWidth - p.clientWidth : p.scrollHeight - p.clientHeight
    if ((o === 'auto' || o === 'scroll') && room > 1) return p
  }
  return document.scrollingElement
}

/** The fixed-position ancestor an element is pinned in (the nav, the home
 *  entry bar, a dock), or null for page content. Walks offsetParent, which
 *  ends at a fixed box, so it costs a handful of steps. */
function fixedLayer(el: HTMLElement): Element | null {
  // The "couldn't be loaded" notice floats, but belongs to the screen or
  // sheet it is in: arrows treat it as part of that content.
  const notice = el.closest<HTMLElement>(NOTICE_SEL)
  if (notice) return notice.parentElement && notice.parentElement !== document.body ? fixedLayer(notice.parentElement) : null
  let node: HTMLElement | null = el
  let last: HTMLElement = el
  while (node) {
    last = node
    node = node.offsetParent as HTMLElement | null
  }
  return last !== document.body && last !== document.documentElement && getComputedStyle(last).position === 'fixed' ? last : null
}

/** Pinned chrome floats over scrolling content, so a bar can share a row's
 *  vertical band without being part of the row. A candidate on another
 *  layer only wins when nothing on the origin's own layer lies that way. */
const OTHER_LAYER = 1_000_000

function tryMove(from: Box, origin: HTMLElement | null, scope: ParentNode, dir: Direction, layer: Element | null, sameLayerOnly = false): boolean {
  // A shelf ends at its last card: sideways never drops into another row,
  // only along this one or to its own shelf's button ("Channel guide").
  const shelf = dir === 'left' || dir === 'right' ? origin?.closest(SHELF_ROW_SEL) : null
  const own = shelf && (shelf.closest('section,[role=region]') ?? shelf)
  let best: HTMLElement | null = null
  let bestScore = Infinity
  for (const el of controlsIn(scope)) {
    if (el === origin) continue
    let s = score(from, box(el), dir)
    if (s === Infinity) continue
    if (own && s >= OFF_AXIS && !own.contains(el)) continue
    const elLayer = fixedLayer(el)
    if (elLayer !== layer) {
      if (sameLayerOnly) continue
      // Pinned chrome side by side in one band (the account control and the
      // section buttons) is one row: page content that has scrolled
      // underneath must not get in between. Chrome elsewhere has no such
      // claim, or Left from the letter index would skip the film beside it.
      const sameRow = !!layer && !!elLayer && (dir === 'left' || dir === 'right') && s < OFF_AXIS
      if (!sameRow) s += OTHER_LAYER
    }
    if (s < bestScore) {
      bestScore = s
      best = el
    }
  }
  if (!best) return false
  focusEl(best)
  return true
}

/** Move focus; when nothing lies that way, scroll the nearest scroller (a
 *  virtualised list mounts its next rows) and look again. */
function move(dir: Direction): boolean {
  pending = null // the viewer has taken over
  if (!topOverlay()) routePending = false
  const scope = topOverlay()
  const root: ParentNode = scope ?? document
  const active = document.activeElement as HTMLElement | null
  if (!active || active === document.body || !root.contains(active) || active === scope) {
    const target = initialTarget(scope)
    if (target && target !== scope) focusEl(target)
    return true
  }
  const from = box(active)
  const layer = fixedLayer(active)
  // The screen's own content first; more of it may only exist once scrolled
  // to (a virtualised list). Chrome pinned over the page (a bar, a notice)
  // is where an arrow goes when the content has nothing more that way.
  if (tryMove(from, active, root, dir, layer, true)) return true
  // From pinned chrome there is nothing to scroll into view: straight on to
  // whatever lies that way.
  if (layer) return tryMove(from, active, root, dir, layer)
  const horizontal = dir === 'left' || dir === 'right'
  const scroller = scrollParent(active, horizontal)
  if (!scroller) return tryMove(from, active, root, dir, layer)
  const before = horizontal ? scroller.scrollLeft : scroller.scrollTop
  const sign = dir === 'right' || dir === 'down' ? 1 : -1
  const step = sign * Math.round((horizontal ? scroller.clientWidth : scroller.clientHeight) * 0.6)
  if (horizontal) scroller.scrollLeft = before + step
  else scroller.scrollTop = before + step
  const moved = (horizontal ? scroller.scrollLeft : scroller.scrollTop) - before
  if (moved === 0) return tryMove(from, active, root, dir, layer)
  const shifted: Box = horizontal
    ? { ...from, left: from.left - moved, right: from.right - moved }
    : { ...from, top: from.top - moved, bottom: from.bottom - moved }
  window.setTimeout(() => {
    const still = document.activeElement === active && active.isConnected ? active : null
    // Fixed chrome did not move with the scroll: measure it from where the
    // origin is now, not from the shifted box.
    if (!tryMove(shifted, still, root, dir, layer, true) && still) tryMove(box(still), still, root, dir, layer)
  }, 60)
  return true
}

// ── Back ─────────────────────────────────────────────────────────────────

type TvHistoryState = { tvIdx?: number; tvOverlay?: number }
let idx = 0
let closingFromHistory = false
let sheetOnlyIdx = -1
let leaveWithSheet = false
let replacing = false
// When we stepped the history back ourselves and it has not landed yet (it is
// asynchronous): until then its state still counts the overlay that closed,
// and stepping again would close the sheet underneath as well.
let steppedAt = 0
const STEP_MS = 3000

function stepBack(entries: number) {
  steppedAt = Date.now()
  window.history.go(-entries)
}

function state(): TvHistoryState {
  const s = window.history.state as TvHistoryState | null
  return s && typeof s === 'object' ? s : {}
}

function closeOverlay(el: HTMLElement) {
  if (isTvLayer(el)) {
    ;(el as TvLayer).tvClose?.()
    return
  }
  if (el.hasAttribute('popover')) {
    ;(el as HTMLElement & { hidePopover?: () => void }).hidePopover?.()
    return
  }
  if (el.tagName === 'DIALOG') {
    // What the platform does for Escape: a cancellable `cancel`, then close.
    const cancel = new Event('cancel', { cancelable: true })
    el.dispatchEvent(cancel)
    if (!cancel.defaultPrevented) (el as HTMLDialogElement).close()
    return
  }
  // Plain-div dialogs and the account menu close on Escape (useModalA11y).
  const target = el.contains(document.activeElement) ? (document.activeElement as HTMLElement) : el
  synthesizing = true
  try {
    target.dispatchEvent(
      new KeyboardEvent('keydown', { key: 'Escape', code: 'Escape', keyCode: 27, which: 27, bubbles: true, cancelable: true } as KeyboardEventInit),
    )
  } finally {
    synthesizing = false
  }
}

type Host = {
  EmeraldTV?: { exit?: () => void }
  tizen?: { application?: { getCurrentApplication?: () => { exit?: () => void } } }
  webOS?: { platformBack?: () => void }
  PalmSystem?: { platformBack?: () => void }
}

/** Back at the root when no TV package is listening: hand the key to the
 *  platform (leave the app). A plain browser has nothing to exit to. */
function exitHost() {
  const host = window as unknown as Host
  try {
    const app = host.tizen?.application?.getCurrentApplication?.()
    if (app?.exit) return app.exit()
    if (host.webOS?.platformBack) return host.webOS.platformBack()
    if (host.PalmSystem?.platformBack) return host.PalmSystem.platformBack()
  } catch {
    /* host API refused */
  }
}

/** True when Back was handled here. False at the root: the event is then
 *  left untouched (not default-prevented), which is how a TV package
 *  (clients/shared/emerald-platform.js) knows to leave the app. */
function back(): boolean {
  const overlay = topOverlay()
  if (overlay) {
    if (overlays().length === 1 && sheetOnlyIdx === (state().tvIdx ?? idx) && sheetOnlyIdx > 0 && !isTvLayer(overlay)) leaveWithSheet = true
    closeOverlay(overlay)
    scheduleEnsure()
    return true
  }
  // Something in flight that Back should cancel (a channel being tuned).
  const cancel = new CustomEvent('eex:tv-cancel', { cancelable: true })
  if (!window.dispatchEvent(cancel)) return true
  const up = document.querySelector<HTMLElement>('[data-tv-back]')
  if (up && shown(up)) {
    up.click()
    return true
  }
  if ((state().tvIdx ?? idx) > 0) {
    window.history.back()
    return true
  }
  if (routeKey() !== 'home') {
    // A deep link with nothing behind it: Back lands on Home, in place.
    replacing = true
    window.location.replace('#/home')
    return true
  }
  if (!(window as unknown as Host).EmeraldTV) exitHost()
  return false
}

/** Each screen gets an index in history.state and each open overlay its own
 *  entry, so a host that implements Back as history.back() (a WebView's back
 *  button, a browser) closes the top overlay first, like the key does. */
function onHistoryMove() {
  const s = state()
  const ours = steppedAt > 0
  steppedAt = 0
  if (typeof s.tvIdx === 'number') {
    idx = s.tvIdx
    if (ours) {
      scheduleEnsure() // whatever opened or closed meanwhile is counted now
      return
    }
    const want = s.tvOverlay ?? 0
    const open = overlays()
    if (open.length > want) {
      closingFromHistory = true
      closeOverlay(open[open.length - 1])
    }
    return
  }
  // A fresh entry (a hash navigation): the next screen.
  if (replacing) replacing = false
  else idx += 1
  // `#/movies/7`: a screen opened only to show one title's sheet (from a
  // Home card, a search hit). Back from that sheet returns to where the
  // viewer came from, not to a screen they never asked for.
  sheetOnlyIdx = /^#\/[a-z]+\/.+/.test(window.location.hash) ? idx : -1
  window.history.replaceState({ ...s, tvIdx: idx }, '')
}

function syncOverlayHistory() {
  if (steppedAt && Date.now() - steppedAt < STEP_MS) return
  steppedAt = 0
  const s = state()
  if (typeof s.tvIdx !== 'number') return
  const have = s.tvOverlay ?? 0
  const open = overlays().length
  if (open > have) {
    for (let depth = have + 1; depth <= open; depth++) {
      window.history.pushState({ tvIdx: s.tvIdx, tvOverlay: depth }, '')
    }
  } else if (open < have) {
    if (closingFromHistory) {
      // history already moved; if more than one overlay went, catch up.
      closingFromHistory = false
      return
    }
    // (One step further when Back closed the sheet a screen was opened for.)
    stepBack(have - open + (leaveWithSheet && open === 0 ? 1 : 0))
    leaveWithSheet = false
    if (open === 0) sheetOnlyIdx = -1
    return
  }
  if (open === 0 && leaveWithSheet) {
    leaveWithSheet = false
    sheetOnlyIdx = -1
    stepBack(1)
  }
  closingFromHistory = false
}

// ── player ───────────────────────────────────────────────────────────────

function click(scope: ParentNode, selector: string): boolean {
  const el = scope.querySelector<HTMLElement>(selector)
  if (!el || (el as HTMLButtonElement).disabled) return false
  el.click()
  return true
}

function togglePlay(player: HTMLElement) {
  if (click(player, '.media-controls__button--primary')) return
  const video = player.querySelector('video')
  if (!video) return
  if (video.paused) void video.play().catch(() => undefined)
  else video.pause()
}

function seek(player: HTMLElement, forward: boolean) {
  if (click(player, forward ? '.media-controls [aria-label^="Forward"]' : '.media-controls [aria-label^="Back "]')) return
  const video = player.querySelector('video')
  if (video && isFinite(video.duration)) video.currentTime = Math.max(0, video.currentTime + (forward ? 30 : -10))
}

function mediaKey(k: RemoteKey): boolean {
  const player = document.querySelector<HTMLElement>(PLAYER_SEL)
  if (!player) return false
  const video = player.querySelector('video')
  switch (k) {
    case 'playpause':
      togglePlay(player)
      return true
    case 'play':
      if (video?.paused) togglePlay(player)
      return true
    case 'pause':
      if (video && !video.paused) togglePlay(player)
      return true
    case 'stop':
      closeOverlay(player)
      return true
    case 'forward':
    case 'rewind':
      seek(player, k === 'forward')
      return true
    case 'next':
      return click(player, '[aria-label="Next episode"]') || surf(1)
    case 'previous':
      return click(player, '[aria-label="Previous episode"]') || surf(-1)
    case 'channelup':
      return surf(1)
    case 'channeldown':
      return surf(-1)
    default:
      return false
  }
}

/** Channel up/down: the live player listens and tunes the neighbour. */
function surf(delta: number): boolean {
  window.dispatchEvent(new CustomEvent('eex:tv-channel', { detail: delta }))
  return true
}

// ── player chrome: shown on a key, gone after a few quiet seconds ────────

const IDLE_MS = 4000
let idleTimer = 0

/** The player whose chrome may fade: on top, with a picture that is playing. */
function fadingPlayer(): HTMLElement | null {
  const top = topOverlay()
  if (!top || !top.matches(PLAYER_SEL)) return null
  const video = top.querySelector('video')
  return video && !video.paused && !video.ended ? top : null
}

function sleep() {
  const player = fadingPlayer()
  if (!player) return
  document.documentElement.classList.add('tv-idle')
  // Nothing invisible keeps focus: the next Enter is play/pause.
  if (!player.hasAttribute('tabindex')) player.tabIndex = -1
  player.focus({ preventScroll: true })
}

/** Show the chrome and restart the countdown. True if it had been hidden. */
function wake(): boolean {
  const wasIdle = document.documentElement.classList.contains('tv-idle')
  if (wasIdle) document.documentElement.classList.remove('tv-idle')
  window.clearTimeout(idleTimer)
  idleTimer = window.setTimeout(sleep, IDLE_MS)
  return wasIdle
}

// ── keys ─────────────────────────────────────────────────────────────────

const DIRS: Partial<Record<RemoteKey, Direction>> = { up: 'up', down: 'down', left: 'left', right: 'right' }

function caretAtEdge(field: HTMLInputElement | HTMLTextAreaElement, dir: Direction): boolean {
  try {
    const start = field.selectionStart
    const end = field.selectionEnd
    if (start === null || end === null) return true
    return dir === 'left' ? start === 0 && end === 0 : start === field.value.length && end === field.value.length
  } catch {
    return true // number/email inputs expose no selection
  }
}

/** A handled key is finished: no default action, and no later handler, not
 *  even one on the same node (the player's own document-level Escape
 *  listener queries `:popover-open`, a selector Chromium < 114 rejects). */
function swallow(e: KeyboardEvent) {
  e.preventDefault()
  e.stopImmediatePropagation()
}

/** Letters from a real keyboard, or the one in a phone's remote app: they go
 *  into our on-screen keyboard's field, or into the highlighted text field. */
function typedOnKeyboard(e: KeyboardEvent): boolean {
  const printable = !!e.key && e.key.length === 1
  const layer = topOverlay()
  if (isTvLayer(layer) && layer.tvType) {
    if (!printable && !isBackspace(e)) return false
    swallow(e)
    layer.tvType(printable ? e.key : 'Backspace')
    return true
  }
  const active = document.activeElement
  if (!printable || !isTextField(active) || !active.hasAttribute('data-tv-parked')) return false
  unpark(active)
  return true // the browser inserts the letter
}

function unpark(field: HTMLInputElement | HTMLTextAreaElement) {
  field.readOnly = false
  field.removeAttribute('data-tv-parked')
}

function onKeyDown(e: KeyboardEvent) {
  if (synthesizing || e.ctrlKey || e.metaKey || e.altKey) return
  if (typedOnKeyboard(e)) return
  const k = remoteKey(e)
  if (!k) return
  userActed = true
  wake()
  let active = document.activeElement as HTMLElement | null
  const typing = isTextField(active) && !active.readOnly

  if (k === 'back') {
    if (typing && isBackspace(e)) return // editing with a real keyboard
    if (back()) swallow(e)
    return
  }

  const dir = DIRS[k]
  const scope = topOverlay()
  const player = scope && scope.matches(PLAYER_SEL) ? scope : null
  // A key can arrive before the focus pass has seen a player that just
  // opened; it must not land on the Close button the modal focused.
  if (player && enterPlayer(player)) active = document.activeElement as HTMLElement | null
  const immersive = !!player && !!player.querySelector('video') && (!active || active === player || active === document.body || active.tagName === 'VIDEO' || !player.contains(active))

  if (!dir && k !== 'enter') {
    if (mediaKey(k)) swallow(e)
    return
  }

  if (dir) {
    if (typing) {
      // Native text editing (platform keyboard or a real one): Left/Right
      // move the caret until it hits the end, Up/Down always leave.
      if ((dir === 'left' || dir === 'right') && !caretAtEdge(active as HTMLInputElement, dir)) return
    }
    if (player && immersive) {
      if (dir === 'left' || dir === 'right') {
        // VOD: MediaControls' own document handler seeks. Live has no seek.
        if (!player.querySelector('.media-controls')) swallow(e)
        return
      }
      swallow(e)
      const first = player.querySelector<HTMLElement>('.media-controls__button--primary') ?? controlsIn(player)[0]
      if (first) focusEl(first)
      return
    }
    if (active && active.tagName === 'INPUT' && (active as HTMLInputElement).type === 'range' && (dir === 'left' || dir === 'right')) {
      // The player's scrubber sits in the middle of the control bar: there
      // Left/Right walk the bar like on any other control (seeking is
      // Left/Right on the picture, or the skip buttons). Any other slider
      // keeps its native step.
      if (!(player && active.classList.contains('media-controls__scrubber'))) {
        e.stopPropagation()
        return
      }
    }
    swallow(e)
    const movedOn = move(dir)
    // Down off the bottom of the player's controls returns to the picture.
    if (!movedOn && player && dir === 'down') player.focus({ preventScroll: true })
    return
  }

  // Enter
  if (player && immersive) {
    swallow(e)
    togglePlay(player)
    return
  }
  if (pending || (routePending && !scope) || (scope && active === scope)) {
    // The neutral place a screen or sheet holds focus on while its content
    // is still arriving: OK does nothing there.
    swallow(e)
    return
  }
  if (!active || active === document.body) {
    swallow(e)
    ensureFocus()
    return
  }
  if (isTextField(active)) {
    if (nativeIme) return
    swallow(e)
    openOsk(active)
    ensureFocus()
    return
  }
  if (active.tagName === 'SELECT') {
    swallow(e)
    openPicker(active as HTMLSelectElement)
    ensureFocus()
    return
  }
  const tag = active.tagName
  const nativeEnter = tag === 'BUTTON' || tag === 'A' || tag === 'SUMMARY'
  if (!nativeEnter) {
    // Checkboxes, radios and ARIA widgets do not click on Enter by themselves.
    swallow(e)
    active.click()
  }
  // Buttons, links and <summary> activate natively on Enter.
}

let ensureTimer = 0
let userActed = false
const seenPlayers = new WeakSet<Element>()
const promptsSeen = new WeakSet<Element>()

// ── the opening highlight ────────────────────────────────────────────────
//
// A highlight the viewer can see never moves by itself. When a screen or a
// sheet opens, focus is parked on a neutral place (nothing focused on a
// screen, the sheet's own box in a sheet: no ring, OK does nothing, arrows
// work) until its content has arrived: no API call in flight and a short
// quiet after the last one. Explicit loading states get a longer bound than
// background traffic, so a slow first row can arrive before the highlight
// is placed once. From then on only the viewer moves it; if the
// control it is on goes away, the nearest sensible control takes over.
const SETTLE_MS = 1500
const LOADING_LIMIT_MS = 5000
const HOLD_MS = 200
const ROW_LOADING_SEL = [
  'main > .loading-pulse[role="status"]',
  'main .home-shelf__notice[role="status"]',
  'main p.iptv-tab__status[role="status"]',
].join(',')
type Pending = { key: string; since: number; lastLoading?: number; choice: HTMLElement | null; seen: boolean }
let pending: Pending | null = null
let scopeKey = ''
let routePending = false
let pollTimer = 0
let overlayCount = 0

function keyOf(scope: HTMLElement | null): string {
  if (!scope) return `r|${routeKey()}`
  // By name, so a <dialog> re-mounted as its data arrives is the same sheet.
  const name = scope.getAttribute('aria-label') ?? document.getElementById(scope.getAttribute('aria-labelledby') ?? '')?.textContent ?? ''
  return `o${overlays().length}|${scope.tagName}|${name}`
}

/** Take the highlight off whatever the app focused and hold it neutrally. */
function park(scope: HTMLElement | null) {
  const active = document.activeElement as HTMLElement | null
  if (scope) {
    if (active === scope) return
    // What the sheet itself chose to focus (Cancel in a confirm) is kept as
    // its preference for when the highlight is placed.
    if (pending && active && scope.contains(active) && isControl(active) && !isCloseButton(active)) pending.choice = active
    focusScope(scope)
  } else if (active && active !== document.body) {
    ownFocus = true
    try {
      active.blur()
    } finally {
      ownFocus = false
    }
  }
}

function beginPending(scope: HTMLElement | null) {
  pending = { key: keyOf(scope), since: Date.now(), choice: null, seen: !!scope }
  park(scope)
}

/** The screen's own first control: in <main>, not pinned chrome. */
function contentTarget(): HTMLElement | null {
  const main = document.querySelector('main')
  if (!main) return null
  const preferred = main.querySelector<HTMLElement>('[data-tv-autofocus]')
  if (preferred && shown(preferred)) return preferred
  const first = firstByPosition(main)
  return first && !fixedLayer(first) && !first.closest(NOTICE_SEL) ? first : null
}

/** Place the opening highlight if the scope is ready for it. True when
 *  there is nothing left to wait for. */
function resolvePending(scope: HTMLElement | null): boolean {
  if (!pending) return true
  const now = Date.now()
  // HOLD_MS: a scope asks for its data in an effect, a moment after it is
  // in the DOM; before that "nothing in flight" means nothing.
  // The bounded wait runs from when the viewer can see the screen, not from
  // when the app started loading its code.
  if (!scope && !pending.seen) {
    if (!controlsIn(document).length) return false
    pending.seen = true
    pending.since = now
  }
  const waited = now - pending.since
  // A page that says one of its rows is still loading is not quiet, however
  // long the gap between two requests: the row on its way may be the first.
  const loading = !scope && !!document.querySelector(ROW_LOADING_SEL)
  // A late chunk can start its first requests as its placeholder disappears.
  // Give those reads the normal settling window within the screen's hard limit.
  if (loading) pending.lastLoading = now
  const settled = now - (pending.lastLoading ?? pending.since) >= SETTLE_MS
  const ready = waited >= LOADING_LIMIT_MS ||
    (!loading && (settled || (waited >= HOLD_MS && apiQuiet(now, 250, pending.since))))
  let target: HTMLElement | null
  if (scope) {
    if (!ready) return false
    const choice = pending.choice
    target = primaryIn(scope) ?? (choice && choice.isConnected && scope.contains(choice) && shown(choice) ? choice : null) ?? initialTarget(scope)
    if (target === scope) target = null
  } else {
    // Where the viewer was on this screen is theirs: back there at once.
    const place = lastFocus.get(routeKey())
    target = place ? findPlace(place, document) : null
    if (!target) {
      if (!ready) return false
      // Quiet with nothing of the screen's own on it yet (its code is still
      // loading, or it is empty): wait out the bounded time before settling
      // for the chrome around it.
      target = contentTarget()
      if (!target && waited >= SETTLE_MS) target = initialTarget(null)
    }
  }
  if (!target) return false // nothing to highlight yet; stay neutral
  pending = null
  focusEl(target, false)
  return true
}

/** A player opens on the picture, not on its Close button: Enter is
 *  play/pause until the viewer moves onto the controls. True the first time
 *  a given player is seen. */
function enterPlayer(player: HTMLElement): boolean {
  if (seenPlayers.has(player)) return false
  if (!player.querySelector('video')) {
    // No picture yet: a question first (resume or start over, an error with
    // Retry). Its first answer takes focus, not the Close button.
    const choice = controlsIn(player).filter((el) => !el.classList.contains('iptv-player-modal__close'))[0]
    if (!choice || promptsSeen.has(choice)) return false
    promptsSeen.add(choice)
    focusEl(choice)
    return true
  }
  seenPlayers.add(player)
  if (!player.hasAttribute('tabindex')) player.tabIndex = -1
  player.focus({ preventScroll: true })
  return true
}

function settleFocus() {
  ensureSince = 0
  window.clearTimeout(pollTimer)
  dropOrphanLayers()
  // The page chrome sits out a playing picture (tv.css: html.tv-playing).
  document.documentElement.classList.toggle('tv-playing', !!document.querySelector(PLAYER_SEL))
  syncOverlayHistory()
  const scope = topOverlay()
  overlayCount = document.querySelectorAll(OVERLAY_SEL).length
  const key = keyOf(scope)
  if (scope && scope.matches(PLAYER_SEL)) {
    // A player has its own opening focus (the picture, or its question).
    scopeKey = key
    pending = null
    if (enterPlayer(scope)) return
  } else if (key !== scopeKey || (routePending && !scope)) {
    scopeKey = key
    if (scope) {
      // Our own keyboard and option list are complete the moment they open.
      if (isTvLayer(scope)) pending = null
      else beginPending(scope)
    } else if (routePending) {
      routePending = false
      beginPending(null)
    } else {
      pending = null // a sheet closed: focus goes back where it was
    }
  }
  if (pending) {
    if (pending.key !== key) pending = null
    else if (!resolvePending(scope)) {
      // Not ready: look again shortly (an answer landing changes nothing in
      // the DOM by itself), until the bounded wait is over.
      if (!pending.seen || Date.now() - pending.since < LOADING_LIMIT_MS + 400) pollTimer = window.setTimeout(settleFocus, 100)
      return
    } else return
  }
  ensureFocus()
}

let ensureSince = 0

/** Debounced on DOM changes, but never starved by a screen that keeps
 *  changing (a progress bar, a clock): it runs within 300ms regardless. */
function scheduleEnsure() {
  const now = Date.now()
  if (!ensureSince) ensureSince = now
  window.clearTimeout(ensureTimer)
  ensureTimer = window.setTimeout(settleFocus, now - ensureSince > 300 ? 0 : 90)
}

let installed = false

export function installRemote() {
  if (installed) return
  installed = true
  nativeIme = prefersNativeIme()
  registerPlatformKeys()

  const s = state()
  if (typeof s.tvIdx === 'number') idx = s.tvIdx
  else window.history.replaceState({ ...s, tvIdx: 0 }, '')
  window.addEventListener('popstate', onHistoryMove)
  window.addEventListener('hashchange', () => {
    if (typeof state().tvIdx !== 'number') onHistoryMove()
    routePending = true
    userActed = false
    dropOrphanLayers(true) // a keyboard or option list never outlives its screen
    // The button that was pressed to get here stops being the highlight now,
    // in answer to that press, not later when the new screen has rendered.
    if (!topOverlay()) park(null)
    scheduleEnsure()
  })

  // Capture on document, not window: a TV package's shim and its checks
  // listen on document/window too and must still see every key
  // (clients/README.md, "Join contract"); stopping propagation here only
  // keeps a handled key from the app's own handlers further down.
  document.addEventListener('keydown', onKeyDown, true)
  // Playback starting or resuming restarts the fade countdown; pausing
  // brings the chrome back and keeps it.
  for (const type of ['play', 'playing', 'pause', 'ended']) document.addEventListener(type, () => wake(), true)
  // A parked field becomes editable again the moment it loses focus, so a
  // pointer or a real keyboard is never locked out.
  document.addEventListener(
    'focusout',
    (e) => {
      const el = e.target as HTMLInputElement | null
      if (el && el.hasAttribute && el.hasAttribute('data-tv-parked') && !document.querySelector('[data-tv-layer]')) unpark(el)
    },
    true,
  )
  // While a scope is waiting for its content, focus the app sets by itself
  // (a dialog focusing its first control, an autofocus) is not shown.
  document.addEventListener(
    'focusin',
    (e) => {
      if (ownFocus) return
      const target = e.target as HTMLElement | null
      if (!target || target === document.body) return
      const scope = topOverlay()
      if (scope && scope.matches(PLAYER_SEL)) return
      if (scope && !isTvLayer(scope) && keyOf(scope) !== scopeKey) {
        settleFocus() // a sheet just opened and focused something itself
        return
      }
      if (routePending && !scope) {
        park(null) // the new screen's wait is about to begin
        return
      }
      if (!pending || keyOf(scope) !== pending.key) return
      if (scope ? target !== scope && scope.contains(target) : true) park(scope)
    },
    true,
  )
  const onPointer = () => {
    pending = null
    if (!topOverlay()) routePending = false
  }
  for (const type of ['pointerdown', 'mousedown']) document.addEventListener(type, onPointer, true)
  let screen = document.querySelector('main')
  new MutationObserver(() => {
    // Hosted pairing replaces the whole screen without changing the hash.
    // Give the new screen its own wait, even if pairing already had focus.
    if (!screen?.isConnected) {
      const next = document.querySelector('main')
      if (screen && next) {
        routePending = true
        userActed = false
      }
      if (next) screen = next
    }
    // A sheet appearing or going is acted on at once, not after the debounce.
    if (document.querySelectorAll(OVERLAY_SEL).length !== overlayCount) settleFocus()
    else scheduleEnsure()
  }).observe(document.body, {
    childList: true,
    subtree: true,
    attributes: true,
    attributeFilter: ['open', 'hidden', 'disabled'],
  })
  installPendingTracker()
  routePending = true
  scheduleEnsure()
}
