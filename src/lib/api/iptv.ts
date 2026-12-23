import { throwApiError, ApiError } from './errors'
import { apiUrl } from './base'
import { withTimeout, type RequestOpts } from './timeout'

const BASE = '/api/iptv'

type QueryParams = Record<string, string | number | boolean | undefined>

function cleanParams(params?: QueryParams): Record<string, string | number | boolean> | undefined {
  if (!params) return undefined
  const out: Record<string, string | number | boolean> = {}
  for (const [key, value] of Object.entries(params)) {
    if (value != null && value !== '') out[key] = value
  }
  return Object.keys(out).length > 0 ? out : undefined
}

export async function get<T>(path: string, params?: QueryParams, opts?: RequestOpts): Promise<T> {
  const { signal, timeout } = withTimeout(opts)
  let res: Response
  try {
    res = await fetch(apiUrl(`${BASE}${path}`, cleanParams(params)), {
      credentials: 'include',
      signal,
    })
  } catch (err) {
    // The hard timeout fired -> a readable error the UI shows instead of a
    // forever-spinner. A caller cancel (unmount / re-query) re-throws so React
    // Query treats it as cancellation, not a surfaced failure.
    if (timeout.aborted) throw new ApiError(0, `IPTV ${path} timed out`)
    throw err
  }
  if (!res.ok) await throwApiError(res, `IPTV ${path}`)
  return res.json() as Promise<T>
}

export async function post<T>(
  path: string,
  body?: unknown,
  opts?: RequestOpts,
  method: 'POST' | 'PUT' = 'POST',
): Promise<T> {
  const { signal, timeout } = withTimeout(opts)
  const init: RequestInit = {
    method,
    credentials: 'include',
    signal,
  }
  if (body !== undefined) {
    init.headers = { 'Content-Type': 'application/json' }
    init.body = JSON.stringify(body)
  }

  let res: Response
  try {
    res = await fetch(apiUrl(`${BASE}${path}`), init)
  } catch (err) {
    if (timeout.aborted) throw new ApiError(0, `IPTV ${path} timed out`)
    throw err
  }
  if (!res.ok) await throwApiError(res, `IPTV ${path}`)
  const text = await res.text()
  return (text ? JSON.parse(text) : undefined) as T
}

export async function del(path: string, opts?: RequestOpts): Promise<void> {
  const { signal, timeout } = withTimeout(opts)
  let res: Response
  try {
    res = await fetch(apiUrl(`${BASE}${path}`), {
      method: 'DELETE',
      credentials: 'include',
      signal,
    })
  } catch (err) {
    if (timeout.aborted) throw new ApiError(0, `IPTV ${path} timed out`)
    throw err
  }
  if (!res.ok) await throwApiError(res, `IPTV ${path}`)
}

// Grant endpoints return URLs as relative paths like `/api/iptv/stream/…`
// because the backend doesn't know its own public hostname. The SPA is
// hosted on theemeraldexchange.com (Netlify) while the backend lives on
// api.theemeraldexchange.com; if we hand the player a relative URL, the
// browser resolves it against window.location and Netlify's catch-all
// rewrite returns the SPA shell HTML instead of the stream bytes. Run
// the URL through apiUrl() so it points at the backend the same way every
// other API call does.
function absolutize(url: string): string {
  return url.startsWith('/') ? apiUrl(url) : url
}

async function grant(path: string): Promise<StreamGrant> {
  const g = await post<StreamGrant>(path)
  return { ...g, url: absolutize(g.url) }
}

export type IptvKind = 'live' | 'vod' | 'series'
export type IptvHistoryKind = 'live' | 'vod' | 'series_episode'

export type StreamDelivery = 'mpegts' | 'hls' | 'progressive'

