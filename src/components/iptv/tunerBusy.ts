import { errorCode, type ApiError } from '../../lib/api/errors'
import { clockTime } from '../../lib/dvrText'

// The 503 `tuner_busy` body (docs/API.md, the live grant): who holds the
// tuners that could carry the channel. Never names a member.
export type TunerHolder = {
  purpose: 'live' | 'preview' | 'record'
  channel: number
  title: string | null
  sinceMs: number
  idle: boolean
}

export type TunerBusyPayload = {
  tunerCount: number
  holders: TunerHolder[]
  /** The device itself reported every tuner taken: something else uses it. */
  external: boolean
}

export function tunerBusyFromError(err: unknown): TunerBusyPayload | null {
  if (errorCode(err) !== 'tuner_busy') return null
  const d = ((err as ApiError).details ?? {}) as {
    devices?: { tunerCount?: number }[]
    holders?: TunerHolder[]
    external?: boolean
  }
  return {
    tunerCount: (d.devices ?? []).reduce((n, dev) => n + (dev.tunerCount ?? 0), 0),
    holders: d.holders ?? [],
    external: d.external === true,
  }
}

export function busyHeadline(p: TunerBusyPayload): string {
  if (p.tunerCount === 1) return 'The antenna tuner is in use'
  if (p.tunerCount === 2) return 'Both antenna tuners are in use'
  return p.tunerCount > 2 ? `All ${p.tunerCount} antenna tuners are in use` : 'All antenna tuners are in use'
}

export const holderChannel = (h: TunerHolder): string => h.title?.trim() || 'Another channel'

export function holderUse(h: TunerHolder): string {
  const since = `since ${clockTime(new Date(h.sinceMs).toISOString())}`
  if (h.purpose === 'record') return `Recording ${since}`
  if (h.purpose === 'preview') return 'Guide preview'
  return h.idle ? 'Paused or left open' : `Being watched ${since}`
}

/** What to do about it: freed by whoever is using it, or outside this app. */
export function busyAdvice(p: TunerBusyPayload): string {
  if (p.external || p.holders.length < p.tunerCount)
    return 'Another app or TV is using the tuner directly. Stop it there, then try again.'
  return 'Stop one of these to free a tuner, then try again.'
}

/** One line for the player's own cover. */
export function busySentence(p: TunerBusyPayload): string {
  const uses = p.holders.map((h) => `${holderChannel(h)} (${holderUse(h).toLowerCase()})`)
  return uses.length ? `${busyHeadline(p)}: ${uses.join(', ')}.` : `${busyHeadline(p)}. ${busyAdvice(p)}`
}
