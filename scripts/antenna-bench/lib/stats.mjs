/** Linear interpolation between closest ranks. */
export function percentile(values, p) {
  if (!values.length) return null
  const v = [...values].sort((a, b) => a - b)
  const at = (v.length - 1) * p
  const lo = Math.floor(at)
  const hi = Math.ceil(at)
  return Math.round((v[lo] + (v[hi] - v[lo]) * (at - lo)) * 10) / 10
}

/** What one channel change is worth: its measured time, or the timeout when it
 *  failed, timed out or showed another channel's picture. Never dropped. */
export function scoreOf(s, timeoutMs) {
  return s.outcome === 'ok' && s.picture !== 'wrong' ? Math.min(s.first_frame_ms, timeoutMs) : timeoutMs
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
