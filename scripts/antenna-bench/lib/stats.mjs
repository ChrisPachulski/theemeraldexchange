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
  return s.behind_live_s != null && s.behind_live_s > STALE_S && !(s.loop_s && s.behind_live_s > s.loop_s - 1) ? 'stale' : null
}

/** What one channel change is worth: its measured time, or the timeout when it
 *  failed in any way. Never dropped. */
export function scoreOf(s, timeoutMs) {
  return faultOf(s) ? timeoutMs : Math.min(s.first_frame_ms, timeoutMs)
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
