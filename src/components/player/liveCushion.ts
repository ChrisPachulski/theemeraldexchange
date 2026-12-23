import type { HlsConfig, Loader, LoaderCallbacks, LoaderConfiguration, PlaylistLoaderContext } from 'hls.js'

// ── Live cushion ─────────────────────────────────────────────────────
//
// The engine lists a channel's first segment about a second after the feed's
// first keyframe, and the web player starts on it (withEarlyStart). It then
// holds one to two seconds of media, and a real-time feed never delivers
// faster than it plays: at normal speed the reserve would stay that thin for
// the whole watch. So a thin reserve is built by playing slightly slow, pitch
// kept, until the player holds as much as a start on four segments used to
// give it, and rebuilt the same way when a feed's pause has eaten it.

/** A live channel on the engine's remux route, the only source started early. */
export function isLiveRemux(url: string): boolean {
  return /\/api\/iptv\/stream\/live\/[^/?]+\/remux\/index\.m3u8\?/.test(url)
}

/** The remux playlist, asked for at its first listed segment. hls.js plays a
 *  one-segment playlist; native HLS players may reject one, so only the
 *  hls.js path asks. Any other URL is returned as it is. */
export function withEarlyStart(url: string): string {
  return isLiveRemux(url) ? `${url}&start=1` : url
}

/** Seconds of media ahead of the playhead, at its lowest between two segments. */
export const CUSHION_TARGET_SECS = 7
/** A built cushion that falls below this is rebuilt. */
export const CUSHION_REBUILD_SECS = 4
/** Below this the next late segment is a stall. */
export const CUSHION_URGENT_SECS = 0.5
export const CUSHION_BUILD_RATE = 0.9
/** For the first three seconds or so of a cold channel, and whenever the
 *  reserve is that thin: a one-second segment must last until the next is made,
 *  listed and fetched. */
export const CUSHION_URGENT_RATE = 0.7
/** Longer than a segment, so the lowest reading in it is between segments. */
export const CUSHION_WINDOW_MS = 5000
export const CUSHION_URGENT_WINDOW_MS = 3000

export type CushionMode = 'urgent' | 'build' | 'full'

const RATES: Record<CushionMode, number> = { urgent: CUSHION_URGENT_RATE, build: CUSHION_BUILD_RATE, full: 1 }

/** The next mode; every channel starts `urgent`. `reserve` is the reading now; `low` is the lowest over the
 *  mode's window, null until that has been watched in full: the reserve rises a
 *  segment at a time, so one high reading proves little. */
export function nextCushionMode(mode: CushionMode, reserve: number, low: number | null): CushionMode {
  if (mode === 'full') {
    if (reserve >= CUSHION_REBUILD_SECS) return 'full'
  } else if (reserve >= CUSHION_TARGET_SECS + CUSHION_REBUILD_SECS) {
    return 'full' // a channel that was already running
  } else if (mode === 'build' && low !== null && low >= CUSHION_TARGET_SECS) {
    return 'full'
  }
  if (reserve < CUSHION_URGENT_SECS) return 'urgent'
  if (mode === 'urgent' && reserve < CUSHION_REBUILD_SECS && (low === null || low < CUSHION_URGENT_SECS)) return 'urgent'
  return 'build'
}

export type CushionVideo = Pick<
  HTMLVideoElement,
  'currentTime' | 'playbackRate' | 'preservesPitch' | 'paused' | 'seeking' | 'buffered'
>

/** Seconds buffered without a gap from the playhead on. */
function reserveOf({ buffered, currentTime }: CushionVideo): number {
  for (let i = 0; i < buffered.length; i += 1) {
    if (currentTime >= buffered.start(i) - 0.1 && currentTime <= buffered.end(i)) return buffered.end(i) - currentTime
  }
  return 0
}

/** Bind `onProgress` to `playing`/`timeupdate`/`waiting` and `onInterrupt` to
 *  `pause`/`seeking`. Live only: a finite title has all its media waiting. */
