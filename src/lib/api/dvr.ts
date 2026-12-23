// DVR client (crates/iptv/src/dvr, docs/API.md "/api/dvr"). Mounted only when
// /api/limits reports dvrEnabled; everything but reading and playing is
// admin-only server-side.
import { apiUrl } from './base'
import { errorCode, errorStatus, throwApiError } from './errors'
import type { StreamGrant } from './iptv'

/** A span of a recording that offers a Skip button (found by iptv's ad detector). */
export type RecordingMarker = { type: 'ad' | 'intro' | 'credits' | 'recap'; startSecs: number; endSecs: number }

type RawRecordingMarker = { marker_type: RecordingMarker['type']; start_ms: number; end_ms: number }

export type DvrRecording = {
  id: string
  channel_stream_id: number
  channel_name: string
  title: string
  start_utc: string
  stop_utc: string
  /** scheduled | recording | completed | failed | missed | cancelled */
  status: string
  file_path: string | null
  error: string | null
  created_at: string
  updated_at: string
  // Absent from servers that predate series rules.
  pad_start_secs?: number
  pad_stop_secs?: number
  extend_secs?: number
  priority?: number
  protected?: boolean
  rule_id?: string | null
  sub_title?: string | null
  season?: number | null
  episode?: number | null
  is_live?: boolean
  captured_secs?: number | null
  /** Seconds of the programme that are not on disk. */
  gap_secs?: number | null
  /** Completed, with more than a moment of the programme missing. */
  partial?: boolean
  gaps?: DvrGap[]
  /** Set while a pending recording has no tuner. */
  conflict?: DvrConflict | null
  /** How much padding gave way to another recording, and which one. */
  padding_trimmed_secs?: number
  padding_trimmed_by?: string | null
}

export type DvrGap = { start_utc: string; stop_utc: string; secs: number; reason: string }

export type DvrConflict = { lost_to: string | null; lost_to_title: string | null; reason: string }

/** What can be asked for on top of the programme itself; absent = the default. */
export type DvrTiming = { pad_start_secs?: number; pad_stop_secs?: number; priority?: number }

/** POST /api/dvr/recordings body: snake_case, like the server's NewRecordingInput. */
export type DvrScheduleInput = Pick<
  DvrRecording,
  'channel_stream_id' | 'channel_name' | 'title' | 'start_utc' | 'stop_utc'
> &
  DvrTiming

export const DEFAULT_PAD_START_SECS = 60
export const DEFAULT_PAD_STOP_SECS = 180
export const MAX_PRIORITY = 100

export type DvrRule = {
  id: string
  title: string
  series_id: string | null
  /** The channel it records from; with `any_channel`, the preferred one. */
  channel_stream_id: number | null
  channel_name: string | null
  any_channel: boolean
  new_only: boolean
  /** null keeps every episode. */
  keep_last: number | null
  priority: number
  pad_start_secs: number
  pad_stop_secs: number
  enabled: boolean
  scheduled: number
  recorded: number
}

export type DvrRuleOptions = Pick<
  DvrRule,
  'any_channel' | 'new_only' | 'keep_last' | 'priority' | 'pad_start_secs' | 'pad_stop_secs'
>

/** POST /rules/preview body. Padding and keep-last don't change which airings
 *  are taken, so they stay out of it (and out of the query key). */
export type DvrPreviewInput = Pick<DvrRule, 'title' | 'channel_stream_id' | 'any_channel' | 'new_only' | 'priority'> & {
  series_id?: string | null
}

export type DvrPreviewAiring = {
  channel_stream_id: number
  channel_name: string
  title: string | null
  sub_title: string | null
  season: number | null
  episode: number | null
  start_utc: string
  stop_utc: string
  would_record: boolean
  moved_to_repeat: boolean
  conflict: DvrConflict | null
}

export type DvrRuleCreated = { rule: DvrRule; recordings: DvrRecording[] }

async function call<T>(method: string, path: string, body?: unknown): Promise<T> {
  const res = await fetch(apiUrl(`/api/dvr${path}`), {
    method,
    credentials: 'include',
    ...(body === undefined ? {} : { headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }),
  })
  if (!res.ok) await throwApiError(res, `DVR ${path}`)
  return res.json() as Promise<T>
}

