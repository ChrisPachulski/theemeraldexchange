import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { ApiError } from './errors'
import { mediaApi, browserCaps, probedCaps, resetProbedCapsForTest } from './media'
import { SESSION_EXPIRED_EVENT } from '../queryClient'

const fetchMock = vi.fn()
let expiryClock = 20_000

beforeEach(() => {
  expiryClock += 3_000
  vi.spyOn(Date, 'now').mockReturnValue(expiryClock)
  fetchMock.mockReset()
  globalThis.fetch = fetchMock as typeof fetch
  const windowTarget = new EventTarget() as EventTarget & {
    location: { origin: string }
  }
  windowTarget.location = { origin: 'http://localhost' }
  vi.stubGlobal('window', windowTarget)
})

function jsonRes(body: unknown, init?: ResponseInit) {
  return new Response(JSON.stringify(body), {
    headers: { 'Content-Type': 'application/json' },
    ...init,
  })
}

describe('mediaApi', () => {
  it('movies(q) hits /api/media/movies?q=... with credentials', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ items: [], total: 0 }))

    await mediaApi.movies('matrix')

    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringContaining('/api/media/movies?q=matrix'),
      expect.objectContaining({ credentials: 'include' }),
    )
  })

  it('movies() without a query omits the q param', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ items: [], total: 0 }))

    await mediaApi.movies()

    const calledUrl = String(fetchMock.mock.calls[0][0])
    expect(calledUrl).toContain('/api/media/movies')
    expect(calledUrl).not.toContain('q=')
  })

  it('normalizes snake_case rows to camelCase', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        items: [
          {
            id: 7,
            tmdb_id: 603,
            imdb_id: 'tt0133093',
            title: 'The Matrix',
            year: 1999,
            added_at: '2026-01-01T00:00:00Z',
            file_id: 42,
            overview: null,
            poster_path: null,
          },
        ],
        total: 1,
      }),
    )

    const res = await mediaApi.movies('matrix')

    expect(res.total).toBe(1)
    expect(res.items[0]).toMatchObject({
      id: 7,
      tmdbId: 603,
      imdbId: 'tt0133093',
      title: 'The Matrix',
      year: 1999,
      addedAt: '2026-01-01T00:00:00Z',
      fileId: 42,
      overview: null,
      posterPath: null,
    })
  })

  it('allMovies() pages past the 200-row cap and concatenates every page', async () => {
    // media-core clamps limit to 200; a >200-title library spans multiple
    // pages. allMovies must fetch them ALL (the "Play Direct" index bug:
    // a single un-limited call only returned the first 50). Page 1 = full
    // 200 rows -> keep going; page 2 = 30 rows (< 200) -> stop.
    const row = (id: number) => ({
      id,
      tmdb_id: id + 1000,
      imdb_id: null,
      title: `M${id}`,
      year: 2000,
      added_at: '2026-01-01T00:00:00Z',
      file_id: id,
      overview: null,
      poster_path: null,
    })
    const page1 = Array.from({ length: 200 }, (_, i) => row(i))
    const page2 = Array.from({ length: 30 }, (_, i) => row(200 + i))
    fetchMock
      .mockResolvedValueOnce(jsonRes({ items: page1, total: 230 }))
      .mockResolvedValueOnce(jsonRes({ items: page2, total: 230 }))

    const all = await mediaApi.allMovies()

    expect(all).toHaveLength(230)
    expect(fetchMock).toHaveBeenCalledTimes(2)
    // First page offset 0, second page offset 200, both at limit 200.
    expect(String(fetchMock.mock.calls[0][0])).toMatch(/limit=200/)
    expect(String(fetchMock.mock.calls[0][0])).toMatch(/offset=0/)
    expect(String(fetchMock.mock.calls[1][0])).toMatch(/offset=200/)
    expect(all[229]).toMatchObject({ id: 229, tmdbId: 1229 })
  })

  it('allMovies() stops after a single page when the library fits under the cap', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ items: [], total: 0 }))
    const all = await mediaApi.allMovies()
    expect(all).toHaveLength(0)
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('shows() normalizes show rows including tvdbId', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        items: [
          {
            id: 3,
            tmdb_id: null,
            tvdb_id: 81189,
            title: 'Breaking Bad',
            year: 2008,
            added_at: '2026-02-02T00:00:00Z',
            imdb_id: null,
            overview: null,
            poster_path: null,
          },
        ],
        total: 1,
      }),
    )

    const res = await mediaApi.shows()
    expect(res.items[0]).toMatchObject({
      id: 3,
      tmdbId: null,
      tvdbId: 81189,
      title: 'Breaking Bad',
      addedAt: '2026-02-02T00:00:00Z',
    })
  })

  it('defaults total to items.length when the response omits it', async () => {
    // The show-scoped /shows/{id}/episodes route has no `total`.
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        items: [
          { id: 1, show_id: 3, season: 1, episode: 1, title: 'Pilot', air_date: null, file_id: 9 },
          { id: 2, show_id: 3, season: 1, episode: 2, title: null, air_date: null, file_id: 10 },
        ],
      }),
    )

    const res = await mediaApi.episodes(3)
    expect(res.total).toBe(2)
    expect(res.items[0]).toMatchObject({ showId: 3, season: 1, episode: 1, fileId: 9 })
  })

  it('throws a typed ApiError on a non-ok response', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({ error: 'not_found' }, { status: 404 }),
    )

    await expect(mediaApi.movies('nope')).rejects.toMatchObject({
      name: 'ApiError',
      status: 404,
      code: 'not_found',
    } satisfies Partial<ApiError>)
  })

  it('scan() POSTs /api/media/scan', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ status: 'started', jobId: 'abc' }))

    const res = await mediaApi.scan()

    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringContaining('/api/media/scan'),
      expect.objectContaining({ method: 'POST', credentials: 'include' }),
    )
    expect(res).toMatchObject({ status: 'started' })
  })
})

