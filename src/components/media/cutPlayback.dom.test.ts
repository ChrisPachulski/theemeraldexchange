// @vitest-environment jsdom
//
// The family-filter enforcer against a real (jsdom) <video>: a skip cut is a
// seek to its end, a mute cut flips `muted` and puts the person's own state
// back. jsdom has no media pipeline, so the tests move currentTime and fire
// the events a browser would.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createCutEnforcer, MUTE_LEAD_MS, type CutEnforcer, type CutEnforcerOptions } from './cutPlayback'
import type { Cut } from '../../lib/familyFilters'

const skip = (startMs: number, endMs: number): Cut => ({ startMs, endMs, action: 'skip', categories: ['violence'] })
const mute = (startMs: number, endMs: number): Cut => ({ startMs, endMs, action: 'mute', categories: ['language'] })

type Harness = {
  video: HTMLVideoElement
  enforcer: CutEnforcer
  seek: ReturnType<typeof vi.fn<(secs: number) => 'element' | 'handoff'>>
  onReachEnd: ReturnType<typeof vi.fn<() => void>>
  onMuting: ReturnType<typeof vi.fn<(muting: boolean) => void>>
  /** Move the playhead (absolute title secs) as playback or a user seek would. */
  at: (absoluteSecs: number, event?: string) => void
  setPaused: (paused: boolean) => void
}

let enforcers: CutEnforcer[] = []

function harness(cuts: Cut[], over: Partial<CutEnforcerOptions> & { seekLandsAt?: (secs: number) => number } = {}): Harness {
  const video = document.createElement('video')
  let paused = false
  Object.defineProperty(video, 'paused', { get: () => paused })
  const offsetSecs = over.offsetSecs ?? 0
  const seek = vi.fn((secs: number): 'element' | 'handoff' => {
    video.currentTime = (over.seekLandsAt ? over.seekLandsAt(secs) : secs) - offsetSecs
    return 'element'
  })
  const onReachEnd = vi.fn()
  const onMuting = vi.fn()
  const enforcer = createCutEnforcer(video, {
    cuts,
    offsetSecs,
    totalSecs: () => 5400,
    seek,
    onReachEnd,
    onMuting,
    ...over,
  })
  enforcers.push(enforcer)
  return {
    video,
    enforcer,
    seek: (over.seek as Harness['seek']) ?? seek,
    onReachEnd,
    onMuting,
    at: (absoluteSecs, event = 'timeupdate') => {
      video.currentTime = absoluteSecs - offsetSecs
      video.dispatchEvent(new Event(event))
    },
    setPaused: (p) => {
      paused = p
      video.dispatchEvent(new Event(p ? 'pause' : 'play'))
    },
  }
}

beforeEach(() => {
  vi.useFakeTimers()
})
afterEach(() => {
  for (const e of enforcers) e.dispose()
  enforcers = []
  vi.useRealTimers()
})

