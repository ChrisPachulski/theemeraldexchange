// @vitest-environment jsdom
//
// Casting end to end without a Cast device: the web client's real controller
// and protocol module (src/lib/cast) against the real receiver
// (clients/chromecast/receiver/receiver-core.js), joined by stand-ins for
// Google's two SDKs (clients/test/fake-cast.js). Only the SDKs, the API and
// the network are fake, so a message one half gets wrong fails here.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
// @ts-expect-error plain ES module without types
import * as core from '../../clients/chromecast/receiver/receiver-core.js'
import { installReceiverSdk, installSenderSdk, type CastPort, type FakeDevice, type SenderHooks } from '../../clients/test/fake-cast'
import { ApiError } from '../../src/lib/api/errors'
import type { MediaEpisode, PlaybackGrant, WatchEntry } from '../../src/lib/api/media'
import { DEFAULT_PLAYBACK_PREFS, type PlaybackPrefs } from '../../src/lib/playbackPrefs'
import { CAST_SENDER_SDK_URL, resetCastSdkForTests } from '../../src/lib/cast/castSender'
import { createCastController, type CastTitle } from '../../src/lib/cast/castController'

const SERVER = 'https://emerald.example'
const USER = 'local:member-one'
const EPISODES = [1, 2, 3, 4].map((n) => ({ id: 100 + n, showId: 5, season: 1, episode: n, title: `Chapter ${n}`, airDate: null, fileId: n })) as MediaEpisode[]
const FILM: CastTitle = { source: 'media', kind: 'movie', id: 42, title: 'A Film' }
const EPISODE: CastTitle = { source: 'media', kind: 'episode', id: 101, title: 'A Show — S01E01 · Chapter 1', episodes: EPISODES }
const CHANNEL: CastTitle = { source: 'live', id: '9', title: 'News', guideCategoryIds: [21], favorites: [9] }

/** Two ends of a wire: JSON copies, delivered later, in order. */
function wire(): { sender: CastPort; receiver: CastPort; traffic: string[]; swapSender(): void } {
  let toSender: Array<(m: never) => void> = []
  const toReceiver: Array<(m: never) => void> = []
  const traffic: string[] = []
  const send = (to: () => Array<(m: never) => void>) => (message: unknown) => {
    const raw = JSON.stringify(message)
    traffic.push(raw)
    queueMicrotask(() => to().forEach((fn) => fn(JSON.parse(raw) as never)))
  }
  return {
    traffic,
    sender: { post: send(() => toReceiver), on: (fn) => toSender.push(fn) },
    receiver: { post: send(() => toSender), on: (fn) => toReceiver.push(fn) },
    // A page reload: the old page's listeners are gone.
    swapSender: () => {
      toSender = []
    },
  }
}

type World = ReturnType<typeof world>

function world(opts: { appId?: string | null; prefs?: Partial<PlaybackPrefs>; watch?: WatchEntry[] } = {}) {
  const link = wire()
  const device = {} as { __device: FakeDevice; cast: unknown; setInterval: typeof setInterval }
  device.setInterval = ((fn: () => void, ms: number) => setInterval(fn, ms)) as typeof setInterval
  installReceiverSdk(device, link.receiver)

  // The server as the receiver sees it.
  const requests: string[] = []
  const server = { heartbeat: 200, segments: 10 }
  const fetchImpl = async (url: string, init: RequestInit = {}) => {
    requests.push(`${init.method ?? 'GET'} ${url.replace(SERVER, '').replace(/\?.*/, '')}`)
    expect(init.credentials).toBe('omit')
    const beat = url.includes('/heartbeat')
    const text = `#EXTM3U\n${Array.from({ length: server.segments }, (_, i) => `#EXTINF:6.0,\nseg${i}.ts\n`).join('')}`
    const status = beat ? server.heartbeat : 200
    return { ok: status < 300, status, text: async () => text, json: async () => ({}) }
  }
  core.createReceiver({ cast: device.cast, fetch: fetchImpl }).start()

  installSenderSdk(globalThis, link.sender)

  let grants = 0
  const playback = vi.fn(async (kind: string, id: number, caps?: unknown, startSecs?: number, forceHls?: boolean): Promise<PlaybackGrant> => {
    void caps
    void startSecs
    const n = ++grants
    if (kind === 'video' && !forceHls) {
      return { delivery: 'progressive', url: `${SERVER}/api/media/stream/video/${id}?t=tok${n}`, durationSecs: 3600 }
    }
    const s = `${SERVER}/api/transcode/session/s${n}`
    return {
      delivery: 'hls',
      url: `${s}/index.m3u8?t=tok${n}`,
      heartbeatUrl: `${s}/heartbeat?t=tok${n}`,
      stopUrl: `${s}/stop?t=tok${n}`,
      sessionId: `s${n}`,
      durationSecs: 3600,
      subtitle: { url: `${s}/sub_0.vtt?t=tok${n}`, language: 'en', forced: false },
    }
  })
  const deps = {
    appId: () => (opts.appId === undefined ? 'ABCD1234' : opts.appId),
    serverUrl: () => SERVER,
    media: {
      playback,
      saveWatch: vi.fn(async () => ({ ok: true })),
      flushWatch: vi.fn(),
      watch: vi.fn(async () => opts.watch ?? []),
      stop: vi.fn(),
    },
    iptv: {
      grantLive: vi.fn(async (id: string) => ({
        url: `${SERVER}/api/iptv/stream/live/${id}/remux/index.m3u8?t=live${id}`,
        delivery: 'hls' as const,
        sessionId: `live:${id}:${USER}:uuid`,
      })),
      killSession: vi.fn(async () => undefined),
    },
    prefs: () => ({ ...DEFAULT_PLAYBACK_PREFS, ...opts.prefs }),
  }
  const boot = (user = USER) => {
    const cast = createCastController(deps)
    cast.start(user)
    return cast
  }
  return { link, device: device.__device, requests, server, deps, cast: boot(), boot, hooks: (globalThis as unknown as { __sender: SenderHooks }).__sender }
}

