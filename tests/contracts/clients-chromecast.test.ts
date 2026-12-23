// The Cast receiver's logic (clients/chromecast/receiver/receiver-core.js)
// against a mocked cast.framework, and the web sender module. What a real
// Chromecast does with the resulting LOAD is not provable here; that the
// receiver asks the gateway for the right thing, and never leaks a credential
// to another origin, is.

import { describe, it, expect, vi, beforeEach } from 'vitest'
// @ts-expect-error plain ES module without types
import * as core from '../../clients/chromecast/receiver/receiver-core.js'
import {
  CAST_FALLBACK_CAPS,
  CAST_NAMESPACE,
  buildCustomData,
  castTitle,
  contentIdFor,
  initCast,
  progressFromStatus,
  requestReceiverCaps,
} from '../../src/lib/cast/castSender'

const SERVER = 'https://emerald.example'

// --- a cast.framework stand-in --------------------------------------------

type Listener = (event?: unknown) => void

function makeCast(opts: { canDisplay?: (mime: string, codecs?: string) => boolean; hdr?: boolean } = {}) {
  const interceptors = new Map<string, (data: unknown) => unknown>()
  const playerListeners = new Map<string, Listener>()
  const customListeners = new Map<string, Listener>()
  const sent: Array<{ namespace: string; senderId: string | undefined; message: Record<string, unknown> }> = []
  const audio = {
    tracks: [
      { trackId: 1, language: 'en', name: 'English' },
      { trackId: 2, language: 'fr', name: 'Français' },
    ],
    active: 1,
    getTracks: () => audio.tracks,
    getActiveId: () => audio.active,
    getTracksByLanguage: (l: string) => audio.tracks.filter((t) => t.language === l),
    setActiveByLanguage: vi.fn((l: string) => {
      audio.active = audio.tracks.find((t) => t.language === l)!.trackId
    }),
  }
  const text = {
    tracks: [{ trackId: core.SIDECAR_TEXT_TRACK_ID, language: 'en', name: 'en' }],
    active: [] as number[],
    getTracks: () => text.tracks,
    getActiveIds: () => text.active,
    getTracksByLanguage: (l: string) => text.tracks.filter((t) => t.language === l),
    setActiveByLanguage: vi.fn((l: string) => {
      text.active = text.tracks.filter((t) => t.language === l).map((t) => t.trackId)
    }),
  }
  const playerManager = {
    setMessageInterceptor: (type: string, fn: (data: unknown) => unknown) => interceptors.set(type, fn),
    addEventListener: (type: string, fn: Listener) => playerListeners.set(type, fn),
    getAudioTracksManager: () => audio,
    getTextTracksManager: () => text,
    getCurrentTimeSec: () => 120,
    getDurationSec: () => 3000,
    stop: vi.fn(),
  }
  let started: Record<string, unknown> | null = null
  const context = {
    getPlayerManager: () => playerManager,
    canDisplayType: (mime: string, codecs?: string) => (opts.canDisplay ? opts.canDisplay(mime, codecs) : false),
    getDeviceCapabilities: () => ({ is_hdr_supported: opts.hdr ?? false }),
    sendCustomMessage: (namespace: string, senderId: string | undefined, message: Record<string, unknown>) =>
      sent.push({ namespace, senderId, message }),
    addCustomMessageListener: (ns: string, fn: Listener) => customListeners.set(ns, fn),
    addEventListener: () => undefined,
    start: (options: Record<string, unknown>) => {
      started = options
    },
  }
  class Track {
    trackId: number
    type: string
    constructor(id: number, type: string) {
      this.trackId = id
      this.type = type
    }
  }
  class ErrorData {
    type: string
    constructor(type: string) {
      this.type = type
    }
  }
  const cast = {
    framework: {
      CastReceiverContext: { getInstance: () => context },
      CastReceiverOptions: class {},
      PlaybackConfig: class {},
      events: { EventType: { PLAYER_LOAD_COMPLETE: 'PLAYER_LOAD_COMPLETE', MEDIA_FINISHED: 'MEDIA_FINISHED', REQUEST_STOP: 'REQUEST_STOP' } },
      system: { EventType: { SHUTDOWN: 'shutdown' }, MessageType: { JSON: 'JSON' } },
      messages: {
        MessageType: { LOAD: 'LOAD', MEDIA_STATUS: 'MEDIA_STATUS' },
        StreamType: { BUFFERED: 'BUFFERED', LIVE: 'LIVE' },
        HlsSegmentFormat: { FMP4: 'fmp4', TS: 'ts' },
        HlsVideoSegmentFormat: { FMP4: 'fmp4', MPEG2_TS: 'mpeg2_ts' },
        TrackType: { TEXT: 'TEXT' },
        TextTrackType: { SUBTITLES: 'SUBTITLES' },
        ErrorType: { LOAD_FAILED: 'LOAD_FAILED' },
        ErrorReason: { INVALID_REQUEST: 'INVALID_REQUEST' },
        EndedReason: { INTERRUPTED: 'INTERRUPTED' },
        Command: { ALL_BASIC_MEDIA: 12303, EDIT_TRACKS: 4096 },
        Track,
        ErrorData,
      },
    },
  }
  return { cast, context, playerManager, audio, text, sent, interceptors, playerListeners, customListeners, started: () => started }
}