describe('mediaApi playback + watch', () => {
  it('playback() POSTs caps and absolutizes the returned progressive url', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'progressive',
        url: '/api/media/stream/movie/7?t=TOK',
        durationSecs: 1200,
      }),
    )

    const grant = await mediaApi.playback('movie', 7)

    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringContaining('/api/media/playback/movie/7'),
      expect.objectContaining({ method: 'POST', credentials: 'include' }),
    )
    // Default caps are sent in the body.
    const body = JSON.parse(String(fetchMock.mock.calls[0][1].body))
    expect(body).toMatchObject({ containers: ['mp4'], video_codecs: ['h264'], hdr: false })
    // Root-relative url is resolved to an absolute URL (token preserved).
    expect(grant.delivery).toBe('progressive')
    expect(grant.url).toBe('http://localhost/api/media/stream/movie/7?t=TOK')
    expect(grant.durationSecs).toBe(1200)
    expect(grant.heartbeatUrl).toBeNull()
  })

  it('playback() sends a floored start_secs when resuming', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'hls',
        url: '/api/transcode/session/sid/index.m3u8?t=TOK',
        heartbeatUrl: '/api/transcode/session/sid/heartbeat?t=TOK',
        sessionId: 'sid',
        durationSecs: 1200,
      }),
    )

    await mediaApi.playback('movie', 7, browserCaps(), 95.8)

    const body = JSON.parse(String(fetchMock.mock.calls[0][1].body))
    expect(body.start_secs).toBe(95)
  })

  it('distinguishes copied video and only requests conversion for an explicit repair', async () => {
    const hls = { delivery: 'hls', url: '/api/transcode/sid/index.m3u8?t=TOK', durationSecs: 1200 }
    fetchMock.mockResolvedValueOnce(jsonRes({ ...hls, videoCopied: true }))
      .mockResolvedValueOnce(jsonRes(hls))
      .mockResolvedValueOnce(jsonRes({ ...hls, videoCopied: 'false' }))

    const copy = await mediaApi.playback('movie', 7, browserCaps())
    expect(copy.videoCopied).toBe(true)
    expect(JSON.parse(fetchMock.mock.calls[0][1].body)).not.toHaveProperty('force_reencode')

    const repaired = await mediaApi.playback('movie', 7, browserCaps(), 95, 'reencode')
    expect(repaired.videoCopied).not.toBe(true)
    expect(JSON.parse(fetchMock.mock.calls[1][1].body)).toMatchObject({
      start_secs: 95, force_hls: true, force_reencode: true,
    })
    // A progressive stall can force buffered playback without demanding a re-encode.
    const buffered = await mediaApi.playback('movie', 7, browserCaps(), 100, true)
    expect(buffered.videoCopied).not.toBe(true)
    expect(JSON.parse(fetchMock.mock.calls[2][1].body)).not.toHaveProperty('force_reencode')
  })

  it('playback() sends the Quality cap only when one is picked', async () => {
    const grant = { delivery: 'progressive', url: '/api/media/stream/movie/7?t=TOK', durationSecs: 1200 }
    fetchMock.mockResolvedValueOnce(jsonRes(grant)).mockResolvedValueOnce(jsonRes(grant))
    const stored = new Map<string, string>()
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => stored.get(k) ?? null,
      setItem: (k: string, v: string) => void stored.set(k, v),
    })

    await mediaApi.playback('movie', 7, browserCaps())
    expect(JSON.parse(String(fetchMock.mock.calls[0][1].body))).not.toHaveProperty('max_bitrate')

    stored.set('eex.playback', JSON.stringify({ maxBitrate: 4_000_000 }))
    await mediaApi.playback('movie', 7, browserCaps())
    expect(JSON.parse(String(fetchMock.mock.calls[1][1].body)).max_bitrate).toBe(4_000_000)
  })

  it('playback() absolutizes the HLS manifest + heartbeat + stop urls', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'hls',
        url: '/api/transcode/session/sid/index.m3u8?t=TOK',
        heartbeatUrl: '/api/transcode/session/sid/heartbeat?t=TOK',
        stopUrl: '/api/transcode/session/sid/stop?t=TOK',
        sessionId: 'sid',
        durationSecs: null,
      }),
    )

    const grant = await mediaApi.playback('episode', 42)

    expect(grant.url).toBe('http://localhost/api/transcode/session/sid/index.m3u8?t=TOK')
    expect(grant.heartbeatUrl).toBe('http://localhost/api/transcode/session/sid/heartbeat?t=TOK')
    expect(grant.stopUrl).toBe('http://localhost/api/transcode/session/sid/stop?t=TOK')
    expect(grant.sessionId).toBe('sid')
  })

  it('absolutizes the trick-play playlist url (null when the grant has none)', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'hls',
        url: '/api/transcode/session/sid/index.m3u8?t=TOK',
        sessionId: 'sid',
        durationSecs: 600,
        trickplayUrl: '/api/transcode/session/sid/iframe.m3u8?t=TOK',
      }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.trickplayUrl).toBe('http://localhost/api/transcode/session/sid/iframe.m3u8?t=TOK')

    fetchMock.mockResolvedValueOnce(
      jsonRes({ delivery: 'progressive', url: '/api/media/stream/movie/7?t=TOK', durationSecs: 600 }),
    )
    expect((await mediaApi.playback('movie', 7)).trickplayUrl).toBeNull()
  })

  it('progressive grant has no stopUrl (nothing to reap)', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({ delivery: 'progressive', url: '/api/media/stream/movie/7?t=TOK', durationSecs: 1200 }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.stopUrl).toBeNull()
  })

  it('absolutizes the sidecar subtitle url and keeps its language/forced', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'hls',
        url: '/api/transcode/session/sid/index.m3u8?t=TOK',
        heartbeatUrl: '/api/transcode/session/sid/heartbeat?t=TOK',
        sessionId: 'sid',
        durationSecs: null,
        subtitle: {
          url: '/api/transcode/session/sid/subtitles.vtt?t=TOK',
          language: 'eng',
          forced: true,
        },
      }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.subtitle).toEqual({
      url: 'http://localhost/api/transcode/session/sid/subtitles.vtt?t=TOK',
      language: 'eng',
      forced: true,
    })
  })

  it('grant without a sidecar subtitle reports subtitle: null', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'hls',
        url: '/api/transcode/session/sid/index.m3u8?t=TOK',
        sessionId: 'sid',
        durationSecs: null,
      }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.subtitle).toBeNull()
  })

  it('absolutizes every subtitle track and the list url, keeping the token', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'hls',
        url: '/api/transcode/session/sid/index.m3u8?t=TOK',
        sessionId: 'sid',
        durationSecs: null,
        subtitle: { url: '/api/transcode/session/sid/subtitles.vtt?t=TOK', language: 'spa', forced: true },
        subtitles: [
          {
            key: 'emb-2',
            url: '/api/transcode/session/sid/subs/emb-2.vtt?t=TOK',
            language: 'eng',
            title: null,
            forced: false,
            sdh: false,
            source: 'embedded',
            shifted: false,
          },
          {
            key: 'ext-0',
            url: '/api/transcode/session/sid/subs/ext-0.vtt?t=TOK',
            language: 'spa',
            title: 'Español SDH',
            forced: false,
            sdh: true,
            source: 'external',
            shifted: true,
          },
        ],
        subtitlesUrl: '/api/transcode/session/sid/subtitles?t=TOK',
      }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.subtitles).toEqual([
      {
        key: 'emb-2',
        url: 'http://localhost/api/transcode/session/sid/subs/emb-2.vtt?t=TOK',
        language: 'eng',
        title: null,
        forced: false,
        sdh: false,
        source: 'embedded',
        shifted: false,
      },
      {
        key: 'ext-0',
        url: 'http://localhost/api/transcode/session/sid/subs/ext-0.vtt?t=TOK',
        language: 'spa',
        title: 'Español SDH',
        forced: false,
        sdh: true,
        source: 'external',
        shifted: true,
      },
    ])
    expect(grant.subtitlesUrl).toBe('http://localhost/api/transcode/session/sid/subtitles?t=TOK')
    // The single-track field older players read is untouched.
    expect(grant.subtitle).toEqual({
      url: 'http://localhost/api/transcode/session/sid/subtitles.vtt?t=TOK',
      language: 'spa',
      forced: true,
    })
  })

  it('a direct-play grant carries its subtitle tracks beside the stream', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'progressive',
        url: '/api/media/stream/movie/7?t=TOK',
        durationSecs: 600,
        subtitles: [{ key: 'emb-2', url: '/api/media/stream/movie/7/subs/emb-2.vtt?t=TOK', language: 'eng' }],
        subtitlesUrl: '/api/media/stream/movie/7/subtitles?t=TOK',
      }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.subtitles).toEqual([
      {
        key: 'emb-2',
        url: 'http://localhost/api/media/stream/movie/7/subs/emb-2.vtt?t=TOK',
        language: 'eng',
        title: null,
        forced: false,
        sdh: false,
        source: 'embedded',
        shifted: false,
      },
    ])
    expect(grant.subtitlesUrl).toBe('http://localhost/api/media/stream/movie/7/subtitles?t=TOK')
    expect(grant.subtitle).toBeNull()
  })

  it('a grant from a server without the track list reports no tracks', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({ delivery: 'progressive', url: '/api/media/stream/movie/7?t=TOK', durationSecs: 600 }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.subtitles).toEqual([])
    expect(grant.subtitlesUrl).toBeNull()
  })

  it('drops malformed track entries and normalizes an unknown source', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        delivery: 'hls',
        url: '/api/transcode/session/sid/index.m3u8?t=TOK',
        durationSecs: null,
        subtitles: [
          null,
          { key: 'emb-2' },
          { url: '/x.vtt' },
          { key: '', url: '/x.vtt' },
          { key: 'gen-1', url: 'https://cdn.example/gen-1.vtt', source: 'whisper', forced: 'yes', sdh: 1 },
        ],
      }),
    )
    const grant = await mediaApi.playback('movie', 7)
    expect(grant.subtitles).toEqual([
      {
        key: 'gen-1',
        url: 'https://cdn.example/gen-1.vtt',
        language: null,
        title: null,
        forced: false,
        sdh: false,
        source: 'embedded',
        shifted: false,
      },
    ])
  })

  it('subtitleTracks() reads the current list and whether more are coming', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        subtitles: [{ key: 'emb-3', url: '/api/transcode/session/sid/subs/emb-3.vtt?t=TOK', forced: true }],
        pending: true,
      }),
    )
    const list = await mediaApi.subtitleTracks('http://localhost/api/transcode/session/sid/subtitles?t=TOK')
    expect(fetchMock).toHaveBeenCalledWith(
      'http://localhost/api/transcode/session/sid/subtitles?t=TOK',
      expect.objectContaining({ credentials: 'include' }),
    )
    expect(list.pending).toBe(true)
    expect(list.tracks).toEqual([
      {
        key: 'emb-3',
        url: 'http://localhost/api/transcode/session/sid/subs/emb-3.vtt?t=TOK',
        language: null,
        title: null,
        forced: true,
        sdh: false,
        source: 'embedded',
        shifted: false,
      },
    ])
  })

  it('subtitleTracks() is an empty, settled list when the lookup fails', async () => {
    fetchMock.mockResolvedValueOnce(new Response('', { status: 404 }))
    expect(await mediaApi.subtitleTracks('http://localhost/x?t=TOK')).toEqual({ tracks: [], pending: false, failed: true })
    fetchMock.mockRejectedValueOnce(new Error('offline'))
    expect(await mediaApi.subtitleTracks('http://localhost/x?t=TOK')).toEqual({ tracks: [], pending: false, failed: true })
  })

  it('preparePictureSubtitles() POSTs empty JSON body for movie/episode/video and parses 202/200', async () => {
    const ac = new AbortController()
    fetchMock
      .mockResolvedValueOnce(jsonRes({ pending: true }, { status: 202 }))
      .mockResolvedValueOnce(jsonRes({ pending: false }, { status: 200 }))

    expect(await mediaApi.preparePictureSubtitles('movie', 7, { signal: ac.signal })).toEqual({ pending: true })
    expect(await mediaApi.preparePictureSubtitles('video', 12)).toEqual({ pending: false })

    const [url1, init1] = fetchMock.mock.calls[0]
    expect(String(url1)).toMatch(/\/api\/media\/subtitles\/movie\/7\/prepare-picture$/)
    expect(init1).toMatchObject({
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: '{}',
    })
    expect(String(fetchMock.mock.calls[1][0])).toMatch(/\/api\/media\/subtitles\/video\/12\/prepare-picture$/)
  })

  it.each([
    [409, 'picture_read_disabled'],
    [409, 'playback_inactive'],
    [429, 'picture_read_busy'],
    [422, 'picture_read_unavailable'],
    [404, 'not_found'],
    [503, 'service_unavailable'],
  ] as const)('preparePictureSubtitles() throws typed ApiError on %i %s', async (status, code) => {
    fetchMock.mockResolvedValueOnce(jsonRes({ error: code }, { status }))
    await expect(mediaApi.preparePictureSubtitles('episode', 42)).rejects.toMatchObject({
      name: 'ApiError',
      status,
      code,
    } satisfies Partial<ApiError>)
  })

  it.each([
    {},
    null,
    { pending: null },
    { pending: 'true' },
    { pending: 'false' },
  ])('preparePictureSubtitles() rejects malformed body %j', async (body) => {
    fetchMock.mockResolvedValueOnce(jsonRes(body, { status: 200 }))
    await expect(mediaApi.preparePictureSubtitles('movie', 7)).rejects.toBeInstanceOf(ApiError)
  })

  it('stop() POSTs the tokenised stop url with keepalive', async () => {
    fetchMock.mockResolvedValueOnce(new Response('', { status: 200 }))
    await mediaApi.stop('http://localhost/api/transcode/session/sid/stop?t=TOK')
    expect(fetchMock).toHaveBeenCalledWith(
      'http://localhost/api/transcode/session/sid/stop?t=TOK',
      expect.objectContaining({ method: 'POST', keepalive: true }),
    )
  })

  it('watch() normalizes rows and coerces completed to boolean', async () => {
    fetchMock.mockResolvedValueOnce(
      jsonRes({
        items: [
          {
            media_kind: 'movie',
            media_id: 7,
            position_secs: 600,
            duration_secs: 1200,
            watched_at: '2026-06-07T00:00:00Z',
            completed: 0,
          },
          {
            media_kind: 'episode',
            media_id: 9,
            position_secs: 30,
            duration_secs: 1500,
            watched_at: '2026-06-08T00:00:00Z',
            completed: 0,
            title: 'Pilot',
            show_title: 'Severance',
            poster_path: '/sev.jpg',
            season: 1,
            episode: 2,
          },
        ],
      }),
    )

    const rows = await mediaApi.watch()
    expect(rows[0]).toMatchObject({
      mediaKind: 'movie',
      mediaId: 7,
      positionSecs: 600,
      durationSecs: 1200,
      completed: false,
      title: null,
      showTitle: null,
      posterPath: null,
      season: null,
      episode: null,
    })
    // The display fields media-core joins on (Home Continue Watching).
    expect(rows[1]).toMatchObject({
      title: 'Pilot',
      showTitle: 'Severance',
      posterPath: '/sev.jpg',
      season: 1,
      episode: 2,
    })
  })

  it('orders watch writes without changing the legacy save shape', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({
      delivery: 'progressive', url: '/film', watchEpoch: 23, pictureSubtitleCount: 2,
    })).mockImplementation(async () => jsonRes({ ok: true }))
    const grant = await mediaApi.playback('movie', 7, browserCaps())
    expect(JSON.parse(fetchMock.mock.calls[0][1].body).ordered_progress).toBe(true)
    expect(grant).toMatchObject({ watchEpoch: 23, pictureSubtitleCount: 2 })
    const entry = { kind: 'movie' as const, id: 7, positionSecs: 65 }
    await mediaApi.saveWatch({ ...entry, order: { epoch: 23, sequence: 1 } })
    mediaApi.flushWatch({ ...entry, order: { epoch: 23, sequence: 2 } })
    await mediaApi.saveWatch(entry)
    const bodies = fetchMock.mock.calls.map(([, init]) => JSON.parse(init.body))
    expect(bodies[1]).toMatchObject({ watch_epoch: 23, watch_sequence: 1 })
    expect(bodies[2]).toMatchObject({ watch_epoch: 23, watch_sequence: 2 })
    expect(bodies[3]).not.toHaveProperty('watch_epoch')
    expect(bodies[3]).not.toHaveProperty('watch_sequence')
  })

  it('validates forcedPictureSubtitleLanguages, passes valid null, drops malformed, dedupes and caps', async () => {
    fetchMock
      .mockResolvedValueOnce(
        jsonRes({
          delivery: 'progressive',
          url: '/film',
          pictureSubtitleCount: 4,
          forcedPictureSubtitleLanguages: [
            ' ENG ',
            'pt-BR',
            null,
            'eng',
            '',
            'und',
            'und-US',
            'english',
            'en_US',
            '../etc',
            123,
            true,
            {},
            'es-419',
            null,
            'zh-Hans-CN',
          ],
        }),
      )
      .mockResolvedValueOnce(
        jsonRes({
          delivery: 'hls',
          url: '/hls/index.m3u8',
          forcedPictureSubtitleLanguages: ['', 'und', 42, false, 'bad--tag'],
        }),
      )
      .mockResolvedValueOnce(
        jsonRes({
          delivery: 'progressive',
          url: '/film',
          forcedPictureSubtitleLanguages: 'eng',
        }),
      )
      .mockResolvedValueOnce(
        jsonRes({
          delivery: 'progressive',
          url: '/film',
          forcedPictureSubtitleLanguages: Array.from({ length: 35 }, (_, i) =>
            String.fromCharCode(97 + Math.floor(i / 26), 97 + (i % 26)),
          ),
        }),
      )

    const valid = await mediaApi.playback('movie', 7, browserCaps())
    expect(valid.pictureSubtitleCount).toBe(4)
    expect(valid.forcedPictureSubtitleLanguages).toEqual(['eng', 'pt-br', null, 'es-419', 'zh-hans-cn'])

    const allBad = await mediaApi.playback('movie', 7, browserCaps())
    expect(allBad.forcedPictureSubtitleLanguages).toBeUndefined()

    const nonArray = await mediaApi.playback('movie', 7, browserCaps())
    expect(nonArray.forcedPictureSubtitleLanguages).toBeUndefined()

    const capped = await mediaApi.playback('movie', 7, browserCaps())
    expect(capped.forcedPictureSubtitleLanguages).toHaveLength(32)
    expect(capped.forcedPictureSubtitleLanguages?.[0]).toBe('aa')
    expect(capped.forcedPictureSubtitleLanguages?.[31]).toBe('bf')
  })

  it('saveWatch() POSTs floored snake_case progress', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ ok: true }))

    await mediaApi.saveWatch({ kind: 'movie', id: 7, positionSecs: 12.9, durationSecs: 1200.4 })

    const [url, init] = fetchMock.mock.calls[0]
    expect(String(url)).toContain('/api/media/watch')
    expect(init.method).toBe('POST')
    const body = JSON.parse(String(init.body))
    expect(body).toMatchObject({
      media_kind: 'movie',
      media_id: 7,
      position_secs: 12,
      duration_secs: 1200,
      completed: false,
    })
  })

  it('flushWatch() dispatches session expiry for a swallowed unauthenticated 401 response', async () => {
    const listener = vi.fn()
    window.addEventListener(SESSION_EXPIRED_EVENT, listener)
    fetchMock.mockResolvedValueOnce(
      jsonRes({ error: 'unauthenticated' }, { status: 401 }),
    )

    mediaApi.flushWatch({
      kind: 'movie',
      id: 7,
      positionSecs: 12,
      durationSecs: 1200,
    })
    await vi.waitFor(() => expect(listener).toHaveBeenCalledTimes(1))
  })

  it('flushWatch() ignores a swallowed non-session 401 response', async () => {
    const listener = vi.fn()
    window.addEventListener(SESSION_EXPIRED_EVENT, listener)
    fetchMock.mockResolvedValueOnce(
      jsonRes({ error: 'media_core_auth_failed' }, { status: 401 }),
    )

    mediaApi.flushWatch({
      kind: 'movie',
      id: 7,
      positionSecs: 12,
      durationSecs: 1200,
    })
    await new Promise((resolve) => setTimeout(resolve, 0))

    expect(listener).not.toHaveBeenCalled()
  })
})

