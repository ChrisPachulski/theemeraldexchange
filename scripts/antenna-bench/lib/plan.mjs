// Seeded plans. Everything a run chooses at random comes from here, so a seed
// is the whole description of a run and a grader can hold seeds back.

/** Deterministic [0, 1) generator keyed by any string. */
export function rng(seed) {
  let h = 0x811c9dc5
  for (const c of String(seed)) h = Math.imul(h ^ c.codePointAt(0), 0x01000193) >>> 0
  return () => {
    h = (h + 0x6d2b79f5) >>> 0
    let t = Math.imul(h ^ (h >>> 15), 1 | h)
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t
    return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32
  }
}

/** `parts` viewers, each on channels of their own, and `kept` channels at the
 *  end of the lineup that nobody visits (recordings use those). Returns the
 *  channel indexes of each viewer, and the kept ones. */
export function shareLineup(count, viewers, kept) {
  const each = Math.floor((count - kept) / viewers)
  if (each < 4) throw new Error('too few channels for that many viewers and recordings')
  const all = Array.from({ length: count }, (_, i) => i)
  return { viewers: Array.from({ length: viewers }, (_, v) => all.slice(v * each, (v + 1) * each)), kept: all.slice(count - kept) }
}

/** Seconds a viewer stays on a channel after its first frame, [min, max]. */
export const DWELL = { surf: [1, 3], flip: [3, 6], random: [2, 6] }

/** `mix`: a judgement, not data (no viewing log was available). Half the
 *  changes are channel up/down (a short antenna lineup is surfed), three in ten
 *  are guide picks, and two in ten go back to the previous channel. */
export const MIX = { surf: 0.5, random: 0.3, flip: 0.2 }

const between = (r, [lo, hi]) => lo + r() * (hi - lo)

/**
 * `n` measured channel changes of `pattern`. `files[i]` names the stream channel
 * i replays: two channels with the same file cannot be told apart by their
 * picture, so no measured change goes between them.
 * Returns [{to, pattern, dwell_ms, setup?}]; a `setup` step only gets the
 * player into position (the first tune, a flip's new pair) and is not scored.
 */
export function zapPlan({ pattern, n, files, seed, dwell = DWELL }) {
  const r = rng(`${seed}/${pattern}`)
  const count = files.length
  const distinct = new Set(files).size > 1
  const ok = (a, b) => a !== b && (!distinct || files[a] !== files[b])
  const steps = []
  let cur = Math.floor(r() * count)
  let prev = null
  let dir = r() < 0.5 ? 1 : -1
  let run = 0
  const go = (to, p, setup) => {
    steps.push({ to, pattern: p, dwell_ms: Math.round(between(r, dwell[p]) * 1000), ...(setup && { setup: true }) })
    if (to !== cur) prev = cur
    cur = to
  }
  const pick = () => {
    let to
    do to = Math.floor(r() * count)
    while (!ok(cur, to))
    return to
  }
  const move = {
    surf() {
      if (run === 0) {
        run = 2 + Math.floor(r() * 5)
        dir = r() < 0.7 ? dir : -dir
      }
      run -= 1
      let to = cur
      do to = (to + dir + count) % count
      while (!ok(cur, to))
      go(to, 'surf')
    },
    random: () => go(pick(), 'random'),
    flip: () => go(prev, 'flip'),
  }
  go(cur, pattern === 'mix' ? 'surf' : pattern, true)
  let scored = 0
  let pair = 0
  if (pattern === 'mix') {
    // Shuffled exact proportions, so a short run still has the stated mix.
    const kinds = Object.entries(MIX).flatMap(([k, w]) => Array(Math.round(w * n)).fill(k))
    while (kinds.length < n) kinds.push('surf')
    for (let i = kinds.length - 1; i > 0; i -= 1) {
      const j = Math.floor(r() * (i + 1))
      ;[kinds[i], kinds[j]] = [kinds[j], kinds[i]]
    }
    go(pick(), 'random', true)
    for (const k of kinds.slice(0, n)) move[k]()
    return steps
  }
  while (scored < n) {
    if (pattern === 'flip' && pair === 0) {
      go(pick(), 'flip', true)
      pair = 4 + Math.floor(r() * 5)
    }
    move[pattern]()
    if (pattern === 'flip') pair -= 1
    scored += 1
  }
  return steps
}

export const RECORD_FAULTS = ['none', 'kill_service', 'kill_ffmpeg', 'network_pull', 'stall']

/** `reps` recordings per fault: which channel, how long after the tuner starts
 *  the window opens (its phase against the scheduler's tick is random), and
 *  when inside the window the fault lands (40-70% in: past the first 20 s, by
 *  when a scheduler that looks every 20 s has started). */
export function recordPlan({ seed, reps, files, windowSecs, faults = RECORD_FAULTS, faultSecs = 10 }) {
  const r = rng(`${seed}/record`)
  const out = []
  for (let rep = 0; rep < reps; rep += 1) {
    for (const fault of faults) {
      out.push({
        fault, rep,
        channel: Math.floor(r() * files.length),
        lead_s: Math.round((30 + r() * 20) * 1000) / 1000,
        fault_at_s: Math.round(windowSecs * (0.4 + r() * 0.3) * 1000) / 1000,
        fault_s: faultSecs,
        window_s: windowSecs,
      })
    }
  }
  return out
}
