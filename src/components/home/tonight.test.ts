import { afterEach, describe, expect, it, vi } from 'vitest'
import type { TonightItem } from '../../lib/api/tonight'
import { loadRoom, saveRoom, toggleMember, tonightPlayerTitle, tonightProgress } from './tonight'

const SUB = 'apple:me'
const ME = 'h-me'
const SAM = 'h-sam'
const KIT = 'h-kit'

function item(play: Partial<TonightItem['play']>): TonightItem {
  return {
    kind: 'tv',
    tmdbId: 1399,
    title: 'Harbour',
    year: 2022,
    posterPath: null,
    reason: 'next up · S2 E4',
    score: 0.5,
    resume: false,
    play: { mediaKind: 'episode', mediaId: 7, season: 2, episode: 4, positionSecs: 0, durationSecs: 1500, ...play },
  }
}

afterEach(() => vi.unstubAllGlobals())

describe('the remembered room', () => {
  it('round-trips per member and survives broken storage', () => {
    const map = new Map<string, string>()
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => void map.set(k, v),
    })
    expect(loadRoom(SUB)).toEqual([])
    saveRoom(SUB, [ME, SAM])
    expect(loadRoom(SUB)).toEqual([ME, SAM])
    expect(loadRoom('google:sam')).toEqual([])
    map.set(`eex.tonight.room:${SUB}`, '{"not":"a list"}')
    expect(loadRoom(SUB)).toEqual([])
    map.set(`eex.tonight.room:${SUB}`, '[1, "h-kit", null]')
    expect(loadRoom(SUB)).toEqual([KIT])

    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('denied')
      },
      setItem: () => {
        throw new Error('denied')
      },
    })
    expect(loadRoom(SUB)).toEqual([])
    expect(() => saveRoom(SUB, [ME])).not.toThrow()
  })

  it('toggles others in and out but never the signed-in member', () => {
    expect(toggleMember([ME], ME, SAM)).toEqual([ME, SAM])
    expect(toggleMember([ME, SAM, KIT], ME, SAM)).toEqual([ME, KIT])
    expect(toggleMember([ME, SAM], ME, ME)).toEqual([ME, SAM])
    expect(toggleMember([SAM, SAM], ME, KIT)).toEqual([ME, SAM, KIT])
  })
})

describe('a Tonight card', () => {
  it('names the episode a click plays', () => {
    expect(tonightPlayerTitle(item({}))).toBe('Harbour · S2 · E4')
    expect(tonightPlayerTitle(item({ mediaKind: 'movie', season: null, episode: null }))).toBe('Harbour')
  })

  it('shows progress only for something already started', () => {
    expect(tonightProgress(item({}))).toBeNull()
    expect(tonightProgress(item({ positionSecs: 375 }))).toBe(0.25)
    expect(tonightProgress(item({ positionSecs: 9999 }))).toBe(1)
    expect(tonightProgress(item({ positionSecs: 60, durationSecs: null }))).toBeNull()
  })
})
