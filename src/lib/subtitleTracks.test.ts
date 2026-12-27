import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { PlaybackSubtitleTrack } from './api/media'
import {
  MAX_SUBTITLE_POLL_FAILURES,
  MAX_SUBTITLE_POLLS,
  SUBTITLE_POLL_MAX_DELAY_MS,
  findPickedTrack,
  grantSubtitleTracks,
  mergeSubtitleTracks,
  pollSubtitleTracks,
  subtitleLabels,
  subtitlePollDelayMs,
} from './subtitleTracks'

const track = (key: string, over: Partial<PlaybackSubtitleTrack> = {}): PlaybackSubtitleTrack => ({
  key,
  url: `http://api.test/subs/${key}.vtt?t=T`,
  language: 'eng',
  title: null,
  forced: false,
  sdh: false,
  source: 'embedded',
  shifted: false,
  ...over,
})

describe('grantSubtitleTracks', () => {
  const legacy = { url: 'http://api.test/subtitles.vtt?t=T', language: 'eng', forced: true }
  it('uses the list, else the single legacy track, else nothing', () => {
    expect(grantSubtitleTracks({ subtitles: [track('emb-2')], subtitle: legacy })).toEqual([track('emb-2')])
    for (const subtitles of [undefined, []]) {
      expect(grantSubtitleTracks({ subtitles, subtitle: legacy })).toEqual([
        track('legacy', { url: legacy.url, forced: true }),
      ])
    }
    expect(grantSubtitleTracks({ subtitle: null })).toEqual([])
    expect(grantSubtitleTracks(null)).toEqual([])
  })
})

describe('mergeSubtitleTracks', () => {
  it('takes the server order, keeps known tracks as they are, and never drops one', () => {
    const known = [track('emb-3'), track('emb-2')]
    const merged = mergeSubtitleTracks(known, [track('emb-1'), track('emb-2', { url: 'http://api.test/new' })])
    expect(merged.map((t) => t.key)).toEqual(['emb-1', 'emb-2', 'emb-3'])
    expect(merged[1]).toBe(known[1])
  })
})

describe('findPickedTrack', () => {
  it('finds the key, else the same language and kind', () => {
    const list = [track('a', { language: 'es' }), track('b', { sdh: true }), track('c', { forced: true })]
    expect(findPickedTrack(list, track('c'))?.key).toBe('c')
    expect(findPickedTrack(list, track('legacy', { language: 'en' }))?.key).toBe('b')
    expect(findPickedTrack(list, track('legacy', { forced: true }))?.key).toBe('c')
    expect(findPickedTrack(list, track('legacy', { language: 'fr' }))).toBeNull()
    expect(findPickedTrack(list, track('legacy', { language: null }))).toBeNull()
  })
})

describe('subtitleLabels', () => {
  const name = (over: Partial<PlaybackSubtitleTrack>) => subtitleLabels([track('k', over)])[0].name

  it('names the language, then the title, then Forced and SDH', () => {
    expect(name({})).toBe('English')
    expect(name({ title: 'Signs & Songs', forced: true })).toBe('English · Signs & Songs · Forced')
    expect(name({ language: 'fre', sdh: true })).toBe('French · SDH')
    expect(name({ language: 'pt-BR' })).toBe('Brazilian Portuguese')
  })

  it('drops a title that repeats the language or a flag, and never says a flag twice', () => {
    expect(name({ title: 'English' })).toBe('English')
    expect(name({ title: 'English (SDH)', sdh: true })).toBe('English · SDH')
    expect(name({ title: 'Forced', forced: true })).toBe('English · Forced')
    expect(name({ title: 'Commentary SDH', sdh: true })).toBe('English · Commentary SDH')
    expect(name({ language: 'jpn', title: '日本語' })).toBe('Japanese · 日本語')
  })

  it('copes with a track that names no language', () => {
    expect(name({ language: null, title: 'Commentary' })).toBe('Commentary')
    expect(name({ language: null })).toBe('Unknown language')
    expect(name({ language: 'und', forced: true })).toBe('Unknown language · Forced')
  })

  it('says how a machine made the text, and numbers look-alikes', () => {
    expect(
      subtitleLabels([track('1'), track('2'), track('3', { source: 'ocr' }), track('4', { source: 'generated' })]),
    ).toEqual([
      { name: 'English', origin: null },
      { name: 'English 2', origin: null },
      { name: 'English', origin: 'Read from images' },
      { name: 'English', origin: 'Auto-generated' },
    ])
  })
})

