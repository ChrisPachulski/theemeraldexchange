// Device-token auth for a paired TV.
//
// A TV pairs with a link code (./TvPairing.tsx) and receives a device-token
// Bearer instead of a session cookie: a packaged TV app is not same-origin
// with the API, and a TV browser cannot complete a provider sign-in. The
// token is kept in localStorage and attached to API calls by wrapping fetch
// once, so the ~70 existing call sites stay untouched.

import { apiUrl } from '../lib/api/base'
import { tvStorage } from './mode'

const TOKEN_KEY = 'eex.deviceToken'
const DEVICE_ID_KEY = 'eex.deviceId'

export function deviceToken(): string | null {
  return tvStorage.read(TOKEN_KEY)
}

export function storeDeviceToken(token: string | null) {
  tvStorage.write(TOKEN_KEY, token)
}

/** A stable random id for this TV; the link code is bound to it. */
export function deviceId(): string {
  const existing = tvStorage.read(DEVICE_ID_KEY)
  if (existing) return existing
  const bytes = new Uint8Array(16)
  window.crypto.getRandomValues(bytes)
  let id = ''
  for (let i = 0; i < bytes.length; i++) id += (bytes[i] + 0x100).toString(16).slice(1)
  tvStorage.write(DEVICE_ID_KEY, id)
  return id
}

function isApiUrl(url: string): boolean {
  try {
    const api = new URL(apiUrl('/api/'))
    const target = new URL(url, window.location.href)
    return target.origin === api.origin && target.pathname.indexOf('/api/') === 0
  } catch {
    return false
  }
}

let wrapped = false
let unwrapped: typeof window.fetch | null = null

/** fetch without the device token attached (the refused-or-unreachable probe). */
export function plainFetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
  return (unwrapped ?? window.fetch.bind(window))(input, init)
}

const TV_BUILD = import.meta.env.VITE_TV_BUILD === '1'

/** Attach `Authorization: Bearer <device token>` to API requests while a
 *  token is stored. A 401 on the session read means the device was revoked:
 *  the token is dropped so the pairing screen comes back.
 *
 *  Requests that carry the token, and every API request of the packaged TV
 *  build, are sent without cookies: the Bearer is the credential there, and
 *  a credentialed cross-origin request would need the server to name the
 *  app's (file:// = "null") origin in its CORS reply. */
export function installBearerFetch() {
  if (wrapped) return
  wrapped = true
  const original = window.fetch.bind(window)
  unwrapped = original
  window.fetch = (input: RequestInfo | URL, init?: RequestInit) => {
    const token = deviceToken()
    const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url
    if ((!token && !TV_BUILD) || !isApiUrl(url)) return original(input, init)
    const headers = new Headers(init?.headers ?? (typeof input === 'object' && 'headers' in input ? input.headers : undefined))
    if (token && !headers.has('Authorization')) headers.set('Authorization', `Bearer ${token}`)
    return original(input, { ...init, headers, credentials: 'omit' }).then((res) => {
      if (token && res.status === 401 && new URL(url, window.location.href).pathname === '/api/me') {
        storeDeviceToken(null)
        noteSignedOut()
      }
      return res
    })
  }
}

/** Sign-out on a paired TV: revoke this device's token on the server (the
 *  member's own-device endpoint marks the Bearer's device `is_current`), then
 *  forget it locally. Best effort: the local token goes either way, so the
 *  TV always returns to the pairing screen. */
export async function revokeThisDevice(): Promise<boolean> {
  let revoked = false
  try {
    if (deviceToken()) {
      const res = await fetch(apiUrl('/api/devices/self'))
      const body = res.ok ? ((await res.json()) as { devices?: Array<{ jti: string; is_current?: boolean }> }) : {}
      const current = body.devices?.find((d) => d.is_current)
      if (current) {
        const gone = await fetch(apiUrl(`/api/devices/self/${encodeURIComponent(current.jti)}`), { method: 'DELETE' })
        revoked = gone.ok
      }
    }
  } catch {
    /* offline: the token is still dropped below */
  }
  storeDeviceToken(null)
  return revoked
}

const NOTICE_KEY = 'eex.tv.signedOutNotice'

/** Remember to tell the viewer that this TV's access was withdrawn (its
 *  token was refused), so the pairing screen does not appear unexplained. */
export function noteSignedOut() {
  tvStorage.write(NOTICE_KEY, '1')
}

/** True once after access was withdrawn. */
export function takeSignedOutNotice(): boolean {
  const pending = tvStorage.read(NOTICE_KEY) === '1'
  if (pending) tvStorage.write(NOTICE_KEY, null)
  return pending
}
