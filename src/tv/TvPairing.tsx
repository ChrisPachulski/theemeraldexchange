import { useEffect, useEffectEvent, useRef, useState } from 'react'
import { apiBaseConfigured, apiUrl, serverCandidates, setRuntimeApiBase } from '../lib/api/base'
import { useAuth } from '../lib/auth'
import { AuthRequestTimeoutError, boundedAuthRequest } from '../lib/auth/request'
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
  | { kind: 'starting'; label: string }
  | { kind: 'code'; started: Started; pollNotice: string | null }
  | { kind: 'error'; message: string }
  | { kind: 'linked' }

const PLATFORM_NAMES = { tizen: 'Samsung TV', webos: 'LG TV', firetv: 'Fire TV', androidtv: 'Android TV', web: 'TV browser' }

const START_TIMEOUT_MS = 10_000
const POLL_TIMEOUT_MS = 10_000
const HEALTH_TIMEOUT_MS = 6_000
const START_RETRY_MS = 15_000
const START_RETRY_MAX_MS = 60_000
const POLL_RETRY_MAX_MS = 20_000

class HttpStatusError extends Error {
  readonly status: number
  readonly retryAfterMs: number | null

  constructor(status: number, message: string, retryAfterMs: number | null = null) {
    super(message)
    this.name = 'HttpStatusError'
    this.status = status
    this.retryAfterMs = retryAfterMs
  }
}

function parseRetryAfterMs(header: string | null): number | null {
  if (!header) return null
  const trimmed = header.trim()
  if (/^\d+$/.test(trimmed)) {
    const secs = Number(trimmed)
    return Number.isFinite(secs) && secs > 0 ? Math.max(1_000, Math.min(secs * 1000, START_RETRY_MAX_MS)) : null
  }
  const at = Date.parse(trimmed)
  if (!Number.isNaN(at)) {
    const delta = at - Date.now()
    return delta > 0 ? Math.max(1_000, Math.min(delta, START_RETRY_MAX_MS)) : null
  }
  return null
}

async function post<T>(path: string, body: unknown, signal: AbortSignal, timeoutMs: number): Promise<T> {
  return boundedAuthRequest(signal, timeoutMs, async (requestSignal) => {
    const res = await fetch(apiUrl(path), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal: requestSignal,
    })
    if (res.status === 429) {
      throw new HttpStatusError(
        429,
        'Too many attempts. Trying again shortly.',
        parseRetryAfterMs(res.headers.get('Retry-After')),
      )
    }
    if (!res.ok) throw new HttpStatusError(res.status, `The server answered ${res.status}.`)
    return (await res.json()) as T
  })
}

function parseStarted(raw: unknown): Started {
  if (!raw || typeof raw !== 'object') throw new Error('The server sent an unreadable response.')
  const r = raw as Record<string, unknown>
  if (typeof r.code !== 'string' || !r.code.trim() || typeof r.verify_url !== 'string' || !r.verify_url.trim()) {
    throw new Error('The server sent an incomplete link code.')
  }
  const expires_in = typeof r.expires_in === 'number' && Number.isFinite(r.expires_in) && r.expires_in > 0 ? r.expires_in : 600
  const interval = typeof r.interval === 'number' && Number.isFinite(r.interval) && r.interval > 0 ? r.interval : 5
  return { code: r.code, verify_url: r.verify_url, expires_in, interval }
}

function parsePoll(raw: unknown): Poll {
  if (!raw || typeof raw !== 'object') throw new Error('Unreadable poll response.')
  const r = raw as Record<string, unknown>
  if (r.status === 'pending') return { status: 'pending' }
  if (r.status === 'denied') return { status: 'denied', reason: typeof r.reason === 'string' ? r.reason : '' }
  if (r.status === 'authorized' && typeof r.token === 'string' && r.token.length > 0) {
    return { status: 'authorized', token: r.token }
  }
  throw new Error('Unexpected poll response.')
}

function startErrorMessage(err: unknown): string {
  if (err instanceof HttpStatusError) return err.message
  if (err instanceof AuthRequestTimeoutError) return 'The server took too long to answer.'
  if (err instanceof TypeError) return 'Couldn’t reach the server.'
  if (err instanceof SyntaxError) return 'The server sent an unreadable response.'
  return err instanceof Error && err.message ? err.message : 'Couldn’t reach the server.'
}

