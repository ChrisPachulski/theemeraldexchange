// When does a picture move at normal speed, and when does it stop? Pure
// functions over what the page saw, so page, report and tests use one rule.
//
// ticks:  [[t, currentTime, shown, rate]] sampled at every animation frame: ms
//         since the click, the playhead (s), the browser's own count of pictures
//         shown (decoded less dropped) and the playback rate.
// frames: when requestVideoFrameCallback reported a picture, ms since the click.
//
// A busy page skips frame callbacks for pictures that were shown. So a missing
// callback proves nothing: the picture stood still only if the callbacks AND the
// browser's count both say so. The playhead is judged apart from the picture.

/** A stop shorter than this is not seen as one: three pictures at 30 a second. */
export const HITCH_MS = 100
/** A stop this long, once moving, is a freeze. */
export const FREEZE_MS = 250
/** Moving at normal speed: for this long, no hitch ... */
export const STEADY_MS = 1000
/** ... and the playhead covers at least this share of the time. The player may
 *  run at 0.93 on purpose to build a cushion; that is normal speed. */
export const STEADY_SPEED = 0.9

/** Stretches of at least `min` ms in which the playhead or the picture stood
 *  still: [{from, to, kind: 'playhead' | 'picture'}], by start. */
export function standstills(ticks, frames, from, end, min = HITCH_MS) {
  const out = []
  const add = (a, b, kind) => {
    const lo = Math.max(a, from)
    const hi = Math.min(b, end)
    if (hi - lo >= min) out.push({ from: lo, to: hi, kind })
  }
  // Playhead: neighbouring samples in which it covered under half the time.
  let open = null
  for (let i = 1; i < ticks.length; i += 1) {
    const [t0, m0] = ticks[i - 1]
    const [t1, m1, , rate] = ticks[i]
    const moved = ((m1 - m0) * 1000) / (rate || 1)
    if (moved >= 0 && moved < (t1 - t0) / 2) open = { a: open?.a ?? t0, lost: (open?.lost ?? 0) + (t1 - t0 - moved) }
    else if (open) {
      add(t0 - open.lost, t0, 'playhead')
      open = null
    }
  }
  if (open) add(ticks.at(-1)[0] - open.lost, end, 'playhead')
  // Picture: gaps between proofs that a new one was shown. A long sample in
  // which the count kept rising (ten a second or more) is proof throughout.
  const proof = frames.map((t) => [t, t])
  for (let i = 1; i < ticks.length; i += 1) {
    const more = ticks[i][2] - ticks[i - 1][2]
    const [a, b] = [ticks[i - 1][0], ticks[i][0]]
    if (more > 0) proof.push(more >= (b - a) / 100 ? [a, b] : [b, b])
  }
  proof.sort((x, y) => x[0] - y[0])
  let last = from
  for (const [a, b] of [...proof, [end, end]]) {
    if (a > last) add(last, a, 'picture')
    last = Math.max(last, b)
  }
  return out.sort((x, y) => x.from - y.from)
}

/** Ms after the click from which the picture moved at normal speed for a whole
 *  STEADY_MS, or null when it never did. */
export function steadyAt(ticks, frames, first, end) {
  const stops = standstills(ticks, frames, first, end)
  const playhead = (t) => {
    let i = ticks.findIndex((x) => x[0] >= t)
    if (i < 1) i = 1
    const [t0, m0] = ticks[i - 1]
    const [t1, m1] = ticks[i]
    return m0 + (m1 - m0) * Math.min(1, Math.max(0, (t - t0) / (t1 - t0 || 1)))
  }
  if (ticks.length < 2) return null
  let at = first
  for (;;) {
    const until = at + STEADY_MS
    if (until > end || until > ticks.at(-1)[0]) return null
    const stop = stops.findLast((s) => s.from < until && s.to > at)
    if (stop) at = stop.to
    else if (playhead(until) - playhead(at) >= (STEADY_MS / 1000) * STEADY_SPEED) return at
    else at += 20
  }
}

/** Everything the report says about one change's motion. */
export function motion(ticks, frames, first, end) {
  const steady = steadyAt(ticks, frames, first, end)
  const total = (list) => Math.round(list.reduce((a, s) => a + s.to - s.from, 0))
  const before = steady === null ? end : steady
  const early = standstills(ticks, frames, first, before)
  // Callback gaps the browser's count does not confirm: nobody saw those.
  let skipped = 0
  const calls = frames.filter((t) => t >= first && t <= before)
  for (let i = 1; i < calls.length; i += 1) {
    const [a, b] = [calls[i - 1], calls[i]]
    if (b - a >= HITCH_MS && !early.some((s) => s.kind === 'picture' && s.from < b && s.to > a)) skipped += b - a
  }
  // One stop often shows both ways (no data: the playhead waits, the picture
  // stands): count it once.
  const freezes = []
  for (const s of steady === null ? [] : standstills(ticks, frames, steady, end, FREEZE_MS)) {
    const last = freezes.at(-1)
    if (last && s.from <= last.to) {
      last.to = Math.max(last.to, s.to)
      if (!last.kind.includes(s.kind)) last.kind += `+${s.kind}`
    } else freezes.push({ ...s })
  }
  return {
    steady_ms: steady === null ? null : Math.round(steady * 10) / 10,
    before_steady: {
      playhead_stood_ms: total(early.filter((s) => s.kind === 'playhead')),
      picture_stood_ms: total(early.filter((s) => s.kind === 'picture')),
      callbacks_skipped_ms: Math.round(skipped),
    },
    freezes: freezes.map((s) => ({ after_first_ms: Math.round(s.from - first), ms: Math.round(s.to - s.from), kind: s.kind })),
  }
}
