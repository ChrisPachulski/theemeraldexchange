import { readFileSync } from 'fs'
import type { Page, Route } from '@playwright/test'
import type { FavoriteRow } from '../../src/lib/api/iptv'
import type { TonightRow } from '../../src/lib/api/tonight'
import { ADMIN_USER, emptyQueue, installBackgroundMocks, mockMe, type MockUser } from '../e2e/helpers/mockApi'

// One populated, fully mocked server for the TV measurement and the
// remote-only journeys: every one of the 9 routes renders real content
// (shelves, grids, the guide, a queue, members, YouTube, music) and the
// players get decodable streams (the repo's VP8 WebM and MPEG-TS HLS
// fixtures). No request leaves the machine.

const WEBM = readFileSync('tests/fixtures/webm/episode-60s.webm')
const HLS_DIR = 'tests/fixtures/hls'
const ALT_AUDIO_DIR = 'tests/fixtures/hls-alt-audio'
const VTT = 'WEBVTT\n\n00:00.000 --> 01:00.000\nHello from the sidecar\n'

export const json = (body: unknown, status = 200) => ({
  status,
  contentType: 'application/json',
  body: JSON.stringify(body),
})

// Both hosted and file-based Home read these endpoints on first render.
export const EMPTY_TONIGHT: TonightRow = { items: [], source: 'none', room: [], household: [] }
export const liveFavorites = (channels: { stream_id: number }[]): FavoriteRow[] =>
  channels.map((channel) => ({
    sub: ADMIN_USER.sub, kind: 'live', item_id: String(channel.stream_id), added_ts: '2026-10-01T00:00:00Z',
  }))

const MOVIE_TITLES = [
  'Dune', 'Arrival', 'Heat', 'Alien', 'Blade Runner', 'Casablanca', 'Chinatown', 'Drive', 'Fargo', 'Gattaca',
  'Her', 'Inception', 'Jaws', 'Klute', 'Looper', 'Memento', 'Network', 'Oldboy', 'Parasite', 'Ran',
  'Sicario', 'Tenet', 'Unforgiven', 'Vertigo', 'Whiplash', 'Zodiac', 'Moon', 'Solaris', 'Stalker', 'Sunshine',
]
const SHOW_TITLES = [
  'Severance', 'Breaking Bad', 'The Wire', 'Andor', 'Atlanta', 'Barry', 'Chernobyl', 'Dark', 'Fleabag', 'Fringe',
  'Hannibal', 'Justified', 'Lost', 'Mad Men', 'Narcos', 'Ozark', 'Patriot', 'Rome', 'Succession', 'The Bear',
  'The Expanse', 'True Detective', 'Twin Peaks', 'Utopia', 'Veep', 'Watchmen', 'Westworld', 'Yellowjackets',
]

export const MOVIES = MOVIE_TITLES.map((title, i) => ({
  id: i + 1,
  tmdbId: 1000 + i,
  title,
  sortTitle: title.toLowerCase(),
  year: 1990 + i,
  added: new Date(Date.UTC(2026, 9, 28 - (i % 27), 10)).toISOString(),
  images: [],
  monitored: true,
  hasFile: true,
  status: 'released',
  certification: 'PG-13',
  runtime: 120,
  overview: `${title} — a film in the mocked library.`,
  genres: ['Drama'],
  qualityProfileId: 1,
  rootFolderPath: '/movies',
  sizeOnDisk: 4_000_000_000,
}))

export const SERIES = SHOW_TITLES.map((title, i) => ({
  id: i + 1,
  tvdbId: 5000 + i,
  tmdbId: 9000 + i,
  title,
  sortTitle: title.toLowerCase(),
  year: 2000 + i,
  status: 'ended',
  images: [],
  overview: `${title} — a show in the mocked library.`,
  genres: ['Drama'],
  seasons: [{ seasonNumber: 1, monitored: true, statistics: { episodeCount: 3, totalEpisodeCount: 3, episodeFileCount: 3 } }],
  statistics: { seasonCount: 1, episodeCount: 3, totalEpisodeCount: 3, episodeFileCount: 3, sizeOnDisk: 0 },
  monitored: true,
  qualityProfileId: 1,
  rootFolderPath: '/tv',
  added: new Date(Date.UTC(2026, 9, 28 - (i % 27), 9)).toISOString(),
}))

