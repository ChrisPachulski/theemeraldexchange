import { useAuth } from '../../lib/auth'
import { useLimits } from '../../lib/hooks/useLimits'
import { isPlexUser } from '../../lib/hooks/usePlexLinks'
import { useRatingGate, useSectionAccess } from '../../lib/hooks/usePolicy'
import type { Route } from '../../lib/router'

export type NavRoute = Exclude<Route, 'home'>

export const ROUTE_LABEL: Record<NavRoute, string> = {
  search: 'Search',
  tv: 'TV Shows',
  movies: 'Movies',
  youtube: 'YouTube',
  music: 'Music',
  live: 'Live',
  downloads: 'Downloads',
  users: 'Users',
  review: 'Filter review',
  ai: 'AI',
}

// Filter review and AI have their own entry points in the account menu.
const TABS: NavRoute[] = ['search', 'tv', 'movies', 'youtube', 'music', 'live', 'downloads', 'users']

/** Home, the header and direct links share one set of gates. While limits
 *  are placeholders, don't advertise a service or reject a deep link to it. */
export function useRouteAccess() {
  const { isAdmin, user } = useAuth()
  const plexUser = isPlexUser(user)
  const { data, isPlaceholderData } = useLimits()
  const sections = useSectionAccess()
  const { capped } = useRatingGate()
  // Older servers omit these flags. Only the newer Music and YouTube
  // libraries require an explicit opt-in. Local media fills either catalog.
  const sonarrEnabled = data?.sonarrEnabled !== false
  const radarrEnabled = data?.radarrEnabled !== false
  const mediaEnabled = data?.mediaEnabled !== false
  const service = (enabled: boolean) => isPlaceholderData ? undefined : enabled
  const access: Record<Route, boolean | undefined> = {
    home: true,
    search: true,
    tv: service(sonarrEnabled || mediaEnabled),
    movies: service(radarrEnabled || mediaEnabled),
    youtube: !capped && service(data?.youtubeEnabled === true),
    music: service(data?.musicEnabled === true),
    live: sections.live && service(data?.iptvEnabled !== false),
    downloads: sections.downloads && service(data?.sabEnabled !== false),
    users: isAdmin && plexUser, // the list needs the session's Plex token
    review: isAdmin,
    ai: true,
  }
  const tabs = TABS.filter((route) => access[route])
  return { access, tabs, plexUser, sonarrEnabled, radarrEnabled }
}
