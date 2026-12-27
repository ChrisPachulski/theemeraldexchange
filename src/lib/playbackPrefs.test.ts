import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  DEFAULT_PLAYBACK_PREFS,
  canonicalLanguage,
  getPictureSubtitleWait,
  getPlaybackPrefs,
  parsePlaybackPrefs,
  preferredTrackIndex,
  rememberShowSubtitle,
  setPictureSubtitleWait,
  setPlaybackPrefs,
  showTrackMemory,
  startupSubtitleIndex,
  subtitleCueVars,
  type SubtitleTrackInfo,
} from './playbackPrefs'

function memoryStorage() {
  const map = new Map<string, string>()
  return {
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => void map.set(k, v),
  }
}

beforeEach(() => {
  vi.stubGlobal('localStorage', memoryStorage())
})

describe('playback prefs storage', () => {
  it('defaults when nothing (or garbage) is stored', () => {
    expect(getPlaybackPrefs()).toEqual(DEFAULT_PLAYBACK_PREFS)
    expect(parsePlaybackPrefs('not json')).toEqual(DEFAULT_PLAYBACK_PREFS)
    expect(parsePlaybackPrefs(JSON.stringify({ speed: 3, subtitleMode: 'sometimes' }))).toEqual(
      DEFAULT_PLAYBACK_PREFS,
    )
  })

  it('keeps only an offered Quality cap, defaulting to Original', () => {
    expect(DEFAULT_PLAYBACK_PREFS.maxBitrate).toBe(0)
    expect(parsePlaybackPrefs(JSON.stringify({ maxBitrate: 8_000_000 })).maxBitrate).toBe(8_000_000)
    expect(parsePlaybackPrefs(JSON.stringify({ maxBitrate: 5_000_000 })).maxBitrate).toBe(0)
    expect(parsePlaybackPrefs(JSON.stringify({ maxBitrate: '8000000' })).maxBitrate).toBe(0)
  })

  it('persists a patch and returns a stable snapshot until it changes', () => {
    const before = getPlaybackPrefs()
    expect(getPlaybackPrefs()).toBe(before)
    setPlaybackPrefs({ speed: 1.5, autoplayNext: false })
    const after = getPlaybackPrefs()
    expect(after).not.toBe(before)
    expect(after).toMatchObject({ speed: 1.5, autoplayNext: false, subtitleMode: 'off' })
  })

  it('degrades to defaults when storage throws', () => {
    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('denied')
      },
      setItem: () => {
        throw new Error('denied')
      },
    })
    expect(() => setPlaybackPrefs({ speed: 2 })).not.toThrow()
    expect(getPlaybackPrefs()).toEqual(DEFAULT_PLAYBACK_PREFS)
  })

  it('remembers a per-show subtitle language or an explicit Off', () => {
    expect(showTrackMemory(7)).toBeNull()
    rememberShowSubtitle(7, 'es')
    rememberShowSubtitle(8, null)
    expect(showTrackMemory(7)).toEqual({ subtitleLanguage: 'es' })
    expect(showTrackMemory(8)).toEqual({ subtitleOff: true })
    rememberShowSubtitle(7, 'es', { forced: false, sdh: true })
    expect(showTrackMemory(7)).toEqual({ subtitleLanguage: 'es', subtitleSdh: true })
    rememberShowSubtitle(7, null)
    expect(showTrackMemory(7)).toEqual({ subtitleOff: true })
  })

  it('persists picture-subtitle wait separately per user sub without changing global prefs', () => {
    expect(getPictureSubtitleWait('plex:1001')).toBe(false)
    expect(getPictureSubtitleWait('')).toBe(false)
    expect(getPictureSubtitleWait(null)).toBe(false)

    setPictureSubtitleWait('plex:1001', true)
    expect(getPictureSubtitleWait('plex:1001')).toBe(true)
    expect(getPictureSubtitleWait('plex:2002')).toBe(false)
    expect(getPlaybackPrefs()).toEqual(DEFAULT_PLAYBACK_PREFS)
    expect(localStorage.getItem('eex.playback')).toBeNull()

    setPictureSubtitleWait('plex:1001', false)
    expect(getPictureSubtitleWait('plex:1001')).toBe(false)

    // Blank sub is ignored, and disabled/missing storage degrades safely to false.
    setPictureSubtitleWait('   ', true)
    expect(getPictureSubtitleWait('   ')).toBe(false)
    vi.stubGlobal('localStorage', {
      getItem: () => { throw new Error('denied') },
      setItem: () => { throw new Error('denied') },
    })
    expect(() => setPictureSubtitleWait('plex:1001', true)).not.toThrow()
    expect(getPictureSubtitleWait('plex:1001')).toBe(false)
  })
})

describe('language matching', () => {
  it('canonicalises ISO 639-2 and region tags', () => {
    expect(canonicalLanguage('eng')).toBe('en')
    expect(canonicalLanguage('fre')).toBe('fr')
    expect(canonicalLanguage('pt-BR')).toBe('pt')
    expect(canonicalLanguage('EN')).toBe('en')
  })

  it('picks by tag first, then by label', () => {
    expect(preferredTrackIndex([{ language: 'fra' }, { language: 'eng' }], 'en')).toBe(1)
    expect(preferredTrackIndex([{ label: 'Commentary' }, { label: 'English 5.1' }], 'en')).toBe(1)
    expect(preferredTrackIndex([{ language: 'ja' }], 'en')).toBe(-1)
    expect(preferredTrackIndex([{ language: 'en' }], '')).toBe(-1)
  })
})