/** media-core rows mirror the *arr libraries (matched by tvdb/tmdb id). */
const MEDIA_SHOWS = SERIES.map((s) => ({
  id: 500 + s.id, tmdb_id: s.tmdbId, tvdb_id: s.tvdbId, title: s.title, year: s.year, added_at: s.added,
}))
const MEDIA_MOVIES = MOVIES.map((m) => ({
  id: 700 + m.id, tmdb_id: m.tmdbId, title: m.title, year: m.year, added_at: m.added, file_id: 800 + m.id, duration_secs: 60,
}))
const episodesOf = (showId: number) =>
  [1, 2, 3].map((n) => ({
    id: showId * 10 + n, show_id: showId, season: 1, episode: n, title: `Chapter ${n}`, air_date: null, file_id: showId * 100 + n,
  }))

type Programme = { channel_id: string; start_utc: string; stop_utc: string; title: string; description: string | null }
const programme = (channel: string, title: string, fromMin: number, toMin: number): Programme => {
  const now = Date.now()
  return {
    channel_id: channel,
    start_utc: new Date(now + fromMin * 60_000).toISOString(),
    stop_utc: new Date(now + toMin * 60_000).toISOString(),
    title,
    description: `${title} on ${channel}.`,
  }
}
const CHANNEL_NAMES = ['US ABC', 'US CBS', 'US NBC', 'US FOX', 'US ESPN', 'US TNT', 'US CNN', 'US PBS', 'US AMC', 'US HBO', 'US TBS', 'US USA']
export const CHANNELS = CHANNEL_NAMES.map((name, i) => ({
  stream_id: 101 + i,
  num: 101 + i,
  name,
  stream_icon: null,
  epg_channel_id: name,
  category_id: 21,
  tv_archive: i === 1 ? 1 : 0,
  tv_archive_duration: i === 1 ? 3 : null,
}))
const grid = () =>
  CHANNELS.map((c, i) => ({
    ...c,
    programmes: [
      programme(c.name, `${c.name} Morning ${i}`, -20, 40),
      programme(c.name, `${c.name} Midday ${i}`, 40, 100),
      programme(c.name, `${c.name} Late ${i}`, 100, 190),
    ],
  }))

const youtubeVideo = (id: number, channel: string, title: string) => ({
  id, channel, title, upload_date: '2026-10-01', description: null, duration_secs: 60,
  thumbUrl: `/api/media/youtube/videos/${id}/thumb`,
})
const YT = [
  youtubeVideo(9, 'PBS', 'Deep Sea Life'), youtubeVideo(10, 'PBS', 'Tide Pools'), youtubeVideo(11, 'PBS', 'Kelp Forests'),
  youtubeVideo(12, 'NASA', 'Launch Day'), youtubeVideo(13, 'NASA', 'Orbit Notes'),
]

function fulfilVideo(route: Route) {
  const range = /bytes=(\d+)-(\d*)/.exec(route.request().headers()['range'] ?? '')
  if (!range) {
    return route.fulfill({ status: 200, contentType: 'video/webm', headers: { 'Accept-Ranges': 'bytes' }, body: WEBM })
  }
  const start = Number(range[1])
  const end = range[2] ? Number(range[2]) : WEBM.length - 1
  return route.fulfill({
    status: 206,
    contentType: 'video/webm',
    headers: { 'Accept-Ranges': 'bytes', 'Content-Range': `bytes ${start}-${end}/${WEBM.length}` },
    body: WEBM.subarray(start, end + 1),
  })
}

export type TvMockLog = { grants: string[]; playback: Array<{ path: string; body: Record<string, unknown> }> }

export type TvMockOptions = {
  /** null = signed out (the TV pairing screen). */
  user?: MockUser | null
  /** VOD grants become HLS with two audio renditions and a sidecar subtitle. */
  tracks?: boolean
}

