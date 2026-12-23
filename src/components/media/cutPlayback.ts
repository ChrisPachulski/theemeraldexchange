// Applies a family-filter cut plan (lib/familyFilters) to a playing <video>.
// It only ever steers the element: a skip cut is a seek to the cut's end, a
// mute cut is `muted = true` for the span. The file and the stream URL are
// never touched, so direct play and transcoded HLS behave the same; the
// owner supplies `seek` because an HLS session's timeline is session-relative
// and a far seek may have to re-grant (see MediaControls).

import type { Cut } from '../../lib/familyFilters'

/** How far ahead of a cut's start it is applied, in media ms at 1x. Audio a
 *  frame or two early beats one syllable late; a skip must not show the
 *  cut's first frame. */
export const MUTE_LEAD_MS = 60
export const SKIP_LEAD_MS = 40
/** A seek may land a hair before its target; this close to a skip cut's end
 *  counts as past it. */
const END_TOLERANCE_MS = 10
/** A skip cut ending this close to the film's end ends the film (wide
 *  enough that a whole-second re-grant past the cut still has media). */
const FILM_END_TOLERANCE_MS = 1500
/** A seek out of a cut that lands back inside it is retried this many times,
 *  then the cut is left alone until the playhead leaves it: never loop. */
const MAX_SKIP_ATTEMPTS = 2
/** Boundaries nearer than this get an exact timer; further ones are reached
 *  by the frame loop / timeupdate first. */
const TIMER_HORIZON_MS = 2000

export type CutEnforcerOptions = {
  cuts: ReadonlyArray<Cut>
  /** Title time where the element's media 0 sits (HLS -ss offset). */
  offsetSecs: number
  /** Full title length in seconds, when known. */
  totalSecs: () => number | null
  /** Move playback to this absolute title time (at or after it, never
   *  before). Returns 'handoff' when the owner is replacing the session to
   *  get there (a re-grant) rather than seeking this element. */
  seek: (absoluteSecs: number) => 'element' | 'handoff'
  /** A skip cut runs to the film's end: finish the film instead of seeking. */
  onReachEnd: () => void
  /** The filter started or stopped muting. */
  onMuting?: (muting: boolean) => void
  /** A skip cut was just applied. */
  onSkipped?: (cut: Cut) => void
}

export type CutEnforcer = {
  /** Re-evaluate now (also runs on its own while the video plays). */
  tick: () => void
  /** The cut most recently applied (skip or mute), for reports. */
  lastApplied: () => Cut | null
  dispose: () => void
}

type FrameVideo = HTMLVideoElement & {
  requestVideoFrameCallback?: (cb: () => void) => number
  cancelVideoFrameCallback?: (handle: number) => void
}

