// What the player offers as subtitles: the grant's tracks (or the single one an
// older server names), their labels, and the tracks that turn up after start.
import type { PlaybackGrant, PlaybackSubtitleTrack } from './api/media'
import { languageMatches, languageName } from './playbackPrefs'

const OPENING_OCR_KEY = /^opening-ocr-([0-9]+)(?:-r([0-9]+))?$/
const FULL_OCR_KEY = /^ocr-([0-9]+)$/

function openingOcrTrackIndex(track: Pick<PlaybackSubtitleTrack, 'key' | 'source'>): string | null {
  if (track.source !== 'ocr') return null
  return OPENING_OCR_KEY.exec(track.key)?.[1] ?? null
}

export function isOpeningOcrTrack(track: Pick<PlaybackSubtitleTrack, 'key' | 'source'>): boolean {
  return openingOcrTrackIndex(track) !== null
}

function fullOcrTrackIndex(track: Pick<PlaybackSubtitleTrack, 'key' | 'source'>): string | null {
  if (track.source !== 'ocr') return null
  return FULL_OCR_KEY.exec(track.key)?.[1] ?? null
}

function isPossibleOcrSource(source: PlaybackSubtitleTrack['source'] | undefined): boolean {
  return source === undefined || source === 'ocr'
}

function fullOcrIndices(tracks: ReadonlyArray<PlaybackSubtitleTrack>): Set<string> {
  const indices = new Set<string>()
  for (const t of tracks) {
    const index = fullOcrTrackIndex(t)
    if (index !== null) indices.add(index)
  }
  return indices
}

function openingVersion(key: string): number {
  return Number(OPENING_OCR_KEY.exec(key)?.[2] ?? 0)
}

function currentSubtitleTracks(tracks: PlaybackSubtitleTrack[]): PlaybackSubtitleTrack[] {
  const full = fullOcrIndices(tracks)
  const versions = new Map<string, number>()
  for (const track of tracks) {
    const index = openingOcrTrackIndex(track)
    if (index !== null) versions.set(index, Math.max(versions.get(index) ?? 0, openingVersion(track.key)))
  }
  return tracks.filter((t) => {
    const index = openingOcrTrackIndex(t)
    return index === null || (!full.has(index) && versions.get(index) === openingVersion(t.key))
  })
}

/** Every track the grant offers. A server that lists none may still name its
 *  one legacy track, whose file can appear after playback starts. */
export function grantSubtitleTracks(
  grant: Pick<PlaybackGrant, 'subtitle' | 'subtitles'> | null,
): PlaybackSubtitleTrack[] {
  if (grant?.subtitles?.length) return currentSubtitleTracks(grant.subtitles)
  if (!grant?.subtitle) return []
  const { url, language, forced } = grant.subtitle
  return [{ key: 'legacy', url, language, title: null, forced, sdh: false, source: 'embedded', shifted: false }]
}

/** A fresh list over the one in hand. A track already known keeps its object
 *  (its URL may carry a new token, and must not reload), and one the server
 *  stopped listing stays: it may be the one on screen. An OCR opening preview
 *  (`opening-ocr-<index>`) is dropped once its matching full track
 *  (`ocr-<index>`) is present. */
export function mergeSubtitleTracks(
  known: PlaybackSubtitleTrack[],
  listed: PlaybackSubtitleTrack[],
): PlaybackSubtitleTrack[] {
  const merged = listed.map((t) => known.find((k) => k.key === t.key) ?? t)
  return currentSubtitleTracks([
    ...merged,
    ...known.filter((k) => !listed.some((t) => t.key === k.key)),
  ])
}

/** What the viewer picked, precise enough to find it again when the list is
 *  replaced (a re-grant, or the full list succeeding the legacy track). */
export type SubtitlePick = Pick<PlaybackSubtitleTrack, 'key' | 'language' | 'forced' | 'sdh'> &
  Partial<Pick<PlaybackSubtitleTrack, 'source'>>

export function findPickedTrack<T extends SubtitlePick>(tracks: ReadonlyArray<T>, pick: SubtitlePick): T | null {
  const previewIndex = isPossibleOcrSource(pick.source) ? (OPENING_OCR_KEY.exec(pick.key)?.[1] ?? null) : null
  if (previewIndex !== null) {
    const fullKey = `ocr-${previewIndex}`
    const full = tracks.find((t) => t.key === fullKey && isPossibleOcrSource(t.source))
    if (full) return full
    const previews = tracks.filter((t) =>
      isPossibleOcrSource(t.source) && OPENING_OCR_KEY.exec(t.key)?.[1] === previewIndex,
    )
    previews.sort((a, b) => openingVersion(b.key) - openingVersion(a.key))
    if (previews[0]) return previews[0]
  }
  const same = tracks.filter(
    (t) =>
      t.forced === pick.forced &&
      (t.language && pick.language ? languageMatches(t.language, pick.language) : t.language === pick.language),
  )
  return tracks.find((t) => t.key === pick.key) ?? same.find((t) => t.sdh === pick.sdh) ?? same[0] ?? null
}

// ── Labels ───────────────────────────────────────────────────────────

export type SubtitleLabel = {
  /** "English · Signs & Songs · Forced" */
  name: string
  /** How the text was made, when no person wrote it, or that only the opening is ready. */
  origin: string | null
}

