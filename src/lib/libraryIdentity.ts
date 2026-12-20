import type { MediaShow } from './api/media'

/** Two distinct rows for an identifier make the join ambiguous. Never
 * silently choose whichever row happened to arrive last. */
export function uniqueRows<T extends { id: number }, K extends number | string>(
  rows: readonly T[], key: (row: T) => K | null | undefined,
) {
  const index = new Map<K, T | null>()
  for (const row of rows) {
    const k = key(row)
    if (!k || (typeof k === 'number' && (!Number.isSafeInteger(k) || k < 1))) continue
    if (!index.has(k)) index.set(k, row)
    else if (index.get(k)?.id !== row.id) index.set(k, null)
  }
  return index
}

export function showIndex(shows: MediaShow[]) {
  const tmdb = uniqueRows(shows, s => s.tmdbId)
  const tvdb = uniqueRows(shows, s => s.tvdbId)
  return {
    get(id?: number, alternate?: number) {
      const primary = id ? tmdb.get(id) : undefined
      const other = alternate ? tvdb.get(alternate) : undefined
      if (primary === null || (primary && other && primary.id !== other.id)) return undefined
      if (primary) return primary.id
      if (id && other?.tmdbId && other.tmdbId !== id) return undefined
      return other?.id
    },
  }
}
