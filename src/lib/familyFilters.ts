// Family filters: the pure half. A film's content marks (media-core
// /content-marks) and one person's filter settings (gateway Policy.filters)
// become a cut plan the player applies during playback: seek past a `skip`
// cut, silence a `mute` cut. Nothing here (or anywhere) alters the film file
// or the stream; the plan only steers the player. A help, not a guarantee.
//
// Keep the algorithm in lockstep with the other clients: same inputs must
// give the same cuts on web and Apple.

export const FILTER_CATEGORIES = ['violence', 'sex', 'language', 'flashing'] as const
export type FilterCategory = (typeof FILTER_CATEGORIES)[number]
export type FilterAction = 'off' | 'skip' | 'mute'
/** 1 mild, 2 moderate, 3 strong. */
export type FilterLevel = 1 | 2 | 3

export type CategoryFilter = { action: FilterAction; minLevel: FilterLevel }
/** Policy.filters. An absent category is off. */
export type FamilyFilters = Partial<Record<FilterCategory, CategoryFilter>>

/** Starting points by age, for an admin to apply to a person and then edit.
 *  Nothing is filtered until one is applied and saved. Flashing lights are not
 *  part of any: that protection is a health setting for anyone, at any age. */
export const AGE_PRESETS: ReadonlyArray<{ label: string; filters: FamilyFilters }> = [
  {
    // No violence, sex, nudity or swearing.
    label: 'Under 8',
    filters: {
      violence: { action: 'skip', minLevel: 1 },
      sex: { action: 'skip', minLevel: 1 },
      language: { action: 'mute', minLevel: 1 },
    },
  },
  {
    // No strong violence, no sex or nudity, no strong swearing.
    label: '8 to 12',
    filters: {
      violence: { action: 'skip', minLevel: 3 },
      sex: { action: 'skip', minLevel: 1 },
      language: { action: 'mute', minLevel: 3 },
    },
  },
  {
    // No graphic violence or explicit sex.
    label: '13 to 16',
    filters: { violence: { action: 'skip', minLevel: 3 }, sex: { action: 'skip', minLevel: 3 } },
  },
  { label: '17 and over', filters: {} },
]

/** `current` with an age preset applied: its flashing setting is kept. */
export function applyAgePreset(current: FamilyFilters, preset: FamilyFilters): FamilyFilters {
  return { ...preset, ...(current.flashing ? { flashing: current.flashing } : {}) }
}

/** True when `filters` does exactly what the preset does (flashing aside). */
export function matchesAgePreset(filters: FamilyFilters, preset: FamilyFilters): boolean {
  return FILTER_CATEGORIES.every((c) => {
    if (c === 'flashing') return true
    const action = filterAction(c, filters[c])
    return action === filterAction(c, preset[c]) && (action === null || filters[c]?.minLevel === preset[c]?.minLevel)
  })
}

/** One row of GET /content-marks `items`. */
export type ContentMark = {
  id?: number
  category: string
  level: number
  start_ms: number
  end_ms: number
  /** The analyzer's suggestion. The person's own filter action decides. */
  action?: string
  source?: string
  confidence?: number | null
}

export type ContentAnalysis = {
  analyzer_version: string
  analyzed_at: string
  duration_ms: number | null
  analysis_secs: number | null
  /** Swearing was found by listening alone, with no subtitles to read. */
  by_ear?: boolean
  /** Categories that were really looked at; any other is "not checked". */
  checked?: string[]
}

/** GET /content-marks. `analysis: null` = this film has not been checked. */
export type ContentMarks = { analysis: ContentAnalysis | null; items: ContentMark[] }

export type Cut = {
  startMs: number
  endMs: number
  action: 'skip' | 'mute'
  categories: string[]
}

/** Same-action cuts closer than this are one cut. */
export const MERGE_GAP_MS = 1500
/** Cuts shorter than this are dropped. */
export const MIN_CUT_MS = 200

const isCategory = (c: string): c is FilterCategory => (FILTER_CATEGORIES as readonly string[]).includes(c)

/** The action a category's filter takes, or null when it is off. `mute` is
 *  only meaningful for language; any other category always skips. */
export function filterAction(category: FilterCategory, filter: CategoryFilter | undefined): 'skip' | 'mute' | null {
  if (!filter || (filter.action !== 'skip' && filter.action !== 'mute')) return null
  return category === 'language' && filter.action === 'mute' ? 'mute' : 'skip'
}

/** True when at least one category is switched on. */
export function anyFilterOn(filters: FamilyFilters | null | undefined): boolean {
  if (!filters) return false
  return FILTER_CATEGORIES.some((c) => filterAction(c, filters[c]) !== null)
}

