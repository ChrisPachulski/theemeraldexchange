// The packaged TV client: the TV build running on an origin that is not the
// server's (file:// in a Tizen/webOS package, appassets in the Android TV
// WebView). The gateway treats such origins narrowly (crates/auth: packaged
// origins). From them only these are accepted AND readable by the page:
//
//   - POST /api/auth/device/link/start and /poll, without a cookie;
//   - cookie-free requests with a LIVE device token in Authorization,
//   - successful cookie-free GET/HEAD on designated stream routes with ?t=.
//
// Other replies (including an expired token's 401) lack the packaged
// CORS headers, so the page sees a network
// error, not a status. The rules below follow from that. None of them apply
// to the hosted site or to TV mode served from the server's own origin.

import { apiUrl, packageConfig } from '../lib/api/base'
import { deviceId, deviceToken, noteSignedOut, plainFetch, storeDeviceToken, takeSignedOutNotice } from './deviceAuth'
import { isTvMode } from './mode'

function apiOrigin(): string | null {
  try {
    return new URL(apiUrl('/api/')).origin
  } catch {
    return null
  }
}

const TV_BUILD = import.meta.env.VITE_TV_BUILD === '1'

/** A packaged app (the TV build, or a build a TV package loads) talking to a
 *  server on another origin. The hosted site in a TV's browser is not one,
 *  though its API may be on another origin too: that origin is allow-listed,
 *  and a session cookie signs its viewers in. */
export function isPackagedClient(): boolean {
  if (typeof window === 'undefined' || !isTvMode()) return false
  if (!TV_BUILD && packageConfig().tvMode !== true) return false
  const origin = apiOrigin()
  return origin !== null && origin !== window.location.origin
}

/** No token on a packaged client: nothing but pairing can be read, so the
 *  app goes straight there and asks the server nothing else first. */
export function packagedSignedOut(): boolean {
  return isPackagedClient() && !deviceToken()
}

/** The Authorization value for a media request (playlist, segment, key,
 *  subtitle) the page makes itself, or null. Only on a packaged client, and
 *  only for the configured server: the token never goes to another origin. */
export function mediaAuthorization(url: string): string | null {
  if (!isPackagedClient()) return null
  const token = deviceToken()
  if (!token) return null
  try {
    const target = new URL(url, window.location.href)
    if (target.origin !== apiOrigin() || target.pathname.indexOf('/api/') !== 0) return null
  } catch {
    return null
  }
  return `Bearer ${token}`
}

/** The session read failed as a network error while a token is stored. A
 *  refused token and an unreachable server look the same from here, so ask
 *  the one endpoint that always answers a packaged origin: link/poll, with a
 *  code that cannot exist. Any readable reply (it is "denied: unknown_code",
 *  or a 429) means the server is up, so it was the token that was refused. */
export async function tokenWasRefused(signal?: AbortSignal): Promise<boolean> {
  try {
    await plainFetch(apiUrl('/api/auth/device/link/poll'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      credentials: 'omit',
      body: JSON.stringify({ code: 'ZZZZZZZZ', device_id: deviceId() }),
      signal,
    })
    return true
  } catch {
    return false
  }
}

/** Forget a refused token and remember to tell the viewer why the pairing
 *  screen is back. */
export function forgetRefusedToken() {
  storeDeviceToken(null)
  noteSignedOut()
}

export { takeSignedOutNotice }
