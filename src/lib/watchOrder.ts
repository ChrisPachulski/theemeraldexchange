/** The server assigns a new epoch per grant. Allocate each sequence at the
 * moment of the sample, before a throttled mutation or keepalive can race.
 * Legacy servers have no epoch and keep receiving the original request. */
export type WatchCursor = { epoch: number; sequence: number }

export function watchCursor(epoch?: number): WatchCursor | null {
  return epoch != null && Number.isSafeInteger(epoch) && epoch > 0 ? { epoch, sequence: 0 } : null
}

export function nextWatchOrder(cursor?: WatchCursor | null): { order?: WatchCursor } {
  if (!cursor) return {}
  cursor.sequence += 1
  return { order: { ...cursor } }
}
