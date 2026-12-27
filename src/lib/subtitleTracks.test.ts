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

  it('keeps an opening OCR preview alone, and drops it if its matching full track is also in the grant', () => {
    const preview = track('opening-ocr-0', { source: 'ocr' })
    const full = track('ocr-0', { source: 'ocr' })
    expect(grantSubtitleTracks({ subtitles: [preview], subtitle: null })).toEqual([preview])
    expect(grantSubtitleTracks({ subtitles: [preview, full], subtitle: null })).toEqual([full])
  })
})

describe('mergeSubtitleTracks', () => {
  it('updates a selected partial track while ignoring a stale poll', () => {
    const first = track('opening-ocr-4-r15000', { source: 'ocr' })
    const next = track('opening-ocr-4-r19000', { source: 'ocr' })
    const complete = track('ocr-4', { source: 'ocr' })
    expect(mergeSubtitleTracks([first], [next])).toEqual([next])
    expect(mergeSubtitleTracks([next], [first])).toEqual([next])
    expect(findPickedTrack([next], first)).toBe(next)
    expect(mergeSubtitleTracks([next], [complete])).toEqual([complete])
  })

  it('takes the server order, keeps known tracks as they are, and never drops one', () => {
    const known = [track('emb-3'), track('emb-2')]
    const merged = mergeSubtitleTracks(known, [track('emb-1'), track('emb-2', { url: 'http://api.test/new' })])
    expect(merged.map((t) => t.key)).toEqual(['emb-1', 'emb-2', 'emb-3'])
    expect(merged[1]).toBe(known[1])
  })

  it('keeps an opening OCR preview until its matching full track arrives, then removes it', () => {
    const preview0 = track('opening-ocr-0', { source: 'ocr' })
    const preview12 = track('opening-ocr-12', { source: 'ocr' })
    const keptOnEmpty = mergeSubtitleTracks([preview0], [])
    expect(keptOnEmpty).toEqual([preview0])
    expect(keptOnEmpty[0]).toBe(preview0)

    const keptOnSame = mergeSubtitleTracks([preview0], [track('opening-ocr-0', { source: 'ocr', url: 'http://api.test/new' })])
    expect(keptOnSame[0]).toBe(preview0)

    const replaced = mergeSubtitleTracks([preview0, preview12], [track('ocr-0', { source: 'ocr' })])
    expect(replaced.map((t) => t.key)).toEqual(['ocr-0', 'opening-ocr-12'])
    expect(replaced[1]).toBe(preview12)

    const finished = mergeSubtitleTracks(replaced, [track('ocr-0', { source: 'ocr' }), track('ocr-12', { source: 'ocr' })])
    expect(finished.map((t) => t.key)).toEqual(['ocr-0', 'ocr-12'])
    expect(finished[0]).toBe(replaced[0])
  })

  it('replaces only the matching preview among multiple same-language tracks and retains ordinary tracks', () => {
    const embedded = track('emb-1', { language: 'eng' })
    const preview2 = track('opening-ocr-2', { language: 'eng', source: 'ocr' })
    const preview5 = track('opening-ocr-5', { language: 'eng', source: 'ocr' })
    const merged = mergeSubtitleTracks(
      [embedded, preview2, preview5],
      [track('emb-1', { language: 'eng', url: 'http://api.test/new' }), track('ocr-2', { language: 'eng', source: 'ocr' })],
    )
    expect(merged.map((t) => t.key)).toEqual(['emb-1', 'ocr-2', 'opening-ocr-5'])
    expect(merged[0]).toBe(embedded)
    expect(merged[2]).toBe(preview5)
  })

  it('drops a superseded preview listed beside its full track and ignores a stale preview after full arrived', () => {
    const full = track('ocr-2', { source: 'ocr' })
    const both = mergeSubtitleTracks([], [track('opening-ocr-2', { source: 'ocr' }), full])
    expect(both).toEqual([full])

    const stale = mergeSubtitleTracks([full], [track('opening-ocr-2', { source: 'ocr' })])
    expect(stale).toEqual([full])
    expect(stale[0]).toBe(full)
  })

  it('ignores non-ocr sources and arbitrary keys that do not match the exact preview/full syntax', () => {
    const nonOcrPreview = track('opening-ocr-2', { source: 'embedded' })
    const malformed = [
      track('opening-ocr-', { source: 'ocr' }),
      track('opening-ocr--2', { source: 'ocr' }),
      track('opening-ocr-+2', { source: 'ocr' }),
      track('opening-ocr-2a', { source: 'ocr' }),
      track('x-opening-ocr-2', { source: 'ocr' }),
    ]
    const merged = mergeSubtitleTracks([nonOcrPreview, ...malformed], [track('ocr-2', { source: 'ocr' })])
    expect(merged.map((t) => t.key)).toEqual([
      'ocr-2',
      'opening-ocr-2',
      'opening-ocr-',
      'opening-ocr--2',
      'opening-ocr-+2',
      'opening-ocr-2a',
      'x-opening-ocr-2',
    ])

    const realPreview = track('opening-ocr-2', { source: 'ocr' })
    const nonMatchingFulls = [
      track('ocr-2', { source: 'embedded' }),
      track('ocr-2a', { source: 'ocr' }),
      track('ocr--2', { source: 'ocr' }),
      track('x-ocr-2', { source: 'ocr' }),
    ]
    const kept = mergeSubtitleTracks([realPreview], nonMatchingFulls)
    expect(kept.map((t) => t.key)).toEqual(['ocr-2', 'ocr-2a', 'ocr--2', 'x-ocr-2', 'opening-ocr-2'])
    expect(kept[kept.length - 1]).toBe(realPreview)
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

  it('prefers the matching full OCR track when the viewer picked its preview, even among same-language tracks', () => {
    const preview2 = track('opening-ocr-2', { language: 'eng', source: 'ocr' })
    const preview5 = track('opening-ocr-5', { language: 'eng', source: 'ocr' })
    const emb = track('emb-1', { language: 'eng' })
    const full1 = track('ocr-1', { language: 'eng', source: 'ocr' })
    const full2 = track('ocr-2', { language: 'eng', source: 'ocr' })

    // Still on preview before full arrives
    expect(findPickedTrack([emb, preview2, preview5], preview2)?.key).toBe('opening-ocr-2')
    // Switches to matching full over earlier same-language embedded and OCR tracks
    expect(findPickedTrack([emb, full1, full2, preview5], preview2)?.key).toBe('ocr-2')
    // Prefers matching full even if preview is still present in the list
    expect(findPickedTrack([preview2, full2], preview2)?.key).toBe('ocr-2')
    // Works when source is omitted on a minimal SubtitlePick
    const minimalPick = { key: 'opening-ocr-2', language: 'eng', forced: false, sdh: false }
    expect(findPickedTrack([emb, full1, full2], minimalPick)?.key).toBe('ocr-2')
  })

  it('does not upgrade non-ocr or malformed preview picks to a full track', () => {
    const emb = track('emb-1', { language: 'eng' })
    const full2 = track('ocr-2', { language: 'eng', source: 'ocr' })
    const nonOcrFull2 = track('ocr-2', { language: 'eng', source: 'embedded' })
    const ocrPreview2 = track('opening-ocr-2', { language: 'eng', source: 'ocr' })
    const nonOcrPreview2 = track('opening-ocr-2', { language: 'eng', source: 'embedded' })

    expect(findPickedTrack([emb, full2], nonOcrPreview2)?.key).toBe('emb-1')
    expect(findPickedTrack([emb, nonOcrFull2], ocrPreview2)?.key).toBe('emb-1')
    expect(findPickedTrack([ocrPreview2, nonOcrFull2], ocrPreview2)?.key).toBe('opening-ocr-2')
    expect(findPickedTrack([emb, full2], track('opening-ocr-2a', { language: 'eng', source: 'ocr' }))?.key).toBe('emb-1')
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

  it('labels valid OCR opening previews without changing full OCR or non-matching labels', () => {
    expect(
      subtitleLabels([
        track('opening-ocr-2', { source: 'ocr' }),
        track('opening-ocr-5', { source: 'ocr' }),
        track('ocr-2', { source: 'ocr' }),
        track('opening-ocr-2', { source: 'embedded' }),
        track('opening-ocr-foo', { source: 'ocr' }),
      ]),
    ).toEqual([
      { name: 'English', origin: 'Opening captions' },
      { name: 'English 2', origin: 'Opening captions' },
      { name: 'English', origin: 'Read from images' },
      { name: 'English', origin: null },
      { name: 'English 2', origin: 'Read from images' },
    ])
  })
})

describe('pollSubtitleTracks', () => {
  it('checks once a second for thirty seconds even when an unrelated track is available', async () => {
    const fetchList = vi.fn().mockResolvedValue({ tracks: [track('emb-1')], pending: true })
    const stop = pollSubtitleTracks({ fetchList, onList: vi.fn(), opening: true })
    await vi.advanceTimersByTimeAsync(30_000)
    expect(fetchList).toHaveBeenCalledTimes(31)
    await vi.advanceTimersByTimeAsync(999)
    expect(fetchList).toHaveBeenCalledTimes(31)
    await vi.advanceTimersByTimeAsync(1)
    expect(fetchList).toHaveBeenCalledTimes(32)
    stop()
  })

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

  it('delivers an opening preview while pending, then replaces it with the full track when ready', async () => {
    const preview = track('opening-ocr-2', { source: 'ocr' })
    const full = track('ocr-2', { source: 'ocr' })
    const fetchList = vi
      .fn()
      .mockResolvedValueOnce({ tracks: [preview], pending: true })
      .mockResolvedValueOnce({ tracks: [full], pending: false })
    let known: PlaybackSubtitleTrack[] = []
    const updates: Array<{ keys: string[]; pending: boolean }> = []
    pollSubtitleTracks({
      fetchList,
      onList: (update) => {
        known = mergeSubtitleTracks(known, update.tracks)
        updates.push({ keys: known.map((t) => t.key), pending: update.pending })
      },
    })
    await vi.advanceTimersByTimeAsync(2_000)
    expect(fetchList).toHaveBeenCalledTimes(2)
    expect(updates).toEqual([
      { keys: ['opening-ocr-2'], pending: true },
      { keys: ['ocr-2'], pending: false },
    ])
    expect(findPickedTrack(known, preview)?.key).toBe('ocr-2')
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
