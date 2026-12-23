import { apiUrl } from './base'
import { throwApiError } from './errors'
import { withTimeout, type RequestOpts } from './timeout'

// POST /api/search/plain: a request in plain words ("something funny under 90
// minutes") answered by the household's own recommender. Mounted only when
// /api/limits says plainSearchEnabled. Only the text is sent: the server takes
// the member and their rating cap from the session.

type Range = { min: number | null; max: number | null }

/** What the server understood. Only the parts it did understand are present. */
export type ParsedRequest = {
  runtime?: Range
  year?: Range
  kind?: 'movie' | 'tv'
  genres?: { name: string }[]
  /** Either-or groups: one genre of each. */
  genres_any?: { name: string }[][]
  genres_not?: { name: string }[]
  certification?: { min: string | null; max: string | null }
  /** The cap the search ran under, when anyone asking has one. */
  rating_cap?: string
  owned?: boolean
  watched?: boolean
  /** ISO 639-1 codes. */
  languages?: string[]
  languages_not?: string[]
  people?: string[]
  like?: { title: string }[]
  tone?: { genre: string; weight: number }[]
  avoid?: string[]
  prior?: 'acclaimed' | 'popular' | 'lesser-known'
  /** Words that looked like a limit and were not applied. */
  not_understood?: string[]
}

export type PlainSearchTitle = {
  tmdbId: number
  kind: 'movie' | 'tv'
  title: string
  year: number | null
  runtime: number | null
  posterPath: string | null
  certification: string | null
  /** Short reasons this title fits, most specific first. */
  why: string[]
}

export type PlainSearchAnswer = {
  /** 'household' when the request said "we": it then speaks for every member. */
  scope: 'you' | 'household'
  parsed: ParsedRequest
  results: PlainSearchTitle[]
}

/** The server refuses anything longer. */
export const PLAIN_SEARCH_MAX_CHARS = 500
// Shorter than the server's own limit: past this the title search stands alone.
const TIMEOUT_MS = 8_000

export async function plainSearch(query: string, opts?: RequestOpts): Promise<PlainSearchAnswer> {
  const { signal } = withTimeout({ timeoutMs: TIMEOUT_MS, ...opts })
  const r = await fetch(apiUrl('/api/search/plain'), {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ query }),
    signal,
  })
  if (!r.ok) await throwApiError(r, 'Search')
  return (await r.json()) as PlainSearchAnswer
}
