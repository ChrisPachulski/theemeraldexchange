import { describe, expect, it } from 'vitest'
import {
  AGE_PRESETS,
  FILTER_CATEGORIES,
  NOTICE_UNCHECKED,
  anyFilterOn,
  buildCutPlan,
  cutAt,
  formatCutDuration,
  summarizePlan,
  type ContentMark,
  type FamilyFilters,
} from './familyFilters'

const mark = (category: string, level: number, start_ms: number, end_ms: number): ContentMark => ({
  category,
  level,
  start_ms,
  end_ms,
})

const ALL: FamilyFilters = {
  violence: { action: 'skip', minLevel: 1 },
  sex: { action: 'skip', minLevel: 1 },
  language: { action: 'mute', minLevel: 1 },
  flashing: { action: 'skip', minLevel: 1 },
}
const HOUR = 3_600_000

describe('buildCutPlan', () => {
  it('makes no cuts without filters, with every filter off, or with no marks', () => {
    const items = [mark('violence', 3, 1000, 5000)]
    expect(buildCutPlan(items, undefined, HOUR)).toEqual([])
    expect(buildCutPlan(items, null, HOUR)).toEqual([])
    expect(buildCutPlan(items, {}, HOUR)).toEqual([])
    expect(buildCutPlan(items, { violence: { action: 'off', minLevel: 1 } }, HOUR)).toEqual([])
    expect(buildCutPlan([], ALL, HOUR)).toEqual([])
  })

  it('keeps only marks of a switched-on category', () => {
    const items = [mark('violence', 3, 1000, 5000), mark('sex', 3, 20_000, 30_000)]
    expect(buildCutPlan(items, { sex: { action: 'skip', minLevel: 1 } }, HOUR)).toEqual([
      { startMs: 20_000, endMs: 30_000, action: 'skip', categories: ['sex'] },
    ])
  })

  it('acts on level >= minLevel only', () => {
    const items = [
      mark('violence', 1, 1000, 5000),
      mark('violence', 2, 20_000, 25_000),
      mark('violence', 3, 40_000, 45_000),
    ]
    const at = (minLevel: 1 | 2 | 3) =>
      buildCutPlan(items, { violence: { action: 'skip', minLevel } }, HOUR).map((c) => c.startMs)
    expect(at(1)).toEqual([1000, 20_000, 40_000])
    expect(at(2)).toEqual([20_000, 40_000])
    expect(at(3)).toEqual([40_000])
  })

  it("uses the person's action, not the analyzer's suggestion", () => {
    const items: ContentMark[] = [{ ...mark('language', 2, 1000, 1600), action: 'mute' }]
    expect(buildCutPlan(items, { language: { action: 'skip', minLevel: 1 } }, HOUR)[0].action).toBe('skip')
    expect(buildCutPlan(items, { language: { action: 'mute', minLevel: 1 } }, HOUR)[0].action).toBe('mute')
  })

  it('always skips a non-language category, even if its filter says mute', () => {
    const cuts = buildCutPlan(
      [{ ...mark('violence', 3, 1000, 5000), action: 'mute' }],
      { violence: { action: 'mute', minLevel: 1 } },
      HOUR,
    )
    expect(cuts).toEqual([{ startMs: 1000, endMs: 5000, action: 'skip', categories: ['violence'] }])
  })

  it('ignores marks of an unknown category', () => {
    const filters = { ...ALL, smoking: { action: 'skip', minLevel: 1 } } as FamilyFilters
    expect(buildCutPlan([mark('smoking', 3, 1000, 5000)], filters, HOUR)).toEqual([])
  })

  it('merges overlapping cuts of the same action and unions their categories', () => {
    const cuts = buildCutPlan([mark('sex', 2, 4000, 9000), mark('violence', 3, 1000, 5000)], ALL, HOUR)
    expect(cuts).toEqual([{ startMs: 1000, endMs: 9000, action: 'skip', categories: ['violence', 'sex'] }])
  })

  it('merges cuts less than 1500 ms apart, and not ones 1500 ms apart', () => {
    const near = buildCutPlan([mark('violence', 3, 1000, 5000), mark('violence', 3, 6499, 9000)], ALL, HOUR)
    expect(near).toEqual([{ startMs: 1000, endMs: 9000, action: 'skip', categories: ['violence'] }])
    const apart = buildCutPlan([mark('violence', 3, 1000, 5000), mark('violence', 3, 6500, 9000)], ALL, HOUR)
    expect(apart.map((c) => [c.startMs, c.endMs])).toEqual([
      [1000, 5000],
      [6500, 9000],
    ])
  })

  it('merges a chain and keeps the furthest end when one cut contains another', () => {
    const cuts = buildCutPlan(
      [mark('violence', 3, 1000, 20_000), mark('violence', 3, 2000, 3000), mark('violence', 3, 21_000, 22_000)],
      ALL,
      HOUR,
    )
    expect(cuts).toEqual([{ startMs: 1000, endMs: 22_000, action: 'skip', categories: ['violence'] }])
  })

  it('does not merge a mute with a nearby skip', () => {
    const cuts = buildCutPlan([mark('violence', 3, 1000, 5000), mark('language', 2, 5500, 6000)], ALL, HOUR)
    expect(cuts).toEqual([
      { startMs: 1000, endMs: 5000, action: 'skip', categories: ['violence'] },
      { startMs: 5500, endMs: 6000, action: 'mute', categories: ['language'] },
    ])
  })

  it('drops a mute that lies fully inside a skip', () => {
    const cuts = buildCutPlan([mark('violence', 3, 1000, 9000), mark('language', 2, 3000, 3600)], ALL, HOUR)
    expect(cuts).toEqual([{ startMs: 1000, endMs: 9000, action: 'skip', categories: ['violence'] }])
  })

  it('lets skip win on a partial overlap: the mute is trimmed to what is outside', () => {
    const cuts = buildCutPlan([mark('violence', 3, 1000, 5000), mark('language', 2, 4500, 6000)], ALL, HOUR)
    expect(cuts).toEqual([
      { startMs: 1000, endMs: 5000, action: 'skip', categories: ['violence'] },
      { startMs: 5000, endMs: 6000, action: 'mute', categories: ['language'] },
    ])
  })

  it('splits a mute that spans a skip, and drops a leftover under 200 ms', () => {
    const cuts = buildCutPlan([mark('language', 2, 1000, 9000), mark('violence', 3, 1100, 5000)], ALL, HOUR)
    // 1000-1100 (100 ms) is too short to keep; 5000-9000 survives.
    expect(cuts).toEqual([
      { startMs: 1100, endMs: 5000, action: 'skip', categories: ['violence'] },
      { startMs: 5000, endMs: 9000, action: 'mute', categories: ['language'] },
    ])
  })

  it('never returns overlapping cuts, and returns them in start order', () => {
    const cuts = buildCutPlan(
      [
        mark('language', 2, 50_000, 50_400),
        mark('violence', 3, 10_000, 20_000),
        mark('language', 1, 9000, 10_500),
        mark('sex', 2, 19_000, 30_000),
        mark('language', 3, 29_900, 31_000),
      ],
      ALL,
      HOUR,
    )
    for (let i = 1; i < cuts.length; i += 1) expect(cuts[i].startMs).toBeGreaterThanOrEqual(cuts[i - 1].endMs)
    expect(cuts.map((c) => `${c.action}:${c.startMs}-${c.endMs}`)).toEqual([
      'mute:9000-10000',
      'skip:10000-30000',
      'mute:30000-31000',
      'mute:50000-50400',
    ])
  })

  it('drops cuts shorter than 200 ms but keeps short marks that merge into a longer cut', () => {
    expect(buildCutPlan([mark('language', 2, 1000, 1199)], ALL, HOUR)).toEqual([])
    expect(buildCutPlan([mark('language', 2, 1000, 1200)], ALL, HOUR)).toHaveLength(1)
    const merged = buildCutPlan([mark('language', 2, 1000, 1100), mark('language', 2, 1500, 1600)], ALL, HOUR)
    expect(merged).toEqual([{ startMs: 1000, endMs: 1600, action: 'mute', categories: ['language'] }])
  })

  it('clamps to [0, duration] and drops what falls outside', () => {
    const cuts = buildCutPlan(
      [mark('violence', 3, -500, 2000), mark('violence', 3, 58_000, 70_000), mark('violence', 3, 80_000, 90_000)],
      ALL,
      60_000,
    )
    expect(cuts.map((c) => [c.startMs, c.endMs])).toEqual([
      [0, 2000],
      [58_000, 60_000],
    ])
  })

  it('clamps only at zero when the duration is unknown', () => {
    for (const duration of [null, undefined, 0, Number.NaN]) {
      const cuts = buildCutPlan([mark('violence', 3, -500, 2000), mark('violence', 3, 80_000, 90_000)], ALL, duration)
      expect(cuts.map((c) => [c.startMs, c.endMs])).toEqual([
        [0, 2000],
        [80_000, 90_000],
      ])
    }
  })

  it('ignores inverted, empty and non-finite marks', () => {
    const cuts = buildCutPlan(
      [mark('violence', 3, 5000, 5000), mark('violence', 3, 9000, 4000), mark('violence', 3, Number.NaN, 4000)],
      ALL,
      HOUR,
    )
    expect(cuts).toEqual([])
  })

  it('does not mutate its input', () => {
    const items = [mark('violence', 3, 1000, 5000), mark('violence', 3, 5500, 9000)]
    const copy = structuredClone(items)
    buildCutPlan(items, ALL, HOUR)
    expect(items).toEqual(copy)
  })
})

