import { afterEach, describe, expect, it, vi } from 'vitest'
import type { HlsConfig, Loader, PlaylistLoaderContext } from 'hls.js'
import {
  alignLiveStart,
  createLiveCushion,
  nextCushionMode,
  withEarlyStart,
  withPromptPlaylists,
  CUSHION_BUILD_RATE,
  CUSHION_URGENT_RATE,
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
    ['urgent', 0.9, null, 'urgent'],
    ['urgent', 1.6, 0.3, 'urgent'],
    ['urgent', 1.6, 0.6, 'build'],
    ['urgent', 8, null, 'build'], // a channel that ran for a few seconds
    ['urgent', 15, null, 'full'], // one with the whole sync window
    ['build', 8.5, null, 'build'], // just after a segment: proves nothing
    ['build', 8.5, 6.5, 'build'],
    ['build', 8.5, 7, 'full'],
    ['build', 0.4, null, 'urgent'],
    ['full', 4, 4, 'full'],
    ['full', 3.9, 3.9, 'build'],
    ['full', 0.2, 0.2, 'urgent'],
  ] as const)('%s with %s s held (low %s) becomes %s', (mode, reserve, low, next) => {
    expect(nextCushionMode(mode, reserve, low)).toBe(next)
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
  it.each([1, 2])('builds a reserve from one %s s segment without a stall, then plays at normal speed', (segment) => {
    const w = watchFeed(segment, segment)
    expect(w.video.playbackRate).toBe(CUSHION_URGENT_RATE)
    expect(w.video.preservesPitch).toBe(true)
    w.run(10)
    expect(w.video.playbackRate).toBe(CUSHION_BUILD_RATE)
    expect(w.log.rates.filter((r) => r === CUSHION_URGENT_RATE).length / 4).toBeLessThanOrEqual(5)
    w.run(80)
    expect(w.video.playbackRate).toBe(1)
    expect(w.reserve()).toBeGreaterThanOrEqual(7)
    expect(w.log.stalled).toBe(0)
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
    w.run(60)
    expect(w.video.playbackRate).toBe(1)
    expect(w.reserve()).toBeGreaterThanOrEqual(7)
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
    w.video.end = w.video.currentTime + 9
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
    return { ask, got, asked: () => asked }
  }

  it('asks again until the playlist has news', () => {
    const s = setup(['a', 'a', 'a', 'b'])
    s.ask()
    s.ask()
    expect(s.got).toEqual(['a'])
    vi.advanceTimersByTime(2 * PLAYLIST_RETRY_MS)
    expect(s.got).toEqual(['a', 'b'])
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
