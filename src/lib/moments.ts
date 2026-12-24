import type { Moment } from './api/moments'
import { words } from './wordMatch'

/** Fewer words are a title or a name; the server answers those with nothing. */
const LINE_WORDS = 3

export const couldBeLine = (q: string): boolean => words(q).length >= LINE_WORDS

// Words of a request for something to watch, rare in a remembered line.
const WANTED = new Set('something anything movie movies film films show shows series episode documentary minutes mins unwatched'.split(' '))
const DECADE = /^(?:19|20)?\d0s$/

/** The text could be a line and does not ask for a title: with no title of
 *  that name in the library, moments belong first. */
export function readsAsLine(q: string): boolean {
  return couldBeLine(q) && !words(q).some((w) => WANTED.has(w) || DECADE.test(w))
}

/** "S2 E3" for an episode, the year for a film. */
export function momentWhere(m: Moment): string {
  return m.kind === 'episode' ? `S${m.season} E${m.episode}` : m.year ? String(m.year) : ''
}

/** The player's title. */
export function momentTitle(m: Moment): string {
  return m.kind === 'episode' ? `${m.title}: ${m.episodeTitle ?? momentWhere(m)}` : m.title
}
