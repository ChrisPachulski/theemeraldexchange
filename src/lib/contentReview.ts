// The admin side of family filters: what the scene detector suggests, and an
// admin's decisions on it (GET /content-marks/review and the writes beside
// it). Pure helpers only; the screen is components/tabs/ReviewTab.tsx.

import type { ContentAnalysis, FilterCategory, FilterLevel } from './familyFilters'

export type MarkStatus = 'suggested' | 'approved' | 'rejected'
export type ReviewKind = 'movie' | 'episode'
export type ReviewTitleRef = { kind: ReviewKind; id: number }

/** One mark as an admin sees it, whatever its status. */
export type ReviewMark = {
  id: number
  category: FilterCategory
  level: FilterLevel
  start_ms: number
  end_ms: number
  action: string
  source: string
  confidence: number | null
  detector: string | null
  note: string | null
  status: MarkStatus
}

export type MarkPatch = Partial<Pick<ReviewMark, 'status' | 'start_ms' | 'end_ms' | 'level'>>

/** GET /content-marks/review for one title: `checked` is the raw list, before
 *  the "automatic or signed off" rule a player's answer goes through. */
export type FilmReview = {
  title: string | null
  /** Categories that apply without review (media-core's AUTO_CATEGORIES). */
  auto: string[]
  analysis: (ContentAnalysis & { checked: string[]; reviewed: string[] }) | null
  items: ReviewMark[]
}

/** One row of GET /content-marks/review without a title. */
export type ReviewFilm = {
  media_kind: ReviewKind
  media_id: number
  title: string
  suggested: number
  approved: number
  rejected: number
  checked: string[]
  reviewed: string[]
  analyzed_at: string
}

/** GET /content-marks/review without a title. */
export type ReviewFilms = { auto: string[]; films: ReviewFilm[] }

/** A hand-placed mark, for POST /content-marks/manual. */
export type NewMark = { category: FilterCategory; level: FilterLevel; startMs: number; endMs: number }

export const CATEGORY_LABEL: Record<FilterCategory, string> = {
  violence: 'Violence',
  sex: 'Sex',
  language: 'Swearing',
  flashing: 'Flashing lights',
}
export const LEVEL_LABEL: Record<FilterLevel, string> = { 1: 'Mild', 2: 'Moderate', 3: 'Strong' }
export const LEVELS: readonly FilterLevel[] = [1, 2, 3]

/** How much of the film leads into a mark played for review. */
export const REVIEW_LEAD_SECS = 5

export function reviewStartSecs(startMs: number): number {
  return Math.max(0, Math.floor(startMs / 1000) - REVIEW_LEAD_SECS)
}

/** "1:02:03.5", "0:07.0": a tenth of a second is what an edge needs. */
export function formatMarkTime(ms: number): string {
  const tenths = Math.max(0, Math.round(ms / 100))
  const s = Math.floor(tenths / 10) % 60
  const m = Math.floor(tenths / 600) % 60
  const h = Math.floor(tenths / 36_000)
  const ss = `${String(s).padStart(2, '0')}.${tenths % 10}`
  return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`
}

/** The inverse, forgiving: "1:02:03.5", "62:03", "75.25". Null when it is not
 *  a time. */
export function parseMarkTime(text: string): number | null {
  const m = /^(?:(?:(\d{1,2}):)?(\d{1,3}):)?(\d{1,5}(?:[.,]\d{1,3})?)$/.exec(text.trim())
  if (!m) return null
  const secs = Number(m[3].replace(',', '.'))
  if (m[2] != null && secs >= 60) return null
  if (m[1] != null && Number(m[2]) >= 60) return null
  return Math.round((Number(m[1] ?? 0) * 3600 + Number(m[2] ?? 0) * 60 + secs) * 1000)
}

/** The next waiting mark after `fromId` in list order, wrapping to the first;
 *  null when nothing waits. */
export function nextWaiting<T extends { id: number; status: MarkStatus }>(marks: ReadonlyArray<T>, fromId: number | null): T | null {
  const from = marks.findIndex((m) => m.id === fromId)
  const ordered = [...marks.slice(from + 1), ...marks.slice(0, from + 1)]
  return ordered.find((m) => m.status === 'suggested') ?? null
}

/** The patch that puts `before` back after `patch` was applied to it. */
export function inversePatch(before: ReviewMark, patch: MarkPatch): MarkPatch {
  const back: MarkPatch = {}
  if (patch.status !== undefined) back.status = before.status
  if (patch.start_ms !== undefined) back.start_ms = before.start_ms
  if (patch.end_ms !== undefined) back.end_ms = before.end_ms
  if (patch.level !== undefined) back.level = before.level
  return back
}

export type MarkChange = { id: number; patch: MarkPatch }

/**
 * Saves decisions in the background so the list never waits for the server:
 * up to `limit` at once, and never two for the same mark, so an undo cannot
 * overtake the decision it undoes. `onIdle` runs when everything has settled,
 * with the number that failed since the last time.
 */
export function createSaveQueue(
  save: (change: MarkChange) => Promise<unknown>,
  onIdle: (failed: number) => void,
  limit = 6,
) {
  const waiting: MarkChange[] = []
  const busy = new Set<number>()
  let failed = 0
  const pump = () => {
    while (busy.size < limit) {
      const i = waiting.findIndex((c) => !busy.has(c.id))
      if (i === -1) break
      const [change] = waiting.splice(i, 1)
      busy.add(change.id)
      save(change)
        .catch(() => {
          failed += 1
        })
        .finally(() => {
          busy.delete(change.id)
          pump()
          if (busy.size === 0 && waiting.length === 0) {
            const n = failed
            failed = 0
            onIdle(n)
          }
        })
    }
  }
  return {
    push(changes: ReadonlyArray<MarkChange>) {
      waiting.push(...changes)
      pump()
    },
    pending: () => busy.size + waiting.length,
  }
}