export function createCutEnforcer(video: HTMLVideoElement, opts: CutEnforcerOptions): CutEnforcer {
  const { cuts } = opts
  const el = video as FrameVideo
  let disposed = false
  // The mute cut this enforcer muted the element for (null = not our mute).
  let mutedFor: Cut | null = null
  // A mute cut the person took over (was already muted, or unmuted during
  // it): theirs until the playhead leaves it.
  let yielded: Cut | null = null
  // Loop guard for skips.
  let skipping: Cut | null = null
  let skipAttempts = 0
  let abandoned: Cut | null = null
  let last: Cut | null = null
  let timer: ReturnType<typeof setTimeout> | null = null
  let frame: { handle: number; video: boolean } | null = null

  const positionMs = () => (opts.offsetSecs + video.currentTime) * 1000
  const leadFor = (cut: Cut) => {
    if (video.paused) return 0
    return (cut.action === 'mute' ? MUTE_LEAD_MS : SKIP_LEAD_MS) * (video.playbackRate || 1)
  }
  const activeCut = (ms: number): Cut | null => {
    for (const cut of cuts) {
      if (cut.startMs - leadFor(cut) > ms) break
      if (ms < cut.endMs - (cut.action === 'skip' ? END_TOLERANCE_MS : 0)) return cut
    }
    return null
  }

  const releaseMute = () => {
    if (!mutedFor) return
    mutedFor = null
    // Only undo our own mute: the person's volume is never touched, and a
    // mute they set themselves is not ours to clear.
    if (video.muted) video.muted = false
    opts.onMuting?.(false)
  }

  const applyMute = (cut: Cut) => {
    if (yielded === cut) return
    if (mutedFor) {
      mutedFor = cut
      return
    }
    if (video.muted) {
      // Already muted by the person: leave their state alone for this cut.
      yielded = cut
      return
    }
    mutedFor = cut
    last = cut
    video.muted = true
    opts.onMuting?.(true)
  }

  const applySkip = (cut: Cut) => {
    if (abandoned === cut) return
    if (skipping === cut) {
      // Our own seek is still in flight.
      if (video.seeking) return
      skipAttempts += 1
      if (skipAttempts > MAX_SKIP_ATTEMPTS) {
        abandoned = cut
        return
      }
    } else {
      skipping = cut
      skipAttempts = 1
    }
    last = cut
    const total = opts.totalSecs()
    if (total != null && cut.endMs >= total * 1000 - FILM_END_TOLERANCE_MS) {
      // Nothing left after this cut. Seeking to the very end is unreliable
      // (a transcode has no segment there), so end the film directly.
      abandoned = cut
      opts.onSkipped?.(cut)
      opts.onReachEnd()
      return
    }
    opts.onSkipped?.(cut)
    // A hand-off tears this element down; asking again would re-grant twice.
    if (opts.seek(cut.endMs / 1000) === 'handoff') abandoned = cut
  }

  const scheduleBoundary = (ms: number, current: Cut | null) => {
    if (timer) clearTimeout(timer)
    timer = null
    if (video.paused) return
    let boundary: number | null = current ? current.endMs : null
    if (boundary == null) {
      for (const cut of cuts) {
        const start = cut.startMs - leadFor(cut)
        if (start > ms) {
          boundary = start
          break
        }
      }
    }
    if (boundary == null || boundary - ms > TIMER_HORIZON_MS) return
    const wait = Math.max(0, (boundary - ms) / (video.playbackRate || 1))
    timer = setTimeout(tick, wait)
  }

  function tick() {
    if (disposed) return
    const ms = positionMs()
    const cut = activeCut(ms)
    if (cut !== skipping && cut !== abandoned) {
      skipping = null
      skipAttempts = 0
    }
    if (abandoned && cut !== abandoned) abandoned = null
    if (yielded && cut !== yielded) yielded = null
    if (cut?.action === 'mute') applyMute(cut)
    else releaseMute()
    if (cut?.action === 'skip') applySkip(cut)
    scheduleBoundary(ms, cut?.action === 'mute' ? cut : null)
  }

  // Per-frame checks while playing: timeupdate alone (~4 Hz) is far too
  // coarse for word-level mutes. requestVideoFrameCallback follows presented
  // frames; rAF is the fallback. Neither runs in a hidden tab, where the
  // boundary timer and timeupdate carry on.
  const scheduleFrame = () => {
    if (disposed || frame || video.paused) return
    const onFrame = () => {
      frame = null
      tick()
      scheduleFrame()
    }
    if (typeof el.requestVideoFrameCallback === 'function') {
      frame = { handle: el.requestVideoFrameCallback(onFrame), video: true }
    } else if (typeof requestAnimationFrame === 'function') {
      frame = { handle: requestAnimationFrame(onFrame), video: false }
    }
  }
  const cancelFrame = () => {
    if (!frame) return
    if (frame.video) el.cancelVideoFrameCallback?.(frame.handle)
    else cancelAnimationFrame(frame.handle)
    frame = null
  }

  const onPlay = () => {
    tick()
    scheduleFrame()
  }
  const onPause = () => {
    cancelFrame()
    tick()
  }
  const onVolumeChange = () => {
    // Unmuted while we were muting: the person wants to hear this one.
    if (mutedFor && !video.muted) {
      yielded = mutedFor
      mutedFor = null
      opts.onMuting?.(false)
    }
  }

  const tickEvents = ['timeupdate', 'seeking', 'seeked', 'ratechange', 'loadedmetadata'] as const
  for (const name of tickEvents) video.addEventListener(name, tick)
  video.addEventListener('play', onPlay)
  video.addEventListener('playing', onPlay)
  video.addEventListener('pause', onPause)
  video.addEventListener('volumechange', onVolumeChange)
  tick()
  scheduleFrame()

  return {
    tick,
    lastApplied: () => last,
    dispose: () => {
      if (disposed) return
      disposed = true
      for (const name of tickEvents) video.removeEventListener(name, tick)
      video.removeEventListener('play', onPlay)
      video.removeEventListener('playing', onPlay)
      video.removeEventListener('pause', onPause)
      video.removeEventListener('volumechange', onVolumeChange)
      if (timer) clearTimeout(timer)
      cancelFrame()
      releaseMute()
    },
  }
}