function minLevelOf(filter: CategoryFilter): number {
  const n = Number(filter.minLevel)
  return Number.isFinite(n) ? Math.min(3, Math.max(1, Math.round(n))) : 1
}

const byCanonicalOrder = (a: string, b: string) =>
  (FILTER_CATEGORIES as readonly string[]).indexOf(a) - (FILTER_CATEGORIES as readonly string[]).indexOf(b)

/** Merge overlapping or near-adjacent (< MERGE_GAP_MS apart) cuts. */
function merge(cuts: Cut[]): Cut[] {
  const sorted = [...cuts].sort((a, b) => a.startMs - b.startMs || a.endMs - b.endMs)
  const out: Cut[] = []
  for (const cut of sorted) {
    const last = out[out.length - 1]
    if (last && cut.startMs - last.endMs < MERGE_GAP_MS) {
      last.endMs = Math.max(last.endMs, cut.endMs)
      for (const c of cut.categories) if (!last.categories.includes(c)) last.categories.push(c)
      last.categories.sort(byCanonicalOrder)
    } else {
      out.push({ ...cut, categories: [...cut.categories] })
    }
  }
  return out
}

/** What is left of `cut` outside every span in `skips` (sorted, disjoint). */
function subtract(cut: Cut, skips: Cut[]): Cut[] {
  const out: Cut[] = []
  let start = cut.startMs
  for (const s of skips) {
    if (s.endMs <= start) continue
    if (s.startMs >= cut.endMs) break
    if (s.startMs > start) out.push({ ...cut, startMs: start, endMs: s.startMs })
    start = Math.max(start, s.endMs)
    if (start >= cut.endMs) break
  }
  if (start < cut.endMs) out.push({ ...cut, startMs: start, endMs: cut.endMs })
  return out
}

/**
 * The cuts one person's filters make in one film, sorted by start and never
 * overlapping.
 *
 * 1. Keep marks whose category filter is on and whose level >= its minLevel;
 *    the action is the person's (language may mute, everything else skips).
 * 2. Clamp to [0, durationMs] (an unknown duration only clamps at 0).
 * 3. Merge same-action cuts that overlap or sit < 1500 ms apart.
 * 4. Skip wins: a mute inside a skip is dropped, a partial overlap is trimmed.
 * 5. Drop cuts shorter than 200 ms.
 */
export function buildCutPlan(
  items: ReadonlyArray<ContentMark>,
  filters: FamilyFilters | null | undefined,
  durationMs: number | null | undefined,
): Cut[] {
  if (!filters) return []
  const limit = durationMs != null && Number.isFinite(durationMs) && durationMs > 0 ? durationMs : Infinity
  const skips: Cut[] = []
  const mutes: Cut[] = []
  for (const mark of items) {
    if (!isCategory(mark.category)) continue
    const filter = filters[mark.category]
    const action = filterAction(mark.category, filter)
    if (!action || !filter || !(mark.level >= minLevelOf(filter))) continue
    const startMs = Math.max(0, mark.start_ms)
    const endMs = Math.min(limit, mark.end_ms)
    if (!Number.isFinite(startMs) || !Number.isFinite(endMs) || endMs <= startMs) continue
    ;(action === 'skip' ? skips : mutes).push({ startMs, endMs, action, categories: [mark.category] })
  }
  const long = (c: Cut) => c.endMs - c.startMs >= MIN_CUT_MS
  const skipCuts = merge(skips).filter(long)
  const muteCuts = merge(mutes)
    .flatMap((m) => subtract(m, skipCuts))
    .filter(long)
  return [...skipCuts, ...muteCuts].sort((a, b) => a.startMs - b.startMs)
}

/** The cut covering `ms`, if any ([start, end)). */
export function cutAt(cuts: ReadonlyArray<Cut>, ms: number): Cut | null {
  for (const c of cuts) {
    if (c.startMs > ms) break
    if (ms < c.endMs) return c
  }
  return null
}

export type PlanSummary = {
  /** 'unchecked': filters on, film never analysed. 'clean': checked, nothing
   *  to cut. 'cuts': the plan will skip and/or mute. */
  state: 'unchecked' | 'clean' | 'cuts'
  /** The pre-play notice. */
  text: string
  /** Per category: how many cuts touch it and their total length. A cut
   *  merged from two categories counts under both. */
  categories: Partial<Record<FilterCategory, { action: 'skip' | 'mute'; count: number; ms: number }[]>>
  skippedMs: number
  mutedMs: number
}