export async function installTvMocks(page: Page, opts: TvMockOptions = {}): Promise<TvMockLog> {
  const log: TvMockLog = { grants: [], playback: [] }
  await installBackgroundMocks(page)
  await mockMe(page, opts.user === undefined ? ADMIN_USER : opts.user)
  await page.route('**/api/limits', (route) =>
    route.fulfill(json({
      maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true, mediaEnabled: true, youtubeEnabled: true, musicEnabled: true,
      sonarrEnabled: true, radarrEnabled: true, sabEnabled: true,
    })),
  )
  await page.route('**/api/policy', (route) => route.fulfill(json({})))
  await page.route('**/api/recommender/**', (route) => {
    if (!route.request().url().includes('/metrics')) return route.fulfill(json({}))
    const rate = { n: 1, d: 10, rate: 0.1, ci95: [0.02, 0.4] }
    return route.fulfill(json({
      window_days: 30, impressions: 10,
      metrics: { added_rate: rate, click_rate: rate, like_rate: rate, dislike_rate: rate },
    }))
  })
  await page.route('**/api/settings/**', (route) => route.fulfill(json({})))
  await page.route('**/api/notifications/**', (route) => route.fulfill(json({})))
  await page.route('**/api/devices/**', (route) => route.fulfill(json({ devices: [] })))
  await page.route('**/api/users', (route) =>
    route.fulfill(json({
      users: ['Ada', 'Brook', 'Cyrus', 'Dana', 'Eli'].map((n, i) => ({
        id: i + 1, username: n.toLowerCase(), title: n, email: `${n.toLowerCase()}@example.test`, thumb: null,
        role: i === 0 ? 'admin' : 'user', relation: i === 0 ? 'owner' : 'friend', status: i === 4 ? 'pending' : 'accepted',
      })),
    })),
  )
  await page.route((url) => url.pathname.startsWith('/api/tonight'), (route) => route.fulfill(json(EMPTY_TONIGHT)))
  await page.route('**/api/suggestions/movie**', (route) =>
    route.fulfill(json({
      source: 'recommender', diag: null,
      items: MOVIES.slice(0, 8).map((m) => ({ id: m.tmdbId, title: m.title, year: m.year, posterPath: null })),
    })),
  )
  await page.route('**/api/suggestions/tv**', (route) =>
    route.fulfill(json({
      source: 'recommender', diag: null,
      items: SERIES.slice(0, 8).map((s) => ({ id: s.tmdbId, title: s.title, year: s.year, posterPath: null })),
    })),
  )
  await page.route('**/api/radarr/api/v3/movie', (route) => route.fulfill(json(MOVIES)))
  await page.route('**/api/radarr/api/v3/movie/lookup**', (route) => {
    const term = (new URL(route.request().url()).searchParams.get('term') ?? '').toLowerCase()
    const tmdb = /^tmdb:(\d+)$/.exec(term)
    const hits = MOVIES.filter((m) => (tmdb ? m.tmdbId === Number(tmdb[1]) : m.title.toLowerCase().includes(term)))
    return route.fulfill(json(hits.map((m) => ({ ...m, id: undefined }))))
  })
  await page.route('**/api/sonarr/api/v3/series', (route) => route.fulfill(json(SERIES)))
  await page.route('**/api/sonarr/api/v3/series/lookup**', (route) => {
    const term = (new URL(route.request().url()).searchParams.get('term') ?? '').toLowerCase()
    const tmdb = /^tmdb:(\d+)$/.exec(term)
    const hits = SERIES.filter((s) => (tmdb ? s.tmdbId === Number(tmdb[1]) : s.title.toLowerCase().includes(term)))
    return route.fulfill(json(hits.map((s) => ({ ...s, id: undefined }))))
  })
  await page.route('**/api/sab/**', (route) => {
    const mode = new URL(route.request().url()).searchParams.get('mode')
    if (mode === 'history') {
      return route.fulfill(json({ history: { slots: [], total_size: '0', month_size: '0', week_size: '0', day_size: '0' } }))
    }
    return route.fulfill(json({
      queue: {
        ...emptyQueue(), status: 'Downloading', speed: '5.5', sizeleft: '5.5 GB', size: '10 GB',
        slots: [
          { nzo_id: 'active-1', filename: 'Active.Item.mkv', cat: 'movies', status: 'Downloading', size: '5 GB', sizeleft: '2 GB', percentage: '60', timeleft: '0:05:00', index: 0 },
          { nzo_id: 'queued-1', filename: 'Queued.Item.mkv', cat: 'movies', status: 'Queued', size: '5 GB', sizeleft: '5 GB', percentage: '0', timeleft: '0:10:00', index: 1 },
          { nzo_id: 'queued-2', filename: 'Another.Item.mkv', cat: 'tv', status: 'Queued', size: '1 GB', sizeleft: '1 GB', percentage: '0', timeleft: '0:12:00', index: 2 },
        ],
      },
    }))
  })

  await page.route('**/api/media/**', async (route) => {
    const url = new URL(route.request().url())
    const p = url.pathname
    const method = route.request().method()
    const grant = /\/playback\/(episode|movie|video|track)\/(\d+)$/.exec(p)
    if (grant) {
      const body = (route.request().postDataJSON() ?? {}) as Record<string, unknown>
      log.playback.push({ path: p, body })
      if (opts.tracks) {
        // Transcoded HLS with two audio renditions (hls.js fills the Audio
        // menu from them) and a sidecar subtitle.
        return route.fulfill(json({
          delivery: 'hls',
          url: `/api/transcode/alt-${grant[2]}/master.m3u8?t=tok`,
          durationSecs: 8,
          subtitle: { url: `/api/media/subs/${grant[2]}.vtt?t=tok`, language: 'eng', forced: false },
        }))
      }
      return route.fulfill(json({
        delivery: 'progressive',
        url: `/api/media/stream/${grant[1]}/${grant[2]}?t=tok`,
        durationSecs: 60,
        subtitle: null,
      }))
    }
    if (p.startsWith('/api/media/stream/')) return fulfilVideo(route)
    if (p.startsWith('/api/media/subs/')) {
      return route.fulfill({ status: 200, contentType: 'text/vtt', headers: { 'Access-Control-Allow-Origin': '*' }, body: VTT })
    }
    if (p.startsWith('/api/media/images/') || p.endsWith('/thumb')) return route.fulfill({ status: 404, body: '' })
    const showEps = /\/shows\/(\d+)\/episodes$/.exec(p)
    if (showEps) return route.fulfill(json({ items: episodesOf(Number(showEps[1])) }))
    if (p.endsWith('/shows')) return route.fulfill(json({ items: MEDIA_SHOWS, total: MEDIA_SHOWS.length }))
    if (p.endsWith('/movies')) return route.fulfill(json({ items: MEDIA_MOVIES, total: MEDIA_MOVIES.length }))
    if (p.endsWith('/episodes')) {
      const q = (url.searchParams.get('q') ?? '').toLowerCase()
      const items = q ? [{ ...episodesOf(501)[1], title: `A Clue for ${q}` }] : []
      return route.fulfill(json({ items, total: items.length }))
    }
    if (p.endsWith('/markers')) return route.fulfill(json({ items: [] }))
    if (p.endsWith('/watch')) {
      if (method !== 'GET') return route.fulfill(json({ ok: true }))
      return route.fulfill(json({
        items: [
          {
            media_kind: 'episode', media_id: 5012, show_id: 501, position_secs: 20, duration_secs: 60,
            watched_at: '2026-10-09T20:00:00Z', completed: 0,
            title: 'Chapter 2', show_title: 'Severance', poster_path: null, season: 1, episode: 2,
          },
          {
            media_kind: 'movie', media_id: 701, position_secs: 15, duration_secs: 60,
            watched_at: '2026-10-08T20:00:00Z', completed: 0, title: 'Dune', poster_path: null,
          },
        ],
      }))
    }
    if (p === '/api/watchlist') return route.fulfill(json({ items: [] }))
    if (p === '/api/media/youtube/channels') {
      return route.fulfill(json({ items: [{ name: 'PBS', video_count: 3, latest_upload: '2026-10-01' }, { name: 'NASA', video_count: 2, latest_upload: '2026-09-01' }] }))
    }
    if (p === '/api/media/youtube/videos') {
      const channel = url.searchParams.get('channel')
      const items = channel === null ? YT : YT.filter((v) => v.channel === channel)
      return route.fulfill(json({ items, total: items.length }))
    }
    if (p === '/api/media/music/artists') {
      const items = ['Boards of Canada', 'Burial', 'Autechre', 'Aphex Twin', 'Four Tet', 'Caribou'].map((name, i) => ({ id: i + 1, name, album_count: 1 }))
      return route.fulfill(json({ items, total: items.length }))
    }
    if (p === '/api/media/music/albums') {
      return route.fulfill(json({
        items: [{ id: 7, artist_id: 1, artist_name: 'Boards of Canada', title: 'Geogaddi', year: 2002, track_count: 2, art_url: '/api/media/images/album/7' }],
        total: 1,
      }))
    }
    if (p === '/api/media/music/tracks') {
      return route.fulfill(json({
        items: [
          { id: 70, album_id: 7, title: 'Ready Lets Go', track_no: 1, duration_secs: 59 },
          { id: 71, album_id: 7, title: 'Music Is Math', track_no: 2, duration_secs: 60 },
        ],
        total: 2,
      }))
    }
    return route.fulfill(json({ items: [], total: 0 }))
  })

  await page.route('**/api/transcode/**', (route) => {
    const name = new URL(route.request().url()).pathname.split('/').pop() ?? ''
    if (!/^[\w.]+$/.test(name)) return route.fulfill({ status: 404, body: '' })
    const type = name.endsWith('.m3u8') ? 'application/vnd.apple.mpegurl' : 'video/mp2t'
    return route.fulfill({ status: 200, contentType: type, body: readFileSync(`${ALT_AUDIO_DIR}/${name}`) })
  })

  await page.route('**/api/iptv/**', async (route) => {
    const url = new URL(route.request().url())
    const p = url.pathname
    const method = route.request().method()
    if (p.endsWith('/grant')) {
      log.grants.push(p)
      const id = p.split('/').at(-2)
      return route.fulfill(json({ url: `/api/iptv/stream/live/${id}/remux/index.m3u8?t=tok`, delivery: 'hls', sessionId: `live:${id}` }))
    }
    if (p.endsWith('index.m3u8')) {
      return route.fulfill({ status: 200, contentType: 'application/vnd.apple.mpegurl', body: readFileSync(`${HLS_DIR}/index.m3u8`, 'utf-8') })
    }
    if (p.includes('seg_')) {
      return route.fulfill({ status: 200, contentType: 'video/mp2t', body: readFileSync(`${HLS_DIR}/${p.split('/').pop()}`) })
    }
    if (p.endsWith('/categories')) {
      return route.fulfill(json([
        { category_id: 21, name: 'US| Sports', parent_id: 0 },
        { category_id: 23, name: 'UK| News', parent_id: 0 },
      ]))
    }
    if (p.endsWith('/live')) {
      const q = (url.searchParams.get('q') ?? '').toLowerCase()
      const items = q ? CHANNELS.filter((c) => c.name.toLowerCase().includes(q)) : CHANNELS
      return route.fulfill(json({ items, total: items.length, limit: 100, offset: 0 }))
    }
    if (p.endsWith('/epg/grid')) return route.fulfill(json(url.searchParams.get('q') ? [] : grid()))
    if (p.endsWith('/epg/now')) {
      return route.fulfill(json(CHANNELS.slice(0, 3).map((c) => ({ channel_stream_id: c.stream_id, current: programme(c.name, `${c.name} Morning`, -20, 40), next: null }))))
    }
    if (p.endsWith('/epg/search')) return route.fulfill(json({ hits: [], total: 0 }))
    if (p.endsWith('/sessions')) {
      return route.fulfill(json({ self: 'plex:1001', upstream: { activeConnections: 0, maxConnections: 2, status: 'Active' }, ours: [] }))
    }
    if (p.endsWith('/favorites') && method === 'GET') {
      return route.fulfill(json(liveFavorites(CHANNELS.slice(0, 3))))
    }
    if (method === 'DELETE') return route.fulfill({ status: 204, body: '' })
    if (p.endsWith('/history') || p.endsWith('/recordings')) return route.fulfill(json([]))
    return route.fulfill(json({}))
  })
  return log
}
