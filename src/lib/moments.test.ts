import { describe, expect, it } from 'vitest'
import type { Moment } from './api/moments'
import { momentTitle, momentWhere, readsAsLine } from './moments'

describe('readsAsLine', () => {
  it.each(['i’ll be back', 'you broke my heart', 'where we’re going we don’t need roads'])('%s could be one', (q) =>
    expect(readsAsLine(q)).toBe(true),
  )
  it.each(['heat', 'scooby doo', '', 'something funny under 90 minutes', 'crime from the 1990s', 'a movie for us tonight'])(
    '%s is not',
    (q) => expect(readsAsLine(q)).toBe(false),
  )
})

it('names an episode by its show and number, a film by its year', () => {
  const film: Moment = {
    kind: 'movie', id: 1, title: 'Heat', year: 1995, season: null, episode: null, episodeTitle: null,
    line: 'x', startSecs: 0, fidelity: 'exact',
  }
  const ep: Moment = { ...film, kind: 'episode', title: 'The Show', season: 2, episode: 3, episodeTitle: 'Part One' }
  expect([momentWhere(film), momentTitle(film)]).toEqual(['1995', 'Heat'])
  expect([momentWhere(ep), momentTitle(ep)]).toEqual(['S2 E3', 'The Show: Part One'])
  expect(momentTitle({ ...ep, episodeTitle: null })).toBe('The Show: S2 E3')
  expect(momentWhere({ ...film, year: null })).toBe('')
})
