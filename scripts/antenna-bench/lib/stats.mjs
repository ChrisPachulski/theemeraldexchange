/** Linear interpolation between closest ranks. */
export function percentile(values, p) {
  if (!values.length) return null
  const v = [...values].sort((a, b) => a - b)
  const at = (v.length - 1) * p
  const lo = Math.floor(at)
  const hi = Math.ceil(at)
  return Math.round((v[lo] + (v[hi] - v[lo]) * (at - lo)) * 10) / 10
}

/** A first picture further than this behind the broadcast is an old one. */
export const STALE_S = 5

/** Why a change failed, or null. A picture nobody can name (blank, torn, or
 *  fitting two streams alike) is not a channel change. */
export function faultOf(s) {
  if (s.outcome !== 'ok') return s.outcome
  if (s.picture === 'wrong') return 'wrong'
  if (s.picture !== 'right') return 'unrecognised'
  // null: a run from before ages were taken. The age wraps at the loop length,
  // so "just ahead" reads as nearly a whole loop.
  const old = (age) => age != null && age > STALE_S && !(s.loop_s && age > s.loop_s - 1)
  // When two moments of the stream fit alike, the older reading counts.
  return old(s.behind_live_s) || old(s.or_behind_live_s) ? 'stale' : null
}

/** Write what identify.py said into the samples it is about. */
export function applyVerdicts(samples, verdicts) {
  for (const x of samples) {
    x.match = verdicts.filter((v) => v.sample === x.i).map(({ sample: _s, ...v }) => v)
    const last = x.shots?.findLast((h) => h.last)
    const lastMatch = last && x.match.find((m) => m.k === x.shots.indexOf(last))
    x.age_at_leaving_s = lastMatch?.verdict === 'right' ? lastMatch.behind_live_s : null
    // Any wrong shot condemns the sample; otherwise the first frame speaks.
    x.picture = x.match.length ? (x.match.some((m) => m.verdict === 'wrong') ? 'wrong' : x.match[0].verdict) : 'none'
    const m = x.match[0]?.verdict === 'right' ? x.match[0] : null
    x.behind_live_s = m?.behind_live_s ?? null
    x.or_behind_live_s = m?.or_behind_live_s ?? null
    x.loop_s = m?.loop_s ?? null
  }
}

/** What one channel change is worth: its measured time, or the timeout when it
 *  failed in any way. Never dropped. */
export function scoreOf(s, timeoutMs) {
  return faultOf(s) ? timeoutMs : Math.min(s.first_frame_ms, timeoutMs)
}

/** When the new channel moved at normal speed; the timeout if the change failed
 *  or it never did. */
export function steadyScoreOf(s, timeoutMs) {
  return faultOf(s) || s.steady_ms == null ? timeoutMs : Math.min(s.steady_ms, timeoutMs)
}

export function summarize(samples, timeoutMs) {
  const scores = samples.map((s) => scoreOf(s, timeoutMs))
  const ok = samples.filter((s) => s.outcome === 'ok')
  const part = (k) => percentile(ok.map((s) => s[k]).filter((v) => v != null), 0.5)
  const pictures = {}
  for (const s of samples) pictures[s.picture ?? 'none'] = (pictures[s.picture ?? 'none'] ?? 0) + 1
  return {
    n: samples.length,
    p50_ms: percentile(scores, 0.5),
    p95_ms: percentile(scores, 0.95),
    max_ms: scores.length ? Math.max(...scores) : null,
    steady_p50_ms: percentile(samples.map((s) => steadyScoreOf(s, timeoutMs)), 0.5),
    steady_p95_ms: percentile(samples.map((s) => steadyScoreOf(s, timeoutMs)), 0.95),
    never_steady: samples.filter((s) => s.outcome === 'ok' && s.steady_ms == null).length,
    failures: samples.filter((s) => s.outcome === 'failed').length,
    timeouts: samples.filter((s) => s.outcome === 'timeout').length,
    faults: samples.reduce((a, s) => {
      const f = faultOf(s)
      return f ? { ...a, [f]: (a[f] ?? 0) + 1 } : a
    }, {}),
    pictures,
    // Channels the tuner was already sending when the viewer clicked.
    already_tuned: samples.filter((s) => s.already_tuned).length,
    median_parts_ms: {
      grant: part('grant_ms'),
      manifest: part('manifest_ms'),
      first_segment: part('first_segment_ms'),
      first_frame: part('first_frame_ms'),
      moving: part('moving_ms'),
    },
    frozen_ms_total: Math.round(ok.reduce((a, s) => a + (s.frozen_ms ?? 0), 0)),
    other_cpu_cores_p50: percentile(samples.map((s) => s.other_cpu_cores), 0.5),
    other_cpu_cores_max: samples.length ? Math.max(...samples.map((s) => s.other_cpu_cores)) : null,
  }
}