describe('createCutEnforcer: skip cuts', () => {
  it('leaves playback alone outside every cut', () => {
    const h = harness([skip(60_000, 75_000)])
    h.at(10)
    h.at(59.9)
    h.at(75)
    h.at(80)
    expect(h.seek).not.toHaveBeenCalled()
    expect(h.video.muted).toBe(false)
  })

  it('seeks to the end of a skip cut when playback enters it', () => {
    const h = harness([skip(60_000, 75_840)])
    h.at(60)
    expect(h.seek).toHaveBeenCalledExactlyOnceWith(75.84)
    expect(h.video.currentTime).toBe(75.84)
    // Landed at the end: the cut is [start, end), so nothing more happens.
    h.at(75.84)
    h.at(76)
    expect(h.seek).toHaveBeenCalledTimes(1)
  })

  it('applies a skip a frame early while playing, so its first frame never shows', () => {
    const h = harness([skip(60_000, 75_000)])
    h.at(59.97)
    expect(h.seek).toHaveBeenCalledExactlyOnceWith(75)
  })

  it('lands a user seek INTO a cut at the cut end', () => {
    const h = harness([skip(60_000, 75_000)])
    h.at(10)
    h.at(67.5, 'seeking')
    expect(h.seek).toHaveBeenCalledExactlyOnceWith(75)
    expect(h.video.currentTime).toBe(75)
  })

  it('skips again when the person seeks back into the cut later', () => {
    const h = harness([skip(60_000, 75_000)])
    h.at(60)
    h.at(90)
    h.at(70, 'seeking')
    expect(h.seek).toHaveBeenCalledTimes(2)
    expect(h.video.currentTime).toBe(75)
  })

  it('works in session time on an offset (resumed HLS) session', () => {
    // Session media 0 = title 600 s; the cut is at title 660-675 s.
    const h = harness([skip(660_000, 675_000)], { offsetSecs: 600 })
    h.at(650)
    expect(h.seek).not.toHaveBeenCalled()
    h.at(660)
    expect(h.seek).toHaveBeenCalledExactlyOnceWith(675)
    expect(h.video.currentTime).toBe(75)
  })

  it('skips out of a cut the session starts inside (resume point in a cut)', () => {
    const video = document.createElement('video')
    video.currentTime = 65
    const seek = vi.fn((): 'element' => 'element')
    enforcers.push(
      createCutEnforcer(video, { cuts: [skip(60_000, 75_000)], offsetSecs: 0, totalSecs: () => 5400, seek, onReachEnd: vi.fn() }),
    )
    expect(seek).toHaveBeenCalledExactlyOnceWith(75)
  })

  it('never loops: a seek that keeps landing back inside the cut is given up on', () => {
    // A broken seek that snaps back to the middle of the cut every time.
    const h = harness([skip(60_000, 75_000)], { seekLandsAt: () => 65 })
    h.at(60)
    for (let i = 0; i < 20; i += 1) h.at(65 + i * 0.1)
    expect(h.seek).toHaveBeenCalledTimes(2)
    // Once the playhead is out of the cut, the cut is live again.
    h.at(80)
    h.at(61, 'seeking')
    expect(h.seek).toHaveBeenCalledTimes(3)
  })

  it('waits for its own seek to land instead of re-seeking', () => {
    const video = document.createElement('video')
    let seeking = false
    Object.defineProperty(video, 'seeking', { get: () => seeking })
    // The seek is "in flight": the playhead still reads inside the cut.
    const seek = vi.fn((): 'element' => {
      seeking = true
      return 'element'
    })
    enforcers.push(
      createCutEnforcer(video, { cuts: [skip(60_000, 75_000)], offsetSecs: 0, totalSecs: () => 5400, seek, onReachEnd: vi.fn() }),
    )
    video.currentTime = 60
    video.dispatchEvent(new Event('timeupdate'))
    for (let i = 0; i < 10; i += 1) video.dispatchEvent(new Event('timeupdate'))
    expect(seek).toHaveBeenCalledTimes(1)
  })

  it('asks once when the owner replaces the session to get past the cut', () => {
    const seek = vi.fn((): 'handoff' => 'handoff')
    const h = harness([skip(60_000, 75_000)], { seek })
    h.at(60)
    for (let i = 0; i < 10; i += 1) h.at(60 + i * 0.05)
    expect(seek).toHaveBeenCalledExactlyOnceWith(75)
  })

  it('ends the film instead of seeking when a cut runs to the end', () => {
    const h = harness([skip(5_390_000, 5_400_000)])
    h.at(5390)
    for (let i = 0; i < 5; i += 1) h.at(5390 + i * 0.1)
    expect(h.onReachEnd).toHaveBeenCalledTimes(1)
    expect(h.seek).not.toHaveBeenCalled()
  })

  it('reports the cut it last applied', () => {
    const cut = skip(60_000, 75_000)
    const h = harness([cut])
    expect(h.enforcer.lastApplied()).toBeNull()
    h.at(60)
    expect(h.enforcer.lastApplied()).toBe(cut)
  })
})