describe('pollSubtitleTracks', () => {
  beforeEach(() => vi.useFakeTimers())
  afterEach(() => vi.useRealTimers())
  const none = { tracks: [], pending: false }

  it('asks at once, then backs off to a minute', () => {
    expect([0, 1, 2, 3].map(subtitlePollDelayMs)).toEqual([0, 1000, 2000, 4000])
    expect(subtitlePollDelayMs(40)).toBe(SUBTITLE_POLL_MAX_DELAY_MS)
  })

  it('asks once when the list is complete', async () => {
    const fetchList = vi.fn().mockResolvedValue(none)
    const onList = vi.fn()
    pollSubtitleTracks({ fetchList, onList })
    expect(fetchList).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(3_600_000)
    expect(fetchList).toHaveBeenCalledTimes(1)
    expect(onList).toHaveBeenCalledExactlyOnceWith(none)
  })

  it('is bounded while the server stays pending, and marks the end exhausted', async () => {
    const fetchList = vi.fn().mockResolvedValue({ tracks: [], pending: true })
    const onList = vi.fn()
    pollSubtitleTracks({ fetchList, onList })
    await vi.advanceTimersByTimeAsync(24 * 3_600_000)
    expect(fetchList).toHaveBeenCalledTimes(MAX_SUBTITLE_POLLS)
    expect(onList).toHaveBeenLastCalledWith({ tracks: [], pending: false, exhausted: true })
  })

  it('rides out failures, but not for ever, and reports failure at the end', async () => {
    const fetchList = vi.fn().mockResolvedValue({ ...none, failed: true })
    const onList = vi.fn()
    pollSubtitleTracks({ fetchList, onList })
    await vi.advanceTimersByTimeAsync(3_600_000)
    expect(fetchList).toHaveBeenCalledTimes(MAX_SUBTITLE_POLL_FAILURES)
    expect(onList).toHaveBeenNthCalledWith(1, { tracks: [], pending: true, failed: true })
    expect(onList).toHaveBeenLastCalledWith({ tracks: [], pending: false, failed: true })
  })

  it('bounds polling and reports failure when fetchList rejects', async () => {
    const fetchList = vi.fn().mockRejectedValue(new Error('network down'))
    const onList = vi.fn()
    pollSubtitleTracks({ fetchList, onList })
    await vi.advanceTimersByTimeAsync(3_600_000)
    expect(fetchList).toHaveBeenCalledTimes(MAX_SUBTITLE_POLL_FAILURES)
    expect(onList).toHaveBeenLastCalledWith({ tracks: [], pending: false, failed: true })
  })

  it('stopping aborts the request in flight and drops its answer or rejection', async () => {
    let answer: (v: typeof none) => void = () => undefined
    const fetchList = vi.fn((signal: AbortSignal) => {
      void signal
      return new Promise<typeof none>((resolve) => (answer = resolve))
    })
    const onList = vi.fn()
    const stop = pollSubtitleTracks({ fetchList, onList })
    await vi.advanceTimersByTimeAsync(1000)
    stop()
    expect(fetchList.mock.calls[0][0].aborted).toBe(true)
    answer(none)
    await vi.advanceTimersByTimeAsync(60_000)
    expect(onList).not.toHaveBeenCalled()
    expect(fetchList).toHaveBeenCalledTimes(1)

    let fail: (err: Error) => void = () => undefined
    const rejecting = vi.fn(() => new Promise<typeof none>((_resolve, reject) => (fail = reject)))
    const stopReject = pollSubtitleTracks({ fetchList: rejecting, onList })
    await vi.advanceTimersByTimeAsync(1000)
    stopReject()
    fail(new Error('aborted'))
    await vi.advanceTimersByTimeAsync(60_000)
    expect(onList).not.toHaveBeenCalled()
    expect(rejecting).toHaveBeenCalledTimes(1)
  })
})
