// Living-room (10-foot) mode switch.
//
// TV mode is opt-in and never changes the phone-first default:
//   - `?tv=1` turns it on and remembers the choice; `?tv=0` turns it off;
//   - a Tizen / webOS / Android TV / Fire TV user agent turns it on;
//   - the packaged TV build (VITE_TV_BUILD=1, `npm run build:tv`) is always on,
//     and so is any build a TV package loads (`__EMERALD_CONFIG__.tvMode`).
// When on, <html> carries the `tv` class: every TV style is scoped to it and
// the remote controller (./remote.ts) is installed.

import { packageConfig } from '../lib/api/base'

const STORAGE_KEY = 'eex.tv'

const TV_UA =
  /Tizen|Web0S|WebOS|NetCast|SMART-TV|SmartTV|Smart TV|Android TV|GoogleTV|Google TV|BRAVIA|AFT[A-Z0-9]{1,6}\b|CrKey|HbbTV|VIDAA|AppleTV|\bTV Safari\b/i

export type TvPlatform = 'tizen' | 'webos' | 'firetv' | 'androidtv' | 'web'

/** ponytail: exported for the node-env unit tests. */
export function isTvUserAgent(ua: string): boolean {
  return TV_UA.test(ua)
}

export function tvPlatform(ua: string = typeof navigator === 'undefined' ? '' : navigator.userAgent): TvPlatform {
  if (/Tizen/i.test(ua)) return 'tizen'
  if (/Web0S|WebOS|NetCast/i.test(ua)) return 'webos'
  if (/AFT[A-Z0-9]{1,6}\b/.test(ua)) return 'firetv'
  if (/Android TV|GoogleTV|Google TV|BRAVIA|CrKey/i.test(ua)) return 'androidtv'
  return 'web'
}

function read(key: string): string | null {
  try {
    return window.localStorage.getItem(key)
  } catch {
    return null
  }
}

function write(key: string, value: string | null) {
  try {
    if (value === null) window.localStorage.removeItem(key)
    else window.localStorage.setItem(key, value)
  } catch {
    /* storage unavailable (private mode, packaged app quota) */
  }
}

/** Decide TV mode from the build, the URL, the stored choice and the UA.
 *  ponytail: `search`, `ua` and `forced` are parameters for the unit tests. */
export function resolveTvMode(search: string, ua: string, forced: boolean): boolean {
  const param = new URLSearchParams(search).get('tv')
  if (param === '1' || param === 'true') {
    write(STORAGE_KEY, '1')
    return true
  }
  if (param === '0' || param === 'false') {
    write(STORAGE_KEY, '0')
    return false
  }
  if (forced) return true
  const stored = read(STORAGE_KEY)
  if (stored === '1') return true
  if (stored === '0') return false
  return isTvUserAgent(ua)
}

let active = false

export function isTvMode(): boolean {
  return active
}

/** Resolve the mode once at startup and mark <html>. */
export function initTvMode(): boolean {
  active = resolveTvMode(
    window.location.search,
    navigator.userAgent,
    import.meta.env.VITE_TV_BUILD === '1' || packageConfig().tvMode === true,
  )
  document.documentElement.classList.toggle('tv', active)
  return active
}

/** `?ime=native` (remembered) hands text entry to the platform keyboard
 *  instead of the built-in on-screen one. */
export function prefersNativeIme(): boolean {
  const param = new URLSearchParams(window.location.search).get('ime')
  if (param === 'native' || param === 'osk') write('eex.tv.ime', param)
  return read('eex.tv.ime') === 'native'
}

export const tvStorage = { read, write }
