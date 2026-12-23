import { afterEach, describe, expect, it, vi } from 'vitest'
import type { HlsConfig, Loader, PlaylistLoaderContext } from 'hls.js'
import {
  alignLiveStart,
  canStart,
  createLiveCushion,
  createLiveHold,
  nextCushionMode,
  withEarlyStart,
  withPromptPlaylists,
  CUSHION_BUILD_RATE,
  HOLD_CHECK_MS,
  PLAYLIST_HOLD_MS,
  PLAYLIST_RETRY_MS,
} from './liveCushion'

afterEach(() => {
  vi.useRealTimers()
})

function ranges(...r: [number, number][]): TimeRanges {
  return { length: r.length, start: (i) => r[i][0], end: (i) => r[i][1] }
}

describe('withEarlyStart', () => {
  it('asks for the remux playlist at its first segment', () => {
    expect(withEarlyStart('https://api.example/api/iptv/stream/live/10/remux/index.m3u8?t=x')).toBe(
      'https://api.example/api/iptv/stream/live/10/remux/index.m3u8?t=x&start=1',
    )
  })
  it.each(['/api/transcode/session/abc/index.m3u8?t=tok', '/api/iptv/stream/live/10.ts?t=x', '/api/iptv/stream/vod/10/index.m3u8?t=x'])(
    'leaves %s alone',
    (url) => expect(withEarlyStart(url)).toBe(url),
  )
})

describe('nextCushionMode', () => {
  it.each([
    // mode, reserve now, lowest over the window, next
    ['build', 0.1, null, 'build'],
    ['build', 10, null, 'build'], // just after a segment: proves nothing
    ['build', 10, 7.5, 'build'],
    ['build', 10, 8, 'full'],
    ['build', 15, null, 'full'], // a channel with the whole sync window
    ['full', 4, 4, 'full'],
    ['full', 3.9, 3.9, 'build'],
  ] as const)('%s with %s s held (low %s) becomes %s', (mode, reserve, low, next) => {
    expect(nextCushionMode(mode, reserve, low)).toBe(next)
  })
})

describe('canStart', () => {
  it.each([
    ['nothing fetched yet', { buffered: 0, ahead: 8, listed: [2, 2, 2, 2], sinceNews: 0 }, false],
    ['a burst already listed', { buffered: 1, ahead: 3, listed: [1, 1, 1], sinceNews: 0 }, true],
    ['a full window, a segment fetched', { buffered: 2, ahead: 13, listed: [0.6, 3.7, 2.1, 3.4], sinceNews: 0 }, true],
    ['eight seconds listed at once, uneven', { buffered: 1, ahead: 6.1, listed: [1, 7], sinceNews: 0 }, true],
    ['eight seconds in one segment', { buffered: 8, ahead: 8, listed: [8], sinceNews: 0 }, true],
    ['just under eight, the same shape', { buffered: 1, ahead: 5.9, listed: [1, 6.8], sinceNews: 0 }, false],
    ['the same with too little fetched', { buffered: 0.4, ahead: 13, listed: [0.6, 3.7, 2.1, 3.4], sinceNews: 0 }, false],
    ['two even segments, the next not yet due', { buffered: 3.1, ahead: 3.1, listed: [2.002, 2.002], sinceNews: 0 }, true],
    ['one even segment and a part, too early', { buffered: 1.2, ahead: 1.2, listed: [1, 1], sinceNews: 0.7 }, false],
    ['the same, the next one nearly due', { buffered: 1.2, ahead: 1.2, listed: [1, 1], sinceNews: 0.8 }, true],
    ['one segment: the next may be long', { buffered: 1, ahead: 1, listed: [1], sinceNews: 3.4 }, false],
    ['one segment, long enough waited', { buffered: 1, ahead: 1, listed: [1], sinceNews: 3.5 }, true],
    ['two alike by chance, a frame apart', { buffered: 1.64, ahead: 1.64, listed: [0.84, 0.8], sinceNews: 1 }, false],
    ['a segment longer than expected', { buffered: 5, ahead: 5, listed: [5], sinceNews: 0.9 }, false],
    ['a sliver of media, waited out', { buffered: 0.3, ahead: 0.3, listed: [1], sinceNews: 4.2 }, true],
  ])('%s', (_name, view, want) => {
    expect(canStart(view)).toBe(want)
  })
})

