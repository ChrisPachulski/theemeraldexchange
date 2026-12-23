import { apiUrl } from './base'
import { throwApiError } from './errors'
import { withTimeout, type RequestOpts } from './timeout'

// POST /api/search/moments: a remembered line of dialogue, answered with where
// in the household's library it is said. Mounted only when /api/limits says
// momentsEnabled. Only the text is sent: the server takes the member and their
// rating cap from the session.

export type Moment = {
  kind: 'movie' | 'episode'
  /** media-core's id, what the player takes. */
  id: number
  /** The film, or the show. */
  title: string
  year: number | null
  season: number | null
  episode: number | null
  episodeTitle: string | null
  line: string
  /** Where playback starts, shortly before the line. */
  startSecs: number
  /** 'guess' is the gist rather than the words, sent only without anything better. */
  fidelity: 'exact' | 'close' | 'guess'
}

/** The server refuses anything longer. */
export const MOMENTS_MAX_CHARS = 500
const TIMEOUT_MS = 6_000

export async function searchMoments(query: string, opts?: RequestOpts): Promise<Moment[]> {
  const { signal } = withTimeout({ timeoutMs: TIMEOUT_MS, ...opts })
  const r = await fetch(apiUrl('/api/search/moments'), {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ query }),
    signal,
  })
  if (!r.ok) await throwApiError(r, 'Search')
  return ((await r.json()) as { moments: Moment[] }).moments
}
