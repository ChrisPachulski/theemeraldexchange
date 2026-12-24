import type { WatchEntry } from '../../lib/api/media'
import type { EpgNowRow, EpgProgrammeDto } from '../../lib/api/iptv'
import type { WatchlistEntry } from '../../lib/api/watchlist'
import type { IntentRoute } from '../../lib/router'

// Pure selectors behind the Home shelves (Apple HomeScreen.swift parity).

/** In-progress titles, newest first, capped (Apple's resume shelf). */
export function continueWatching(rows: Iterable<WatchEntry>, cap = 20): WatchEntry[] {
  // One slot per identified show. Never merge unidentifiable legacy rows
  // on a shared title (remakes and spin-offs can have identical names).
  const seen = new Set<number>()
  return [...rows]
    // Movies and episodes only (Apple's shelf): YouTube and music rows share the watch map.
    .filter((r) => (r.mediaKind === 'movie' || r.mediaKind === 'episode') && !r.completed && r.positionSecs > 0)
    .sort((a, b) => b.watchedAt.localeCompare(a.watchedAt)
      || (b.season ?? 0) - (a.season ?? 0)
      || (b.episode ?? 0) - (a.episode ?? 0)
      || b.mediaId - a.mediaId)
    .filter((r) => {
      if (r.mediaKind !== 'episode' || !r.showId) return true
      if (seen.has(r.showId)) return false
      seen.add(r.showId)
      return true
    })
    .slice(0, cap)
}

/** Every name a resume row's title goes by, to match a Tonight pick against
 *  (isResuming in tonight.ts): TMDB id when the server sends it, and what it plays. */
export function resumeKeys(rows: Iterable<WatchEntry>): Set<string> {
  const keys = new Set<string>()
  for (const r of rows) {
    keys.add(`play:${r.mediaKind}:${r.mediaId}`)
    const tmdb = r.mediaKind === 'movie' ? r.movieTmdbId : r.showTmdbId
    if (tmdb) keys.add(`${r.mediaKind === 'movie' ? 'movie' : 'tv'}:${tmdb}`)
  }
  return keys
}

/** Card title: the show for an episode, else the movie. */
export function resumeTitle(r: WatchEntry): string {
  return r.mediaKind === 'episode' ? (r.showTitle ?? r.title ?? 'Episode') : (r.title ?? 'Movie')
}

/** "S1 · E2" for an episode row, else null. */
export function episodeLabel(r: WatchEntry): string | null {
  return r.mediaKind === 'episode' && r.season != null && r.episode != null
    ? `S${r.season} · E${r.episode}`
    : null
}

/** Library join key for a resume row's title: case, accents and punctuation
 *  blind, "&" = "and", a trailing year dropped. The row's own TMDB poster can
 *  be a wrong match, so Home prefers the Sonarr/Radarr art the tabs show. */
export function titleKey(title: string): string {
  const parts = title
    .normalize('NFD')
    .replace(/[̀-ͯ]/g, '')
    .toLowerCase()
    .replace(/&/g, 'and')
    .split(/[^a-z0-9]+/)
    .filter(Boolean)
  if (parts.length > 1 && /^(19|20)\d\d$/.test(parts[parts.length - 1])) parts.pop()
  return parts.join(' ')
}

type Cert = string | null | undefined

/** Library certifications by {@link titleKey}. Watch rows carry no rating, so
 *  a capped profile matches them by title; every entry sharing a key is kept
 *  (a remake, or the same title in two years) rather than the last one winning. */
export function certsByTitle(items: Iterable<{ title: string; certification?: Cert }>): Map<string, Cert[]> {
  const map = new Map<string, Cert[]>()
  for (const item of items) {
    const key = titleKey(item.title)
    map.set(key, [...(map.get(key) ?? []), item.certification])
  }
  return map
}

/** A title passes only if every rating its key matched does; no match is
 *  unrated, which a cap fails closed. */
export function titleAllowed(certs: Map<string, Cert[]>, title: string, allows: (c: Cert) => boolean): boolean {
  return (certs.get(titleKey(title)) ?? [undefined]).every((c) => allows(c))
}

/** Where a Watchlist row opens: its tab, by the id the row stores (TMDB for a
 *  movie, TVDB for a show). The tab resolves it library-first. */
export function watchlistIntent(e: Pick<WatchlistEntry, 'kind' | 'id'>): [IntentRoute, string] {
  return e.kind === 'movie' ? ['movies', `tmdb:${e.id}`] : ['tv', `tvdb:${e.id}`]
}

export type Airing = {
  streamId: number
  channelName: string | null
  channelIcon: string | null
  programme: EpgProgrammeDto
  startMs: number
  stopMs: number
}

/** Each channel's programme on air at `nowMs`: `current`, or `next` once the
 *  cached `current` has ended, so the row stays right between refetches. */
export function airingNow(rows: EpgNowRow[], nowMs: number): Airing[] {
  const out: Airing[] = []
  for (const row of rows) {
    for (const programme of [row.current, row.next]) {
      if (!programme) continue
      const startMs = Date.parse(programme.start_utc)
      const stopMs = Date.parse(programme.stop_utc)
      if (startMs <= nowMs && nowMs < stopMs) {
        out.push({
          streamId: row.channel_stream_id,
          channelName: row.name || null,
          channelIcon: row.stream_icon || null,
          programme,
          startMs,
          stopMs,
        })
        break
      }
    }
  }
  return out
}

/** "12m" / "1h 5m" left, never under a minute. */
export function timeLeft(stopMs: number, nowMs: number): string {
  const m = Math.max(1, Math.floor((stopMs - nowMs) / 60_000))
  return m >= 60 ? `${Math.floor(m / 60)}h ${m % 60}m` : `${m}m`
}
