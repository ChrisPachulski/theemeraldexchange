import { describe, expect, it } from 'vitest'
import { notUnderstood, ratedUpTo, readsAsRequest, understoodChips } from './plainSearch'

describe('readsAsRequest', () => {
  it.each([
    'something funny under 90 minutes',
    'thriller we haven’t seen',
    'crime from the 1990s',
    'a man relives the same day over and over',
  ])('%s asks', (q) => expect(readsAsRequest(q)).toBe(true))

  it.each(['heat', 'scooby doo', 'the lord of the rings', 'no country for old men', 'comedy', ''])(
    '%s does not',
    (q) => expect(readsAsRequest(q)).toBe(false),
  )
})

describe('understoodChips', () => {
  it('is empty for a title or free words', () => {
    expect(understoodChips({}, 'you')).toEqual([])
  })

  it('reads strict and round runtimes back as they were said', () => {
    const rt = (min: number | null, max: number | null) => understoodChips({ runtime: { min, max } }, 'you')[0]
    expect(rt(null, 89)).toBe('under 90 minutes')
    expect(rt(null, 90)).toBe('up to 90 minutes')
    expect(rt(121, null)).toBe('over 120 minutes')
    expect(rt(150, null)).toBe('at least 150 minutes')
    expect(rt(90, 120)).toBe('90 to 120 minutes')
  })

  it('names years and decades', () => {
    const yr = (min: number | null, max: number | null) => understoodChips({ year: { min, max } }, 'you')[0]
    expect(yr(1990, 1999)).toBe('1990s')
    expect(yr(1994, 1994)).toBe('1994')
    expect(yr(1994, 1998)).toBe('1994 to 1998')
    expect(yr(2010, null)).toBe('2010 or later')
    expect(yr(null, 1999)).toBe('1999 or earlier')
  })

  it('says whose watching counts', () => {
    expect(understoodChips({ watched: false }, 'you')).toEqual(['not seen by you'])
    expect(understoodChips({ watched: false }, 'household')).toEqual(['not seen by anyone here'])
  })

  it('covers the rest once each', () => {
    expect(
      understoodChips(
        {
          kind: 'movie',
          genres: [{ name: 'comedy' }],
          genres_not: [{ name: 'horror' }],
          tone: [{ genre: 'comedy', weight: 1 }, { genre: 'drama', weight: -0.5 }],
          people: ['Bill Murray'],
          like: [{ title: 'Heat' }],
          languages: ['fr'],
          certification: { min: null, max: 'PG' },
          owned: true,
          prior: 'acclaimed',
          avoid: ['clowns'],
        },
        'you',
      ),
    ).toEqual([
      'movies', 'comedy', 'with Bill Murray', 'like Heat', 'in French', ratedUpTo('PG'),
      'in the library', 'well reviewed', 'no horror', 'less drama', 'no clowns',
    ])
  })
})

describe('either-or genres', () => {
  it('read as one chip', () => {
    expect(understoodChips({ genres_any: [[{ name: 'comedy' }, { name: 'horror' }]] }, 'you')).toEqual(['comedy or horror'])
  })
})

describe('notUnderstood', () => {
  it('names what was left out, and is silent otherwise', () => {
    expect(notUnderstood({})).toBeNull()
    expect(notUnderstood({ not_understood: [] })).toBeNull()
    expect(notUnderstood({ not_understood: ['own', 'rated'] })).toContain('“own”, “rated”')
  })
})
