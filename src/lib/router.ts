import { useEffect, useEffectEvent, useState } from 'react'

export type Route = 'home' | 'search' | 'tv' | 'movies' | 'downloads' | 'users' | 'live' | 'youtube' | 'music' | 'review' | 'ai'

const ROUTES: Route[] = ['home', 'search', 'tv', 'movies', 'live', 'downloads', 'users', 'youtube', 'music', 'review', 'ai']
const DEFAULT_ROUTE: Route = 'home'

// `#/<tab>/<ref>` asks that tab to open one item, so any surface (Home shelves,
// Downloads, a person's filmography) can land on a specific title instead of
// just the tab. Refs: movies = Radarr id or `tmdb:N`; tv = Sonarr id, `tvdb:N`
// or `tmdb:N`; live = stream id, or `guide:<streamId>:<startUnixSecs>` for a
// programme search hit to open in that channel's guide. A tv ref may end in
// `/s<N>e<N>` to open that season with that episode in view, so a shared link
// can point at one episode. The tab consumes it once (useIntent).
export type IntentRoute = 'movies' | 'tv' | 'live'
const INTENT = /^(movies|tv|live)\/((?:tmdb:|tvdb:|guide:\d+:)?\d+(?:\/s\d+e\d+)?)$/
const EPISODE_SUFFIX = /^(.+)\/s(\d+)e(\d+)$/

// `#/review` is the family-filter review list and `#/review/<kind>/<media-core
// id>` one title in it. Unlike an intent it stays in the address bar, so Back
// returns to the list. `#/review?q=<text>` opens the list narrowed to a title.
const REVIEW = /^review(?:\/(movie|episode)\/(\d+)|\?q=(.*))?$/

export type ReviewView = { title: { kind: 'movie' | 'episode'; id: number } | null; query: string }

export function parseReview(): ReviewView {
  const m = REVIEW.exec(rawHash())
  let query = ''
  try {
    query = decodeURIComponent(m?.[3] ?? '')
  } catch {
    // A malformed escape is just no query.
  }
  return { title: m?.[1] ? { kind: m[1] as 'movie' | 'episode', id: Number(m[2]) } : null, query }
}

export const reviewHref = (title?: { kind: 'movie' | 'episode'; id: number }) =>
  title ? `#/review/${title.kind}/${title.id}` : '#/review'
export const reviewSearchHref = (query: string) => `#/review?q=${encodeURIComponent(query)}`

export function useReviewView(): ReviewView {
  const [view, setView] = useState(parseReview)
  useEffect(() => {
    const onChange = () => setView(parseReview())
    window.addEventListener('hashchange', onChange)
    return () => window.removeEventListener('hashchange', onChange)
  }, [])
  return view
}

function rawHash(): string {
  return window.location.hash.replace(/^#\/?/, '').trim().toLowerCase()
}

/** The intent for this hash, or null; an episode suffix is tv-only. */
function matchIntent(): RegExpExecArray | null {
  const m = INTENT.exec(rawHash())
  if (!m) return null
  const [, route, ref] = m
  if (route === 'live') return /^(?:guide:\d+:)?\d+$/.test(ref) ? m : null
  if (ref.startsWith('guide:')) return null
  return route === 'tv' || /^(?:tmdb:)?\d+$/.test(ref) ? m : null
}

/** Split a tv ref into the show ref and the episode it asks for, if any. */
export function splitEpisodeRef(ref: string): { show: string; season: number | null; episode: number | null } {
  const m = EPISODE_SUFFIX.exec(ref)
  if (!m) return { show: ref, season: null, episode: null }
  return { show: m[1], season: Number(m[2]), episode: Number(m[3]) }
}

// ponytail: parseHash/nextHash/takeIntent are exported for the node-env unit
// tests (no renderer, so useRoute itself can't be exercised); useRoute and
// useIntent are the only production callers.
export function parseHash(): Route {
  const raw = rawHash()
  if ((ROUTES as string[]).includes(raw)) return raw as Route
  if (REVIEW.test(raw)) return 'review'
  return (matchIntent()?.[1] as Route | undefined) ?? DEFAULT_ROUTE
}

export function nextHash(current: Route, next: Route): string | null {
  return next === current ? null : `#/${next}`
}

/** Navigate to `route` and have it open `ref` (see INTENT). */
export function openIntent(route: IntentRoute, ref: string | number) {
  window.location.hash = `#/${route}/${ref}`
}

/** Read and clear a pending intent for `route`. Clearing (replaceState fires no
 *  hashchange) means a reload doesn't reopen it and a repeat open of the same
 *  title is a real hash change. */
export function takeIntent(route: IntentRoute): string | null {
  const m = matchIntent()
  if (!m || m[1] !== route) return null
  window.history.replaceState(window.history.state, '', `#/${route}`)
  return m[2]
}

/** Hand each intent for `route` to `onIntent`, waiting until `ready` (e.g. the
 *  library the ref resolves against has loaded). */
export function useIntent(route: IntentRoute, ready: boolean, onIntent: (ref: string) => void) {
  const [hashTick, setHashTick] = useState(0)
  const handle = useEffectEvent(onIntent)
  useEffect(() => {
    const bump = () => setHashTick((t) => t + 1)
    window.addEventListener('hashchange', bump)
    return () => window.removeEventListener('hashchange', bump)
  }, [])
  useEffect(() => {
    if (!ready) return
    const ref = takeIntent(route)
    if (ref !== null) handle(ref)
  }, [route, ready, hashTick])
}

export function useRoute(): [Route, (next: Route) => void] {
  const [route, setRoute] = useState<Route>(parseHash)

  useEffect(() => {
    const onChange = () => setRoute(parseHash())
    window.addEventListener('hashchange', onChange)
    return () => window.removeEventListener('hashchange', onChange)
  }, [])

  const navigate = (next: Route) => {
    const target = nextHash(route, next)
    if (target !== null) window.location.hash = target
  }

  return [route, navigate]
}