const tick = async (ms = 0) => {
  await vi.advanceTimersByTimeAsync(ms)
}

async function casting(w: World, title: CastTitle = FILM, startSecs = 600) {
  const connected = w.cast.connect()
  await tick(10)
  expect(await connected).toBe(true)
  const done = w.cast.play(title, startSecs)
  await tick(10)
  await done
  expect(w.cast.getSnapshot().phase).toBe('playing')
}

/** The same browser after a reload: a new page, a new controller. */
async function reload(w: World, user = USER) {
  w.link.swapSender()
  resetCastSdkForTests()
  installSenderSdk(globalThis, w.link.sender)
  w.cast = w.boot(user)
  await tick(50)
}

beforeEach(() => {
  vi.useFakeTimers()
  localStorage.clear()
  sessionStorage.clear()
  resetCastSdkForTests()
})
afterEach(() => {
  vi.useRealTimers()
  const g = globalThis as unknown as Record<string, unknown>
  delete g.chrome
  delete g.cast
  delete g.__sender
  document.head.innerHTML = ''
})

describe('when casting is not set up', () => {
  it('adds no script and offers nothing', async () => {
    const w = world({ appId: null })
    delete (globalThis as { cast?: unknown }).cast
    expect(await w.cast.prepare()).toBe(false)
    expect(await w.cast.connect()).toBe(false)
    expect(document.querySelectorAll('script')).toHaveLength(0)
    expect(w.cast.getSnapshot()).toMatchObject({ available: false, phase: 'off' })
  })

  it('with an id, asks for the SDK only when a player does, once, and again after a failure', async () => {
    const w = world()
    delete (globalThis as { cast?: unknown }).cast
    expect(document.querySelectorAll('script')).toHaveLength(0)
    const first = w.cast.prepare()
    void w.cast.prepare()
    const script = document.querySelector('script')!
    expect(script.src).toBe(CAST_SENDER_SDK_URL)
    expect(document.querySelectorAll('script')).toHaveLength(1)
    script.onerror!(new Event('error'))
    expect(await first).toBe(false)
    void w.cast.prepare()
    expect(document.querySelectorAll('script')).toHaveLength(1)
  })

  it('is available only while a device is on the network', async () => {
    const w = world()
    w.hooks.devices = false
    expect(await w.cast.prepare()).toBe(true)
    expect(w.cast.getSnapshot().available).toBe(false)
    w.hooks.setDevices(true)
    expect(w.cast.getSnapshot().available).toBe(true)
    expect(w.hooks.options).toMatchObject({ receiverApplicationId: 'ABCD1234', autoJoinPolicy: 'origin_scoped' })
  })
})