describe('mediaApi family filters', () => {
  it('contentMarks() reads one title\'s marks and keeps the wire shape', async () => {
    const body = {
      analysis: { analyzer_version: '0.1.0', analyzed_at: '2026-01-01T00:00:00Z', duration_ms: 5400000, analysis_secs: 812.4 },
      items: [
        { id: 3, category: 'violence', level: 3, start_ms: 61200, end_ms: 75840, action: 'skip', source: 'detected', confidence: 0.91 },
      ],
    }
    fetchMock.mockResolvedValueOnce(jsonRes(body))

    await expect(mediaApi.contentMarks('movie', 12)).resolves.toEqual(body)

    const url = String(fetchMock.mock.calls[0][0])
    expect(url).toMatch(/\/api\/media\/content-marks\/movie\/12$/)
    expect(fetchMock.mock.calls[0][1]).toEqual(expect.objectContaining({ credentials: 'include' }))
  })

  it('contentMarks() reads a film that has not been checked as analysis: null', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ analysis: null, items: [] }))
    await expect(mediaApi.contentMarks('episode', 7)).resolves.toEqual({ analysis: null, items: [] })
    // A sparse body is the same thing.
    fetchMock.mockResolvedValueOnce(jsonRes({}))
    await expect(mediaApi.contentMarks('episode', 7)).resolves.toEqual({ analysis: null, items: [] })
  })

  it('contentMarks() rejects on an error status (an older media-core has no route)', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ error: 'not_found' }, { status: 404 }))
    await expect(mediaApi.contentMarks('movie', 12)).rejects.toBeInstanceOf(ApiError)
  })

  it('reportContent() POSTs the report with a whole-millisecond position', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ ok: true }))

    await mediaApi.reportContent({ kind: 'movie', id: 12, report: 'missed', positionMs: 300500.4 })

    const [url, init] = fetchMock.mock.calls[0]
    expect(String(url)).toContain('/api/media/content-reports')
    expect(init).toEqual(expect.objectContaining({ method: 'POST', credentials: 'include' }))
    expect(JSON.parse(init.body)).toEqual({ media_kind: 'movie', media_id: 12, kind: 'missed', position_ms: 300500 })
  })

  it('reportContent() sends the category when known and never a negative position', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ ok: true }))

    await mediaApi.reportContent({ kind: 'episode', id: 7, report: 'wrong_cut', positionMs: -4, category: 'language' })

    expect(JSON.parse(fetchMock.mock.calls[0][1].body)).toEqual({
      media_kind: 'episode',
      media_id: 7,
      kind: 'wrong_cut',
      position_ms: 0,
      category: 'language',
    })
  })
})