describe('cutAt', () => {
  const cuts = buildCutPlan([mark('violence', 3, 1000, 5000), mark('language', 2, 8000, 8500)], ALL, HOUR)
  it('treats a cut as [start, end)', () => {
    expect(cutAt(cuts, 999)).toBeNull()
    expect(cutAt(cuts, 1000)?.action).toBe('skip')
    expect(cutAt(cuts, 4999)?.action).toBe('skip')
    expect(cutAt(cuts, 5000)).toBeNull()
    expect(cutAt(cuts, 8200)?.action).toBe('mute')
    expect(cutAt(cuts, 9000)).toBeNull()
  })
})

describe('anyFilterOn', () => {
  it('is true only when some category skips or mutes', () => {
    expect(anyFilterOn(undefined)).toBe(false)
    expect(anyFilterOn({})).toBe(false)
    expect(anyFilterOn({ sex: { action: 'off', minLevel: 1 } })).toBe(false)
    expect(anyFilterOn({ sex: { action: 'off', minLevel: 1 }, language: { action: 'mute', minLevel: 3 } })).toBe(true)
  })
})

describe('summarizePlan', () => {
  const CHECKED: string[] = [...FILTER_CATEGORIES]
  it('names what was not checked, never implying it is clean', () => {
    const seen = ['violence', 'sex', 'flashing']
    expect(summarizePlan([], { checked: seen, filters: ALL })).toMatchObject({
      state: 'clean',
      text: 'Nothing found to skip or mute. Not checked for swearing. A help, not a guarantee.',
    })
    const cuts = buildCutPlan([mark('violence', 3, 10_000, 15_000)], ALL, HOUR)
    expect(summarizePlan(cuts, { checked: seen, filters: ALL })?.text).toContain('(5 s). Not checked for swearing. A help')
    // Only what this person filters is named.
    const onlySwearing = { language: { action: 'mute', minLevel: 1 } } as const
    expect(summarizePlan([], { checked: seen, filters: onlySwearing })?.state).toBe('unchecked')
  })

  it('says when swearing was found by listening alone', () => {
    const text = (checked: string[], filters: FamilyFilters) => summarizePlan([], { checked, byEar: true, filters })?.text
    const heard = 'Swearing was found by listening, so expect some misses.'
    expect(text(CHECKED, ALL)).toBe(`Nothing found to skip or mute. ${heard} A help, not a guarantee.`)
    expect(text(['language'], ALL)).toBe(
      `Nothing found to skip or mute. Not checked for violence, sex and flashing lights. ${heard} A help, not a guarantee.`,
    )
    // Not for someone who does not filter swearing.
    expect(text(CHECKED, { violence: { action: 'skip', minLevel: 1 } })).not.toContain('listening')
  })

  it('names what still waits for review on an analyzed film nobody has reviewed', () => {
    // The server leaves unreviewed categories out of `checked`: only swearing
    // applies without an admin.
    const unreviewed = ['language']
    expect(summarizePlan([], { checked: unreviewed, filters: ALL })?.text).toBe(
      'Nothing found to skip or mute. Not checked for violence, sex and flashing lights. A help, not a guarantee.',
    )
    const muted = buildCutPlan([mark('language', 3, 10_000, 10_400)], ALL, HOUR)
    expect(summarizePlan(muted, { checked: unreviewed, filters: ALL })?.text).toBe(
      'Will mute language once. Not checked for violence, sex and flashing lights. A help, not a guarantee.',
    )
    // Filtering none of what was checked: still named, never "clean".
    const scenes = { violence: { action: 'skip', minLevel: 1 }, sex: { action: 'skip', minLevel: 1 } } as const
    expect(summarizePlan([], { checked: unreviewed, filters: scenes })).toMatchObject({
      state: 'unchecked',
      text: 'Not checked for violence and sex. Nothing will be skipped.',
    })
  })

  it('says nothing when the person has no filter on', () => {
    expect(summarizePlan([], { checked: CHECKED, filters: undefined })).toBeNull()
    expect(summarizePlan([], { checked: [], filters: { violence: { action: 'off', minLevel: 1 } } })).toBeNull()
  })

  it('says an unchecked film will not be filtered', () => {
    const s = summarizePlan([], { checked: [], filters: ALL })
    expect(s?.state).toBe('unchecked')
    expect(s?.text).toBe('This film has not been checked. Nothing will be skipped.')
    expect(s?.text).toBe(NOTICE_UNCHECKED)
  })

  it('says a checked film with nothing to cut is clean, still as a help not a guarantee', () => {
    const s = summarizePlan([], { checked: CHECKED, filters: ALL })
    expect(s?.state).toBe('clean')
    expect(s?.text).toBe('Nothing found to skip or mute. A help, not a guarantee.')
  })

  it('counts cuts and total time per category', () => {
    const items = [
      mark('violence', 3, 10_000, 40_000),
      mark('violence', 3, 100_000, 140_000),
      mark('violence', 2, 200_000, 230_000),
      mark('violence', 2, 300_000, 330_000),
      ...Array.from({ length: 12 }, (_, i) => mark('language', 2, 400_000 + i * 5000, 400_400 + i * 5000)),
    ]
    const s = summarizePlan(buildCutPlan(items, ALL, HOUR), { checked: CHECKED, filters: ALL })
    expect(s?.state).toBe('cuts')
    expect(s?.text).toBe(
      'Will skip 4 violent moments (2 min 10 s) and mute language 12 times. A help, not a guarantee.',
    )
    expect(s?.categories.violence).toEqual([{ action: 'skip', count: 4, ms: 130_000 }])
    expect(s?.categories.language).toEqual([{ action: 'mute', count: 12, ms: 4800 }])
    expect(s?.skippedMs).toBe(130_000)
    expect(s?.mutedMs).toBe(4800)
  })

  it('uses singular wording and lists several skipped categories', () => {
    const items = [mark('violence', 3, 10_000, 15_000), mark('sex', 2, 60_000, 150_000), mark('flashing', 3, 200_000, 203_000)]
    const s = summarizePlan(buildCutPlan(items, ALL, HOUR), { checked: CHECKED, filters: ALL })
    expect(s?.text).toBe(
      'Will skip 1 violent moment (5 s), 1 sexual moment (1 min 30 s) and 1 flashing sequence (3 s). A help, not a guarantee.',
    )
  })

  it('describes skipped language and a single mute', () => {
    const skipLanguage: FamilyFilters = { language: { action: 'skip', minLevel: 1 } }
    const items = [mark('language', 2, 10_000, 12_000)]
    expect(summarizePlan(buildCutPlan(items, skipLanguage, HOUR), { checked: CHECKED, filters: skipLanguage })?.text).toBe(
      'Will skip 1 moment of strong language (2 s). A help, not a guarantee.',
    )
    expect(summarizePlan(buildCutPlan(items, ALL, HOUR), { checked: CHECKED, filters: ALL })?.text).toBe(
      'Will mute language once. A help, not a guarantee.',
    )
  })

  it('reports the cuts of manual marks on a film no analyzer has run on', () => {
    const s = summarizePlan(buildCutPlan([mark('violence', 3, 10_000, 15_000)], ALL, HOUR), {
      checked: [],
      filters: ALL,
    })
    expect(s?.state).toBe('cuts')
    expect(s?.text).toContain('Will skip 1 violent moment')
  })
})