export const NOTICE_TAGLINE = 'A help, not a guarantee.'
export const NOTICE_BY_EAR = 'Swearing was found by listening, so expect some misses.'
export const NOTICE_UNCHECKED = 'This film has not been checked. Nothing will be skipped.'

/** "2 min 10 s", "45 s", "1 h 3 min". */
export function formatCutDuration(ms: number): string {
  const total = Math.max(1, Math.round(ms / 1000))
  const h = Math.floor(total / 3600)
  const m = Math.floor((total % 3600) / 60)
  const s = total % 60
  if (h > 0) return m > 0 ? `${h} h ${m} min` : `${h} h`
  if (m > 0) return s > 0 ? `${m} min ${s} s` : `${m} min`
  return `${s} s`
}

const CATEGORY_NOUN: Record<FilterCategory, string> = {
  violence: 'violence',
  sex: 'sex',
  language: 'swearing',
  flashing: 'flashing lights',
}

const SKIP_NOUN: Record<FilterCategory, [string, string]> = {
  violence: ['violent moment', 'violent moments'],
  sex: ['sexual moment', 'sexual moments'],
  language: ['moment of strong language', 'moments of strong language'],
  flashing: ['flashing sequence', 'flashing sequences'],
}

function joinList(parts: string[]): string {
  if (parts.length <= 1) return parts.join('')
  return `${parts.slice(0, -1).join(', ')} and ${parts[parts.length - 1]}`
}

/**
 * The pre-play notice for one film and one person. Null when the person has
 * no filter on (nothing to say). `checked` is `analysis.checked` from
 * GET /content-marks (empty when there is no analysis): a category the person
 * filters that is not in it is named as not checked, never implied clean.
 */
export function summarizePlan(
  cuts: ReadonlyArray<Cut>,
  opts: { checked: ReadonlyArray<string>; byEar?: boolean; filters: FamilyFilters | null | undefined },
): PlanSummary | null {
  if (!anyFilterOn(opts.filters)) return null
  const categories: PlanSummary['categories'] = {}
  let skippedMs = 0
  let mutedMs = 0
  for (const cut of cuts) {
    const ms = cut.endMs - cut.startMs
    if (cut.action === 'skip') skippedMs += ms
    else mutedMs += ms
    for (const c of cut.categories) {
      if (!isCategory(c)) continue
      const rows = (categories[c] ??= [])
      let row = rows.find((r) => r.action === cut.action)
      if (!row) rows.push((row = { action: cut.action, count: 0, ms: 0 }))
      row.count += 1
      row.ms += ms
    }
  }
  const wanted = FILTER_CATEGORIES.filter((c) => filterAction(c, opts.filters?.[c]) !== null)
  const missing = wanted.filter((c) => !opts.checked.includes(c))
  const byEar = opts.byEar === true && wanted.includes('language') && !missing.includes('language')
  const tail = [
    ...(missing.length > 0 ? [`Not checked for ${joinList(missing.map((c) => CATEGORY_NOUN[c]))}.`] : []),
    ...(byEar ? [NOTICE_BY_EAR] : []),
    NOTICE_TAGLINE,
  ].join(' ')
  if (cuts.length === 0) {
    // Manual marks can exist on a film no analyzer has run on; with none
    // either, say so plainly rather than imply a clean bill.
    return missing.length < wanted.length
      ? { state: 'clean', text: `Nothing found to skip or mute. ${tail}`, categories, skippedMs, mutedMs }
      : {
          state: 'unchecked',
          // Analyzed, but for none of this person's categories yet (an admin
          // still has to review them): name them. Otherwise nobody looked.
          text:
            opts.checked.length > 0
              ? `Not checked for ${joinList(missing.map((c) => CATEGORY_NOUN[c]))}. Nothing will be skipped.`
              : NOTICE_UNCHECKED,
          categories,
          skippedMs,
          mutedMs,
        }
  }
  const skipParts: string[] = []
  const muteParts: string[] = []
  for (const c of FILTER_CATEGORIES) {
    for (const row of categories[c] ?? []) {
      if (row.action === 'skip') {
        skipParts.push(`${row.count} ${SKIP_NOUN[c][row.count === 1 ? 0 : 1]} (${formatCutDuration(row.ms)})`)
      } else {
        muteParts.push(`language ${row.count === 1 ? 'once' : `${row.count} times`}`)
      }
    }
  }
  const clauses: string[] = []
  if (skipParts.length > 0) clauses.push(`skip ${joinList(skipParts)}`)
  if (muteParts.length > 0) clauses.push(`mute ${joinList(muteParts)}`)
  return {
    state: 'cuts',
    text: `Will ${clauses.join(' and ')}. ${tail}`,
    categories,
    skippedMs,
    mutedMs,
  }
}