describe('mediaApi filter review', () => {
  it('reads the review of one title and of all', async () => {
    fetchMock.mockResolvedValueOnce(jsonRes({ title: 'A', auto: ['language'], analysis: null, items: [] }))
    await expect(mediaApi.reviewFilm('movie', 12)).resolves.toEqual({ title: 'A', auto: ['language'], analysis: null, items: [] })
    expect(String(fetchMock.mock.calls[0][0])).toContain('/api/media/content-marks/review/movie/12')
    fetchMock.mockResolvedValueOnce(jsonRes({}))
    await expect(mediaApi.reviewFilms()).resolves.toEqual({ auto: [], films: [] })
  })

  it('sends decisions, sign-offs, hand-placed marks and removals', async () => {
    fetchMock.mockImplementation(async () => jsonRes({ ok: true }))
    await mediaApi.updateMark(3, { status: 'approved', start_ms: 10 })
    await mediaApi.signOffCategories('movie', 12, ['violence'])
    await mediaApi.addMark('movie', 12, { category: 'language', level: 2, startMs: 1000.4, endMs: 1500 })
    await mediaApi.addMark('movie', 12, { category: 'sex', level: 1, startMs: 0, endMs: 9 })
    await mediaApi.deleteMark(3)

    const calls = fetchMock.mock.calls.map(([url, init]) => [
      init.method,
      String(url).replace(/^.*\/api\/media/, ''),
      init.body === undefined ? null : JSON.parse(init.body),
    ])
    expect(calls).toEqual([
      ['PUT', '/content-marks/3', { status: 'approved', start_ms: 10 }],
      ['POST', '/content-marks/reviewed', { media_kind: 'movie', media_id: 12, categories: ['violence'] }],
      ['POST', '/content-marks/manual', { media_kind: 'movie', media_id: 12, category: 'language', level: 2, start_ms: 1000, end_ms: 1500, action: 'mute' }],
      ['POST', '/content-marks/manual', { media_kind: 'movie', media_id: 12, category: 'sex', level: 1, start_ms: 0, end_ms: 9, action: 'skip' }],
      ['DELETE', '/content-marks/3', null],
    ])
  })
})

