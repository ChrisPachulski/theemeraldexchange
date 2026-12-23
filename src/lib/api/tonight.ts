import { apiUrl } from './base'
import { throwApiError } from './errors'
import { notifySessionExpiredResponse } from '../sessionExpiry'

// The Home "Tonight" row (crates/gateway/src/tonight.rs): owned titles nobody
// in the room has finished, ranked on the household's own recommender.

export type TonightItem = {
  kind: 'movie' | 'tv'
  tmdbId: number
  title: string
  year: number | null
  /** A bare TMDB path from the local library, when it has one. */
  posterPath: string | null
  /** Why it is here: "next up · S2 E4", "matches Heat", "recently added". */
  reason: string
  score: number | null
  /** Someone in the room is part-way through it. */
  resume: boolean
  /** What a click plays: the movie, or the room's next episode. */
  play: {
    mediaKind: 'movie' | 'episode'
    mediaId: number
    season: number | null
    episode: number | null
    /** The signed-in member's own resume point, 0 for none. */
    positionSecs: number
    durationSecs: number | null
  }
}

/** A household member as the picker knows them: `id` is an opaque handle this
 *  server made up (never their account id) and the only thing sent back. */
export type TonightPerson = { id: string; name: string }

export type TonightRow = {
  items: TonightItem[]
  /** 'recommender', or 'recent' when it fell back to recently added. */
  source: 'recommender' | 'recent' | 'none'
  /** The room the server used, by handle: the caller first. */
  room: string[]
  /** Who the picker can offer: the caller first. */
  household: TonightPerson[]
}

export const tonightApi = {
  /** `members` are handles; empty asks for the default room (just the caller). */
  row: async (members: readonly string[], opts: { signal?: AbortSignal } = {}): Promise<TonightRow> => {
    const q = new URLSearchParams({ tz: String(new Date().getTimezoneOffset()) })
    if (members.length > 0) q.set('members', members.join(','))
    const res = await fetch(apiUrl(`/api/tonight?${q}`), { credentials: 'include', signal: opts.signal })
    if (!res.ok) await throwApiError(res, 'Tonight')
    return (await res.json()) as TonightRow
  },
}

export type TonightPlay = {
  item: TonightItem
  /** Who the picker showed when play was pressed, by handle. */
  room: readonly string[]
  /** 0-based position in the row. */
  rank: number
  source: TonightRow['source']
}

/** Record that playback started from the row, with the room on screen: the
 *  watch history only knows who pressed play. Fire-and-forget like
 *  postClickEvent; a lost event must never get in the way of playing. */
export function postTonightPlay(p: TonightPlay): void {
  void fetch(apiUrl('/api/tonight/event'), {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      kind: p.item.kind,
      tmdbId: p.item.tmdbId,
      mediaKind: p.item.play.mediaKind,
      mediaId: p.item.play.mediaId,
      room: p.room,
      rank: p.rank,
      source: p.source,
      tz: new Date().getTimezoneOffset(),
    }),
  })
    .then(notifySessionExpiredResponse)
    .catch(() => {})
}