type FetchCall = { url: string; init: RequestInit & { headers?: Record<string, string> } }

function makeFetch(routes: Array<[RegExp, (call: FetchCall) => { status?: number; json?: unknown; text?: string }]>) {
  const calls: FetchCall[] = []
  const impl = vi.fn(async (url: string, init: FetchCall['init'] = {}) => {
    const call = { url, init }
    calls.push(call)
    const route = routes.find(([re]) => re.test(url))
    const r = route ? route[1](call) : { status: 404 }
    const status = r.status ?? 200
    return {
      ok: status >= 200 && status < 300,
      status,
      json: async () => r.json,
      text: async () => r.text ?? '',
    }
  })
  return { impl: impl as unknown as typeof fetch, calls }
}

function makeTimers() {
  const intervals: Array<{ fn: () => void; ms: number; id: number; live: boolean }> = []
  return {
    intervals,
    setInterval: (fn: () => void, ms: number) => {
      const t = { fn, ms, id: intervals.length + 1, live: true }
      intervals.push(t)
      return t.id
    },
    clearInterval: (id: number) => {
      const t = intervals.find((x) => x.id === id)
      if (t) t.live = false
    },
  }
}

const HLS_GRANT = {
  delivery: 'hls',
  url: '/api/transcode/session/abc/master.m3u8?t=TOK',
  heartbeatUrl: '/api/transcode/session/abc/heartbeat?t=TOK',
  stopUrl: '/api/transcode/session/abc/stop?t=TOK',
  sessionId: 'abc',
  durationSecs: 3600,
  subtitle: { url: '/api/transcode/session/abc/sub.vtt?t=TOK', language: 'en', forced: false },
}
const MASTER = '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="fr",URI="a1.m3u8?t=TOK"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nindex.m3u8?t=TOK\n'
const FMP4_VARIANT = '#EXTM3U\n#EXT-X-MAP:URI="init.mp4?t=TOK"\n#EXTINF:6,\nseg0.m4s?t=TOK\n'
const TS_VARIANT = '#EXTM3U\n#EXTINF:6,\nseg0.ts?t=TOK\n'

// --- customData -------------------------------------------------------------

describe('parseCustomData', () => {
  it('accepts a sender-minted grant and absolutizes its root-relative URLs', () => {
    const d = core.parseCustomData({ serverUrl: `${SERVER}/`, grant: HLS_GRANT, startSecs: 90.7 })
    expect(d.serverUrl).toBe(SERVER)
    expect(d.grant.url).toBe(`${SERVER}/api/transcode/session/abc/master.m3u8?t=TOK`)
    expect(d.grant.heartbeatUrl).toBe(`${SERVER}/api/transcode/session/abc/heartbeat?t=TOK`)
    expect(d.grant.subtitle.url).toBe(`${SERVER}/api/transcode/session/abc/sub.vtt?t=TOK`)
    expect(d.startSecs).toBe(90)
    expect(d.bearer).toBeNull()
  })

  it('accepts a bearer plus an item', () => {
    const d = core.parseCustomData({ serverUrl: SERVER, bearer: ' jwe.token ', item: { kind: 'movie', id: 42 } })
    expect(d.bearer).toBe('jwe.token')
    expect(d.item).toEqual({ source: 'media', kind: 'movie', id: '42' })
  })

  it.each([
    [undefined, 'no_custom_data'],
    [{ grant: HLS_GRANT }, 'bad_server_url'],
    [{ serverUrl: 'javascript:alert(1)', grant: HLS_GRANT }, 'bad_server_url'],
    [{ serverUrl: 'https://user:pw@emerald.example', grant: HLS_GRANT }, 'bad_server_url'],
    [{ serverUrl: SERVER }, 'nothing_to_play'],
    [{ serverUrl: SERVER, bearer: 'x' }, 'nothing_to_play'],
    [{ serverUrl: SERVER, bearer: 'x', item: { kind: 'movie', id: '../1' } }, 'bad_item'],
    [{ serverUrl: SERVER, bearer: 'x', item: { kind: 'playlist', id: 1 } }, 'bad_item'],
    [{ serverUrl: SERVER, grant: { ...HLS_GRANT, delivery: 'mpegts' } }, 'unsupported_delivery'],
    // A grant must never point the player (or the Bearer) at another host.
    [{ serverUrl: SERVER, grant: { ...HLS_GRANT, url: 'https://evil.example/x.m3u8' } }, 'grant_foreign_origin'],
    [{ serverUrl: SERVER, grant: { ...HLS_GRANT, heartbeatUrl: 'https://evil.example/hb' } }, 'grant_foreign_origin'],
  ])('refuses %j with %s', (data, code) => {
    let thrown: unknown
    try {
      core.parseCustomData(data)
    } catch (e) {
      thrown = e
    }
    expect(thrown).toBeInstanceOf(core.ReceiverError)
    expect((thrown as { code: string }).code).toBe(code)
  })
})

