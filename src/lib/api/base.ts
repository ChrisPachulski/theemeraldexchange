// API base URL plumbing.
//
// Dev:  VITE_API_BASE_URL is empty. apiUrl() returns same-origin URLs;
//       Vite's /api/* proxy forwards them to the Hono backend.
// Prod: VITE_API_BASE_URL=https://api.theemeraldexchange.com. apiUrl()
//       returns absolute URLs to the backend, which sets cross-origin
//       cookies (SameSite=None; Secure) so credentialed fetches work.

//
// TV build (`npm run build:tv`, VITE_TV_BUILD=1): the bundle is loaded from a
//       packaged app or file://, so it is never same-origin with the API and
//       the address cannot be baked in. It is read at runtime, first match:
//       `window.__EMERALD_CONFIG__.apiBaseUrl` (set by a TV package's shim,
//       clients/README.md "Join contract"), `?api=<url>` (remembered), the
//       address saved on the pairing screen, then
//       `window.__EEX_CONFIG__.apiBase` from dist-tv/config.js.
//       Only the TV build honours the URL and storage sources: on the hosted
//       site a link must not be able to point the app at another server.

const RUNTIME_KEY = 'eex.apiBase'
const TV_BUILD = import.meta.env.VITE_TV_BUILD === '1'

/** ponytail: exported for the node-env unit tests. */
export function normalizeApiBase(raw: string | null | undefined): string | null {
  const value = (raw ?? '').trim().replace(/\/+$/, '')
  if (!/^https?:\/\/[^\s/]+/i.test(value)) return null
  return value
}

type PackageConfig = { apiBaseUrl?: string | null; tvMode?: boolean }

/** What a TV package (clients/shared/emerald-platform.js) injects before any
 *  bundle code: the join contract in clients/README.md. A page cannot set
 *  this from a link, so it is honoured by every build. */
export function packageConfig(): PackageConfig {
  if (typeof window === 'undefined') return {}
  return (window as unknown as { __EMERALD_CONFIG__?: PackageConfig }).__EMERALD_CONFIG__ ?? {}
}

function runtimeApiBase(): string {
  if (typeof window === 'undefined') return ''
  const packaged = normalizeApiBase(packageConfig().apiBaseUrl)
  if (packaged) return packaged
  if (!TV_BUILD) return ''
  try {
    const fromUrl = normalizeApiBase(new URLSearchParams(window.location.search).get('api'))
    if (fromUrl) window.localStorage.setItem(RUNTIME_KEY, fromUrl)
    const stored = normalizeApiBase(window.localStorage.getItem(RUNTIME_KEY))
    if (stored) return stored
  } catch {
    /* storage unavailable */
  }
  const injected = (window as unknown as { __EEX_CONFIG__?: { apiBase?: string } }).__EEX_CONFIG__?.apiBase
  return normalizeApiBase(injected) ?? ''
}

const API_BASE = runtimeApiBase() || (import.meta.env.VITE_API_BASE_URL ?? '').replace(/\/$/, '')

/** False when there is no API to talk to yet: a packaged TV app before its
 *  server address is set. Same-origin web pages are always configured. */
export function apiBaseConfigured(): boolean {
  return API_BASE !== '' || /^https?:$/.test(window.location.protocol)
}

/** Save the server address (TV build pairing screen). False if it is not a URL. */
export function setRuntimeApiBase(raw: string): boolean {
  const value = normalizeApiBase(raw)
  if (!value) return false
  // Inside a TV package the shim owns the address (its own storage key).
  const shim = (window as unknown as { EmeraldTV?: { setServerUrl?: (url: string) => string | null } }).EmeraldTV
  if (shim?.setServerUrl) return shim.setServerUrl(value) !== null
  try {
    window.localStorage.setItem(RUNTIME_KEY, value)
  } catch {
    return false
  }
  return true
}

export function apiUrl(
  path: string,
  params?: Record<string, string | number | boolean>,
): string {
  // An unconfigured packaged app has no usable origin; a placeholder keeps
  // URL building total (the pairing screen asks for the address first).
  const base = API_BASE || (apiBaseConfigured() ? window.location.origin : 'http://server.invalid')
  const url = new URL(path, base)
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      url.searchParams.set(k, String(v))
    }
  }
  return url.toString()
}