describe('createLiveHold', () => {
  function setup() {
    vi.useFakeTimers()
    const video = {
      currentTime: 0,
      playbackRate: 1,
      preservesPitch: true,
      paused: true,
      seeking: false,
      buffered: ranges(),
    }
    const play = vi.fn()
    let edge: number | undefined
    const hold = createLiveHold({ video, edge: () => edge, play, now: () => Date.now() })
    return { video, play, hold, list: (secs: number[], at: number) => ((edge = at), hold.onListed(secs)) }
  }

  it('plays once, when the next segment is sure to arrive in time', () => {
    const { video, play, hold, list } = setup()
    vi.advanceTimersByTime(5000)
    list([1], 1)
    video.buffered = ranges([0, 1])
    vi.advanceTimersByTime(1000)
    expect(play).not.toHaveBeenCalled()
    list([1, 1], 2)
    video.buffered = ranges([0, 2])
    vi.advanceTimersByTime(HOLD_CHECK_MS)
    expect(play).toHaveBeenCalledOnce()
    expect(hold.isHolding()).toBe(false)
    vi.advanceTimersByTime(10_000)
    expect(play).toHaveBeenCalledOnce()
  })

  it('passes a channel that already lists plenty on its first fetched segment', () => {
    const { video, play, list } = setup()
    list([2, 3.4, 0.6, 2, 3.7, 2, 1.3], 30)
    video.currentTime = 15
    video.buffered = ranges([14.9, 17])
    vi.advanceTimersByTime(HOLD_CHECK_MS)
    expect(play).toHaveBeenCalledOnce()
  })

  it.each([[[2, 2, 2, 2]], [[3.7, 0.6, 3.7]], [[1, 7]]])('passes a first playlist of eight seconds (%j) at once', (secs) => {
    const { video, play, list } = setup()
    list(secs, 8)
    vi.advanceTimersByTime(1000)
    expect(play).not.toHaveBeenCalled() // nothing fetched yet
    video.buffered = ranges([0, secs[0]])
    vi.advanceTimersByTime(HOLD_CHECK_MS)
    expect(play).toHaveBeenCalledOnce()
  })

  it('gives way to a viewer who presses play, and to cleanup', () => {
    const early = setup()
    early.video.paused = false
    vi.advanceTimersByTime(HOLD_CHECK_MS)
    expect(early.hold.isHolding()).toBe(false)
    expect(early.play).not.toHaveBeenCalled()
    const gone = setup()
    gone.list([2, 2, 2], 6)
    gone.video.buffered = ranges([0, 6])
    gone.hold.cleanup()
    vi.advanceTimersByTime(1000)
    expect(gone.play).not.toHaveBeenCalled()
  })
})

/** A <video> on a feed that adds `segment` seconds every `segment` seconds,
 *  ticked four times a second like `timeupdate`. */
function watchFeed(held: number, segment = 1) {
  const video = {
    currentTime: 0,
    playbackRate: 1,
    preservesPitch: false,
    paused: false,
    seeking: false,
    end: held,
    get buffered() {
      return ranges([0, this.end])
    },
  }
  let t = 0
  const cushion = createLiveCushion({ video, isCancelled: () => false, now: () => t * 1000 })
  const log = { stalled: 0, rates: [] as number[] }
  const run = (secs: number, feeding = true) => {
    for (let i = 0; i < secs * 4; i += 1) {
      t += 0.25
      if (feeding && t % segment === 0) video.end += segment
      const step = video.paused ? 0 : 0.25 * video.playbackRate
      if (video.currentTime + step > video.end) log.stalled += 0.25
      video.currentTime = Math.min(video.currentTime + step, video.end)
      cushion.onProgress()
      log.rates.push(video.playbackRate)
    }
  }
  cushion.onProgress()
  return { video, cushion, run, log, reserve: () => video.end - video.currentTime }
}

describe('createLiveCushion', () => {
  it.each([1, 2])('builds a reserve from two %s s segments without a stall, never under 0.95x', (segment) => {
    const w = watchFeed(2 * segment, segment)
    expect(w.video.playbackRate).toBe(CUSHION_BUILD_RATE)
    expect(w.video.preservesPitch).toBe(true)
    w.run(170)
    expect(w.video.playbackRate).toBe(1)
    expect(w.reserve()).toBeGreaterThanOrEqual(8)
    expect(w.log.stalled).toBe(0)
    expect(Math.min(...w.log.rates)).toBe(0.95)
    const settled = w.reserve()
    w.run(60)
    expect(w.video.playbackRate).toBe(1)
    expect(w.reserve()).toBeCloseTo(settled, 0)
  })

  it('rebuilds a reserve a feed pause has eaten', () => {
    const w = watchFeed(15)
    w.run(2)
    expect(w.video.playbackRate).toBe(1)
    w.run(12, false)
    expect(w.video.playbackRate).toBe(CUSHION_BUILD_RATE)
    w.run(120)
    expect(w.video.playbackRate).toBe(1)
    expect(w.reserve()).toBeGreaterThanOrEqual(8)
  })

  it('leaves a paused or seeking player and a speed the viewer picked alone', () => {
    const w = watchFeed(1)
    w.video.playbackRate = 1.5
    w.run(5)
    expect(w.video.playbackRate).toBe(1.5)
    w.video.playbackRate = 1
    w.video.paused = true
    w.cushion.onProgress()
    expect(w.video.playbackRate).toBe(1)
    expect(w.cushion.isThin()).toBe(false)
    w.video.paused = false
    w.video.seeking = true
    w.cushion.onProgress()
    expect(w.video.playbackRate).toBe(1)
  })

  it('judges the reserve afresh after a seek', () => {
    const w = watchFeed(1)
    w.run(10)
    expect(w.video.playbackRate).toBe(CUSHION_BUILD_RATE)
    w.cushion.onInterrupt()
    w.video.end = w.video.currentTime + 10
    w.run(4)
    expect(w.video.playbackRate).toBe(CUSHION_BUILD_RATE)
    w.run(2)
    expect(w.video.playbackRate).toBe(1)
  })

  it('gives the speed back on cleanup', () => {
    const w = watchFeed(1)
    w.cushion.cleanup()
    expect(w.video.playbackRate).toBe(1)
  })
})

