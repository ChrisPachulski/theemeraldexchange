// The recorder's facts in plain words, shared by the guide dialog and the
// Recordings screen.
import type { DvrGap, DvrRecording, DvrRule } from './api/dvr'

const clock = new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit' })
const dayTime = new Intl.DateTimeFormat(undefined, { weekday: 'short', month: 'short', day: 'numeric' })

export const clockTime = (iso: string): string => clock.format(new Date(iso))
export const timeRange = (r: { start_utc: string; stop_utc: string }): string =>
  `${clockTime(r.start_utc)}–${clockTime(r.stop_utc)}`
export const shortDay = (iso: string): string => dayTime.format(new Date(iso))

const at = (iso: string): number => new Date(iso).getTime()

/** "Today", "Tomorrow" or the date, in the viewer's own time zone. */
export function dayLabel(iso: string, nowMs: number): string {
  const day = new Date(iso)
  const midnight = (d: Date) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime()
  // Rounded: a day around a clock change is 23 or 25 hours long.
  const days = Math.round((midnight(day) - midnight(new Date(nowMs))) / 86_400_000)
  if (days === 0) return 'Today'
  if (days === 1) return 'Tomorrow'
  return dayTime.format(day)
}

export type RecordingDay = { label: string; recordings: DvrRecording[] }

/** What is recording now, then soonest first, one group per local day. */
export function groupByDay(recordings: readonly DvrRecording[], nowMs: number): RecordingDay[] {
  const out: RecordingDay[] = []
  const later = (r: DvrRecording) => Number(r.status !== 'recording')
  for (const r of [...recordings].sort((a, b) => later(a) - later(b) || at(a.start_utc) - at(b.start_utc))) {
    const label = later(r) ? dayLabel(r.start_utc, nowMs) : 'Now'
    const last = out.at(-1)
    if (last?.label === label) last.recordings.push(r)
    else out.push({ label, recordings: [r] })
  }
  return out
}

export const isPending = (r: DvrRecording): boolean => r.status === 'scheduled' || r.status === 'recording'

/** "S2 E5 -- The Heist", or null when the guide named no episode. */
export function episodeLabel(e: Pick<DvrRecording, 'season' | 'episode' | 'sub_title'>): string | null {
  const number = e.episode == null ? '' : e.season == null ? `Episode ${e.episode}` : `S${e.season} E${e.episode}`
  return [number, e.sub_title?.trim()].filter(Boolean).join(' -- ') || null
}

/**
 * How many tuners are taken when `loser` finds none free. The API reports the
 * loss but not the count. A recording loses only at a moment when every tuner
 * already records something, so the most recordings that overlap at one moment
 * of its programme is that count.
 */
export function tunersTaken(loser: DvrRecording, all: readonly DvrRecording[]): number {
  const [from, to] = [at(loser.start_utc), at(loser.stop_utc)]
  const holding = all.filter(
    (r) => r.id !== loser.id && isPending(r) && !r.conflict && at(r.start_utc) < to && at(r.stop_utc) > from,
  )
  const moments = [from, ...holding.map((r) => at(r.start_utc)).filter((t) => t > from)]
  return Math.max(0, ...moments.map((t) => holding.filter((r) => at(r.start_utc) <= t && at(r.stop_utc) > t).length))
}

/** "Lost to X at 8:00 PM because both tuners are in use." */
export function conflictLine(r: DvrRecording, all: readonly DvrRecording[]): string {
  if (r.conflict?.reason === 'tuner_removed') return 'The tuner for this channel was removed.'
  const winner = r.conflict?.lost_to_title
  if (!winner) return `No tuner is free at ${clockTime(r.start_utc)}.`
  const n = tunersTaken(r, all)
  const why =
    n === 1 ? 'the only tuner is in use' : n === 2 ? 'both tuners are in use' : n ? `all ${n} tuners are in use` : 'every tuner is in use'
  return `Lost to ${winner} at ${clockTime(r.start_utc)} because ${why}.`
}

const GAP_REASONS: [RegExp, string][] = [
  [/^not_started/, 'the recording started late'],
  [/^interrupted/, 'the recorder was interrupted'],
  [/^stall/, 'the signal dropped out'],
  [/^stop/, 'the recording was stopped'],
]

function gapReason(reason: string): string {
  return GAP_REASONS.find(([re]) => re.test(reason))?.[1] ?? 'the channel’s stream broke off'
}

function minutes(secs: number): string {
  const n = Math.round(secs / 60)
  return n < 1 ? 'Less than a minute' : n === 1 ? '1 minute' : `${n} minutes`
}

/** "6 minutes are missing because the signal dropped out." Null when complete. */
export function missingLine(r: { partial?: boolean; gap_secs?: number | null; gaps?: DvrGap[] }): string | null {
  if (!r.partial) return null
  const secs = r.gap_secs ?? (r.gaps ?? []).reduce((sum, g) => sum + g.secs, 0)
  const why = [...new Set([...(r.gaps ?? [])].sort((a, b) => b.secs - a.secs).map((g) => gapReason(g.reason)))]
  const lead = `${minutes(secs)} ${Math.round(secs / 60) > 1 ? 'are' : 'is'} missing`
  return why.length ? `${lead} because ${why.join(' and ')}.` : `${lead}.`
}

/** Why a finished recording has nothing to play. */
export function failureLine(r: DvrRecording): string | null {
  if (!r.error) return null
  if (r.error.startsWith('tuner removed')) return 'The tuner for this channel was removed.'
  return r.error.startsWith('conflict:') ? 'No tuner was free when it aired.' : r.error
}

/** A setting's words, from the same list the picker offers. */
export function priorityLabel(priority: number): string {
  return PRIORITIES.find((p) => p.value === priority)?.label ?? `Custom (${priority})`
}

export const PRIORITIES = [
  { value: 10, label: 'High' },
  { value: 0, label: 'Normal' },
  { value: -10, label: 'Low' },
] as const

/** "New episodes -- WEWS-HD -- keep last 5 -- high priority" */
export function ruleSummary(r: DvrRule): string {
  return [
    r.new_only ? 'New episodes' : 'All episodes',
    r.any_channel ? 'Any channel' : (r.channel_name ?? 'One channel'),
    r.keep_last ? `Keep last ${r.keep_last}` : 'Keep all',
    ...(r.priority === 0 ? [] : [`${priorityLabel(r.priority)} priority`]),
  ].join(' -- ')
}