export type StreamGrant = {
  url: string
  delivery: StreamDelivery
  sessionId?: string
  mime?: string
  /** 'tuner': an antenna channel from a network tuner. */
  source?: 'tuner'
  /** Live remux only: the engine may answer with a single segment, so the
   *  player asks for it and holds the picture itself. */
  earlyStart?: boolean
  /** Optional sidecar subtitle (local-media transcode path only) rendered as a
   *  `<track>`. Live/IPTV grants leave it unset. `url` is absolute + token-bearing. */
  subtitle?: { url: string; language: string | null; forced: boolean } | null
}

export type SessionKind = 'live' | 'vod' | 'series' | 'catchup' | 'remux'

export type SessionRow = {
  sessionId: string
  // null for another household member's row in a non-admin's concurrency-cap
  // 429 view (server redacts sub/ip/title on rows that aren't the caller's own
  // or, for admins, always populated — see enrichSessionsFor in server/routes/iptv.ts).
  sub: string | null
  kind: SessionKind
  resourceId: string
  title: string | null
  resolvedTitle: string | null
  ip: string | null
  startedAt: number
  lastSeen: number
}

export type SessionsResponse = {
  self: string
  upstream: { activeConnections: number; maxConnections: number; status: string } | null
  ours: SessionRow[]
}

export type PlaylistTokenRow = {
  jti: string
  sub: string
  deviceName: string | null
  issuedAt: string
  expiresAt: string
  revokedAt: string | null
  revoked: boolean
}

export type ConcurrencyLimitError = {
  reason: 'iptv_concurrency_limit'
  limit: number
  current: number
  sessions: SessionRow[]
}

// Payload for the 'source_unavailable' reason code (§9 / §12.4).
// Surfaced when the rank-1 source (Plex / media-core) goes offline
// mid-session. The client MUST present this as an explicit user action
// rather than seamlessly downgrading — codec, quality, and progress-
// attribution change when sources switch.
export type SourceUnavailableError = {
  reason: 'source_unavailable'
  available_alternatives: Array<{
    source: 'plex' | 'iptv' | 'local'
    displayName: string
    kind: string
    id: string
  }>
}

export type CategoryDto = {
  category_id: number
  name: string
  parent_id: number
}

/** On rows from a network tuner (antenna); absent on provider channels. */
export type AntennaFields = {
  source?: string
  /** The broadcast channel number, "5.1". */
  guide_number?: string | null
}

export type ChannelDto = AntennaFields & {
  stream_id: number
  num: number
  name: string
  stream_icon: string | null
  epg_channel_id: string | null
  category_id: number | null
  tv_archive: number
  tv_archive_duration: number | null
}

export type EpgProgrammeDto = {
  channel_id: string
  start_utc: string
  stop_utc: string
  title: string | null
  description: string | null
}

export type EpgNowRow = {
  channel_stream_id: number
  /** Channel name + logo (absent from backends that predate them). */
  name?: string
  stream_icon?: string | null
  current: EpgProgrammeDto | null
  next: EpgProgrammeDto | null
}

export type EpgGridDto = AntennaFields & {
  stream_id: number
  num: number
  name: string
  stream_icon: string | null
  epg_channel_id: string | null
  tv_archive: number
  tv_archive_duration: number | null
  programmes: EpgProgrammeDto[]
}

// One `GET /epg/search` hit: a programme whose title or description matched,
// plus the channel it airs on (crates/iptv/src/catalog.rs, the search route).
export type EpgSearchHit = {
  channel?: ChannelDto
  streamId: number
  channelName: string
  categoryId: number | null
  programIndex: number
  programme: EpgProgrammeDto
}

export type EpgSearchResult = {
  hits: EpgSearchHit[]
  total: number
}

export type VodDto = {
  stream_id: number
  name: string
  stream_icon: string | null
  rating: number | null
  category_id: number | null
  year: number | null
  tmdb_id: number | null
}

export type VodDetailDto = VodDto & {
  container_extension: string | null
  plot: string | null
  director: string | null
  cast_csv: string | null
}

