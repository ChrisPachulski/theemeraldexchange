import { useQuery } from '@tanstack/react-query'
import { apiUrl } from '../api/base'

// Server-configured policy limits surfaced to the SPA so tooltips and
// gates can explain them without hardcoding values in two places.
export type Limits = {
  minFreeGb: number
  maxMovieGb: number
  maxTvGbPerEpisode: number
  /** When true, the server routes every personalized request through
   *  the local recommender sidecar — local ranking always wins over
   *  external ranking. Optional for forward-compat with older backends. */
  useLocalRecommender?: boolean
  /** True ONLY when USE_LOCAL_RECOMMENDER is off and the operator
   *  explicitly set ALLOW_EXTERNAL_RANKING=1. False or omitted
   *  otherwise (including older backends and startup). External key
   *  setup, migration and paid ranking require BOTH
   *  useLocalRecommender === false AND externalRankingEnabled === true. */
  externalRankingEnabled?: boolean
  /** Curated quality-profile name (lowercase) the server prefers for
   *  non-admin adds. The admin Add modals read this so their
   *  client-side picker default agrees with the server's
   *  materializeNonAdmin path instead of silently hardcoding
   *  "choose me." Optional for forward-compat. */
  defaultProfileName?: string
  /** Curated root-folder paths the server prefers for non-admin adds.
   *  The Add modals/tabs always submit rootFolderPath, so the server's
   *  own fallback never runs — the client has to prefer the same folder
   *  or the add silently lands under whichever root the *arr listed
   *  first. Null/absent on older backends → first-folder fallback. */
  defaultSonarrRootFolderPath?: string | null
  defaultRadarrRootFolderPath?: string | null
  /** False when the server was booted with IPTV_DISABLED=1 — Live, VOD,
   *  and IPTV-Series tabs hide. Default true on older backends that
   *  predate the flag. Reviewer-insurance per contract §13.3. */
  iptvEnabled?: boolean
  /** True when the server booted with USE_MEDIA_CORE=1 and mounted the
   *  /api/media proxy — the Media Library tab shows. Default true on
   *  older backends that predate the flag (mirrors iptvEnabled). */
  mediaEnabled?: boolean
  /** Optional integrations (plan 006 Phase 3): false hides the matching
   *  request/download surface. Default true on older backends. */
  sonarrEnabled?: boolean
  radarrEnabled?: boolean
  sabEnabled?: boolean
  /** True when media-core has a YouTube / music library configured — the
   *  YouTube and Music tabs show. Unlike the flags above these default OFF:
   *  an older backend without the field has no such library to browse. */
  youtubeEnabled?: boolean
  musicEnabled?: boolean
  /** DELETE /api/account/self is mounted. Absent on older backends, which
   *  have no self-service deletion, so the UserMenu hides the button. */
  accountDeletionEnabled?: boolean
  /** /api/dvr is mounted (DVR_ENABLED with IPTV on). Record and Recordings
   *  show only when true; absent on older backends, so DVR stays hidden. */
  dvrEnabled?: boolean
  /** Plain-language search is on (PLAIN_SEARCH_ENABLED with the local
   *  recommender). The search box adds its suggestions only when true. */
  plainSearchEnabled?: boolean
  /** The library's subtitles are indexed (MOMENTS_ENABLED with media-core).
   *  The search box finds remembered lines only when true. */
  momentsEnabled?: boolean
}

const DEFAULT_LIMITS: Limits = {
  minFreeGb: 100,
  maxMovieGb: 10,
  maxTvGbPerEpisode: 5,
  // Unknown during startup or a failed read. External ranking needs both
  // useLocalRecommender === false and externalRankingEnabled === true.
  defaultProfileName: 'choose me',
  defaultSonarrRootFolderPath: null,
  defaultRadarrRootFolderPath: null,
  iptvEnabled: true,
  mediaEnabled: true,
  sonarrEnabled: true,
  radarrEnabled: true,
  sabEnabled: true,
  youtubeEnabled: false,
  musicEnabled: false,
}

async function fetchLimits(signal: AbortSignal, fallback?: Limits): Promise<Limits> {
  const response = await fetch(apiUrl('/api/limits'), { credentials: 'include', signal })
  if (!response.ok) {
    if (fallback) return fallback
    throw new Error('Could not read server capabilities.')
  }
  return (await response.json()) as Limits
}

export function useLimits() {
  return useQuery({
    queryKey: ['limits'],
    queryFn: ({ signal }) => fetchLimits(signal, DEFAULT_LIMITS),
    staleTime: 60 * 60 * 1000,
    placeholderData: DEFAULT_LIMITS,
  })
}

// The first-run checklist needs reported capabilities. Navigation can keep its
// older-server defaults while this query exposes failures and missing flags.
export function useSetupLimits(enabled: boolean) {
  return useQuery({
    queryKey: ['setup-limits'],
    queryFn: ({ signal }) => fetchLimits(signal),
    enabled,
    retry: false,
  })
}