// --- caps -------------------------------------------------------------------

describe('castCaps', () => {
  it('reports the H.264 / stereo AAC floor when the device confirms nothing', () => {
    expect(core.castCaps(() => false, null)).toEqual({
      containers: ['mp4'],
      video_codecs: ['h264'],
      max_height: 720,
      hdr: false,
      audio_codecs: ['aac'],
      aac_max_channels: 2,
      hls_fmp4_hevc: false,
      alt_audio: true,
      dolby_vision: false,
    })
  })

  it('adds HEVC, 4K, HDR and Dolby audio only where canDisplayType says so', () => {
    const caps = core.castCaps(() => true, { is_hdr_supported: true, is_dv_supported: true })
    expect(caps.video_codecs).toEqual(['h264', 'hevc'])
    expect(caps.max_height).toBe(2160)
    expect(caps.hdr).toBe(true)
    expect(caps.hls_fmp4_hevc).toBe(true)
    expect(caps.audio_codecs).toEqual(['aac', 'eac3', 'ac3'])
    expect(caps.dolby_vision).toBe(false)
  })

  it('needs Main 10 as well as Main before it claims HEVC', () => {
    const caps = core.castCaps((_m: string, codecs?: string) => codecs !== 'hev1.2.4.L120.90', { is_hdr_supported: true })
    expect(caps.video_codecs).toEqual(['h264'])
    expect(caps.hdr).toBe(false)
  })

  it('survives a canDisplayType that throws', () => {
    expect(
      core.castCaps(() => {
        throw new Error('not started')
      }, null).video_codecs,
    ).toEqual(['h264'])
  })
})

// --- grant ------------------------------------------------------------------

describe('requestGrant', () => {
  it('POSTs the gateway grant route with the Bearer, the caps and the resume offset, and no cookie', async () => {
    const f = makeFetch([[/playback/, () => ({ json: HLS_GRANT })]])
    const caps = core.castCaps(() => false, null)
    const grant = await core.requestGrant({
      serverUrl: SERVER,
      bearer: 'DEVICE',
      item: { source: 'media', kind: 'episode', id: '7' },
      caps,
      startSecs: 300,
      maxBitrate: 8_000_000,
      fetch: f.impl,
    })
    expect(f.calls).toHaveLength(1)
    expect(f.calls[0].url).toBe(`${SERVER}/api/media/playback/episode/7`)
    expect(f.calls[0].init.method).toBe('POST')
    expect(f.calls[0].init.credentials).toBe('omit')
    expect(f.calls[0].init.headers).toEqual({ Authorization: 'Bearer DEVICE', 'Content-Type': 'application/json' })
    expect(JSON.parse(f.calls[0].init.body as string)).toEqual({ ...caps, start_secs: 300, max_bitrate: 8_000_000 })
    expect(grant.url).toBe(`${SERVER}/api/transcode/session/abc/master.m3u8?t=TOK`)
  })

  it('asks live TV for the HLS remux rather than the raw transport stream', async () => {
    const f = makeFetch([[/iptv/, () => ({ json: { delivery: 'hls', url: '/api/iptv/stream/live/55/remux/index.m3u8?t=T' } })]])
    await core.requestGrant({ serverUrl: SERVER, bearer: 'D', item: { source: 'iptv', kind: 'live', id: '55' }, caps: {}, fetch: f.impl })
    expect(f.calls[0].url).toBe(`${SERVER}/api/iptv/stream/live/55/grant?client=avplayer`)
    expect(f.calls[0].init.body).toBeUndefined()
  })

  it.each([
    [401, 'unauthorized'],
    [403, 'forbidden'],
    [404, 'not_found'],
    [503, 'grant_failed'],
  ])('maps HTTP %i to %s', async (status, code) => {
    const f = makeFetch([[/playback/, () => ({ status })]])
    await expect(
      core.requestGrant({ serverUrl: SERVER, bearer: 'D', item: { source: 'media', kind: 'movie', id: '1' }, caps: {}, fetch: f.impl }),
    ).rejects.toMatchObject({ code })
  })

  it('reports an unreachable server (or a CORS refusal) as server_unreachable', async () => {
    const impl = vi.fn(async () => {
      throw new TypeError('Failed to fetch')
    }) as unknown as typeof fetch
    await expect(
      core.requestGrant({ serverUrl: SERVER, bearer: 'D', item: { source: 'media', kind: 'movie', id: '1' }, caps: {}, fetch: impl }),
    ).rejects.toMatchObject({ code: 'server_unreachable' })
  })
})

// --- request authorization --------------------------------------------------

