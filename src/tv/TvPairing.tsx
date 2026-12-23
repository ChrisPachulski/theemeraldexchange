import { useEffect, useEffectEvent, useState } from 'react'
import { apiBaseConfigured, apiUrl, setRuntimeApiBase } from '../lib/api/base'
import { useAuth } from '../lib/auth'
import { deviceId, storeDeviceToken } from './deviceAuth'
import { tvPlatform } from './mode'
import { isPackagedClient, takeSignedOutNotice } from './packaged'

// The signed-out screen of TV mode: pairing by link code, no keyboard.
//
//   POST /api/auth/device/link/start  -> { code, verify_url, expires_in, interval }
//   POST /api/auth/device/link/poll   -> pending | denied | authorized { token }
//
// The TV shows the code and the address; a member who is signed in on a
// phone or computer opens the address (or Account -> Link a device) and
// approves. The next poll returns a device-token Bearer, stored for every
// later API call (./deviceAuth.ts). A code lives 10 minutes; an expired one
// is replaced without the viewer doing anything.

type Started = { code: string; verify_url: string; expires_in: number; interval: number }
type Poll =
  | { status: 'pending' }
  | { status: 'denied'; reason: string }
  | { status: 'authorized'; token: string }

type Phase =
  | { kind: 'starting' }
  | { kind: 'code'; started: Started }
  | { kind: 'error'; message: string }
  | { kind: 'linked' }

const PLATFORM_NAMES = { tizen: 'Samsung TV', webos: 'LG TV', firetv: 'Fire TV', androidtv: 'Android TV', web: 'TV browser' }

async function post<T>(path: string, body: unknown): Promise<T> {
  const res = await fetch(apiUrl(path), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  if (res.status === 429) throw new Error('Too many attempts. Trying again shortly.')
  if (!res.ok) throw new Error(`The server answered ${res.status}.`)
  return (await res.json()) as T
}

/** "WMKS7CYZ" -> "WMKS 7CYZ": two groups read aloud more easily. */
function spaced(code: string): string {
  return code.length === 8 ? `${code.slice(0, 4)} ${code.slice(4)}` : code
}

function displayUrl(url: string): string {
  return url.replace(/^https?:\/\//, '').replace(/\/#\/link\/.*$/, '/#/link')
}

function ServerSetup() {
  const [value, setValue] = useState('https://')
  const [error, setError] = useState<string | null>(null)
  const save = () => {
    if (!setRuntimeApiBase(value)) {
      setError('Enter the full address, starting with https://')
      return
    }
    window.location.reload()
  }
  return (
    <main role="main" className="tv-pair" aria-labelledby="tv-pair-title">
      <p className="tv-pair__eyebrow">The Emerald Exchange</p>
      <h1 id="tv-pair-title" className="tv-pair__title">Where is your server?</h1>
      <p className="tv-pair__lead">Enter the address of your Emerald Exchange server.</p>
      <form
        className="tv-pair__server"
        onSubmit={(e) => {
          e.preventDefault()
          save()
        }}
      >
        <input
          className="tv-pair__input"
          type="url"
          aria-label="Server address"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          data-tv-autofocus
        />
        <button type="submit" className="tv-pair__button">Connect</button>
      </form>
      {error && <p className="tv-pair__error" role="alert">{error}</p>}
    </main>
  )
}

function LinkCode() {
  const { retrySession } = useAuth()
  const [phase, setPhase] = useState<Phase>({ kind: 'starting' })
  const [attempt, setAttempt] = useState(0)
  const [signedOut] = useState(() => takeSignedOutNotice())
  const onLinked = useEffectEvent((token: string) => {
    storeDeviceToken(token)
    setPhase({ kind: 'linked' })
    // A packaged client skipped everything but pairing until now (it could
    // read nothing else): start over with the token in place.
    if (isPackagedClient()) window.location.reload()
    else void retrySession()
  })

  useEffect(() => {
    let cancelled = false
    let timer = 0
    const platform = tvPlatform()
    const id = deviceId()
    const restart = (delayMs: number) => {
      timer = window.setTimeout(() => {
        if (!cancelled) setAttempt((n) => n + 1)
      }, delayMs)
    }
    void (async () => {
      let started: Started
      try {
        started = await post<Started>('/api/auth/device/link/start', {
          device_id: id,
          device_name: PLATFORM_NAMES[platform],
          device_platform: platform,
        })
      } catch (err) {
        if (cancelled) return
        setPhase({ kind: 'error', message: err instanceof Error ? err.message : 'Couldn’t reach the server.' })
        restart(15_000)
        return
      }
      if (cancelled) return
      setPhase({ kind: 'code', started })
      const expiresAt = Date.now() + started.expires_in * 1000
      const intervalMs = Math.max(1, started.interval) * 1000
      const poll = async () => {
        if (cancelled) return
        if (Date.now() >= expiresAt) {
          setAttempt((n) => n + 1) // a fresh code, silently
          return
        }
        try {
          const r = await post<Poll>('/api/auth/device/link/poll', { code: started.code, device_id: id })
          if (cancelled) return
          if (r.status === 'authorized') {
            onLinked(r.token)
            return
          }
          if (r.status === 'denied') {
            setAttempt((n) => n + 1)
            return
          }
        } catch {
          /* a dropped poll is retried on the next tick */
        }
        timer = window.setTimeout(() => void poll(), intervalMs)
      }
      timer = window.setTimeout(() => void poll(), intervalMs)
    })()
    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
  }, [attempt])

  return (
    <main role="main" className="tv-pair" aria-labelledby="tv-pair-title">
      <p className="tv-pair__eyebrow">The Emerald Exchange</p>
      <h1 id="tv-pair-title" className="tv-pair__title">Link this TV</h1>
      {signedOut && (
        <p className="tv-pair__error" role="alert">This TV was signed out. Link it again to keep watching.</p>
      )}
      {phase.kind === 'code' && (
        <>
          <ol className="tv-pair__steps">
            <li>
              On your phone or computer, open
              <span className="tv-pair__url">{displayUrl(phase.started.verify_url)}</span>
            </li>
            <li>Sign in, then enter this code</li>
          </ol>
          <p className="tv-pair__code" aria-label={`Link code ${phase.started.code.split('').join(' ')}`} data-code={phase.started.code}>
            {spaced(phase.started.code)}
          </p>
          <p className="tv-pair__lead" role="status">Waiting for approval. This screen updates by itself.</p>
          {/* The one control here, so the remote always has a visible
              highlight and something to do if the code went stale. */}
          <button type="button" className="tv-pair__button tv-pair__button--quiet" onClick={() => setAttempt((n) => n + 1)} data-tv-autofocus>
            Get a new code
          </button>
        </>
      )}
      {phase.kind === 'starting' && <p className="tv-pair__lead" role="status">Getting a link code</p>}
      {phase.kind === 'linked' && <p className="tv-pair__lead" role="status">Linked. Opening your library</p>}
      {phase.kind === 'error' && (
        <>
          <p className="tv-pair__error" role="alert">{phase.message}</p>
          <button type="button" className="tv-pair__button" onClick={() => setAttempt((n) => n + 1)} data-tv-autofocus>
            Try again
          </button>
        </>
      )}
    </main>
  )
}

export function TvPairing() {
  return apiBaseConfigured() ? <LinkCode /> : <ServerSetup />
}

export default TvPairing