describe('casting a title', () => {
  it('mints the grant for the device, loads it at the position, and follows the device', async () => {
    const w = world()
    await casting(w)
    const [kind, id, caps, start] = w.deps.media.playback.mock.calls[0]
    expect([kind, id, start]).toEqual(['movie', 42, 600])
    // The receiver's answer, not this browser's abilities.
    expect(caps).toEqual(core.castCaps(() => true, { is_hdr_supported: false }))
    expect(w.device.media!.contentUrl).toBe(`${SERVER}/api/transcode/session/s1/index.m3u8?t=tok1`)
    expect(w.cast.getSnapshot()).toMatchObject({ device: 'Living Room TV', durationSecs: 3600, paused: false })
    await tick(5_000)
    // An HLS session starts at 0 on the device; the title does not.
    expect(w.cast.getSnapshot().positionSecs).toBeCloseTo(605, 0)

    w.cast.togglePlay()
    await tick(10)
    expect(w.device.state).toBe('PAUSED')
    expect(w.cast.getSnapshot().paused).toBe(true)
    w.cast.togglePlay()
    await tick(10)
    expect(w.device.state).toBe('PLAYING')
    w.cast.setVolume(0.8)
    w.cast.toggleMute()
    await tick(10)
    expect(w.device).toMatchObject({ volume: 0.8, muted: true })
    expect(w.cast.getSnapshot()).toMatchObject({ volume: 0.8, muted: true })
  })

  it('never puts a session, a member id or another title\u2019s token on the wire, and reports no token back', async () => {
    document.cookie = 'eex.session=secret-cookie'
    const w = world()
    await casting(w)
    await casting(w, CHANNEL, 0)
    await tick(2_000)
    const all = w.link.traffic.join('\n')
    expect(all).not.toMatch(/secret-cookie|bearer|authorization|member-one/i)
    const loads = w.link.traffic.filter((m) => m.includes('"t":"load"'))
    expect(loads).toHaveLength(2)
    expect(loads[1]).not.toContain('tok1')
    // What every sender on the network can read.
    const reported = w.link.traffic.filter((m) => m.includes('"t":"status"') || m.includes('"t":"custom"'))
    expect(reported.length).toBeGreaterThan(5)
    expect(reported.join('\n')).not.toMatch(/t=(tok|live)/)
  })

  it('saves progress every 10 s, and at the moment it stops', async () => {
    const w = world()
    await casting(w)
    await tick(25_000)
    expect(w.deps.media.saveWatch).toHaveBeenCalledTimes(2)
    expect(w.deps.media.saveWatch).toHaveBeenLastCalledWith(expect.objectContaining({ kind: 'movie', id: 42, durationSecs: 3600, completed: false }))
    await w.cast.stopCasting()
    expect(w.deps.media.saveWatch).toHaveBeenCalledTimes(3)
  })

  it('waits for local playback to free its slot before asking for a new one', async () => {
    const w = world()
    await Promise.all([w.cast.connect(), tick(10)])
    let free = () => {}
    void w.cast.play(FILM, 5, { after: new Promise<void>((done) => (free = done)) })
    await tick(100)
    expect(w.deps.media.playback).not.toHaveBeenCalled()
    free()
    await tick(10)
    expect(w.deps.media.playback).toHaveBeenCalledTimes(1)
  })

  it('a second choice made while the first is starting wins, and frees the first grant', async () => {
    const w = world()
    await Promise.all([w.cast.connect(), tick(10)])
    let first = (_: PlaybackGrant) => {}
    w.deps.media.playback.mockImplementationOnce(() => new Promise((done) => (first = done)))
    void w.cast.play(FILM, 0)
    await tick(10)
    void w.cast.play({ ...FILM, id: 43, title: 'Another' }, 0)
    await tick(10)
    first({ delivery: 'hls', url: `${SERVER}/a?t=late`, stopUrl: `${SERVER}/stop?t=late`, durationSecs: 10 })
    await tick(10)
    expect(w.device.loads.map((l) => l.media.contentId)).toEqual(['emerald:media:movie:43'])
    expect(w.deps.media.stop).toHaveBeenCalledWith(`${SERVER}/stop?t=late`)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', title: { id: 43 } })
  })

  it('closing the picker changes nothing; a failed connection says so', async () => {
    const w = world()
    w.hooks.pick = 'cancel'
    expect(await w.cast.connect()).toBe(false)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'off', error: null })
    w.hooks.pick = 'timeout'
    expect(await w.cast.connect()).toBe(false)
    expect(w.cast.getSnapshot().error).toMatch(/connect/)
  })
})