const ORIGIN: Partial<Record<PlaybackSubtitleTrack['source'], string>> = {
  ocr: 'Read from images',
  generated: 'Auto-generated',
}

function labelOrigin(t: Pick<PlaybackSubtitleTrack, 'key' | 'source'>): string | null {
  if (openingOcrTrackIndex(t) !== null) return 'Opening captions'
  return ORIGIN[t.source] ?? null
}

function labelName(t: Pick<PlaybackSubtitleTrack, 'language' | 'title' | 'forced' | 'sdh'>): string {
  const language = t.language && !languageMatches(t.language, 'und') ? languageName(t.language) : null
  const title = t.title?.trim() || null
  // A title that only repeats the language or the flags ("English (SDH)")
  // adds nothing next to them.
  const news = (title ?? '')
    .toLowerCase()
    .replaceAll((language ?? '').toLowerCase(), '')
    .replace(/\b(forced|sdh|subtitles?)\b|[^\p{L}\p{N}]/gu, '')
  const shownTitle = news ? title : null
  return [
    language ?? (shownTitle ? null : 'Unknown language'),
    shownTitle,
    t.forced && !/\bforced\b/i.test(shownTitle ?? '') ? 'Forced' : null,
    t.sdh && !/\bsdh\b/i.test(shownTitle ?? '') ? 'SDH' : null,
  ]
    .filter(Boolean)
    .join(' · ')
}

/** One label per track; tracks that would read the same are numbered. */
export function subtitleLabels(tracks: ReadonlyArray<PlaybackSubtitleTrack>): SubtitleLabel[] {
  const seen = new Map<string, number>()
  return tracks.map((t) => {
    const name = labelName(t)
    const origin = labelOrigin(t)
    const id = `${name}|${origin}`
    const n = (seen.get(id) ?? 0) + 1
    seen.set(id, n)
    return { name: n > 1 ? `${name} ${n}` : name, origin }
  })
}

// ── Late tracks ──────────────────────────────────────────────────────

export type SubtitleList = { tracks: PlaybackSubtitleTrack[]; pending: boolean; failed?: boolean }

export type SubtitlePollUpdate = {
  tracks: PlaybackSubtitleTrack[]
  pending: boolean
  failed?: true
  exhausted?: true
}

export const SUBTITLE_POLL_MAX_DELAY_MS = 60_000
/** With the delays below, about two hours: longer than preparing a film takes. */
export const MAX_SUBTITLE_POLLS = 130
export const MAX_SUBTITLE_POLL_FAILURES = 5
const SUBTITLE_POLL_TIMEOUT_MS = 15_000

/** At once, then 1s → 2 → 4 → … capped at a minute. A direct-play grant lists
 *  no tracks, so the first answer is what puts subtitles on the first frames. */
export function subtitlePollDelayMs(poll: number): number {
  return poll === 0 ? 0 : Math.min(1000 * 2 ** (poll - 1), SUBTITLE_POLL_MAX_DELAY_MS)
}

/** Ask for the track list until the server says it is complete, handing every
 *  answer to `onList`. The grant doesn't say whether more is coming, so it asks
 *  at least once. Failures in a row, or the poll budget, also end it and report
 *  `failed` or `exhausted` instead of a completed list. Returns the stop function. */
export function pollSubtitleTracks(opts: {
  fetchList: (signal: AbortSignal) => Promise<SubtitleList>
  onList: (list: SubtitlePollUpdate) => void
  opening?: boolean
}): () => void {
  let request: AbortController | null = null
  let timer: ReturnType<typeof setTimeout> | undefined
  let stopped = false
  let failures = 0
  let openingPollsLeft = opts.opening ? 30 : 0
  let regularPoll = 0

  const poll = async (n: number) => {
    request = new AbortController()
    const current = request
    const timeout = setTimeout(() => current.abort(), SUBTITLE_POLL_TIMEOUT_MS)
    let list: SubtitleList
    try {
      list = await opts.fetchList(current.signal)
    } catch {
      list = { tracks: [], pending: false, failed: true }
    } finally {
      clearTimeout(timeout)
    }
    if (stopped) return
    const failed = list.failed === true
    failures = failed ? failures + 1 : 0
    const again = failed ? failures < MAX_SUBTITLE_POLL_FAILURES : list.pending
    const more = again && n + 1 < MAX_SUBTITLE_POLLS
    if (more) {
      opts.onList(failed ? { tracks: [], pending: true, failed: true } : { tracks: list.tracks, pending: true })
      schedule(n + 1)
    } else if (failed) {
      opts.onList({ tracks: [], pending: false, failed: true })
    } else if (list.pending) {
      opts.onList({ tracks: list.tracks, pending: false, exhausted: true })
    } else {
      opts.onList({ tracks: list.tracks, pending: false })
    }
  }
  const schedule = (n: number) => {
    let delay = 0
    if (n > 0 && openingPollsLeft > 0 && failures === 0) {
      // Keep looking briefly for new forced cues while preparation is pending.
      openingPollsLeft--
      delay = 1000
    } else if (n > 0) {
      regularPoll++
      delay = subtitlePollDelayMs(regularPoll)
    }
    timer = setTimeout(() => void poll(n), delay)
  }
  schedule(0)
  return () => {
    stopped = true
    clearTimeout(timer)
    request?.abort()
  }
}