describe('alignLiveStart', () => {
  it('waits for media, then starts on the first frame', () => {
    const video = { currentTime: 0, seeking: false, buffered: ranges() }
    expect(alignLiveStart(video)).toBe(false)
    video.buffered = ranges([1.9, 3.9])
    expect(alignLiveStart(video)).toBe(true)
    expect(video.currentTime).toBe(1.9)
  })
  it.each([
    ['a hole the browser plays over', 0, false, 0.023],
    ['a start hls.js placed inside the buffer', 12, false, 10],
    ['a seek in flight', 5, true, 10],
  ])('leaves %s alone', (_name, at, seeking, start) => {
    const video = { currentTime: at, seeking, buffered: ranges([start, 20]) }
    alignLiveStart(video)
    expect(video.currentTime).toBe(at)
  })
})

describe('withPromptPlaylists', () => {
  /** A loader that answers at once with the next of `answers` (the last repeats). */
  function setup(answers: string[], thin = true) {
    vi.useFakeTimers()
    const listed: number[][] = []
    let asked = 0
    class Fake {
      context = null
      stats = {}
      load(context: unknown, _config: unknown, callbacks: { onSuccess: (...a: unknown[]) => void }) {
        const data = answers[Math.min(asked, answers.length - 1)]
        asked += 1
        callbacks.onSuccess({ url: 'u', data }, this.stats, context, null)
      }
      abort() {}
      destroy() {}
    }
    const Prompt = withPromptPlaylists(
      Fake as unknown as new (c: HlsConfig) => Loader<PlaylistLoaderContext>,
      () => thin,
      (secs) => listed.push(secs),
      () => Date.now(),
    )
    const got: string[] = []
    const ask = (type = 'level') => {
      const loader = new Prompt({} as HlsConfig)
      loader.load({ type } as unknown as PlaylistLoaderContext, {} as never, {
        onSuccess: (r) => got.push(String(r.data)),
        onError: () => undefined,
        onTimeout: () => undefined,
      })
      return loader
    }
    return { ask, got, listed, asked: () => asked }
  }

  it('asks again until the playlist has news', () => {
    const s = setup(['a', 'a', 'a', 'b'])
    s.ask()
    s.ask()
    expect(s.got).toEqual(['a'])
    vi.advanceTimersByTime(2 * PLAYLIST_RETRY_MS)
    expect(s.got).toEqual(['a', 'b'])
  })

  it('reports what each new playlist lists', () => {
    const [one, two] = ['#EXTINF:1.000000,\ns0', '#EXTINF:1.000000,\ns0\n#EXTINF:3.72,\ns1']
    const s = setup([one, one, two])
    s.ask()
    s.ask()
    vi.advanceTimersByTime(2 * PLAYLIST_RETRY_MS)
    expect(s.listed).toEqual([[1], [1, 3.72]])
  })

  it('hands over an unchanged playlist when the feed has paused', () => {
    const s = setup(['a'])
    s.ask()
    s.ask()
    vi.advanceTimersByTime(PLAYLIST_HOLD_MS + PLAYLIST_RETRY_MS)
    expect(s.got).toEqual(['a', 'a'])
  })

  it('stops asking when aborted', () => {
    const s = setup(['a'])
    s.ask()
    s.ask().abort()
    vi.advanceTimersByTime(PLAYLIST_HOLD_MS * 2)
    expect(s.asked()).toBe(2)
  })

  it('stays out of the way once the cushion is built, and of a source reload', () => {
    const built = setup(['a'], false)
    built.ask()
    built.ask()
    expect(built.got).toEqual(['a', 'a'])
    const thin = setup(['a'])
    thin.ask('manifest')
    thin.ask('manifest')
    expect(thin.got).toEqual(['a', 'a'])
  })
})