describe('seeking', () => {
  it('seeks the device where the session has the media, and starts a new one where it has not', async () => {
    const w = world()
    await casting(w)
    // 10 segments of 6 s exist: title time 600 to 660.
    await w.cast.seek(620)
    await tick(10)
    expect(w.device.time).toBeCloseTo(20, 0)
    expect(w.deps.media.playback).toHaveBeenCalledTimes(1)
    void w.cast.seek(655)
    await tick(10)
    expect(w.device.time).toBeCloseTo(55, 0)
    expect(w.deps.media.playback).toHaveBeenCalledTimes(1)

    void w.cast.seek(1800)
    await tick(10)
    expect(w.deps.media.playback).toHaveBeenLastCalledWith('movie', 42, expect.anything(), 1800, undefined)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', positionSecs: 1800 })

    void w.cast.seek(30)
    await tick(10)
    expect(w.deps.media.playback).toHaveBeenLastCalledWith('movie', 42, expect.anything(), 30, undefined)
    // The receiver stopped each session it left.
    expect(w.requests.filter((r) => r.endsWith('/stop'))).toEqual(['POST /api/transcode/session/s1/stop', 'POST /api/transcode/session/s2/stop'])
  })

  it('seeks a direct-play file anywhere', async () => {
    const w = world()
    await casting(w, { source: 'media', kind: 'video', id: 7, title: 'A clip' }, 100)
    expect(w.device.time).toBe(100)
    await w.cast.seek(3000)
    await tick(10)
    expect(w.device.time).toBeCloseTo(3000, 0)
    expect(w.cast.getSnapshot().positionSecs).toBeCloseTo(3000, 0)
    expect(w.deps.media.playback).toHaveBeenCalledTimes(1)
  })
})

describe('tracks', () => {
  it('lists the device\u2019s tracks, switches them, and keeps the choice for the next episode', async () => {
    const w = world()
    w.device.audio = [
      { trackId: 1, language: 'en', name: 'English' },
      { trackId: 2, language: 'fr', name: 'Français' },
    ]
    await casting(w, EPISODE, 0)
    expect(w.cast.getSnapshot().tracks).toMatchObject({ audio: [{ id: 1 }, { id: 2 }], activeAudio: 1, text: [{ id: core.SIDECAR_TEXT_TRACK_ID }], activeText: [] })
    await Promise.all([w.cast.selectAudio(2), tick(10)])
    expect(w.device.activeAudio).toBe(2)
    await Promise.all([w.cast.selectText(core.SIDECAR_TEXT_TRACK_ID), tick(10)])
    // Changing subtitles leaves the audio alone.
    expect(w.device).toMatchObject({ activeAudio: 2, activeText: [core.SIDECAR_TEXT_TRACK_ID] })

    void w.cast.playEpisode(EPISODES[1])
    await tick(10)
    expect(w.device).toMatchObject({ activeAudio: 2, activeText: [core.SIDECAR_TEXT_TRACK_ID] })
    expect(w.cast.getSnapshot().tracks).toMatchObject({ activeAudio: 2 })
    await Promise.all([w.cast.selectText(null), tick(10)])
    expect(w.device.activeText).toEqual([])
  })
})

describe('the end of it', () => {
  it('Stop casting frees the transcoder and hands the title back at its position', async () => {
    const w = world()
    await casting(w)
    await tick(8_000)
    void w.cast.stopCasting()
    await tick(10)
    expect(w.requests).toContain('POST /api/transcode/session/s1/stop')
    const s = w.cast.getSnapshot()
    expect(s.phase).toBe('off')
    expect(s.local!.title).toEqual(FILM)
    expect(s.local!.positionSecs).toBeCloseTo(608, 0)
    w.cast.takeLocal()
    expect(w.cast.getSnapshot().local).toBeNull()
    expect(localStorage.getItem('eex.cast')).toBeNull()
  })

  it('a device that disappears leaves a way to go on here', async () => {
    const w = world()
    await casting(w)
    await tick(4_000)
    w.device.shutdown()
    await tick(10)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'lost', device: 'Living Room TV', local: null })
    expect(w.deps.media.saveWatch).toHaveBeenCalled()
    w.cast.playHere()
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'off', local: { title: FILM } })
    expect(w.cast.getSnapshot().local!.positionSecs).toBeCloseTo(604, 0)
  })

  it('stopped with the TV remote, it stays connected and can resume there', async () => {
    const w = world()
    await casting(w)
    await tick(4_000)
    w.device.end('CANCELLED')
    await tick(10)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'idle', finished: false })
    w.cast.resume()
    await tick(10)
    expect(w.deps.media.playback).toHaveBeenLastCalledWith('movie', 42, expect.anything(), 604, undefined)
  })

  it('moves on to the next episode at its own resume point, and pauses after three unattended', async () => {
    const w = world({ watch: [{ mediaKind: 'episode', mediaId: 102, positionSecs: 77, completed: false } as WatchEntry] })
    await casting(w, EPISODE, 0)
    w.device.end('FINISHED')
    await tick(20)
    expect(w.deps.media.saveWatch).toHaveBeenCalledWith(expect.objectContaining({ id: 101, completed: true }))
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', title: { id: 102, title: 'A Show — S01E02 · Chapter 2' }, positionSecs: 77 })
    w.device.end('FINISHED')
    await tick(20)
    expect(w.cast.getSnapshot().title).toMatchObject({ id: 103 })
    w.device.end('FINISHED')
    await tick(20)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'idle', finished: true, title: { id: 103 } })
  })

  it('does not move on when autoplay is off', async () => {
    const w = world({ prefs: { autoplayNext: false } })
    await casting(w, EPISODE, 0)
    w.device.end('FINISHED')
    await tick(20)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'idle', finished: true, title: { id: 101 } })
  })
})