describe('authorizeRequest', () => {
  const ctx = { serverUrl: SERVER, bearer: 'DEVICE', attachBearerToSegments: false }

  it('adds the Bearer to a session-gated URL on the server', () => {
    const info = core.authorizeRequest({ url: `${SERVER}/api/media/subtitles/movie/1/en.vtt`, headers: { Range: 'bytes=0-' } }, ctx)
    expect(info.headers).toEqual({ Range: 'bytes=0-', Authorization: 'Bearer DEVICE' })
    expect(info.withCredentials).toBe(false)
  })

  it('leaves token-bearing segment URLs alone unless asked', () => {
    const url = `${SERVER}/api/transcode/session/abc/seg0.ts?t=TOK`
    expect(core.authorizeRequest({ url }, ctx).headers).toBeUndefined()
    expect(core.authorizeRequest({ url }, { ...ctx, attachBearerToSegments: true }).headers).toEqual({
      Authorization: 'Bearer DEVICE',
    })
  })

  it('never sends the Bearer to another origin', () => {
    for (const url of ['https://cdn.example/seg0.ts', 'https://emerald.example.evil.test/x', 'http://emerald.example/x', 'not a url']) {
      expect(core.authorizeRequest({ url }, { ...ctx, attachBearerToSegments: true }).headers).toBeUndefined()
    }
  })

  it('does nothing in grant mode (no Bearer)', () => {
    const info = { url: `${SERVER}/api/media/subtitles/movie/1/en.vtt` }
    expect(core.authorizeRequest(info, { serverUrl: SERVER, bearer: null })).toBe(info)
    expect(core.authorizeRequest(info, null)).toBe(info)
  })
})

// --- HLS segment format -----------------------------------------------------

describe('detectHlsSegmentFormat', () => {
  it('follows a master playlist to its first variant', async () => {
    const f = makeFetch([
      [/master\.m3u8/, () => ({ text: MASTER })],
      [/index\.m3u8/, () => ({ text: FMP4_VARIANT })],
    ])
    expect(await core.detectHlsSegmentFormat(`${SERVER}/api/transcode/session/abc/master.m3u8?t=TOK`, f.impl)).toBe('fmp4')
    expect(f.calls[1].url).toBe(`${SERVER}/api/transcode/session/abc/index.m3u8?t=TOK`)
  })

  it('reads a media playlist directly and tells TS from fMP4', async () => {
    const ts = makeFetch([[/./, () => ({ text: TS_VARIANT })]])
    expect(await core.detectHlsSegmentFormat(`${SERVER}/x.m3u8`, ts.impl)).toBe('ts')
  })

  it('is null when the playlist cannot be read', async () => {
    const f = makeFetch([[/./, () => ({ status: 503 })]])
    expect(await core.detectHlsSegmentFormat(`${SERVER}/x.m3u8`, f.impl)).toBeNull()
  })
})

// --- session keeper ---------------------------------------------------------

describe('createSessionKeeper', () => {
  const grant = core.absolutizeGrant(HLS_GRANT, SERVER)

  it('heartbeats, reports a reaped session once, and then stops beating', async () => {
    const timers = makeTimers()
    let status = 200
    const f = makeFetch([[/heartbeat/, () => ({ status })]])
    const onLost = vi.fn()
    const keeper = core.createSessionKeeper({ grant, fetch: f.impl, onLost, timers })
    expect(timers.intervals[0].ms).toBe(core.HEARTBEAT_INTERVAL_MS)
    timers.intervals[0].fn()
    await Promise.resolve()
    expect(f.calls[0]).toMatchObject({ url: grant.heartbeatUrl, init: { method: 'POST', credentials: 'omit' } })
    expect(onLost).not.toHaveBeenCalled()
    status = 404
    timers.intervals[0].fn()
    await new Promise((r) => setTimeout(r, 0))
    expect(onLost).toHaveBeenCalledTimes(1)
    expect(timers.intervals[0].live).toBe(false)
    // The stop URL points at the same dead session: stop() must not call it.
    keeper.stop()
    expect(f.calls.filter((c) => c.url.includes('/stop'))).toHaveLength(0)
  })

  it('stop() frees the transcoder slot exactly once', () => {
    const timers = makeTimers()
    const f = makeFetch([[/./, () => ({})]])
    const keeper = core.createSessionKeeper({ grant, fetch: f.impl, timers })
    keeper.stop()
    keeper.stop()
    expect(f.calls.map((c) => c.url)).toEqual([grant.stopUrl])
    expect(timers.intervals[0].live).toBe(false)
  })

  it('does not heartbeat a direct-play grant', () => {
    const timers = makeTimers()
    const f = makeFetch([])
    const direct = core.absolutizeGrant({ delivery: 'progressive', url: '/api/media/stream/movie/1?t=T', durationSecs: 10 }, SERVER)
    core.createSessionKeeper({ grant: direct, fetch: f.impl, timers }).stop()
    expect(timers.intervals).toHaveLength(0)
    expect(f.calls).toHaveLength(0)
  })
})

// --- progress ---------------------------------------------------------------

