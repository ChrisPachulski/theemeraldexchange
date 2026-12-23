// Reading the software tuner's own log.

/** When each channel had a tuner, one entry per connection. */
export function holds(events) {
  const open = new Map()
  for (const e of events) {
    if (e.event === 'connect') open.set(e.conn, { conn: e.conn, channel: e.channel, from: e.unix_ms, to: Infinity })
    if (e.event === 'disconnect' && open.has(e.conn)) Object.assign(open.get(e.conn), { to: e.unix_ms, reason: e.reason })
  }
  return [...open.values()]
}

/** What the tuner's log says happened to one recording: how many tuners were
 *  taken when it was asked for, how long until its channel was being sent,
 *  every stretch of its window without a connection, how often the channel was
 *  connected again, and requests the device refused for want of a tuner. */
export function tunerStory(events, row, tuners) {
  const all = holds(events)
  const [start, stop] = [row.start_unix_ms, row.stop_unix_ms]
  const others = all.filter((h) => h.channel !== row.channel && h.from <= start && h.to > start)
  const own = all.filter((h) => h.channel === row.channel && h.to > start && h.from < stop).sort((a, b) => a.from - b.from)
  const without = []
  let covered = start
  for (const h of own) {
    if (h.from > covered) without.push([covered, h.from])
    covered = Math.max(covered, h.to)
  }
  if (covered < stop) without.push([covered, stop])
  const seconds = (ms) => Math.round((ms - start) / 100) / 10
  return {
    tuners,
    held_by_others_at_start: others.map((h) => h.channel),
    all_held_at_start: others.length >= tuners,
    already_tuned_at_start: own.some((h) => h.from <= start),
    first_connect_after_ms: own.length ? Math.max(0, own[0].from - start) : null,
    connections: own.length,
    reconnects: Math.max(0, own.length - 1),
    ended_inside: own.filter((h) => h.to < stop - 500).map((h) => ({ at_s: seconds(h.to), reason: h.reason })),
    without_a_tuner_s: without.map(([a, b]) => [seconds(a), seconds(b)]).filter(([a, b]) => b - a >= 0.1),
    refused: events.filter((e) => e.event === 'rejected' && e.unix_ms >= start && e.unix_ms <= stop)
      .map((e) => ({ at_s: seconds(e.unix_ms), channel: e.channel, status: e.status })),
  }
}