describe('formatCutDuration', () => {
  it('formats seconds, minutes and hours', () => {
    expect(formatCutDuration(300)).toBe('1 s')
    expect(formatCutDuration(45_000)).toBe('45 s')
    expect(formatCutDuration(120_000)).toBe('2 min')
    expect(formatCutDuration(130_000)).toBe('2 min 10 s')
    expect(formatCutDuration(3_780_000)).toBe('1 h 3 min')
  })
})

describe('AGE_PRESETS', () => {
  it('cuts what each age should not see, and nothing at 17', () => {
    const items = FILTER_CATEGORIES.flatMap((c, i) =>
      [1, 2, 3].map((l) => mark(c, l, (i * 3 + l) * 60_000, (i * 3 + l) * 60_000 + 5_000)),
    )
    const cutsPer = (label: string) => {
      const cuts = buildCutPlan(items, AGE_PRESETS.find((p) => p.label === label)!.filters, HOUR)
      return FILTER_CATEGORIES.map((c) => cuts.filter((k) => k.categories.includes(c)).length)
    }
    // violence, sex, language, flashing: how many of the three levels go.
    expect(cutsPer('Under 8')).toEqual([3, 3, 3, 0])
    expect(cutsPer('8 to 12')).toEqual([1, 3, 1, 0])
    expect(cutsPer('13 to 16')).toEqual([1, 1, 0, 0])
    expect(cutsPer('17 and over')).toEqual([0, 0, 0, 0])
  })
})