describe('progress', () => {
  it('adds the resume offset back for HLS and trusts the grant duration', () => {
    expect(
      core.absoluteProgress({ delivery: 'hls', startSecs: 600, currentTime: 30, grantDurationSecs: 3600, playerDurationSecs: 3000 }),
    ).toEqual({ pos: 630, dur: 3600, completed: false })
  })

  it('uses the real timeline for direct play and marks the credits tail complete', () => {
    expect(
      core.absoluteProgress({ delivery: 'progressive', startSecs: 600, currentTime: 3580, grantDurationSecs: 3600, playerDurationSecs: 3600 }),
    ).toEqual({ pos: 3580, dur: 3600, completed: true })
  })

  it('saves watch state with the Bearer in the body shape media-core expects', async () => {
    const f = makeFetch([[/watch/, () => ({ json: { ok: true } })]])
    const ok = await core.saveProgress({
      serverUrl: SERVER,
      bearer: 'DEVICE',
      item: { source: 'media', kind: 'movie', id: '9' },
      progress: { pos: 630.9, dur: 3600, completed: false },
      fetch: f.impl,
    })
    expect(ok).toBe(true)
    expect(f.calls[0].url).toBe(`${SERVER}/api/media/watch`)
    expect(f.calls[0].init.headers).toMatchObject({ Authorization: 'Bearer DEVICE' })
    expect(JSON.parse(f.calls[0].init.body as string)).toEqual({
      media_kind: 'movie',
      media_id: 9,
      position_secs: 630,
      duration_secs: 3600,
      completed: false,
    })
  })

  it('does not save for IPTV, music or grant mode', async () => {
    const f = makeFetch([])
    const progress = { pos: 1, dur: 2, completed: false }
    expect(await core.saveProgress({ serverUrl: SERVER, bearer: 'D', item: { source: 'iptv', kind: 'live', id: '1' }, progress, fetch: f.impl })).toBe(false)
    expect(await core.saveProgress({ serverUrl: SERVER, bearer: null, item: { source: 'media', kind: 'movie', id: '1' }, progress, fetch: f.impl })).toBe(false)
    expect(f.calls).toHaveLength(0)
  })
})

// --- the wired receiver -----------------------------------------------------

