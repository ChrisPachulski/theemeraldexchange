// The live web player as a pure function of when segments were listed: hls.js's
// playlist asks, the hold before play, and the cushion's speeds. Everything the
// player decides comes from liveCushion.ts itself.
import {
  CUSHION_BUILD_RATE,
  CUSHION_WINDOW_MS,
  HOLD_CHECK_MS,
  nextCushionMode,
  PLAYLIST_HOLD_MS,
  PLAYLIST_RETRY_MS,
  type CushionMode,
  type HoldView,
} from '../../src/components/player/liveCushion.ts'

/** Listed at `t` ms, `d` seconds long. A first segment's opening audio, before
 *  its first frame, is not part of `d`. */
export type Segment = { t: number; d: number }
export type Join = { phase_ms: number; segments: Segment[] }
export type Recording = { source: string; gate: string; runs: Join[] }
export type Player = {
  /** Null: play at normal speed as soon as there is media, as before this work. */
  hold: ((view: HoldView) => boolean) | null
  latencyMs: number
}
export type Watched = {
  still: number
  start: number
  watched: number
  stalls: { at: number; ms: number }[]
  /** The reserve every 250 ms from the start of play. */
  reserve: number[]
  fullAfter: number | null
}

/** Parse, append and decode of one segment, on top of its fetch. */
const APPEND_MS = 60
const STEP_MS = 10

/** When each segment is in the buffer, and when the player last saw news. */
function arrivals(join: Join, latency: number, prompt: () => boolean) {
  const { segments } = join
  let ask = 0
  let known = 0
  let changedAt = 0
  let free = 0
  const seen: number[] = []
  const buffered: number[] = []
  /** Every answer that has come back by `now`. */
  const upTo = (now: number) => {
    for (;;) {
      // The first request is held by the engine until there is something to list.
      const answered = (known ? ask : Math.max(ask, segments[0].t)) + latency
      if (answered > now || known >= segments.length) return
      const listed = segments.filter((s) => s.t <= answered - latency).length
      if (listed > known) {
        for (; known < listed; known += 1) seen.push(answered)
        changedAt = answered
        ask = Math.max(answered, ask + 1000 * Math.min(2, segments[known - 1].d))
      } else if (prompt() && answered - changedAt < PLAYLIST_HOLD_MS) {
        ask = answered + PLAYLIST_RETRY_MS
      } else {
        ask = Math.max(answered, ask + 1000)
      }
      while (buffered.length < known) {
        free = Math.max(free, answered) + latency + APPEND_MS
        buffered.push(free)
      }
    }
  }
  return { upTo, seen, buffered }
}

export function watch(join: Join, player: Player, watchMs = Infinity): Watched {
  let mode: CushionMode = player.hold ? 'build' : 'full'
  const feed = arrivals(join, player.latencyMs, () => player.hold !== null && mode !== 'full')
  const last = join.segments[join.segments.length - 1].t
  const out: Watched = { still: 0, start: 0, watched: 0, stalls: [], reserve: [], fullAfter: null }
  let head = 0
  let end = 0
  let have = 0
  let stalledAt: number | null = null
  let since = 0
  let readings: number[] = []
  let started = false
  for (let now = 0; now <= last && !(started && now - out.start > watchMs); now += STEP_MS) {
    feed.upTo(now)
    while (have < feed.buffered.length && feed.buffered[have] <= now) {
      end += join.segments[have].d
      if (have === 0) out.still = now
      have += 1
    }
    if (have === 0) continue
    if (!started) {
      const listed = join.segments.slice(0, feed.seen.length).map((s) => s.d)
      const ahead = listed.reduce((sum, d) => sum + d, 0)
      const view = { buffered: end, ahead, listed, sinceNews: (now - feed.seen[feed.seen.length - 1]) / 1000 }
      const settled = now % HOLD_CHECK_MS === 0
      if (player.hold && !(settled && player.hold(view))) continue
      started = true
      out.start = since = now
    }
    const step = (STEP_MS / 1000) * (mode === 'build' ? CUSHION_BUILD_RATE : 1)
    if (end - head >= step) {
      head += step
      if (stalledAt !== null) out.stalls.push({ at: stalledAt - out.start, ms: now - stalledAt })
      stalledAt = null
    } else {
      stalledAt ??= now
    }
    if ((now - out.start) % 250 === 0) {
      const reserve = end - head
      out.reserve.push(reserve)
      if (player.hold) {
        const was = mode
        readings.push(reserve)
        readings = readings.slice(-CUSHION_WINDOW_MS / 250)
        mode = nextCushionMode(mode, reserve, now - since >= CUSHION_WINDOW_MS ? Math.min(...readings) : null)
        if (mode !== was) {
          since = now
          readings = []
          if (mode === 'full') out.fullAfter ??= now - out.start
        }
      }
    }
    out.watched = now - out.start
  }
  return out
}