describe('a page reload', () => {
  it('finds the running title again, with its position, episodes and upkeep', async () => {
    const w = world()
    await casting(w, EPISODE, 300)
    await tick(12_000)
    await reload(w)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', device: 'Living Room TV', title: EPISODE, durationSecs: 3600 })
    expect(w.cast.getSnapshot().positionSecs).toBeCloseTo(312, 0)
    expect(w.cast.getSnapshot().tracks).not.toBeNull()
    expect(w.device.loads).toHaveLength(1)
    w.deps.media.saveWatch.mockClear()
    await tick(11_000)
    expect(w.deps.media.saveWatch).toHaveBeenCalledWith(expect.objectContaining({ id: 101 }))
    w.device.end('FINISHED')
    await tick(20)
    expect(w.cast.getSnapshot().title).toMatchObject({ id: 102 })
  })

  it('stores nothing that opens a stream', async () => {
    const w = world()
    await casting(w)
    expect(localStorage.getItem('eex.cast')).toContain('A Film')
    expect(JSON.stringify({ ...localStorage })).not.toMatch(/tok1|https:/)
  })

  it('forgets a cast that ended while no page was open', async () => {
    const w = world()
    await casting(w)
    sessionStorage.clear() // the SDK has no session to resume
    await reload(w)
    expect(w.cast.getSnapshot().phase).toBe('off')
    expect(localStorage.getItem('eex.cast')).not.toBeNull()
    await tick(16_000)
    expect(localStorage.getItem('eex.cast')).toBeNull()
  })

  it('lets go of another member\u2019s cast instead of saving it as theirs', async () => {
    const w = world()
    await casting(w)
    w.deps.media.saveWatch.mockClear()
    await reload(w, 'local:member-two')
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'off', title: null })
    expect(w.device.state).toBe('PLAYING')
    await tick(30_000)
    expect(w.deps.media.saveWatch).not.toHaveBeenCalled()
  })

  it('signing out leaves the TV playing and forgets it here', async () => {
    const w = world()
    await casting(w)
    w.cast.signedOut()
    await tick(10)
    expect(w.device.state).toBe('PLAYING')
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'off', local: null })
    expect(localStorage.getItem('eex.cast')).toBeNull()
  })
})