describe('startupSubtitleIndex', () => {
  const tracks = [{ language: 'eng' }, { language: 'spa' }]
  const prefs = { subtitleMode: 'off' as const, subtitleLanguage: 'en', audioLanguage: 'en' }

  it('shows nothing with mode Off and no memory', () => {
    expect(startupSubtitleIndex({ tracks, memory: null, prefs, playingAudioLanguage: 'ja' })).toBe(-1)
  })

  it('Always shows the preferred language', () => {
    const p = { ...prefs, subtitleMode: 'always' as const, subtitleLanguage: 'es' }
    expect(startupSubtitleIndex({ tracks, memory: null, prefs: p, playingAudioLanguage: null })).toBe(1)
  })

  it('foreign-audio mode only fires when the playing audio is known and foreign', () => {
    const p = { ...prefs, subtitleMode: 'foreignOnly' as const }
    expect(startupSubtitleIndex({ tracks, memory: null, prefs: p, playingAudioLanguage: 'jpn' })).toBe(0)
    expect(startupSubtitleIndex({ tracks, memory: null, prefs: p, playingAudioLanguage: 'eng' })).toBe(-1)
    expect(startupSubtitleIndex({ tracks, memory: null, prefs: p, playingAudioLanguage: null })).toBe(-1)
  })

  it('per-show memory beats prefs, and a remembered Off turns everything off', () => {
    const p = { ...prefs, subtitleMode: 'always' as const }
    expect(
      startupSubtitleIndex({ tracks, memory: { subtitleOff: true }, prefs: p, playingAudioLanguage: null }),
    ).toBe(-1)
    expect(
      startupSubtitleIndex({ tracks, memory: { subtitleLanguage: 'es' }, prefs, playingAudioLanguage: null }),
    ).toBe(1)
  })

  const start = (
    list: SubtitleTrackInfo[],
    over: Partial<Parameters<typeof startupSubtitleIndex>[0]> = {},
  ) => startupSubtitleIndex({ tracks: list, memory: null, prefs, playingAudioLanguage: null, ...over })
  const always = { ...prefs, subtitleMode: 'always' as const }

  it('prefers people over text from images over speech recognition, whatever the order', () => {
    const gen = { language: 'en', source: 'generated' as const }
    const ocr = { language: 'eng', source: 'ocr' as const }
    const human = { language: 'eng', source: 'external' as const }
    expect(start([gen, ocr, human], { prefs: always })).toBe(2)
    expect(start([gen, ocr], { prefs: always })).toBe(1)
    expect(start([gen], { prefs: always })).toBe(0)
    // Even its SDH variant beats the others; a plain one beats SDH.
    expect(start([ocr, { ...human, sdh: true }], { prefs: always })).toBe(1)
    expect(start([{ ...human, sdh: true }, human], { prefs: always })).toBe(1)
  })

  it('takes a full track over a forced one, unless forced is all there is', () => {
    const forced = { language: 'en', forced: true }
    expect(start([forced, { language: 'en', source: 'generated' }], { prefs: always })).toBe(1)
    expect(start([forced], { prefs: always })).toBe(0)
  })

  it('with full subtitles off, a forced track in the audio language comes on', () => {
    const list = [{ language: 'spa', forced: true }, { language: 'eng', forced: true }, { language: 'eng' }]
    expect(start(list)).toBe(1) // audio unknown: the viewer's audio language
    expect(start(list, { playingAudioLanguage: 'es' })).toBe(0)
    expect(start([list[0], list[2]])).toBe(-1) // Spanish forced lines are no use over English audio
    expect(start([{ forced: true }])).toBe(0) // untagged: made for this file
    expect(start(list, { memory: { subtitleOff: true } })).toBe(-1)
    // Audio language "Original" and nothing known: any forced track.
    expect(start([list[0]], { prefs: { ...prefs, audioLanguage: '' } })).toBe(0)
  })

  it('a remembered variant finds the same kind of track in the next episode', () => {
    const list = [{ language: 'eng' }, { language: 'eng', sdh: true }, { language: 'eng', forced: true }, {}]
    expect(start(list, { memory: { subtitleLanguage: 'eng', subtitleSdh: true } })).toBe(1)
    expect(start(list, { memory: { subtitleLanguage: 'eng', subtitleForced: true } })).toBe(2)
    expect(start(list, { memory: { subtitleLanguage: 'und' } })).toBe(3)
    // Values saved before variants were kept.
    expect(start(list, { memory: { subtitleLanguage: 'en' } })).toBe(0)
  })

  it('finds an untagged track whose title names the language', () => {
    expect(start([{ title: 'Commentary' }, { title: 'English (full)' }], { prefs: always })).toBe(1)
  })
})

describe('subtitleCueVars', () => {
  it('is null for all-default appearance (system styling stays in charge)', () => {
    expect(subtitleCueVars(DEFAULT_PLAYBACK_PREFS)).toBeNull()
  })

  it('emits only the overridden properties', () => {
    expect(
      subtitleCueVars({ subtitleSize: 'large', subtitleColor: 'white', subtitleBackground: 'solid' }),
    ).toEqual({ '--cue-size': '140%', '--cue-bg': '#000' })
  })
})
