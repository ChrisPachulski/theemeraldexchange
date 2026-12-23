import { describe, expect, it } from 'vitest'
import type { DvrRecording, DvrRule } from './api/dvr'
import { channelNumber } from './channelNumber'
import {
  clockTime,
  conflictLine,
  dayLabel,
  episodeLabel,
  failureLine,
  groupByDay,
  missingLine,
  ruleSummary,
  tunersTaken,
} from './dvrText'

const NOON = new Date(2026, 9, 10, 12).getTime()
const at = (h: number) => new Date(NOON + h * 3_600_000).toISOString()

function rec(id: string, from: number, to: number, over: Partial<DvrRecording> = {}): DvrRecording {
  return {
    id,
    channel_stream_id: 1,
    channel_name: 'KEX',
    title: id,
    start_utc: at(from),
    stop_utc: at(to),
    status: 'scheduled',
    file_path: null,
    error: null,
    created_at: at(0),
    updated_at: at(0),
    ...over,
  }
}
const lost = (over: Partial<DvrRecording> = {}) =>
  rec('loser', 1, 3, { conflict: { lost_to: 'a', lost_to_title: 'Game', reason: 'no_tuner' }, ...over })

describe('conflictLine', () => {
  it.each([
    [[rec('a', 1, 2)], 'the only tuner is in use'],
    [[rec('a', 1, 2), rec('b', 1, 4)], 'both tuners are in use'],
    [[rec('a', 0, 4), rec('b', 1, 4), rec('c', 2, 3)], 'all 3 tuners are in use'],
  ])('names the winner, the time and the count', (others, why) => {
    const r = lost()
    expect(conflictLine(r, [r, ...others])).toBe(`Lost to Game at ${clockTime(r.start_utc)} because ${why}.`)
  })

  it('counts what overlaps at one moment, not everything in the window', () => {
    const r = lost()
    expect(tunersTaken(r, [r, rec('a', 1, 2), rec('b', 2, 3)])).toBe(1)
    // Other losers, finished rows and neighbours hold no tuner.
    expect(tunersTaken(r, [r, rec('a', 1, 2), lost({ id: 'x' }), rec('d', 1, 2, { status: 'completed' }), rec('n', 3, 4)])).toBe(1)
  })

  it('says so when nothing can be named', () => {
    const r = lost({ conflict: { lost_to: null, lost_to_title: null, reason: 'no_tuner' } })
    expect(conflictLine(r, [r])).toBe(`No tuner is free at ${clockTime(r.start_utc)}.`)
    expect(conflictLine(lost(), [])).toContain('every tuner is in use')
    const gone = lost({ conflict: { lost_to: null, lost_to_title: null, reason: 'tuner_removed' } })
    expect(conflictLine(gone, [gone])).toBe('The tuner for this channel was removed.')
  })
})

describe('missingLine', () => {
  const gap = (secs: number, reason: string) => ({ start_utc: at(0), stop_utc: at(1), secs, reason })
  it('gives minutes and every reason, the longest first', () => {
    expect(missingLine({ partial: true, gap_secs: 372, gaps: [gap(72, 'not_started'), gap(300, 'stall: no data for 20s')] })).toBe(
      '6 minutes are missing because the signal dropped out and the recording started late.',
    )
  })
  it('handles one minute, moments, unknown reasons and complete recordings', () => {
    expect(missingLine({ partial: true, gap_secs: 60 })).toBe('1 minute is missing.')
    expect(missingLine({ partial: true, gaps: [gap(9, 'exit code=1')] })).toBe(
      'Less than a minute is missing because the channel’s stream broke off.',
    )
    expect(missingLine({ partial: false, gap_secs: 1 })).toBeNull()
  })
})

describe('groupByDay', () => {
  it('puts what is recording first, then local days soonest first', () => {
    const days = groupByDay([rec('d', 48, 49), rec('b', 20, 21), rec('a', 1, 2), rec('now', -14, 1, { status: 'recording' })], NOON)
    expect(days.map((d) => d.recordings.map((r) => r.id))).toEqual([['now'], ['a'], ['b'], ['d']])
    expect(days.slice(0, 3).map((d) => d.label)).toEqual(['Now', 'Today', 'Tomorrow'])
    expect(days[3].label).toBe(dayLabel(at(48), NOON))
  })
})

describe('labels', () => {
  it('episodes, failures and rules', () => {
    expect(episodeLabel({ season: 2, episode: 5, sub_title: 'Fog' })).toBe('S2 E5 -- Fog')
    expect(episodeLabel({ season: null, episode: 5, sub_title: null })).toBe('Episode 5')
    expect(episodeLabel({})).toBeNull()
    expect(failureLine(rec('x', 0, 1, { error: 'conflict: no_tuner, lost to y' }))).toBe('No tuner was free when it aired.')
    expect(failureLine(rec('x', 0, 1, { error: 'tuner removed: no longer set up' }))).toBe('The tuner for this channel was removed.')
    const rule = { new_only: false, any_channel: true, keep_last: null, priority: 7 } as DvrRule
    expect(ruleSummary(rule)).toBe('All episodes -- Any channel -- Keep all -- Custom (7) priority')
  })
  it('an antenna channel goes by its broadcast number', () => {
    expect(channelNumber({ num: 5001, source: 'tuner', guide_number: '5.1' })).toBe('5.1')
    expect(channelNumber({ num: 101 })).toBe('101')
    expect(channelNumber({ num: 0 })).toBe('')
  })
})