export type SeriesDto = {
  series_id: number
  name: string
  cover: string | null
  rating: number | null
  category_id: number | null
  tmdb_id: number | null
}

export type SeriesEpisodeDto = {
  episode_id: string
  episode_num: number
  title: string | null
  container_extension: string | null
  duration_secs: number | null
  plot: string | null
}

export type SeriesDetailDto = SeriesDto & {
  plot: string | null
  seasons: Array<{ season: number; episodes: SeriesEpisodeDto[] }>
}

export type PagedDto<T> = {
  items: T[]
  total: number
  limit: number
  offset: number
}

export type FavoriteRow = {
  title?: string
  sub: string
  kind: IptvKind
  item_id: string
  added_ts: string
}

export type HistoryRow = {
  sub: string
  kind: IptvHistoryKind
  item_id: string
  position_secs: number
  duration_secs: number | null
  watched_at: string
  completed: number
}

export type PutHistoryInput = {
  kind: IptvHistoryKind
  itemId: string
  positionSecs: number
  durationSecs?: number | null
  completed?: boolean
}

export type ListParams = {
  categoryId?: number
  q?: string
  limit?: number
  offset?: number
}

export function preferAvplayer(): boolean {
  if (typeof navigator === 'undefined') return false

  const ua = navigator.userAgent
  const platform = navigator.platform
  const maxTouchPoints = navigator.maxTouchPoints ?? 0
  const isiOS = /iPad|iPhone|iPod/i.test(ua) || (platform === 'MacIntel' && maxTouchPoints > 1)
  const isSafari = /Safari/i.test(ua) && !/Chrome|Chromium|CriOS|FxiOS|Edg|OPR|Android/i.test(ua)
  return isiOS || isSafari
}

/** Antenna (network tuner) channels have ids in a range of their own
 *  (crates/iptv/src/tuner.rs, TUNER_ID_BASE). */
export function isTunerChannel(streamId: number | string): boolean {
  return Number(streamId) >= 9e12
}

const hasMse = () => typeof window !== 'undefined' && ('MediaSource' in window || 'ManagedMediaSource' in window)