export const dvrApi = {
  list: async () => (await call<{ recordings: DvrRecording[] }>('GET', '/recordings')).recordings,
  schedule: async (input: DvrScheduleInput) =>
    (await call<{ recording: DvrRecording }>('POST', '/recordings', input)).recording,
  update: async (id: string, patch: DvrTiming) =>
    (await call<{ recording: DvrRecording }>('PATCH', `/recordings/${encodeURIComponent(id)}`, patch)).recording,
  remove: (id: string) => call<{ status: string }>('DELETE', `/recordings/${encodeURIComponent(id)}`),
  rules: async () => (await call<{ rules: DvrRule[] }>('GET', '/rules')).rules,
  previewRule: async (input: DvrPreviewInput) =>
    (await call<{ airings: DvrPreviewAiring[] }>('POST', '/rules/preview', input)).airings,
  /** "Record series" from a guide entry. The server reads the series from the
   *  guide row; one that just left the guide falls back to the title. */
  createRule: async (from: DvrScheduleInput, options: DvrRuleOptions): Promise<DvrRuleCreated> => {
    const channel = { channel_stream_id: from.channel_stream_id, channel_name: from.channel_name }
    try {
      return await call('POST', '/rules/from-programme', { ...options, ...channel, start_utc: from.start_utc })
    } catch (err) {
      if (errorCode(err) !== 'programme_not_found') throw err
      return call('POST', '/rules', { ...options, ...channel, title: from.title })
    }
  },
  updateRule: async (id: string, patch: Partial<DvrRuleOptions> & { enabled?: boolean }) =>
    (await call<{ rule: DvrRule }>('PATCH', `/rules/${encodeURIComponent(id)}`, patch)).rule,
  removeRule: (id: string) => call<{ status: string }>('DELETE', `/rules/${encodeURIComponent(id)}`),
  markers: async (id: string): Promise<RecordingMarker[]> =>
    (await call<{ items: RawRecordingMarker[] }>('GET', `/recordings/${encodeURIComponent(id)}/markers`)).items.map(
      (m) => ({ type: m.marker_type, startSecs: m.start_ms / 1000, endSecs: m.end_ms / 1000 }),
    ),
  // An antenna recording comes as HLS, encoded for this viewer. A provider's is
  // granted as progressive video/mp2t, but browsers can't play a raw .ts
  // natively, so it goes through the mpegts.js branch (finite, like catch-up).
  grant: async (id: string): Promise<StreamGrant> => {
    const g = await call<StreamGrant>('POST', `/recordings/${encodeURIComponent(id)}/grant`)
    return { ...g, url: g.url.startsWith('/') ? apiUrl(g.url) : g.url, delivery: g.delivery === 'hls' ? 'hls' : 'mpegts' }
  },
}

export const isPlayable = (r: DvrRecording): boolean => r.status === 'completed' && !!r.file_path

export const statusLabel = (status: string): string => status.charAt(0).toUpperCase() + status.slice(1)

/** The same channel/start/stop is already on the recorder. A cancelled row
 *  doesn't count: the server lets that window be scheduled again. */
export function isAlreadyScheduled(recordings: readonly DvrRecording[], input: DvrScheduleInput): boolean {
  return scheduledRecording(recordings, input) !== undefined
}

export function scheduledRecording(
  recordings: readonly DvrRecording[],
  input: DvrScheduleInput,
): DvrRecording | undefined {
  return recordings.find(
    (r) =>
      r.status !== 'cancelled' &&
      r.channel_stream_id === input.channel_stream_id &&
      r.start_utc === input.start_utc &&
      r.stop_utc === input.stop_utc,
  )
}

// Apple DvrStore.schedule / GuideScheduleActionState.message. The server
// reports an overlap as 400 channel_overlap; a 409 is the Apple contract's.
export function dvrScheduleError(err: unknown): string {
  const status = errorStatus(err)
  const code = errorCode(err)
  if (status === 409 || code === 'channel_overlap') return 'The recorder reported a scheduling conflict.'
  if (status === 401 || status === 403) return 'Only a household admin can schedule recordings.'
  if (status === 404) return 'DVR is not enabled on this server.'
  if (code === 'already_ended') return 'This programme has already ended.'
  if (status === 429) return TOO_MANY
  return 'Couldn’t schedule the recording. Try again.'
}

const TOO_MANY = 'Too many changes at once. Wait a minute, then try again.'

/** A rule or recording change that failed, in words the viewer can act on. */
export function dvrChangeError(err: unknown): string {
  const status = errorStatus(err)
  const code = errorCode(err)
  if (code === 'rule_exists') return 'There is already a series rule for this. Change it under Recordings, Series.'
  if (code === 'already_finished') return 'This recording has already finished.'
  if (status === 401 || status === 403) return 'Only a household admin can change recordings.'
  if (status === 404) return 'It is no longer on the schedule.'
  if (status === 429) return TOO_MANY
  return 'Couldn’t save the change. Try again.'
}

export function dvrPlayError(err: unknown): string {
  if (errorCode(err) === 'rating_blocked') return 'Your profile’s rating limit blocks recorded live TV.'
  if (errorStatus(err) === 404) return 'This recording isn’t ready to play yet.'
  if (errorCode(err) === 'recording_players_busy') return 'Two recordings are already being watched. Try again when one of them stops.'
  return 'Couldn’t start playback. Try again.'
}
