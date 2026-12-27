import { apiUrl } from './api/base'

export type SubtitleCoverage = {
  files: number
  image_only: number
  prepared: number
  with_full_track: number
  failed: number
}

export type SubtitleScheduleMode = 'off' | 'inherit' | 'window'

export type SubtitleSchedule = {
  mode: SubtitleScheduleMode
  window: string | null
  timezone: string
  available: boolean
}

export type SubtitleScheduleUpdate =
  | { mode: 'off' }
  | { mode: 'inherit' }
  | { mode: 'window'; window: string }

export type SubtitleWindowDraft = {
  startTime: string
  endTime: string
}

export type SubtitleWindowValidation =
  | { ok: true; window: string; crossesMidnight: boolean }
  | { ok: false; error: string }

export type SubtitleEnvDraft = {
  startTime: string
  endTime: string
  ocrThreads: number
  cacheMaxMb: number
}

export type SubtitleEnvResult =
  | { ok: true; lines: string; crossesMidnight: boolean }
  | { ok: false; error: string }

const TIME_PATTERN = /^(?:[01]\d|2[0-3]):[0-5]\d$/
const WINDOW_PATTERN = /^((?:[01]\d|2[0-3]):[0-5]\d)-((?:[01]\d|2[0-3]):[0-5]\d)$/

const UNAVAILABLE_MESSAGE = 'Subtitle status is unavailable right now.'
const AUTH_ERROR_MESSAGE = 'Admin sign-in is required to read subtitle status.'
const SCHEDULE_UNAVAILABLE_MESSAGE = 'Subtitle schedule is unavailable right now.'
const SCHEDULE_AUTH_ERROR_MESSAGE = 'Admin sign-in is required to manage the subtitle schedule.'
const SCHEDULE_INVALID_MESSAGE = 'Server returned an invalid subtitle schedule.'
const SCHEDULE_MISMATCH_MESSAGE = 'Server returned a different subtitle schedule than requested.'
const SCHEDULE_SAVE_FAILED_MESSAGE = 'Could not save the subtitle schedule right now.'
const SCHEDULE_REJECTED_MESSAGE = 'The server rejected that schedule. Check the start and end times and try again.'

export const DEFAULT_WINDOW_DRAFT: SubtitleWindowDraft = {
  startTime: '01:00',
  endTime: '07:00',
}

export const DEFAULT_ENV_DRAFT: SubtitleEnvDraft = {
  ...DEFAULT_WINDOW_DRAFT,
  ocrThreads: 1,
  cacheMaxMb: 4096,
}

export const OCR_WORKER_OPTIONS = [
  { value: 1, label: '1 worker' },
  { value: 2, label: '2 workers' },
] as const

export const CACHE_PRESET_OPTIONS = [
  { value: 1024, label: '1 GB (1024 MB)' },
  { value: 2048, label: '2 GB (2048 MB)' },
  { value: 4096, label: '4 GB (4096 MB)' },
  { value: 8192, label: '8 GB (8192 MB)' },
] as const

const ALLOWED_WORKERS = new Set<number>(OCR_WORKER_OPTIONS.map((o) => o.value))
const ALLOWED_CACHE_MB = new Set<number>(CACHE_PRESET_OPTIONS.map((o) => o.value))
const ALLOWED_MODES = new Set<string>(['off', 'inherit', 'window'])

export function parseSubtitleWindow(
  raw: unknown,
): { startTime: string; endTime: string; window: string; crossesMidnight: boolean } | null {
  if (typeof raw !== 'string') return null
  const match = WINDOW_PATTERN.exec(raw)
  if (!match) return null
  const startTime = match[1]
  const endTime = match[2]
  if (startTime === endTime) return null
  return {
    startTime,
    endTime,
    window: `${startTime}-${endTime}`,
    crossesMidnight: startTime > endTime,
  }
}

export function validateSubtitleWindow(startTime: string, endTime: string): SubtitleWindowValidation {
  if (!TIME_PATTERN.test(startTime) || !TIME_PATTERN.test(endTime)) {
    return { ok: false, error: 'Choose valid start and end times.' }
  }
  if (startTime === endTime) {
    return { ok: false, error: 'Start and end times must be different.' }
  }
  return {
    ok: true,
    window: `${startTime}-${endTime}`,
    crossesMidnight: startTime > endTime,
  }
}

export function buildSubtitleEnvConfig(draft: SubtitleEnvDraft): SubtitleEnvResult {
  const windowCheck = validateSubtitleWindow(draft.startTime, draft.endTime)
  if (!windowCheck.ok) {
    return windowCheck
  }
  if (!ALLOWED_WORKERS.has(draft.ocrThreads)) {
    return { ok: false, error: 'Choose 1 or 2 OCR workers.' }
  }
  if (!ALLOWED_CACHE_MB.has(draft.cacheMaxMb)) {
    return { ok: false, error: 'Choose one of the preset cache limits.' }
  }
  return {
    ok: true,
    lines: [
      `MEDIA_SUBTITLE_WINDOW=${windowCheck.window}`,
      `TRANSCODER_OCR_THREADS=${draft.ocrThreads}`,
      `TRANSCODER_SUBCACHE_MAX_MB=${draft.cacheMaxMb}`,
    ].join('\n'),
    crossesMidnight: windowCheck.crossesMidnight,
  }
}