export const iptvApi = Object.assign({
  categories: (kind: IptvKind) => get<CategoryDto[]>('/categories', { kind }),
  listLive: (params: ListParams = {}) => get<PagedDto<ChannelDto>>('/live', params),
  listVod: (params: ListParams = {}) => get<PagedDto<VodDto>>('/vod', params),
  listSeries: (params: ListParams = {}) => get<PagedDto<SeriesDto>>('/series', params),
  vodDetail: (id: number) => get<VodDetailDto>(`/vod/${id}`),
  seriesDetail: (id: number) => get<SeriesDetailDto>(`/series/${id}`),
  favorites: () => get<FavoriteRow[]>('/favorites'),
  addFavorite: (kind: FavoriteRow['kind'], itemId: string) => post<void>('/favorites', { kind, itemId }),
  removeFavorite: (kind: FavoriteRow['kind'], itemId: string) =>
    del(`/favorites/${kind}/${encodeURIComponent(itemId)}`),
  history: (limit = 50) => get<HistoryRow[]>('/history', { limit }),
  putHistory: (input: PutHistoryInput) => post<void>('/history', input),
}, {
  epgNow: (channelIds: number[]) => get<EpgNowRow[]>('/epg/now', {
    channelIds: channelIds.join(','),
  }),
  epgChannel: (channelId: number, fromIso: string, toIso: string) =>
    get<EpgProgrammeDto[]>(`/epg/channel/${channelId}`, { from: fromIso, to: toIso }),
  epgGrid: (
    fromIso: string,
    toIso: string,
    opts: { categoryId?: number; categoryIds?: number[]; q?: string; hasEpg?: boolean; limit?: number } = {},
  ) => {
    // Build params conditionally — apiUrl stringifies undefined into the literal
    // "undefined", which the backend would reject as an invalid category.
    const params: Record<string, string | number> = { from: fromIso, to: toIso }
    // categoryIds (a curated SET, e.g. US + sports) takes precedence over a
    // single categoryId — same as the backend's epgGrid().
    if (opts.categoryIds && opts.categoryIds.length) params.categoryIds = opts.categoryIds.join(',')
    else if (opts.categoryId != null) params.categoryId = opts.categoryId
    if (opts.q && opts.q.trim()) params.q = opts.q.trim()
    if (opts.hasEpg) params.hasEpg = '1'
    if (opts.limit != null) params.limit = opts.limit
    return get<EpgGridDto[]>('/epg/grid', params)
  },
  // Programme search over the whole synced EPG store (title + description), so
  // "maple leafs" finds the channels airing the game, not just channel names.
  epgSearch: (q: string, fromIso: string, toIso: string, limit?: number) =>
    get<EpgSearchResult>('/epg/search', { q: q.trim(), from: fromIso, to: toIso, limit }),
  // Every browser tunes live through the server remux (HLS), the same session
  // AVPlayer uses — not the raw .ts byte proxy + mpegts.js. Measured on prod
  // (2026-08-27): the provider bursts ~10 s of backlog on connect, so the remux
  // has a 4-segment window ~2.5 s after dial and hls.js starts at once with that
  // backlog as its cushion; the provider then pauses delivery for 7-8 s at a
  // time, which the cushion absorbs. On the raw path every mpegts.js stall
  // reload re-dialed the provider (a 2-connection plan) — the overlapping
  // reconnects seen in prod logs tripped its abuse block and corrupted the feed
  // for everyone. With one shared ffmpeg per channel a client reconnect only
  // re-reads segments from disk; the upstream connection is never re-dialed.
  // `avplayer: false` opts back into the raw .ts path (VLC-style clients).
  // `intent: 'preview'` marks a guide thumbnail, not a watch: the server then
  // leaves this account's other live tuners alone (streamLive.ts isPreview).
  grantLive: (streamId: string, opts?: { avplayer?: boolean; intent?: 'preview' }) => {
    const query = new URLSearchParams()
    // A tuner channel's stream is made for its player: `web` is hls.js (AAC
    // sound, blocking reloads), `avplayer` a native one (AC-3 as broadcast).
    if (opts?.avplayer ?? true) query.set('client', isTunerChannel(streamId) && hasMse() ? 'web' : 'avplayer')
    if (opts?.intent) query.set('intent', opts.intent)
    const qs = query.toString()
    return grant(`/stream/live/${streamId}/grant${qs ? `?${qs}` : ''}`)
  },
  /** Tell the server a tuner channel may be opened next, so an idle tuner can
   *  hold it. A hint: takes no slot, and its failure means nothing. */
  warmLive: (streamId: number) => post<void>(`/stream/live/${streamId}/grant?intent=warm`),
  grantVod: (streamId: string) => grant(`/stream/vod/${streamId}/grant`),
  grantSeries: (episodeId: string) => grant(`/stream/series/${episodeId}/grant`),
  grantCatchup: (streamId: number, startUtc: string, durationMin: number) =>
    grant(`/stream/catchup/${streamId}/grant?startUtc=${encodeURIComponent(startUtc)}&durationMin=${durationMin}`),
  generatePlaylist: async () => {
    const r = await post<{ url: string; expiresAt: string }>('/playlist/token')
    return { ...r, url: absolutize(r.url) }
  },
  listPlaylistTokens: () => get<{ tokens: PlaylistTokenRow[] }>('/playlist/tokens'),
  revokePlaylistToken: (jti: string) => del(`/playlist/tokens/${encodeURIComponent(jti)}`),
  listSessions: () => get<SessionsResponse>('/sessions'),
  killSession: (sessionId: string) => del(`/sessions/${encodeURIComponent(sessionId)}`),
})
