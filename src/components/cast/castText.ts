import type { CastSnapshot } from '../../lib/cast/castController'
import type { CastTracks } from '../../lib/cast/castSender'

/** One line saying what the device is doing (a live region: no clock in it). */
export function castStatus(s: CastSnapshot): string {
  const tv = s.device ?? 'your TV'
  switch (s.phase) {
    case 'connecting':
      return 'Connecting…'
    case 'loading':
      return `Starting on ${tv}…`
    case 'playing':
      return s.buffering ? `Buffering on ${tv}…` : `${s.paused ? 'Paused' : 'Playing'} on ${tv}`
    case 'error':
      return `Couldn’t play on ${tv}`
    case 'lost':
      return `${tv} stopped casting`
    case 'idle':
      if (!s.title) return `Connected to ${tv}`
      return `${s.finished ? 'Finished' : 'Stopped'} on ${tv}`
    default:
      return ''
  }
}

/** "French", "English (Commentary)", or "Track 2" when the file says nothing. */
export function trackLabel(track: CastTracks['audio'][number], index: number): string {
  let language: string | null = null
  try {
    if (track.language && track.language !== 'und') language = new Intl.DisplayNames(undefined, { type: 'language' }).of(track.language) ?? null
  } catch {
    language = track.language
  }
  const named = track.name && track.name !== track.language ? track.name : null
  if (language && named && !named.toLowerCase().includes(language.toLowerCase())) return `${language} (${named})`
  return named ?? language ?? `Track ${index + 1}`
}