const nonNegativeInt = (value: unknown): number | null =>
  typeof value === 'number' && Number.isInteger(value) && value >= 0 ? value : null

export function parseCoverage(raw: unknown): SubtitleCoverage | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const r = raw as Record<string, unknown>
  const files = nonNegativeInt(r.files)
  const image_only = nonNegativeInt(r.image_only)
  const prepared = nonNegativeInt(r.prepared)
  const with_full_track = nonNegativeInt(r.with_full_track)
  const failed = nonNegativeInt(r.failed)
  if (files === null || image_only === null || prepared === null || with_full_track === null || failed === null) {
    return null
  }
  return { files, image_only, prepared, with_full_track, failed }
}

export function parseSubtitleSchedule(raw: unknown): SubtitleSchedule | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const r = raw as Record<string, unknown>
  if (typeof r.mode !== 'string' || !ALLOWED_MODES.has(r.mode)) return null
  if (typeof r.available !== 'boolean') return null
  if (typeof r.timezone !== 'string') return null
  const timezone = r.timezone.trim()
  if (!timezone) return null

  const mode = r.mode as SubtitleScheduleMode
  let window: string | null
  if (r.window === null) {
    if (mode === 'window') return null
    window = null
  } else {
    const parsedWindow = parseSubtitleWindow(r.window)
    if (!parsedWindow) return null
    if (mode === 'off') return null
    window = parsedWindow.window
  }

  return { mode, window, timezone, available: r.available }
}

export function scheduleMatchesUpdate(
  schedule: SubtitleSchedule,
  update: SubtitleScheduleUpdate,
): boolean {
  if (schedule.mode !== update.mode) return false
  if (update.mode === 'window') return schedule.window === update.window
  return true
}

export async function fetchSubtitleCoverage(signal?: AbortSignal): Promise<SubtitleCoverage> {
  let response: Response
  try {
    response = await fetch(apiUrl('/api/media/subtitles/coverage'), { credentials: 'include', signal })
  } catch {
    throw new Error(UNAVAILABLE_MESSAGE)
  }
  if (response.status === 401 || response.status === 403) throw new Error(AUTH_ERROR_MESSAGE)
  if (!response.ok) throw new Error(UNAVAILABLE_MESSAGE)
  let body: unknown
  try {
    body = await response.json()
  } catch {
    throw new Error(UNAVAILABLE_MESSAGE)
  }
  const parsed = parseCoverage(body)
  if (!parsed) throw new Error(UNAVAILABLE_MESSAGE)
  return parsed
}

export async function fetchSubtitleSchedule(signal?: AbortSignal): Promise<SubtitleSchedule> {
  let response: Response
  try {
    response = await fetch(apiUrl('/api/media/subtitles/schedule'), { credentials: 'include', signal })
  } catch {
    throw new Error(SCHEDULE_UNAVAILABLE_MESSAGE)
  }
  if (response.status === 401 || response.status === 403) throw new Error(SCHEDULE_AUTH_ERROR_MESSAGE)
  if (!response.ok) throw new Error(SCHEDULE_UNAVAILABLE_MESSAGE)
  let body: unknown
  try {
    body = await response.json()
  } catch {
    throw new Error(SCHEDULE_INVALID_MESSAGE)
  }
  const parsed = parseSubtitleSchedule(body)
  if (!parsed) throw new Error(SCHEDULE_INVALID_MESSAGE)
  return parsed
}

export async function saveSubtitleSchedule(
  update: SubtitleScheduleUpdate,
  signal?: AbortSignal,
): Promise<SubtitleSchedule> {
  let payload: SubtitleScheduleUpdate
  if (update.mode === 'off') {
    payload = { mode: 'off' }
  } else if (update.mode === 'inherit') {
    payload = { mode: 'inherit' }
  } else {
    const parsedWindow = parseSubtitleWindow(update.window)
    if (!parsedWindow) throw new Error('Choose valid start and end times.')
    payload = { mode: 'window', window: parsedWindow.window }
  }

  let response: Response
  try {
    response = await fetch(apiUrl('/api/media/subtitles/schedule'), {
      method: 'PUT',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal,
    })
  } catch {
    throw new Error(SCHEDULE_SAVE_FAILED_MESSAGE)
  }
  if (response.status === 401 || response.status === 403) throw new Error(SCHEDULE_AUTH_ERROR_MESSAGE)
  if (response.status === 400) throw new Error(SCHEDULE_REJECTED_MESSAGE)
  if (!response.ok) throw new Error(SCHEDULE_SAVE_FAILED_MESSAGE)
  let body: unknown
  try {
    body = await response.json()
  } catch {
    throw new Error(SCHEDULE_INVALID_MESSAGE)
  }
  const parsed = parseSubtitleSchedule(body)
  if (!parsed) throw new Error(SCHEDULE_INVALID_MESSAGE)
  if (!scheduleMatchesUpdate(parsed, payload)) throw new Error(SCHEDULE_MISMATCH_MESSAGE)
  return parsed
}
