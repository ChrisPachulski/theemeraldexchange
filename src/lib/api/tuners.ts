// Network tuners (antenna TV): the admin routes under /api/iptv/tuners
// (docs/API.md). Every one of them is admin-only server-side.
import { errorCode, errorStatus } from './errors'
import { del, get, post } from './iptv'

export type TunerStatus = {
  /** "tuner0" */
  resource: string
  /** The guide number it is tuned to; null when idle. */
  channel: string | null
  name: string | null
  signalStrength: number | null
  signalQuality: number | null
  inUse: boolean
}

export type TunerDevice = {
  deviceId: string
  name: string | null
  model: string | null
  tunerCount: number
  channels: number
  enabledChannels: number
  /** Lineup entries left out because they are encrypted. */
  skippedProtected: number
  online: boolean
  tuners: TunerStatus[]
}

export type TunerList = {
  devices: TunerDevice[]
  /** Whether the server was set up for antenna TV at all. */
  enabled: boolean
  /** Whether the server searches the network by itself. */
  discover: boolean
}

export type ScanStatus = {
  inProgress: boolean
  possible: boolean
  /** Percent, while scanning. */
  progress: number | null
  /** Channels found so far, while scanning. */
  found: number | null
  source: string | null
  sourceList: string[]
}

export type TunerChannel = {
  streamId: number
  guideNumber: string
  name: string
  hd: boolean
  atsc3: boolean
  enabled: boolean
}

export type TunerLineup = { channels: TunerChannel[]; skippedProtected: number }

const device = (id: string) => `/tuners/${encodeURIComponent(id)}`

// A discovery pass or a first lineup import waits on devices that may not answer.
const SLOW = { timeoutMs: 60_000 }

export const tunersApi = {
  list: () => get<TunerList>('/tuners'),
  add: (host: string) => post<TunerDevice>('/tuners', { host }, SLOW),
  /** Forget a tuner and its channels, until someone adds it again. */
  remove: (id: string) => del(device(id)),
  /** `found`: ids of the devices that answered this pass. */
  discover: () => post<TunerList & { found: string[] }>('/tuners/discover', undefined, SLOW),
  scanStatus: (id: string) => get<ScanStatus>(`${device(id)}/scan`),
  startScan: (id: string, source?: string) => post<ScanStatus>(`${device(id)}/scan`, source ? { source } : {}),
  lineup: (id: string) => get<TunerLineup>(`${device(id)}/lineup`),
  refreshLineup: (id: string) => post<TunerLineup>(`${device(id)}/lineup`, undefined, SLOW),
  setChannel: (id: string, streamId: number, enabled: boolean) =>
    post<{ ok: boolean }>(`${device(id)}/channels/${streamId}`, { enabled }, undefined, 'PUT'),
}

export function tunerError(err: unknown): string {
  switch (errorCode(err)) {
    case 'bad_host':
      return 'That isn’t an address. Enter the tuner’s name or number on your network.'
    case 'tuner_unreachable':
      return 'Nothing answered at that address. Check that the tuner is on and on the same network.'
    case 'not_a_tuner':
      return 'Something answered, but it isn’t an antenna tuner.'
    case 'tuner_in_use':
      return 'The tuner is busy. Stop live TV and recordings on it, then try again.'
    case 'tuner_configured':
      return 'This tuner is set in the server’s own settings. Take it out there first.'
    case 'scan_not_possible':
      return 'This tuner can’t scan for channels right now.'
    case 'unknown_device':
    case 'unknown_channel':
      return 'The server no longer knows this tuner or channel. Choose Find tuners.'
  }
  if (errorStatus(err) === 403) return 'Only a household admin can set up tuners.'
  return 'That didn’t work. Try again.'
}
