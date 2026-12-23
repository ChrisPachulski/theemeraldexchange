// Is casting set up for this deployment? One value decides: the application id
// Google issues for the receiver page (clients/chromecast/README.md). It is not
// a secret. First match, as for the telemetry DSN (src/lib/telemetry.ts):
//   1. window.__EXCHANGE_CONFIG__.castAppId  (set by the host page at runtime)
//   2. VITE_CAST_APP_ID                      (build time)
// Without one nothing of Google's is loaded and no Cast control exists. Never
// in TV mode: a television is what people cast to.
import { isTvMode } from '../../tv/mode'

const APP_ID = /^[0-9A-F]{8}$/

export function castAppId(): string | null {
  if (typeof window === 'undefined' || isTvMode()) return null
  const id = (window.__EXCHANGE_CONFIG__?.castAppId || import.meta.env.VITE_CAST_APP_ID || '').trim().toUpperCase()
  return APP_ID.test(id) ? id : null
}
