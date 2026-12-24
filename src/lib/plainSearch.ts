import type { ParsedRequest, PlainSearchAnswer } from './api/plainSearch'
import { words } from './wordMatch'

// Words that ask for something rather than name it. Used only to place the
// suggestions (above or below the title matches), never to filter: the server
// does the understanding, so a miss here costs nothing but position.
const ASKING = new Set(
  `something anything movie movies film films show shows series comedy comedies thriller documentary funny scary sad
   short under over less shorter longer minutes mins hour hours about where like similar seen unseen watched
   havent havnt we us our tonight`.split(/\s+/),
)
const DECADE = /^(?:19|20)?\d0s$/
// Longer than nearly any title: a described plot.
const DESCRIPTION_WORDS = 7

/** The text reads as a request ("something funny under 90 minutes"), so its
 *  suggestions belong above the title matches. */
export function readsAsRequest(q: string): boolean {
  const w = words(q)
  return w.length >= DESCRIPTION_WORDS || (w.length >= 3 && w.some((x) => ASKING.has(x) || DECADE.test(x)))
}

// The parser stores "under 90" as at most 89 and "over 120" as at least 121;
// a round limit was said as itself ("90 minutes or less").
const round = (n: number) => n % 5 === 0

function runtimeChip(min: number | null, max: number | null): string | null {
  if (min !== null && max !== null) return `${min} to ${max} minutes`
  if (max !== null) return round(max) ? `up to ${max} minutes` : `under ${max + 1} minutes`
  if (min !== null) return round(min) ? `at least ${min} minutes` : `over ${min - 1} minutes`
  return null
}

function yearChip(min: number | null, max: number | null): string | null {
  if (min !== null && max !== null) {
    if (min === max) return String(min)
    return min % 10 === 0 && max === min + 9 ? `${min}s` : `${min} to ${max}`
  }
  if (max !== null) return `${max} or earlier`
  if (min !== null) return `${min} or later`
  return null
}

function languageName(code: string): string {
  try {
    return new Intl.DisplayNames(['en'], { type: 'language' }).of(code) ?? code
  } catch {
    return code
  }
}

const PRIOR = { acclaimed: 'well reviewed', popular: 'popular', 'lesser-known': 'lesser known' }

/** What was understood, as short readable chips. Empty when the text held
 *  nothing but a title or free words. */
export function understoodChips(p: ParsedRequest, scope: PlainSearchAnswer['scope']): string[] {
  const us = scope === 'household'
  const genres = [
    ...(p.genres ?? []).map((g) => g.name),
    ...(p.genres_any ?? []).map((any) => any.map((g) => g.name).join(' or ')),
  ]
  const tone = [...(p.tone ?? [])].sort((a, b) => b.weight - a.weight)
  const cert = p.certification
  const chips: (string | null | false | undefined)[] = [
    p.kind && (p.kind === 'movie' ? 'movies' : 'TV shows'),
    ...genres,
    // "funny" leans towards comedy; the strongest lean is enough.
    genres.length === 0 && tone[0]?.weight > 0 && tone[0].genre,
    p.runtime && runtimeChip(p.runtime.min, p.runtime.max),
    p.year && yearChip(p.year.min, p.year.max),
    ...(p.people ?? []).map((name) => `with ${name}`),
    ...(p.like ?? []).map((t) => `like ${t.title}`),
    ...(p.languages ?? []).map((l) => `in ${languageName(l)}`),
    ...(p.languages_not ?? []).map((l) => `not in ${languageName(l)}`),
    cert?.min && `rated ${cert.min} or higher`,
    cert?.max && ratedUpTo(cert.max),
    p.watched === false && (us ? 'not seen by anyone here' : 'not seen by you'),
    p.watched === true && (us ? 'seen here before' : 'seen by you'),
    p.owned === true && 'in the library',
    p.owned === false && 'not in the library',
    p.prior && PRIOR[p.prior],
    ...(p.genres_not ?? []).map((g) => `no ${g.name}`),
    ...tone.filter((t) => t.weight < 0).map((t) => `less ${t.genre}`),
    ...(p.avoid ?? []).map((w) => `no ${w}`),
  ]
  return [...new Set(chips.filter((c): c is string => !!c))]
}

/** What to say when part of the request was left out of the search. */
export function notUnderstood(p: ParsedRequest): string | null {
  const left = (p.not_understood ?? []).map((w) => `“${w}”`)
  if (left.length === 0) return null
  return `Not sure what you meant by ${left.join(', ')}, so these may not fit. Try saying it another way.`
}

/** The chip for a rating limit, whether asked for or set on the profile. */
export const ratedUpTo = (rating: string) => `rated ${rating} or lower`