describe('createCutEnforcer: mute cuts', () => {
  it('mutes for the span and restores afterwards', () => {
    const h = harness([mute(60_000, 60_600)])
    h.at(59)
    expect(h.video.muted).toBe(false)
    h.at(60.1)
    expect(h.video.muted).toBe(true)
    expect(h.onMuting).toHaveBeenLastCalledWith(true)
    h.at(60.5)
    expect(h.video.muted).toBe(true)
    h.at(60.6)
    expect(h.video.muted).toBe(false)
    expect(h.onMuting).toHaveBeenLastCalledWith(false)
    expect(h.seek).not.toHaveBeenCalled()
  })

  it('mutes a small lead early while playing, exactly at the start when paused', () => {
    const playing = harness([mute(60_000, 60_600)])
    playing.at(60 - (MUTE_LEAD_MS - 10) / 1000)
    expect(playing.video.muted).toBe(true)

    const paused = harness([mute(60_000, 60_600)])
    paused.setPaused(true)
    paused.at(60 - (MUTE_LEAD_MS - 10) / 1000)
    expect(paused.video.muted).toBe(false)
    paused.at(60)
    expect(paused.video.muted).toBe(true)
  })

  it('never touches the volume', () => {
    const h = harness([mute(60_000, 60_600)])
    h.video.volume = 0.4
    h.at(60.1)
    h.at(61)
    expect(h.video.volume).toBe(0.4)
    expect(h.video.muted).toBe(false)
  })

  it('leaves a person who was already muted muted, and does not unmute them after', () => {
    const h = harness([mute(60_000, 60_600)])
    h.video.muted = true
    h.at(60.1)
    h.at(61)
    expect(h.video.muted).toBe(true)
    expect(h.onMuting).not.toHaveBeenCalled()
  })

  it('does not fight a person who unmutes during a muted span', () => {
    const h = harness([mute(60_000, 62_000)])
    h.at(60.1)
    expect(h.video.muted).toBe(true)
    // The person unmutes.
    h.video.muted = false
    h.video.dispatchEvent(new Event('volumechange'))
    h.at(60.5)
    h.at(61.5)
    expect(h.video.muted).toBe(false)
    expect(h.onMuting).toHaveBeenLastCalledWith(false)
  })

  it('does not fight a person who unmutes a mute of their own inside a span', () => {
    const h = harness([mute(60_000, 62_000)])
    h.video.muted = true
    h.at(60.1)
    h.video.muted = false
    h.video.dispatchEvent(new Event('volumechange'))
    h.at(61)
    expect(h.video.muted).toBe(false)
  })

  it('keeps a mute the person sets during a span after the span ends', () => {
    const h = harness([mute(60_000, 62_000)])
    h.at(60.1)
    // Person unmutes, then mutes again themselves: now it is their mute.
    h.video.muted = false
    h.video.dispatchEvent(new Event('volumechange'))
    h.video.muted = true
    h.video.dispatchEvent(new Event('volumechange'))
    h.at(63)
    expect(h.video.muted).toBe(true)
  })

  it('mutes the next span again after the person overrode an earlier one', () => {
    const h = harness([mute(60_000, 62_000), mute(90_000, 91_000)])
    h.at(60.1)
    h.video.muted = false
    h.video.dispatchEvent(new Event('volumechange'))
    h.at(70)
    h.at(90.2)
    expect(h.video.muted).toBe(true)
    h.at(91)
    expect(h.video.muted).toBe(false)
  })

  it('unmutes when the person seeks out of a muted span', () => {
    const h = harness([mute(60_000, 62_000)])
    h.at(60.5)
    expect(h.video.muted).toBe(true)
    h.at(300, 'seeking')
    expect(h.video.muted).toBe(false)
  })

  it('unmutes on time by a timer when no frame or timeupdate arrives', () => {
    const h = harness([mute(60_000, 60_600)])
    h.at(60.1)
    expect(h.video.muted).toBe(true)
    // Playback runs on with no event; the boundary timer does the unmute.
    h.video.currentTime = 60.6
    vi.advanceTimersByTime(500)
    expect(h.video.muted).toBe(false)
  })

  it('mutes on time by a timer when the start is near and no event arrives', () => {
    const h = harness([mute(60_000, 60_600)])
    h.at(59.5)
    expect(h.video.muted).toBe(false)
    h.video.currentTime = 59.95
    vi.advanceTimersByTime(500)
    expect(h.video.muted).toBe(true)
  })

  it('restores the mute it set when disposed mid-span', () => {
    const h = harness([mute(60_000, 62_000)])
    h.at(60.5)
    expect(h.video.muted).toBe(true)
    h.enforcer.dispose()
    expect(h.video.muted).toBe(false)
    // And no longer reacts.
    h.at(61)
    expect(h.video.muted).toBe(false)
  })

  it('skips a cut and mutes the span that follows it directly', () => {
    const h = harness([skip(60_000, 75_000), mute(75_000, 76_000)])
    h.at(60)
    expect(h.video.currentTime).toBe(75)
    h.at(75)
    expect(h.video.muted).toBe(true)
    h.at(76)
    expect(h.video.muted).toBe(false)
  })
})
