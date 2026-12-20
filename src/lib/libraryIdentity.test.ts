import { describe, expect, it } from 'vitest'
import type { MediaShow } from './api/media'
import { showIndex, uniqueRows } from './libraryIdentity'

const row = (id: number, tmdbId: number | null, tvdbId: number | null): MediaShow => ({
  id, tmdbId, tvdbId, title: 'Twins', year: null, addedAt: '', imdbId: null,
  overview: null, posterPath: null, posterBlurhash: null, contentRating: null,
})

describe('library identity', () => {
  it('allows repeated pages but rejects distinct rows sharing a provider ID', () => {
    const first = row(1, 20, 30)
    expect(showIndex([first, first]).get(20)).toBe(1)
    expect(showIndex([first, row(2, 20, 35)]).get(20)).toBeUndefined()
    expect(uniqueRows([first, row(2, 21, 31)], r => r.title).get('Twins')).toBeNull()
    expect(showIndex([row(7, 0, 0)]).get(0, 0)).toBeUndefined()
  })
  it('uses an unambiguous alternate ID only without a competing match', () => {
    const index = showIndex([row(1, 20, 30), row(2, null, 35)])
    expect(index.get(12, 35)).toBe(2)
    expect(index.get(12, 30)).toBeUndefined()
    expect(index.get(20, 35)).toBeUndefined()
    expect(index.get(20, 30)).toBe(1)
  })
})