describe('browserCaps', () => {
  it('advertises the conservative mp4/h264 web-safe profile', () => {
    const caps = browserCaps()
    expect(caps.containers).toEqual(['mp4'])
    expect(caps.video_codecs).toEqual(['h264'])
    expect(caps.hdr).toBe(false)
    expect(caps.audio_codecs).toEqual(['aac'])
    expect(caps.aac_max_channels).toBe(2)
    expect(caps.hls_fmp4_hevc).toBe(false)
    // NO screen-height gate: browsers downscale 4K natively; forcing those
    // titles through the transcoder traded a perfect picture for a re-encode.
    expect(caps.max_height).toBe(2160)
  })
})

describe('probedCaps', () => {
  afterEach(() => {
    resetProbedCapsForTest()
    vi.unstubAllGlobals()
  })

  /** Install a mediaCapabilities stub that answers per-config. */
  function stubDecoding(
    answer: (cfg: {
      type: string
      video?: { contentType: string; height: number }
      audio?: { contentType: string; channels: string }
    }) => boolean,
  ) {
    vi.stubGlobal('navigator', {
      mediaCapabilities: {
        decodingInfo: (cfg: never) =>
          Promise.resolve({ supported: answer(cfg), smooth: true, powerEfficient: true }),
      },
    })
  }

  it('falls back to the web-safe baseline without mediaCapabilities', async () => {
    vi.stubGlobal('navigator', {})
    const caps = await probedCaps()
    expect(caps).toEqual(browserCaps())
  })

  it('advertises hevc + fmp4 + hdr + surround when every probe passes', async () => {
    stubDecoding(() => true)
    const caps = await probedCaps()
    expect(caps.video_codecs).toEqual(['h264', 'hevc', 'av1'])
    expect(caps.hls_fmp4_hevc).toBe(true)
    expect(caps.hdr).toBe(true)
    expect(caps.aac_max_channels).toBe(6)
    expect(caps.audio_codecs).toEqual(['aac', 'eac3', 'ac3'])
    expect(caps.containers).toEqual(['mp4']) // never mkv
  })

  it('stays h264/stereo when hevc and 6ch probes fail (Chrome-on-no-HW shape)', async () => {
    stubDecoding((cfg) => {
      if (cfg.video?.contentType.includes('hev1') || cfg.video?.contentType.includes('hvc1'))
        return false
      if (cfg.video?.contentType.includes('av01')) return false
      if (cfg.audio && cfg.audio.contentType.includes('mp4a') && cfg.audio.channels === '6')
        return false
      if (cfg.audio && !cfg.audio.contentType.includes('mp4a')) return false
      return true
    })
    const caps = await probedCaps()
    expect(caps.video_codecs).toEqual(['h264'])
    expect(caps.hls_fmp4_hevc).toBe(false)
    expect(caps.hdr).toBe(false)
    expect(caps.aac_max_channels).toBe(2)
    expect(caps.audio_codecs).toEqual(['aac'])
  })

  it('requires BOTH file and media-source decode before advertising eac3', async () => {
    // audio_codecs drives direct play AND the transcoder's copy-into-HLS
    // decision, so one-sided support (e.g. progressive-only) must not pass.
    stubDecoding((cfg) => {
      if (cfg.audio?.contentType.includes('ec-3')) return cfg.type === 'file'
      if (cfg.audio?.contentType.includes('ac-3')) return false
      return true
    })
    const caps = await probedCaps()
    expect(caps.audio_codecs).toEqual(['aac'])
  })

  it('asks for alternate-audio renditions only when hls.js (MSE) will play the grant', async () => {
    stubDecoding(() => true)
    expect((await probedCaps()).alt_audio).toBe(false) // no window: no MSE
    resetProbedCapsForTest()
    vi.stubGlobal('window', { MediaSource: class {} })
    expect((await probedCaps()).alt_audio).toBe(true)
    resetProbedCapsForTest()
    vi.stubGlobal('window', { ManagedMediaSource: class {} }) // iOS 17.1+ Safari
    expect((await probedCaps()).alt_audio).toBe(true)
  })

  /** A mediaCapabilities stub answering { supported, powerEfficient } per config. */
  function stubDecoders(
    answer: (cfg: { type: string; video?: { contentType: string } }) => {
      supported: boolean
      powerEfficient?: boolean
    },
  ) {
    vi.stubGlobal('navigator', {
      mediaCapabilities: {
        decodingInfo: (cfg: never) => Promise.resolve({ smooth: true, ...answer(cfg) }),
      },
    })
  }

  /** A window whose MediaSource.isTypeSupported answers per type. */
  function stubMse(isTypeSupported: (type: string) => boolean) {
    vi.stubGlobal('window', { MediaSource: { isTypeSupported } })
  }

  it('keeps fMP4 HEVC for a software decoder, so an HEVC source is still copied', async () => {
    stubDecoders((cfg) => ({
      supported: true,
      powerEfficient: !cfg.video?.contentType.includes('hev1.1.6'),
    }))
    stubMse(() => true)
    expect((await probedCaps()).hls_fmp4_hevc).toBe(true)
  })

  it('keeps fMP4 HEVC when the browser does not report power efficiency', async () => {
    stubDecoders(() => ({ supported: true }))
    stubMse(() => true)
    expect((await probedCaps()).hls_fmp4_hevc).toBe(true)
  })

  it('requires hls.js to accept the hvc1 form the transcoder sends', async () => {
    stubDecoders(() => ({ supported: true, powerEfficient: true }))
    const asked: string[] = []
    stubMse((type) => {
      asked.push(type)
      return !type.includes('hvc1')
    })
    expect((await probedCaps()).hls_fmp4_hevc).toBe(false)
    expect(asked).toContain('video/mp4; codecs="hvc1.1.6.L120.90"')
  })

  it('advertises fMP4 HEVC without MSE when the native HLS player decodes it', async () => {
    // iPhone Safari before ManagedMediaSource: no MSE, native HLS plays the
    // grant, so the isTypeSupported check does not apply.
    stubDecoders(() => ({ supported: true, powerEfficient: true }))
    const caps = await probedCaps()
    expect(caps.hls_fmp4_hevc).toBe(true)
    expect(caps.hls_fmp4_av1).toBeUndefined()
  })

  it('advertises fMP4 AV1 only for a hardware decoder that MSE accepts', async () => {
    stubDecoders(() => ({ supported: true, powerEfficient: true }))
    stubMse(() => true)
    expect((await probedCaps()).hls_fmp4_av1).toBe(true)

    // Software AV1 (dav1d): supported, not power efficient.
    resetProbedCapsForTest()
    stubDecoders((cfg) => ({
      supported: true,
      powerEfficient: !cfg.video?.contentType.includes('av01'),
    }))
    let caps = await probedCaps()
    expect(caps.hls_fmp4_av1).toBeUndefined()
    expect(caps.hls_fmp4_hevc).toBe(true)

    // Power efficiency unknown: not good enough for AV1.
    resetProbedCapsForTest()
    stubDecoders(() => ({ supported: true }))
    expect((await probedCaps()).hls_fmp4_av1).toBeUndefined()

    // MSE rejects the type hls.js would append.
    resetProbedCapsForTest()
    stubDecoders(() => ({ supported: true, powerEfficient: true }))
    stubMse((type) => !type.includes('av01'))
    caps = await probedCaps()
    expect(caps.hls_fmp4_av1).toBeUndefined()
    expect(caps.hls_fmp4_hevc).toBe(true)
  })

  it('never advertises fMP4 AV1 from the fallback baseline', () => {
    expect(browserCaps().hls_fmp4_av1).toBeUndefined()
  })

  it('is cached: a second call does not re-probe', async () => {
    const spy = vi.fn(() =>
      Promise.resolve({ supported: true, smooth: true, powerEfficient: true }),
    )
    vi.stubGlobal('navigator', { mediaCapabilities: { decodingInfo: spy } })
    await probedCaps()
    const callsAfterFirst = spy.mock.calls.length
    await probedCaps()
    expect(spy.mock.calls.length).toBe(callsAfterFirst)
  })
})
