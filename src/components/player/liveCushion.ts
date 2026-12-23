import type { HlsConfig, Loader, LoaderCallbacks, LoaderConfiguration, PlaylistLoaderContext } from 'hls.js'

// ── Live cushion ─────────────────────────────────────────────────────
//
// The engine lists a channel's first segment about a second after the feed's
// first keyframe, and the web player fetches it at once (withEarlyStart). A
// real-time feed never delivers faster than it plays, so playing on that alone
// would run dry before the next segment, and stay on the edge for the whole
// watch. Two things prevent it. Play is held until the next segment is sure to
// arrive in time (canStart). Then the channel plays 5 % slow, pitch kept, until
// the player holds as much as a start on four segments used to give it, and
// again when a feed's pause has eaten that reserve.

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

/** Seconds of media ahead of the playhead, at its lowest between two segments:
 *  what a start on four segments used to give. */
export const CUSHION_TARGET_SECS = 8
/** A built cushion that falls below this is rebuilt. */
export const CUSHION_REBUILD_SECS = 4
/** The slowest a channel may ever play: nobody notices 5 %. */
export const CUSHION_BUILD_RATE = 0.95
/** Longer than a segment, so the lowest reading in it is between segments. */
export const CUSHION_WINDOW_MS = 5000

export type CushionMode = 'build' | 'full'

/** The next mode; every channel starts on `build`. `reserve` is the reading
 *  now; `low` is the lowest over the window, null until that has been watched
 *  in full: the reserve rises a segment at a time, so one high reading proves
 *  little. */
export function nextCushionMode(mode: CushionMode, reserve: number, low: number | null): CushionMode {
  if (mode === 'full') return reserve >= CUSHION_REBUILD_SECS ? 'full' : 'build'
  // Far over the target even just after a segment: a channel already running.
  if (reserve >= CUSHION_TARGET_SECS + CUSHION_REBUILD_SECS) return 'full'
  return low !== null && low >= CUSHION_TARGET_SECS ? 'full' : 'build'
}

/** What the hold before play is judged on, in seconds. */
export type HoldView = {
  /** Fetched and playable from the start position on. */
  buffered: number
  /** Listed from the start position on, fetched or not. */
  ahead: number
  /** The length of every listed segment. */
  listed: number[]
  /** Since the playlist last listed a new segment. */
  sinceNews: number
}

/** On top of the next segment's length: making, listing and fetching it over a
 *  slow round trip. */
export const HOLD_MARGIN_SECS = 1
/** The longest segment to expect of a feed that has not shown an even beat.
 *  The provider's irregular keyframes make segments of 0.5 to 3.7 s. */
export const HOLD_IRREGULAR_SECS = 3.5
/** Segments of a fixed keyframe interval agree to the millisecond; two that
 *  are alike by chance are a frame or more apart. */
export const HOLD_EVEN_SECS = 0.015
/** Enough in hand to fetch the rest of what is listed. */
export const HOLD_BUFFER_SECS = 1

/** Whether play can begin. A feed lists a segment as late after the last one
 *  as the segment is long, so time already waited counts like media in hand.
 *  scripts/live-start-web/sweep.ts holds the data behind the rule. */
export function canStart({ buffered, ahead, listed, sinceNews }: HoldView): boolean {
  if (buffered <= 0 || !listed.length) return false
  const longest = Math.max(...listed)
  const even = listed.length > 1 && longest - Math.min(...listed) < HOLD_EVEN_SECS
  const next = even ? longest : Math.max(longest, HOLD_IRREGULAR_SECS)
  // The engine lists a full cushion at once for a channel it does not trust to
  // deliver evenly: it has done the waiting.
  const waitedFor = listed.reduce((sum, d) => sum + d, 0) >= CUSHION_TARGET_SECS
  const safe = waitedFor || ahead + sinceNews >= next + HOLD_MARGIN_SECS
  return safe && buffered >= Math.min(HOLD_BUFFER_SECS, ahead - 0.1)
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
      mode = 'build'
    } else {
      since ??= t
      readings = readings.filter((r) => t - r.t <= CUSHION_WINDOW_MS)
      readings.push({ t, reserve })
      const settled = t - since >= CUSHION_WINDOW_MS
      mode = nextCushionMode(mode, reserve, settled ? Math.min(...readings.map((r) => r.reserve)) : null)
    }
    // A new speed is judged on a window of its own.
    if (mode !== was) onInterrupt()
    applied = mode === 'build' ? CUSHION_BUILD_RATE : 1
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

export const HOLD_CHECK_MS = 50

/** Keeps a live channel on its first frame until canStart, then calls `play`
 *  once. Bind `onListed` to the playlists as they come in. A viewer who presses
 *  play first gets it. */
export function createLiveHold(opts: {
  video: CushionVideo
  /** Position of the end of the playlist on the media timeline. */
  edge: () => number | undefined
  play: () => void
  now?: () => number
}): { onListed: (secs: number[]) => void; isHolding: () => boolean; cleanup: () => void } {
  const { video, edge, play } = opts
  const now = opts.now ?? (() => performance.now())
  let listed: number[] = []
  let newsAt = 0
  let holding = true
  const cleanup = () => {
    holding = false
    clearInterval(timer)
  }
  const timer = setInterval(() => {
    if (!video.paused) return cleanup()
    if (video.seeking) return
    const buffered = reserveOf(video)
    const ahead = Math.max(buffered, (edge() ?? 0) - video.currentTime)
    if (!canStart({ buffered, ahead, listed, sinceNews: (now() - newsAt) / 1000 })) return
    cleanup()
    play()
  }, HOLD_CHECK_MS)
  return {
    onListed: (secs) => {
      listed = secs
      newsAt = now()
    },
    isHolding: () => holding,
    cleanup,
  }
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
export const PLAYLIST_RETRY_MS = 100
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
  onListed: (secs: number[]) => void = () => undefined,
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
            onListed(Array.from(text.matchAll(/#EXTINF:([\d.]+)/g), (m) => Number(m[1])))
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