function pollErrorMessage(err: unknown): string {
  if (err instanceof HttpStatusError && err.status === 429) {
    return 'Too many attempts. Waiting a moment before checking again.'
  }
  if (err instanceof AuthRequestTimeoutError) {
    return 'The server is slow to answer. Still checking for approval.'
  }
  return 'Can’t reach the server right now. Checking again automatically.'
}

/** "WMKS7CYZ" -> "WMKS 7CYZ": two groups read aloud more easily. */
function spaced(code: string): string {
  return code.length === 8 ? `${code.slice(0, 4)} ${code.slice(4)}` : code
}

function displayUrl(url: string): string {
  return url.replace(/^https?:\/\//, '').replace(/\/#\/link\/.*$/, '/#/link')
}

/** True when something answers at `base`. The reply is opaque (the server
 *  owes a not-yet-paired page no CORS headers); only reachability matters. */
async function answers(base: string, signal: AbortSignal): Promise<boolean> {
  try {
    await boundedAuthRequest(signal, HEALTH_TIMEOUT_MS, (requestSignal) =>
      fetch(`${base}/api/health`, {
        mode: 'no-cors',
        credentials: 'omit',
        cache: 'no-store',
        signal: requestSignal,
      }),
    )
    return true
  } catch {
    return false
  }
}

function ServerSetup() {
  const [value, setValue] = useState('https://')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const probeAbortRef = useRef<AbortController | null>(null)
  const inputRef = useRef<HTMLInputElement | null>(null)

  useEffect(() => {
    return () => {
      probeAbortRef.current?.abort()
      probeAbortRef.current = null
    }
  }, [])

  const cancelProbe = () => {
    if (!probeAbortRef.current) return
    probeAbortRef.current.abort()
    probeAbortRef.current = null
    setBusy(false)
  }

  const save = async () => {
    if (probeAbortRef.current) return
    const trimmed = value.trim()
    const candidates = serverCandidates(value)
    if (candidates.length === 0) {
      setError('That is not a server address. Enter one like emerald.example.com or https://emerald.example.com.')
      inputRef.current?.focus()
      return
    }
    // An address typed with its scheme is taken as written; one without is
    // tried on https first, then (private networks only) on http.
    let chosen: string | null = candidates.length === 1 && /^https?:\/\//i.test(trimmed) ? candidates[0] : null
    if (!chosen) {
      const controller = new AbortController()
      probeAbortRef.current = controller
      setBusy(true)
      setError(null)
      try {
        for (const candidate of candidates) {
          if (controller.signal.aborted) return
          if (await answers(candidate, controller.signal)) {
            chosen = candidate
            break
          }
        }
      } finally {
        if (probeAbortRef.current === controller) {
          probeAbortRef.current = null
          if (!controller.signal.aborted) setBusy(false)
        }
      }
      if (controller.signal.aborted) return
    } else {
      setError(null)
    }
    if (!chosen) {
      setError(`Nothing answered at ${trimmed}. Check the address and that this TV is on the same network.`)
      inputRef.current?.focus()
      return
    }
    if (!setRuntimeApiBase(chosen)) {
      setError('This TV could not save the address.')
      inputRef.current?.focus()
      return
    }
    window.location.reload()
  }

  return (
    <main role="main" className="tv-pair" aria-labelledby="tv-pair-title" aria-busy={busy || undefined}>
      <p className="tv-pair__eyebrow">The Emerald Exchange</p>
      <h1 id="tv-pair-title" className="tv-pair__title">Where is your server?</h1>
      <p className="tv-pair__lead">Enter the address of your Emerald Exchange server.</p>
      <form
        className="tv-pair__server"
        noValidate
        onSubmit={(e) => {
          e.preventDefault()
          void save()
        }}
      >
        <input
          ref={inputRef}
          className="tv-pair__input"
          type="url"
          aria-label="Server address"
          aria-invalid={error ? true : undefined}
          aria-describedby={error ? 'tv-pair-server-error' : undefined}
          value={value}
          onChange={(e) => {
            cancelProbe()
            if (error) setError(null)
            setValue(e.target.value)
          }}
          data-tv-autofocus
        />
        <button type="submit" className="tv-pair__button" disabled={busy} aria-busy={busy || undefined}>
          {busy ? 'Connecting…' : 'Connect'}
        </button>
      </form>
      {error && (
        <p id="tv-pair-server-error" className="tv-pair__error" role="alert">
          {error}
        </p>
      )}
    </main>
  )
}

function LinkCode() {
  const { retrySession } = useAuth()
  const [phase, setPhase] = useState<Phase>({ kind: 'starting', label: 'Getting a link code' })
  const [attempt, setAttempt] = useState(0)
  const [signedOut] = useState(() => takeSignedOutNotice())
  const attemptAbort = useRef<AbortController | null>(null)
  const linkedRef = useRef(false)
  const startInFlightRef = useRef(false)
  const startFailuresRef = useRef(0)
  const restoreFocusRef = useRef(false)
  const actionRef = useRef<HTMLButtonElement | null>(null)

  const onLinked = useEffectEvent((token: string) => {
    if (linkedRef.current) return
    linkedRef.current = true
    storeDeviceToken(token)
    setPhase({ kind: 'linked' })
    // A packaged client skipped everything but pairing until now (it could
    // read nothing else): start over with the token in place.
    if (isPackagedClient()) window.location.reload()
    else void retrySession()
  })

  const requestNewCode = (label: string) => {
    if (linkedRef.current || startInFlightRef.current) return
    attemptAbort.current?.abort()
    startInFlightRef.current = true
    startFailuresRef.current = 0
    restoreFocusRef.current = true
    setPhase({ kind: 'starting', label })
    setAttempt((n) => n + 1)
  }

  useEffect(() => {
    if (phase.kind !== 'code' && phase.kind !== 'error') return
    const shouldFocus =
      restoreFocusRef.current ||
      (phase.kind === 'error' && (!document.activeElement || document.activeElement === document.body))
    restoreFocusRef.current = false
    if (shouldFocus) actionRef.current?.focus()
  }, [phase.kind])

  useEffect(() => {
    if (linkedRef.current) return
    let timer = 0
    let pollInFlight = false
    let waitingStartRetry = false
    let reconnectMayRetry = true
    let pollFailures = 0
    let pollNow: (() => void) | null = null
    const controller = new AbortController()
    attemptAbort.current = controller
    const platform = tvPlatform()
    const id = deviceId()
    startInFlightRef.current = true

    const triggerNextAttempt = (label: string, resetBackoff: boolean) => {
      if (controller.signal.aborted || linkedRef.current) return
      window.clearTimeout(timer)
      waitingStartRetry = false
      startInFlightRef.current = true
      if (resetBackoff) startFailuresRef.current = 0
      setPhase({ kind: 'starting', label })
      setAttempt((n) => n + 1)
    }

    const onOnline = () => {
      if (controller.signal.aborted || linkedRef.current || !reconnectMayRetry) return
      if (waitingStartRetry) {
        triggerNextAttempt('Getting a link code', true)
        return
      }
      if (pollNow && !pollInFlight && pollFailures > 0) {
        window.clearTimeout(timer)
        pollNow()
      }
    }
    window.addEventListener('online', onOnline)

    void (async () => {
      let started: Started
      try {
        const raw = await post<unknown>(
          '/api/auth/device/link/start',
          {
            device_id: id,
            device_name: PLATFORM_NAMES[platform],
            device_platform: platform,
          },
          controller.signal,
          START_TIMEOUT_MS,
        )
        if (controller.signal.aborted) return
        started = parseStarted(raw)
      } catch (err) {
        if (controller.signal.aborted) return
        startInFlightRef.current = false
        startFailuresRef.current += 1
        const backoffMs = Math.min(START_RETRY_MS * 2 ** (startFailuresRef.current - 1), START_RETRY_MAX_MS)
        const delayMs =
          err instanceof HttpStatusError && err.retryAfterMs !== null ? err.retryAfterMs : backoffMs
        setPhase({ kind: 'error', message: startErrorMessage(err) })
        waitingStartRetry = true
        reconnectMayRetry = !(err instanceof HttpStatusError && err.status === 429)
        timer = window.setTimeout(() => {
          if (controller.signal.aborted) return
          triggerNextAttempt('Getting a link code', false)
        }, delayMs)
        return
      }
      if (controller.signal.aborted) return
      startInFlightRef.current = false
      startFailuresRef.current = 0
      setPhase({ kind: 'code', started, pollNotice: null })

      const expiresAt = Date.now() + started.expires_in * 1000
      const intervalMs = Math.max(1, started.interval) * 1000

      const scheduleNextPoll = (delayMs: number) => {
        if (controller.signal.aborted || linkedRef.current) return
        const remainingMs = expiresAt - Date.now()
        if (remainingMs <= 0) {
          triggerNextAttempt('Getting a new link code', true)
          return
        }
        timer = window.setTimeout(() => void poll(), Math.min(delayMs, remainingMs))
      }

      const poll = async () => {
        if (controller.signal.aborted || linkedRef.current || pollInFlight) return
        if (Date.now() >= expiresAt) {
          triggerNextAttempt('Getting a new link code', true) // a fresh code, silently
          return
        }
        pollInFlight = true
        reconnectMayRetry = true
        let nextDelayMs = intervalMs
        try {
          const raw = await post<unknown>(
            '/api/auth/device/link/poll',
            { code: started.code, device_id: id },
            controller.signal,
            POLL_TIMEOUT_MS,
          )
          if (controller.signal.aborted) return
          const r = parsePoll(raw)
          if (r.status === 'authorized') {
            onLinked(r.token)
            return
          }
          if (r.status === 'denied') {
            triggerNextAttempt('Getting a new link code', true)
            return
          }
          if (pollFailures > 0) {
            pollFailures = 0
            setPhase({ kind: 'code', started, pollNotice: null })
          }
        } catch (err) {
          if (controller.signal.aborted) return
          pollFailures += 1
          const notice = pollErrorMessage(err)
          setPhase((prev) =>
            prev.kind === 'code' && prev.started.code === started.code && prev.pollNotice !== notice
              ? { ...prev, pollNotice: notice }
              : prev,
          )
          if (err instanceof HttpStatusError && err.status === 429) {
            reconnectMayRetry = false
            nextDelayMs = Math.max(intervalMs * 2, err.retryAfterMs ?? 10_000)
          } else if (pollFailures >= 3) {
            nextDelayMs = Math.max(intervalMs, Math.min(intervalMs * 2 ** (pollFailures - 2), POLL_RETRY_MAX_MS))
          }
        } finally {
          pollInFlight = false
        }
        scheduleNextPoll(nextDelayMs)
      }

      pollNow = () => {
        void poll()
      }
      scheduleNextPoll(intervalMs)
    })()

    return () => {
      controller.abort()
      startInFlightRef.current = false
      window.clearTimeout(timer)
      window.removeEventListener('online', onOnline)
    }
  }, [attempt])

  return (
    <main
      role="main"
      className="tv-pair"
      aria-labelledby="tv-pair-title"
      aria-busy={phase.kind === 'starting' || undefined}
    >
      <p className="tv-pair__eyebrow">The Emerald Exchange</p>
      <h1 id="tv-pair-title" className="tv-pair__title">Link this TV</h1>
      {signedOut && phase.kind !== 'linked' && (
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
          <p className="tv-pair__lead" role="status" aria-live="polite" aria-atomic="true">
            {phase.pollNotice ?? 'Waiting for approval. This screen updates by itself.'}
          </p>
          {/* The one control here, so the remote always has a visible
              highlight and something to do if the code went stale. */}
          <button
            ref={actionRef}
            type="button"
            className="tv-pair__button tv-pair__button--quiet"
            onClick={() => requestNewCode('Getting a new link code')}
            data-tv-autofocus
          >
            Get a new code
          </button>
        </>
      )}
      {phase.kind === 'starting' && (
        <p className="tv-pair__lead" role="status" aria-live="polite" aria-atomic="true">
          {phase.label}
        </p>
      )}
      {phase.kind === 'linked' && (
        <p className="tv-pair__lead" role="status" aria-live="polite" aria-atomic="true">
          Linked. Opening your library
        </p>
      )}
      {phase.kind === 'error' && (
        <>
          <p className="tv-pair__error" role="alert">{phase.message}</p>
          <button
            ref={actionRef}
            type="button"
            className="tv-pair__button"
            onClick={() => requestNewCode('Getting a link code')}
            data-tv-autofocus
          >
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