export function createLiveCushion(opts: { video: CushionVideo; isCancelled: () => boolean; now?: () => number }): {
  onProgress: () => void
  onInterrupt: () => void
  /** The cushion is still being built. */
  isThin: () => boolean
  cleanup: () => void
} {
  const { video, isCancelled } = opts
  const now = opts.now ?? (() => performance.now())
  let mode: CushionMode | null = null
  let applied = 1
  let since: number | null = null
  let readings: { t: number; reserve: number }[] = []

  const onInterrupt = () => {
    since = null
    readings = []
  }

  const onProgress = () => {
    if (isCancelled() || video.paused || video.seeking) return
    // A speed the viewer picked is theirs. (A re-attach resets it to 1.)
    if (video.playbackRate !== applied && video.playbackRate !== 1) return
    const t = now()
    const reserve = reserveOf(video)
    const was = mode
    if (mode === null) {
      mode = 'urgent'
    } else {
      since ??= t
      const span = mode === 'urgent' ? CUSHION_URGENT_WINDOW_MS : CUSHION_WINDOW_MS
      readings = readings.filter((r) => t - r.t <= span)
      readings.push({ t, reserve })
      mode = nextCushionMode(mode, reserve, t - since >= span ? Math.min(...readings.map((r) => r.reserve)) : null)
    }
    // A new speed is judged on a window of its own.
    if (mode !== was) onInterrupt()
    applied = RATES[mode]
    if (video.playbackRate !== applied) {
      video.preservesPitch = true
      video.playbackRate = applied
    }
  }

  const cleanup = () => {
    if (applied !== 1 && video.playbackRate === applied) video.playbackRate = 1
    applied = 1
  }

  return { onProgress, onInterrupt, isThin: () => !video.paused && mode !== 'full', cleanup }
}

/** hls.js starts a live channel whose first segment opens with audio (the feed
 *  was joined between keyframes) at the audio, waits, then skips the hole to a
 *  later segment, throwing the opening seconds away. Start on the first frame
 *  instead. A hole the browser plays over by itself is left alone. */
export function alignLiveStart(video: Pick<HTMLVideoElement, 'currentTime' | 'seeking' | 'buffered'>): boolean {
  if (!video.buffered.length) return false
  const start = video.buffered.start(0)
  if (!video.seeking && start - video.currentTime > 0.1) video.currentTime = start
  return true
}

/** Between two asks for a playlist that has no new segment yet. */
export const PLAYLIST_RETRY_MS = 200
/** A feed that has listed nothing for this long is paused, not between segments. */
export const PLAYLIST_HOLD_MS = 5000

type PlaylistLoader = Loader<PlaylistLoaderContext>
// hls.js's enum value; importing it would pull hls.js into the main bundle.
const LEVEL = 'level' as PlaylistLoaderContext['type']

/** hls.js comes back a second or more after a playlist without news, which
 *  costs a thin cushion that much media. While `isThin`, this loader asks again
 *  every PLAYLIST_RETRY_MS and hands hls.js the playlist once it has news. */
export function withPromptPlaylists(
  Base: new (config: HlsConfig) => PlaylistLoader,
  isThin: () => boolean,
  now: () => number = () => performance.now(),
): new (config: HlsConfig) => PlaylistLoader {
  let last = ''
  let changedAt = 0
  return class implements PlaylistLoader {
    context: PlaylistLoaderContext | null = null
    #config: HlsConfig
    #inner: PlaylistLoader
    #timer: ReturnType<typeof setTimeout> | undefined
    constructor(config: HlsConfig) {
      this.#config = config
      this.#inner = new Base(config)
    }
    get stats() {
      return this.#inner.stats
    }
    load(context: PlaylistLoaderContext, config: LoaderConfiguration, callbacks: LoaderCallbacks<PlaylistLoaderContext>) {
      this.context = context
      this.#inner.load(context, config, {
        ...callbacks,
        onSuccess: (response, stats, ctx, details) => {
          const text = String(response.data)
          if (text !== last) {
            last = text
            changedAt = now()
          } else if (context.type === LEVEL && isThin() && now() - changedAt < PLAYLIST_HOLD_MS) {
            this.#timer = setTimeout(() => {
              this.#inner.destroy()
              this.#inner = new Base(this.#config)
              this.load(context, config, callbacks)
            }, PLAYLIST_RETRY_MS)
            return
          }
          callbacks.onSuccess(response, stats, ctx, details)
        },
      })
    }
    abort() {
      clearTimeout(this.#timer)
      this.#inner.abort()
    }
    destroy() {
      clearTimeout(this.#timer)
      this.#inner.destroy()
      this.context = null
    }
    getCacheAge() {
      return this.#inner.getCacheAge?.() ?? null
    }
    getResponseHeader(name: string) {
      return this.#inner.getResponseHeader?.(name) ?? null
    }
  }
}