describe('when something goes wrong', () => {
  it('a refused grant says why and loads nothing', async () => {
    const w = world()
    await Promise.all([w.cast.connect(), tick(10)])
    w.deps.media.playback.mockRejectedValueOnce(new ApiError(403, 'x', 'rating_blocked'))
    void w.cast.play(FILM, 0)
    await tick(10)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'error', error: 'Your account can’t play this title.' })
    expect(w.device.loads).toHaveLength(0)
    w.cast.resume()
    await tick(10)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', error: null })
  })

  it('a refused second title leaves the first one playing and under control', async () => {
    const w = world()
    await casting(w)
    w.deps.media.playback.mockRejectedValueOnce(new ApiError(404, 'x'))
    void w.cast.play({ ...FILM, id: 43, title: 'Gone' }, 0)
    await tick(10)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', title: FILM, error: expect.stringMatching(/no longer/) })
    w.cast.togglePlay()
    await tick(10)
    expect(w.device.state).toBe('PAUSED')
    expect(w.cast.getSnapshot().error).toBeNull()
  })

  it('stops the running title when it holds the only transcoder slot', async () => {
    const w = world()
    await casting(w)
    w.deps.media.playback.mockRejectedValueOnce(new ApiError(503, 'x', 'transcoder_unavailable'))
    void w.cast.play({ ...FILM, id: 43, title: 'Next' }, 0)
    await tick(600)
    expect(w.requests).toContain('POST /api/transcode/session/s1/stop')
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', title: { id: 43 } })
  })

  it('the receiver\u2019s refusal reaches the viewer, and the grant is freed', async () => {
    const w = world()
    await Promise.all([w.cast.connect(), tick(10)])
    const good = await w.deps.media.playback('movie', 42)
    w.deps.media.playback.mockResolvedValueOnce({ ...good, url: 'https://elsewhere.example/x.m3u8?t=z' })
    void w.cast.play(FILM, 0)
    await tick(10)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'error', error: 'The Cast device refused the stream address.' })
    expect(w.deps.media.stop).toHaveBeenCalledWith(good.stopUrl)
  })

  it('an expired grant is replaced where it stopped', async () => {
    const w = world()
    await casting(w)
    await tick(5_000)
    w.server.heartbeat = 401
    await tick(5_100)
    w.server.heartbeat = 200
    await tick(100)
    expect(w.deps.media.playback).toHaveBeenLastCalledWith('movie', 42, expect.anything(), 610, false)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', error: null })
  })

  it('a stream that keeps dying gives up with a way on', async () => {
    const w = world()
    await casting(w)
    for (let i = 0; i < 3; i++) {
      w.device.end('ERROR')
      await tick(4_000)
    }
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'error', title: FILM })
    expect(w.deps.media.playback).toHaveBeenCalledTimes(3)
    w.cast.playHere()
    await tick(10)
    expect(w.cast.getSnapshot().local!.positionSecs).toBeGreaterThan(599)
  })

  it('a direct-play file the device cannot decode goes through the transcoder', async () => {
    const w = world()
    await casting(w, { source: 'media', kind: 'video', id: 7, title: 'A clip' }, 0)
    w.device.end('ERROR')
    await tick(100)
    expect(w.deps.media.playback).toHaveBeenLastCalledWith('video', 7, expect.anything(), 0, true)
    expect(w.device.media!.contentUrl).toContain('/api/transcode/')
  })
})

describe('live channels', () => {
  it('casts, changes channel (freeing the old tuner first) and gives the tuner back', async () => {
    const w = world()
    await casting(w, CHANNEL, 0)
    expect(w.device.loads[0].media).toMatchObject({ streamType: 'LIVE', contentId: 'emerald:iptv:live:9' })
    expect(w.cast.getSnapshot()).toMatchObject({ durationSecs: null })
    const order: string[] = []
    w.deps.iptv.killSession.mockImplementation(async (sid?: unknown) => void order.push(`kill ${String(sid).split(':')[1]}`))
    w.deps.iptv.grantLive.mockImplementationOnce(async (id) => {
      order.push(`grant ${id}`)
      return { url: `${SERVER}/api/iptv/stream/live/${id}/remux/index.m3u8?t=x`, delivery: 'hls', sessionId: `live:${id}:u:v` }
    })
    void w.cast.play({ ...CHANNEL, id: '10', title: 'Sports' }, 0)
    await tick(10)
    expect(order).toEqual(['kill 9', 'grant 10'])
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', title: { title: 'Sports' } })
    expect(w.deps.media.saveWatch).not.toHaveBeenCalled()
    void w.cast.stopCasting()
    await tick(10)
    expect(order.at(-1)).toBe('kill 10')
    expect(w.cast.getSnapshot().local!.title).toMatchObject({ source: 'live', id: '10' })
  })

  it('re-tunes a dropped channel with the live reconnect backoff, through a server that is briefly away', async () => {
    const w = world()
    await casting(w, CHANNEL, 0)
    w.deps.iptv.grantLive.mockRejectedValueOnce(new TypeError('network'))
    w.device.end('FINISHED')
    await tick(3_000)
    expect(w.cast.getSnapshot().phase).toBe('loading')
    await tick(6_000)
    expect(w.cast.getSnapshot()).toMatchObject({ phase: 'playing', title: CHANNEL })
    expect(w.deps.iptv.grantLive).toHaveBeenCalledTimes(3)
  })
})