describe('createReceiver', () => {
  let env: ReturnType<typeof makeCast>
  let timers: ReturnType<typeof makeTimers>

  beforeEach(() => {
    env = makeCast({ canDisplay: () => true, hdr: true })
    timers = makeTimers()
  })

  function boot(routes: Parameters<typeof makeFetch>[0]) {
    const f = makeFetch(routes)
    const receiver = core.createReceiver({ cast: env.cast, fetch: f.impl, timers })
    receiver.start()
    return { receiver, f }
  }

  it('registers the LOAD interceptor, request handlers, namespace and track commands on start()', () => {
    boot([])
    expect(env.interceptors.has('LOAD')).toBe(true)
    const options = env.started() as { playbackConfig: Record<string, unknown>; customNamespaces: Record<string, string>; supportedCommands: number }
    expect(typeof options.playbackConfig.manifestRequestHandler).toBe('function')
    expect(typeof options.playbackConfig.segmentRequestHandler).toBe('function')
    expect(typeof options.playbackConfig.captionsRequestHandler).toBe('function')
    expect(options.customNamespaces).toEqual({ [core.NAMESPACE]: 'JSON' })
    expect(options.supportedCommands & 4096).toBe(4096)
    expect(env.customListeners.has(core.NAMESPACE)).toBe(true)
  })

  it('bearer mode: mints the grant with this device\u2019s caps and rewrites the LOAD for fMP4 HLS', async () => {
    const { receiver, f } = boot([
      [/\/api\/media\/playback\/movie\/42$/, () => ({ json: HLS_GRANT })],
      [/master\.m3u8/, () => ({ text: MASTER })],
      [/index\.m3u8/, () => ({ text: FMP4_VARIANT })],
    ])
    const load = {
      media: {
        contentId: 'emerald:media:movie:42',
        customData: { serverUrl: SERVER, bearer: 'DEVICE', item: { kind: 'movie', id: 42 }, startSecs: 600, prefs: { subtitles: true, audioLanguage: 'fr' } },
      },
    } as Record<string, any> // eslint-disable-line @typescript-eslint/no-explicit-any
    const out = (await receiver.onLoad(load)) as typeof load

    const grantCall = f.calls[0]
    expect(grantCall.init.headers).toMatchObject({ Authorization: 'Bearer DEVICE' })
    const body = JSON.parse(grantCall.init.body as string)
    expect(body).toMatchObject({ video_codecs: ['h264', 'hevc'], hdr: true, alt_audio: true, start_secs: 600 })

    expect(out.media.contentUrl).toBe(`${SERVER}/api/transcode/session/abc/master.m3u8?t=TOK`)
    expect(out.media.contentType).toBe('application/x-mpegurl')
    expect(out.media.streamType).toBe('BUFFERED')
    expect(out.media.hlsSegmentFormat).toBe('fmp4')
    expect(out.media.hlsVideoSegmentFormat).toBe('fmp4')
    // The session is the remainder of the title, starting at 0.
    expect(out.currentTime).toBe(0)
    expect(out.media.duration).toBe(3000)
    // Sidecar WebVTT as a text track, switched on because subtitles were asked for.
    expect(out.media.tracks).toHaveLength(1)
    expect(out.media.tracks[0]).toMatchObject({
      trackId: core.SIDECAR_TEXT_TRACK_ID,
      type: 'TEXT',
      trackContentId: `${SERVER}/api/transcode/session/abc/sub.vtt?t=TOK`,
      trackContentType: 'text/vtt',
      language: 'en',
    })
    expect(out.activeTrackIds).toEqual([core.SIDECAR_TEXT_TRACK_ID])
    // Media status goes to every sender: no Bearer, no grant in it.
    expect(JSON.stringify(out.media.customData)).not.toContain('DEVICE')
    expect(JSON.stringify(out.media.customData)).not.toContain('TOK')
    expect(out.customData).toBeUndefined()

    // Heartbeat + progress timers are running.
    expect(timers.intervals.filter((t) => t.live).map((t) => t.ms)).toEqual([core.HEARTBEAT_INTERVAL_MS, core.PROGRESS_INTERVAL_MS])

    // Request handlers now carry the Bearer for un-tokenized server URLs only.
    expect(receiver.requestHandler({ url: `${SERVER}/api/media/chapters/movie/42` }).headers).toEqual({ Authorization: 'Bearer DEVICE' })
    expect(receiver.requestHandler({ url: `${SERVER}/api/transcode/session/abc/seg0.m4s?t=TOK` }).headers).toBeUndefined()
    expect(receiver.requestHandler({ url: 'https://elsewhere.example/x' }).headers).toBeUndefined()

    // Once the manifest is parsed: preferred audio language, and the track list to senders.
    receiver.onLoadComplete()
    expect(env.audio.setActiveByLanguage).toHaveBeenCalledWith('fr')
    const tracksMsg = env.sent.find((s) => s.message.type === 'tracks')!
    expect(tracksMsg.namespace).toBe(core.NAMESPACE)
    expect(tracksMsg.message).toMatchObject({ activeAudio: 2, audio: [{ id: 1 }, { id: 2 }] })
  })

  it('grant mode: plays the sender\u2019s grant without calling the grant endpoint, and seeks a direct-play file', async () => {
    const { receiver, f } = boot([])
    const load = {
      media: {
        customData: {
          serverUrl: SERVER,
          grant: { delivery: 'progressive', url: `${SERVER}/api/media/stream/movie/42?t=TOK`, durationSecs: 5400 },
          item: { kind: 'movie', id: 42 },
          startSecs: 1200,
        },
      },
    } as Record<string, any> // eslint-disable-line @typescript-eslint/no-explicit-any
    const out = (await receiver.onLoad(load)) as typeof load
    expect(f.calls).toHaveLength(0)
    expect(out.media.contentUrl).toBe(`${SERVER}/api/media/stream/movie/42?t=TOK`)
    expect(out.media.contentType).toBe('video/mp4')
    expect(out.currentTime).toBe(1200)
    expect(out.media.duration).toBe(5400)
    expect(out.media.hlsSegmentFormat).toBeUndefined()
    // No Bearer: nothing to heartbeat, nothing to save, nothing added to requests.
    expect(timers.intervals).toHaveLength(0)
    expect(receiver.requestHandler({ url: `${SERVER}/api/media/chapters/movie/42` }).headers).toBeUndefined()
  })

  it('answers a bad LOAD with LOAD_FAILED and tells the senders why', async () => {
    const { receiver, f } = boot([[/playback/, () => ({ status: 403 })]])
    const refused = (await receiver.onLoad({ media: { customData: { serverUrl: SERVER, bearer: 'D', item: { kind: 'movie', id: 1 } } } })) as Record<string, unknown>
    expect(refused).toMatchObject({ type: 'LOAD_FAILED', reason: 'INVALID_REQUEST', customData: { code: 'forbidden' } })
    expect(env.sent.at(-1)!.message).toEqual({ type: 'error', code: 'forbidden' })
    expect(receiver.state()).toBeNull()

    const foreign = (await receiver.onLoad({ media: { customData: { serverUrl: SERVER, grant: { delivery: 'hls', url: 'https://evil.example/a.m3u8' } } } })) as Record<string, unknown>
    expect(foreign).toMatchObject({ customData: { code: 'grant_foreign_origin' } })
    expect(f.calls.filter((c) => c.url.includes('evil.example'))).toHaveLength(0)
  })

  it('a second LOAD stops the first transcoder session; the late INTERRUPTED finish does not kill the new one', async () => {
    const second = { ...HLS_GRANT, url: '/api/transcode/session/def/index.m3u8?t=T2', heartbeatUrl: '/api/transcode/session/def/heartbeat?t=T2', stopUrl: '/api/transcode/session/def/stop?t=T2', subtitle: null }
    const { receiver, f } = boot([[/\.m3u8/, () => ({ text: TS_VARIANT })], [/./, () => ({})]])
    await receiver.onLoad({ media: { customData: { serverUrl: SERVER, grant: HLS_GRANT } } })
    receiver.onLoadComplete()
    const out = (await receiver.onLoad({ media: { customData: { serverUrl: SERVER, grant: second } } })) as Record<string, any> // eslint-disable-line @typescript-eslint/no-explicit-any
    expect(out.media.hlsVideoSegmentFormat).toBe('mpeg2_ts')
    expect(f.calls.filter((c) => c.url.includes('/stop')).map((c) => c.url)).toEqual([`${SERVER}/api/transcode/session/abc/stop?t=TOK`])
    receiver.onFinished({ endedReason: 'INTERRUPTED' })
    expect(receiver.state()).not.toBeNull()
    receiver.onLoadComplete()
    receiver.onFinished({ endedReason: 'END_OF_STREAM' })
    expect(receiver.state()).toBeNull()
    expect(f.calls.filter((c) => c.url.includes('/stop')).at(-1)!.url).toBe(`${SERVER}/api/transcode/session/def/stop?t=T2`)
  })

  it('stops the player when the transcoder reaps the session', async () => {
    const { receiver } = boot([[/heartbeat/, () => ({ status: 404 })], [/\.m3u8/, () => ({ text: TS_VARIANT })]])
    await receiver.onLoad({ media: { customData: { serverUrl: SERVER, grant: HLS_GRANT } } })
    timers.intervals[0].fn()
    await new Promise((r) => setTimeout(r, 0))
    expect(env.playerManager.stop).toHaveBeenCalled()
    expect(env.sent.some((s) => s.message.type === 'session_lost')).toBe(true)
  })

  it('stops when the stream token has expired (heartbeat 401), like a reaped session', async () => {
    const { receiver, f } = boot([[/heartbeat/, () => ({ status: 401 })], [/\.m3u8/, () => ({ text: TS_VARIANT })]])
    await receiver.onLoad({ media: { customData: { serverUrl: SERVER, grant: HLS_GRANT } } })
    timers.intervals[0].fn()
    await new Promise((r) => setTimeout(r, 0))
    expect(env.sent.some((s) => s.message.type === 'session_lost')).toBe(true)
    expect(f.calls.filter((c) => c.url.includes('/stop'))).toHaveLength(0)
  })

  it('reports no stream token to the senders: the media status goes out without its URLs', async () => {
    const { receiver } = boot([[/\.m3u8/, () => ({ text: TS_VARIANT })]])
    const loaded = (await receiver.onLoad({ media: { contentId: 'emerald:media:movie:42', customData: { serverUrl: SERVER, grant: HLS_GRANT, item: { kind: 'movie', id: 42 }, startSecs: 5 } } })) as { media: Record<string, unknown> }
    const status = env.interceptors.get('MEDIA_STATUS')!({ playerState: 'PLAYING', media: loaded.media }) as { playerState: string; media: Record<string, unknown> }
    expect(JSON.stringify(status)).not.toContain('TOK')
    expect(status).toMatchObject({ playerState: 'PLAYING', media: { contentId: 'emerald:media:movie:42', customData: { delivery: 'hls', startSecs: 5, durationSecs: 3600 } } })
    // The player keeps its own copy.
    expect(loaded.media.contentUrl).toContain('t=TOK')
    expect(env.interceptors.get('MEDIA_STATUS')!(null)).toBeNull()
  })

  it('tells the sender how far the transcoder has got', async () => {
    const { receiver } = boot([[/master/, () => ({ text: MASTER })], [/index/, () => ({ text: `${TS_VARIANT}#EXTINF:4.5,\nseg1.ts\n` })]])
    await receiver.onLoad({ media: { customData: { serverUrl: SERVER, grant: HLS_GRANT } } })
    receiver.onCustomMessage({ senderId: 'sender-1', data: { type: 'edge?' } })
    await new Promise((r) => setTimeout(r, 0))
    expect(env.sent.at(-1)).toMatchObject({ senderId: 'sender-1', message: { type: 'edge', secs: 10.5 } })
  })

  it('answers the sender\u2019s capability question on the custom namespace', () => {
    const { receiver } = boot([])
    receiver.onCustomMessage({ senderId: 'sender-1', data: { type: 'caps?' } })
    expect(env.sent[0]).toMatchObject({ namespace: core.NAMESPACE, senderId: 'sender-1', message: { type: 'caps' } })
    expect((env.sent[0].message.caps as { video_codecs: string[] }).video_codecs).toEqual(['h264', 'hevc'])
  })
})

