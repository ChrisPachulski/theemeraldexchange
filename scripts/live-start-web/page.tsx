// The page measure.ts drives: the real IptvPlayer, handed one grant, with the
// <video> element's own events and presented frames recorded beside it.
import { createRoot } from 'react-dom/client'
import IptvPlayer from '@player'

type Sample = { t: number; at: number; reserve: number; rate: number }
type Stall = { t: number; at: number; ms: number }

const r = (n: number, digits = 0) => Math.round(n * 10 ** digits) / 10 ** digits

/** Give the player a channel, watch it for `watchMs` after its picture moves
 *  (or give up after 40 s without one), and return what the viewer got. */
async function watch(url: string, watchMs: number, earlyStart: boolean) {
  const out = {
    /** First presented frame, moving or not. */
    still_ms: null as number | null,
    /** First frame after it: the picture moves. */
    moving_ms: null as number | null,
    playing_ms: null as number | null,
    stalls: [] as Stall[],
    // Frames that stayed on screen for over 300 ms once playing, whatever the cause.
    frozen: [] as Stall[],
    seeks: 0,
    samples: [] as Sample[],
    lost: [] as string[],
    dropped: 0,
  }
  const t0 = performance.now()
  const since = () => performance.now() - t0
  let video: HTMLVideoElement | null = null
  let waiting: { t: number; at: number } | null = null
  let lastFrame = 0
  let firstAt = 0
  const endStall = () => {
    if (!waiting) return
    out.stalls.push({ t: r(waiting.t), at: r(waiting.at, 2), ms: r(since() - waiting.t) })
    waiting = null
  }
  const onVideo = (v: HTMLVideoElement | null) => {
    if (!v || video) return
    video = v
    v.addEventListener('playing', () => {
      out.playing_ms ??= r(since())
      endStall()
    })
    v.addEventListener('waiting', () => {
      if (out.playing_ms !== null && !v.seeking) waiting ??= { t: since(), at: v.currentTime }
    })
    v.addEventListener('seeking', () => (out.seeks += 1))
    const onFrame = (now: number, frame: VideoFrameCallbackMetadata) => {
      const t = now - t0
      if (out.moving_ms !== null && t - lastFrame > 300) {
        out.frozen.push({ t: r(lastFrame), at: r(v.currentTime, 2), ms: r(t - lastFrame) })
      }
      if (out.still_ms === null) {
        out.still_ms = r(t)
        firstAt = frame.mediaTime
      } else if (out.playing_ms !== null && !v.paused && frame.mediaTime > firstAt) out.moving_ms ??= r(t)
      lastFrame = t
      v.requestVideoFrameCallback(onFrame)
    }
    v.requestVideoFrameCallback(onFrame)
  }
  const root = createRoot(document.getElementById('root')!)
  const grant = { url, delivery: 'hls' as const, earlyStart }
  root.render(
    <IptvPlayer grant={grant} autoPlay onVideoElement={onVideo} onLiveLost={(why: string) => out.lost.push(why)} />,
  )
  await new Promise<void>((done) => {
    const timer = setInterval(() => {
      const t = since()
      if (video) {
        const b = video.buffered
        const reserve = b.length ? b.end(b.length - 1) - video.currentTime : 0
        out.samples.push({ t: r(t), at: r(video.currentTime, 2), reserve: r(reserve, 2), rate: video.playbackRate })
      }
      if (out.moving_ms === null ? t < 40_000 : t < out.moving_ms + watchMs) return
      clearInterval(timer)
      done()
    }, 250)
  })
  endStall()
  out.dropped = (video as HTMLVideoElement | null)?.getVideoPlaybackQuality().droppedVideoFrames ?? 0
  root.unmount()
  return out
}

declare global {
  interface Window {
    watchChannel: typeof watch
  }
}
window.watchChannel = watch
