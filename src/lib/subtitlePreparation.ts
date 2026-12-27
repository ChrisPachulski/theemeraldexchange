import { apiUrl } from './api/base'

export type SubtitleCoverage = {
  files: number
  image_only: number
  prepared: number
  with_full_track: number
  failed: number
}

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
const UNAVAILABLE_MESSAGE = 'Subtitle status is unavailable right now.'
const AUTH_ERROR_MESSAGE = 'Admin sign-in is required to read subtitle status.'

export const DEFAULT_ENV_DRAFT: SubtitleEnvDraft = {
  startTime: '01:00',
  endTime: '07:00',
  ocrThreads: 1,
  cacheMaxMb: 4096,
}

export const TIME_OPTIONS: ReadonlyArray<{ value: string; label: string }> = Array.from(
  { length: 48 },
  (_, i) => {
    const value = `${String(Math.floor(i / 2)).padStart(2, '0')}:${i % 2 === 0 ? '00' : '30'}`
    return { value, label: value }
  },
)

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

export function buildSubtitleEnvConfig(draft: SubtitleEnvDraft): SubtitleEnvResult {
  if (!TIME_PATTERN.test(draft.startTime) || !TIME_PATTERN.test(draft.endTime)) {
    return { ok: false, error: 'Choose valid start and end times.' }
  }
  if (draft.startTime === draft.endTime) {
    return { ok: false, error: 'Start and end times must be different.' }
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
      `MEDIA_SUBTITLE_WINDOW=${draft.startTime}-${draft.endTime}`,
      `TRANSCODER_OCR_THREADS=${draft.ocrThreads}`,
      `TRANSCODER_SUBCACHE_MAX_MB=${draft.cacheMaxMb}`,
    ].join('\n'),
    crossesMidnight: draft.startTime > draft.endTime,
  }
}

const nonNegativeInt = (value: unknown): number | null =>
  typeof value === 'number' && Number.isInteger(value) && value >= 0 ? value : null

export function parseCoverage(raw: unknown): SubtitleCoverage | null {
  if (!raw || typeof raw !== 'object') return null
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