// --- web sender -------------------------------------------------------------

describe('castSender', () => {
  it('shares the namespace with the receiver', () => {
    expect(CAST_NAMESPACE).toBe(core.NAMESPACE)
  })

  it('builds customData the receiver accepts, and refuses what it would refuse', () => {
    const data = buildCustomData({ serverUrl: `${SERVER}/`, grant: HLS_GRANT as never, item: { kind: 'movie', id: 42 }, startSecs: 12.9 })
    const { sessionId: _own, ...forDevice } = HLS_GRANT
    expect(data).toEqual({ serverUrl: SERVER, grant: forDevice, item: { kind: 'movie', id: 42 }, startSecs: 12 })
    expect(() => core.parseCustomData(data)).not.toThrow()
    expect(() => buildCustomData({ serverUrl: SERVER } as never)).toThrow(/grant/)
    expect(() => buildCustomData({ serverUrl: 'emerald.example', grant: HLS_GRANT as never })).toThrow(/absolute/)
    expect(() => buildCustomData({ serverUrl: SERVER, grant: { delivery: 'mpegts', url: 'x' } })).toThrow(/MPEG-TS/)
  })

  it('sends the receiver its own fields of a grant and nothing else, whatever a caller passes', () => {
    const extras = { sessionId: 'live:9:local:someone:uuid', trickplayUrl: '/x?t=T', bearer: 'DEVICE', cookie: 'eex.session=x' }
    const data = buildCustomData({ serverUrl: SERVER, grant: { ...HLS_GRANT, ...extras } as never, ...({ bearer: 'DEVICE', attachBearerToSegments: true } as object) })
    expect(Object.keys(data)).toEqual(['serverUrl', 'grant'])
    expect(Object.keys(data.grant).sort()).toEqual(['delivery', 'durationSecs', 'heartbeatUrl', 'stopUrl', 'subtitle', 'url'])
    expect(JSON.stringify(data)).not.toMatch(/DEVICE|someone|eex\.session/)
  })

  it('keeps the stream token out of the content id', () => {
    expect(contentIdFor({ serverUrl: SERVER, grant: HLS_GRANT as never, item: { kind: 'movie', id: 42 } })).toBe('emerald:media:movie:42')
    expect(contentIdFor({ serverUrl: SERVER, grant: HLS_GRANT as never })).toBe('emerald:grant')
  })

  it('computes absolute progress the same way the receiver does', () => {
    const args = { delivery: 'hls' as const, startSecs: 600, currentTime: 30, grantDurationSecs: 3600 }
    const mine = progressFromStatus(args)
    const theirs = core.absoluteProgress({ ...args, playerDurationSecs: 3000 })
    expect(mine).toEqual({ positionSecs: theirs.pos, durationSecs: theirs.dur, completed: theirs.completed })
  })

  it('rejects a malformed Cast application id', () => {
    expect(() => initCast('not-an-id')).toThrow(/8 hex/)
  })

  function fakeSession(reply: boolean) {
    const listeners: Array<(ns: string, raw: string) => void> = []
    const loaded: unknown[] = []
    const session = {
      loadMedia: async (r: unknown) => {
        loaded.push(r)
      },
      sendMessage: async (_ns: string, msg: unknown) => {
        if (reply && (msg as { type: string }).type === 'caps?') {
          const caps = core.castCaps(() => true, { is_hdr_supported: true })
          queueMicrotask(() => listeners.forEach((l) => l(CAST_NAMESPACE, JSON.stringify({ type: 'caps', caps }))))
        }
      },
      addMessageListener: (_ns: string, l: (ns: string, raw: string) => void) => listeners.push(l),
      removeMessageListener: (_ns: string, l: (ns: string, raw: string) => void) => {
        listeners.splice(listeners.indexOf(l), 1)
      },
    }
    return { session, listeners, loaded }
  }

  it('asks the receiver for its caps and falls back to the safe profile on silence', async () => {
    const answering = fakeSession(true)
    expect((await requestReceiverCaps(answering.session)).video_codecs).toEqual(['h264', 'hevc'])
    expect(answering.listeners).toHaveLength(0)
    const silent = fakeSession(false)
    expect(await requestReceiverCaps(silent.session, 10)).toEqual(CAST_FALLBACK_CAPS)
  })

  it('castTitle mints the grant for the receiver\u2019s caps and loads it with the customData the receiver parses', async () => {
    const { session, loaded } = fakeSession(true)
    class MediaInfo {
      contentId: string
      contentType: string
      constructor(id: string, type: string) {
        this.contentId = id
        this.contentType = type
      }
    }
    class LoadRequest {
      media: MediaInfo
      constructor(m: MediaInfo) {
        this.media = m
      }
    }
    vi.stubGlobal('chrome', {
      cast: {
        AutoJoinPolicy: { ORIGIN_SCOPED: 'origin_scoped' },
        media: { MediaInfo, LoadRequest, GenericMediaMetadata: class {}, EditTracksInfoRequest: class {}, StreamType: { BUFFERED: 'BUFFERED', LIVE: 'LIVE' } },
      },
    })
    vi.stubGlobal('cast', { framework: { CastContext: { getInstance: () => ({ getCurrentSession: () => session, setOptions: () => undefined }) } } })
    const mintGrant = vi.fn(async () => HLS_GRANT as never)
    await castTitle({ serverUrl: SERVER, item: { kind: 'movie', id: 42 }, metadata: { title: 'A Film' }, startSecs: 600, mintGrant })
    expect(mintGrant).toHaveBeenCalledWith(expect.objectContaining({ video_codecs: ['h264', 'hevc'], alt_audio: true }), 600)
    const request = loaded[0] as { media: { contentId: string; contentType: string; customData: unknown; metadata: { title: string } }; autoplay: boolean }
    expect(request.media.contentId).toBe('emerald:media:movie:42')
    expect(request.media.contentType).toBe('application/x-mpegurl')
    expect(request.media.metadata.title).toBe('A Film')
    expect(request.autoplay).toBe(true)
    // The round trip: what the sender sends is what the receiver plays.
    const parsed = core.parseCustomData(request.media.customData)
    expect(parsed.grant.url).toBe(`${SERVER}/api/transcode/session/abc/master.m3u8?t=TOK`)
    expect(parsed.startSecs).toBe(600)
  })
})
