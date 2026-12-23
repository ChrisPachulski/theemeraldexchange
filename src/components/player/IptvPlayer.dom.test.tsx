// @vitest-environment jsdom
//
// Mounted-DOM tests for IptvPlayer's hls.js engine wiring. The pure handler
// (createFatalHlsErrorHandler) is unit-tested in IptvPlayer.test.tsx; this
// file mounts the real component with a mocked hls.js module and fires
// synthetic Hls.Events.ERROR events to prove the component actually ROUTES
// fatal errors into the recovery ladder — recoverMediaError → swapAudioCodec
// +recoverMediaError → destroy + visible error — bounded, with the message
// rendered where the user can see it. (The 5.1-AAC grey-box incident was
// exactly this path: a persistent MSE append rejection that needed a bounded
// escalation instead of an infinite recoverMediaError loop.)

import '@testing-library/jest-dom/vitest'
import { act, render, screen, waitFor, cleanup } from '@testing-library/react'
import { afterEach, beforeEach, beforeAll, describe, expect, it, vi } from 'vitest'
import IptvPlayer, { MAX_SUBTITLE_LOAD_ATTEMPTS, SidecarSubtitleTrack, shiftCues, subtitleRetryDelayMs } from './IptvPlayer'
import type { StreamGrant } from '../../lib/api/iptv'

// ── hls.js module mock ───────────────────────────────────────────────
// Structural stand-in for the parts IptvPlayer touches: statics
// (isSupported/Events/ErrorTypes), the engine methods the recovery ladder
// drives, and an `on` bus we can fire synthetic events through.

const { FakeHls, hlsInstances } = vi.hoisted(() => {
  type Handler = (...args: unknown[]) => void
  class FakeHls {
    static isSupported = () => true
    // Answers with a playlist of three even segments.
    static DefaultConfig = {
      loader: class {
        load(context: unknown, _config: unknown, callbacks: { onSuccess: Handler }) {
          callbacks.onSuccess({ data: '#EXTINF:1.0,\n'.repeat(3) }, {}, context)
        }
      },
    }
    static Events = {
      MANIFEST_PARSED: 'hlsManifestParsed',
      FRAG_BUFFERED: 'hlsFragBuffered',
      AUDIO_TRACKS_UPDATED: 'hlsAudioTracksUpdated',
      AUDIO_TRACK_SWITCHED: 'hlsAudioTrackSwitched',
      SUBTITLE_TRACKS_UPDATED: 'hlsSubtitleTracksUpdated',
      ERROR: 'hlsError',
    }
    static ErrorTypes = {
      NETWORK_ERROR: 'networkError',
      MEDIA_ERROR: 'mediaError',
      OTHER_ERROR: 'otherError',
    }

    audioTracks: Array<{ name?: string; lang?: string }> = []
    subtitleTracks: Array<{ name?: string; lang?: string }> = []
    audioTrack = -1
    subtitleTrack = -1
    // A parsed manifest's variants; empty until then.
    levels: unknown[] = [{}]
    latestLevelDetails: { edge: number } | null = null

    loadSource = vi.fn()
    attachMedia = vi.fn()
    startLoad = vi.fn()
    recoverMediaError = vi.fn()
    swapAudioCodec = vi.fn()
    destroy = vi.fn()

    private handlers = new Map<string, Handler[]>()
    on(event: string, handler: Handler) {
      const list = this.handlers.get(event) ?? []
      list.push(handler)
      this.handlers.set(event, list)
    }
    off(event: string, handler: Handler) {
      this.handlers.set(event, (this.handlers.get(event) ?? []).filter((h) => h !== handler))
    }
    emit(event: string, ...args: unknown[]) {
      for (const handler of this.handlers.get(event) ?? []) handler(event, ...args)
    }

    config: Record<string, unknown>
    constructor(config: Record<string, unknown> = {}) {
      this.config = config
      hlsInstances.push(this)
    }
  }
  return { FakeHls, hlsInstances: [] as InstanceType<typeof FakeHls>[] }
})

vi.mock('hls.js', () => ({ default: FakeHls }))

function hlsGrant(): StreamGrant {
  return {
    delivery: 'hls',
    url: '/api/transcode/session/abc/index.m3u8?t=tok',
    mime: 'application/vnd.apple.mpegurl',
  }
}

beforeAll(() => {
  // jsdom has no media pipeline: canPlayType must report "can't play HLS
  // natively" so the component takes the hls.js branch (like Chrome), and
  // play/pause/load must not hit jsdom's not-implemented stubs.
  Object.defineProperty(HTMLMediaElement.prototype, 'canPlayType', {
    configurable: true,
    writable: true,
    value: () => '',
  })
  Object.defineProperty(HTMLMediaElement.prototype, 'play', {
    configurable: true,
    writable: true,
    value: vi.fn(() => Promise.resolve()),
  })
  Object.defineProperty(HTMLMediaElement.prototype, 'pause', {
    configurable: true,
    writable: true,
    value: vi.fn(),
  })
  Object.defineProperty(HTMLMediaElement.prototype, 'load', {
    configurable: true,
    writable: true,
    value: vi.fn(),
  })
})

afterEach(() => {
  cleanup()
  hlsInstances.length = 0
  vi.useRealTimers()
})

/** Mount the player and wait for the async hls.js setup (dynamic import) to
 *  construct the engine. Returns the live FakeHls instance. */
async function mountHlsPlayer(vodHls = false) {
  const utils = render(<IptvPlayer grant={hlsGrant()} vodHls={vodHls} />)
  await waitFor(() => expect(hlsInstances).toHaveLength(1))
  return { ...utils, hls: hlsInstances[0] }
}

function fatalError(type: string) {
  return { fatal: true, type }
}

describe('IptvPlayer (mounted) — hls.js engine wiring', () => {
  it.each([
    { name: 'one AAC frame before video', vod: true, start: 0.023222, position: 0, want: 0.023222 },
    { name: 'a real gap', vod: true, start: 3, position: 0, want: 0 },
    { name: 'a live channel', vod: false, start: 0.023222, position: 0, want: 0 },
    { name: 'a resume position', vod: true, start: 0.023222, position: 60, want: 60 },
  ])('handles the first playable range for $name only at startup', async ({ vod, start, position, want }) => {
    const { hls } = await mountHlsPlayer(vod)
    const video = screen.getByTestId('iptv-player-video') as HTMLVideoElement
    video.currentTime = position
    let length = 0
    Object.defineProperty(video, 'buffered', {
      get: () => ({ length, start: () => start, end: () => 120 }),
    })
    hls.emit(FakeHls.Events.FRAG_BUFFERED)
    expect(video.currentTime).toBe(position)
    length = 1
    hls.emit(FakeHls.Events.FRAG_BUFFERED)
    expect(video.currentTime).toBe(want)
    // Seeking back to zero later belongs to the viewer.
    video.currentTime = 0
    hls.emit(FakeHls.Events.FRAG_BUFFERED)
    expect(video.currentTime).toBe(0)
  })

  it('loads the grant URL into hls.js and attaches the <video> element', async () => {
    const { hls } = await mountHlsPlayer()

    expect(hls.loadSource).toHaveBeenCalledWith(hlsGrant().url)
    expect(hls.attachMedia).toHaveBeenCalledWith(screen.getByTestId('iptv-player-video'))
  })

  it('destroys the engine on unmount', async () => {
    const { hls, unmount } = await mountHlsPlayer()

    unmount()

    expect(hls.destroy).toHaveBeenCalledTimes(1)
  })

  it('ignores non-fatal errors entirely', async () => {
    const { hls } = await mountHlsPlayer()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, { fatal: false, type: FakeHls.ErrorTypes.MEDIA_ERROR })
    })

    expect(hls.recoverMediaError).not.toHaveBeenCalled()
    expect(hls.destroy).not.toHaveBeenCalled()
    expect(screen.queryByText(/Playback failed/)).not.toBeInTheDocument()
  })
})

describe('IptvPlayer (mounted) — live remux start', () => {
  const remux: StreamGrant = {
    delivery: 'hls',
    url: '/api/iptv/stream/live/10/remux/index.m3u8?t=tok',
    earlyStart: true,
  }
  const early = `${remux.url}&start=1`

  async function mountLive(grant: StreamGrant, vodHls = false) {
    const { unmount } = render(<IptvPlayer grant={grant} vodHls={vodHls} />)
    await waitFor(() => expect(hlsInstances).toHaveLength(1))
    const video = screen.getByTestId('iptv-player-video') as HTMLVideoElement
    Object.defineProperty(video, 'paused', { configurable: true, value: false })
    Object.defineProperty(video, 'buffered', {
      configurable: true,
      value: { length: 1, start: () => 0, end: () => 1 },
    })
    return { hls: hlsInstances[0], video, unmount }
  }

  it('asks for the first segment, plays slightly slow, and gives the speed back', async () => {
    const { hls, video, unmount } = await mountLive(remux)
    expect(hls.loadSource).toHaveBeenCalledWith(early)
    video.dispatchEvent(new Event('playing'))
    expect(video.playbackRate).toBe(0.95)
    unmount()
    expect(video.playbackRate).toBe(1)
  })

  it('holds autoplay until the reserve is safe', async () => {
    const play = vi.mocked(HTMLMediaElement.prototype.play)
    render(<IptvPlayer grant={remux} autoPlay />)
    await waitFor(() => expect(hlsInstances).toHaveLength(1))
    const video = screen.getByTestId('iptv-player-video') as HTMLVideoElement
    await waitFor(() => expect(HTMLMediaElement.prototype.pause).toHaveBeenCalled())
    play.mockClear()
    const [hls] = hlsInstances
    hls.latestLevelDetails = { edge: 3 }
    Object.defineProperty(video, 'buffered', { value: { length: 1, start: () => 0, end: () => 3 } })
    await new Promise((done) => setTimeout(done, 150))
    expect(play).not.toHaveBeenCalled()
    const Loader = hls.config.pLoader as new (c: unknown) => { load: (...a: unknown[]) => void }
    new Loader({}).load({ type: 'level' }, {}, { onSuccess: vi.fn() })
    await waitFor(() => expect(play).toHaveBeenCalledOnce())
  })

  it('reloads the same early URL when the source never parsed', async () => {
    const { hls } = await mountLive(remux)
    vi.useFakeTimers()
    hls.levels = []
    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.NETWORK_ERROR))
      vi.advanceTimersByTime(500)
    })
    expect(hls.loadSource.mock.calls).toEqual([[early], [early]])
  })

  it.each([
    ['a VOD title', hlsGrant(), true],
    ['another HLS route', { ...hlsGrant(), earlyStart: true }, false],
    ['a live channel with early starts off', { ...remux, earlyStart: undefined }, false],
  ])('leaves %s alone', async (_name, grant, vodHls) => {
    const { hls, video } = await mountLive(grant, vodHls)
    expect(hls.loadSource).toHaveBeenCalledWith(grant.url)
    expect(hls.config).not.toHaveProperty('pLoader')
    video.dispatchEvent(new Event('playing'))
    expect(video.playbackRate).toBe(1)
  })

  it('hands a native HLS engine the plain grant URL', async () => {
    const supported = vi.spyOn(FakeHls, 'isSupported').mockReturnValue(false)
    const canPlay = vi.spyOn(HTMLMediaElement.prototype, 'canPlayType').mockReturnValue('maybe')
    render(<IptvPlayer grant={remux} />)
    const video = screen.getByTestId('iptv-player-video')
    await waitFor(() => expect(video).toHaveAttribute('src', remux.url))
    expect(hlsInstances).toHaveLength(0)
    supported.mockRestore()
    canPlay.mockRestore()
  })
})

// 2026-10-16 review item 4: LiveTab passes onEscalate inline, a new function
// every render, and it sat in the engine effect's deps: every parent re-render
// destroyed the engine and reset the <video>.
describe('IptvPlayer (mounted) — parent re-renders', () => {
  it('keeps the engine when the parent passes fresh inline callbacks', async () => {
    const grant = hlsGrant()
    const props = () => ({ onDeliveryStruggling: () => {}, onSeekableEndUpdate: () => {}, onLiveLost: () => {} })
    const { rerender } = render(<IptvPlayer grant={grant} {...props()} />)
    await waitFor(() => expect(hlsInstances).toHaveLength(1))
    rerender(<IptvPlayer grant={grant} {...props()} />)
    rerender(<IptvPlayer grant={grant} {...props()} />)
    expect(hlsInstances).toHaveLength(1)
    expect(hlsInstances[0].destroy).not.toHaveBeenCalled()
  })

  it('calls the latest callback the parent passed', () => {
    const grant: StreamGrant = { delivery: 'progressive', url: '/api/media/stream/movie/9?t=tok' }
    const first = vi.fn()
    const latest = vi.fn()
    const { rerender } = render(<IptvPlayer grant={grant} onDeliveryStruggling={first} />)
    rerender(<IptvPlayer grant={grant} onDeliveryStruggling={latest} />)
    const video = screen.getByTestId('iptv-player-video')
    Object.defineProperty(video, 'error', { configurable: true, value: { code: 3 } })
    video.dispatchEvent(new Event('error'))
    expect(first).not.toHaveBeenCalled()
    expect(latest).toHaveBeenCalledOnce()
  })
})

describe('IptvPlayer (mounted) — hls.js alternate audio', () => {
  // hls.js fills audioTracks when it selects the variant's audio group
  // (AUDIO_TRACKS_UPDATED), after MANIFEST_PARSED.
  function listTracks(hls: InstanceType<typeof FakeHls>, tracks: Array<{ name?: string; lang?: string }>) {
    hls.audioTracks = tracks
    hls.audioTrack = -1
    act(() => {
      hls.emit(FakeHls.Events.MANIFEST_PARSED)
      hls.emit(FakeHls.Events.AUDIO_TRACKS_UPDATED)
    })
  }

  it('starts on the preferred audio language and lists the renditions by language', async () => {
    render(<IptvPlayer grant={hlsGrant()} preferredAudioLanguage="es" />)
    await waitFor(() => expect(hlsInstances).toHaveLength(1))
    const hls = hlsInstances[0]
    listTracks(hls, [
      { name: 'eng', lang: 'eng' },
      { name: 'spa', lang: 'spa' },
    ])

    expect(hls.audioTrack).toBe(1)
    const select = screen.getByRole('combobox', { name: /Audio/ })
    expect(select).toHaveValue('1')
    expect(Array.from((select as HTMLSelectElement).options).map((o) => o.text)).toEqual(['English', 'Spanish'])

    // The element's own (empty, under MSE) track list must not wipe the menu.
    act(() => {
      screen.getByTestId('iptv-player-video').dispatchEvent(new Event('loadedmetadata'))
    })
    expect(screen.getByRole('combobox', { name: /Audio/ })).toHaveValue('1')

    // A later track-list refresh keeps the viewer's own pick.
    act(() => {
      hls.audioTrack = 0
      hls.emit(FakeHls.Events.AUDIO_TRACK_SWITCHED)
      hls.emit(FakeHls.Events.AUDIO_TRACKS_UPDATED)
    })
    expect(hls.audioTrack).toBe(0)
    expect(screen.getByRole('combobox', { name: /Audio/ })).toHaveValue('0')
  })

  it('leaves the engine pick alone without a preference (IPTV)', async () => {
    const { hls } = await mountHlsPlayer()
    listTracks(hls, [{ name: 'English' }, { name: 'French' }])
    expect(hls.audioTrack).toBe(-1)
  })
})

describe('IptvPlayer (mounted) — MEDIA_ERROR recovery ladder', () => {
  it('first fatal media error → recoverMediaError() only, player still alive', async () => {
    const { hls } = await mountHlsPlayer()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.MEDIA_ERROR))
    })

    expect(hls.recoverMediaError).toHaveBeenCalledTimes(1)
    expect(hls.swapAudioCodec).not.toHaveBeenCalled()
    expect(hls.destroy).not.toHaveBeenCalled()
    expect(screen.queryByText(/Playback failed/)).not.toBeInTheDocument()
  })

  it('second fatal media error inside the window → swapAudioCodec() + recoverMediaError()', async () => {
    const { hls } = await mountHlsPlayer()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.MEDIA_ERROR))
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.MEDIA_ERROR))
    })

    expect(hls.swapAudioCodec).toHaveBeenCalledTimes(1)
    expect(hls.recoverMediaError).toHaveBeenCalledTimes(2)
    expect(hls.destroy).not.toHaveBeenCalled()
    expect(screen.queryByText(/Playback failed/)).not.toBeInTheDocument()
  })

  it('third fatal media error → bounded give-up: destroy + a VISIBLE error, no recovery loop', async () => {
    const { hls } = await mountHlsPlayer()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.MEDIA_ERROR))
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.MEDIA_ERROR))
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.MEDIA_ERROR))
    })

    expect(hls.destroy).toHaveBeenCalledTimes(1)
    // The escalation is bounded: exactly two recovery attempts, then stop.
    expect(hls.recoverMediaError).toHaveBeenCalledTimes(2)
    expect(hls.swapAudioCodec).toHaveBeenCalledTimes(1)
    // The user sees a real message instead of a frozen grey box.
    expect(
      screen.getByText('Playback failed; this stream couldn’t be decoded. Close and re-open to retry.'),
    ).toBeInTheDocument()
  })

  it('fatal errors of unknown type destroy immediately with a visible message', async () => {
    const { hls } = await mountHlsPlayer()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.OTHER_ERROR))
    })

    expect(hls.destroy).toHaveBeenCalledTimes(1)
    expect(hls.recoverMediaError).not.toHaveBeenCalled()
    expect(screen.getByText('Playback failed.')).toBeInTheDocument()
  })

  it('renders a Retry affordance alongside a terminal error (not a dead-end message)', async () => {
    const { hls } = await mountHlsPlayer()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.OTHER_ERROR))
    })

    // The error surfaces as an alert with an actionable Retry button, so the
    // user can reconnect in place instead of only being able to close the modal.
    const alert = screen.getByRole('alert')
    expect(alert).toHaveTextContent('Playback failed.')
    expect(screen.getByRole('button', { name: 'Retry' })).toBeInTheDocument()
  })
})

describe('IptvPlayer (mounted) — NETWORK_ERROR retry', () => {
  it('fatal network error schedules a backed-off startLoad() instead of dying', async () => {
    const { hls } = await mountHlsPlayer()
    // Fake timers AFTER setup so the dynamic import resolved on real timers;
    // the handler grabs window.setTimeout lazily, so it picks up the fake.
    vi.useFakeTimers()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.NETWORK_ERROR))
    })
    expect(hls.startLoad).not.toHaveBeenCalled()

    act(() => {
      vi.advanceTimersByTime(500)
    })

    expect(hls.startLoad).toHaveBeenCalledTimes(1)
    expect(hls.destroy).not.toHaveBeenCalled()
    expect(screen.queryByText(/Couldn’t start playback/)).not.toBeInTheDocument()
  })

  it('a startup failure before any manifest reloads the source (startLoad has nothing to resume)', async () => {
    const { hls } = await mountHlsPlayer()
    hls.levels = []
    vi.useFakeTimers()
    hls.loadSource.mockClear()

    act(() => {
      hls.emit(FakeHls.Events.ERROR, fatalError(FakeHls.ErrorTypes.NETWORK_ERROR))
    })
    act(() => {
      vi.advanceTimersByTime(500)
    })

    expect(hls.loadSource).toHaveBeenCalledWith(hlsGrant().url)
    expect(hls.startLoad).not.toHaveBeenCalled()
  })
})

// ── Sidecar subtitle ─────────────────────────────────────────────────
//
// The .vtt can land tens of seconds after the grant and 404s until then, so
// the load retries. It is fetched here and mounted as a same-origin blob; a
// `crossorigin` attribute appearing on the <video> would reload the media.
// jsdom has no text tracks or object URLs, so those are stubbed; cue painting
// is covered in tests/e2e/subtitles.spec.ts.

const SUB = { url: 'http://api.test/subs/emb-2.vtt?t=TOK', language: 'eng', label: 'English', offsetSecs: 0 }
const VTT = 'WEBVTT\n\n00:00.000 --> 00:01.000\nhi\n'

describe('SidecarSubtitleTrack', () => {
  const fetchMock = vi.fn()
  const textTrack = { mode: 'disabled', cues: [], removeCue: vi.fn() }
  beforeEach(() => {
    vi.useFakeTimers()
    fetchMock.mockReset()
    textTrack.mode = 'disabled'
    vi.stubGlobal('fetch', fetchMock)
    URL.createObjectURL = vi.fn(() => 'blob:http://localhost/1')
    URL.revokeObjectURL = vi.fn()
    Object.defineProperty(HTMLTrackElement.prototype, 'track', { configurable: true, get: () => textTrack })
  })
  afterEach(() => {
    vi.unstubAllGlobals()
    Reflect.deleteProperty(HTMLTrackElement.prototype, 'track')
  })
  const mount = () => {
    const utils = render(
      <video>
        <SidecarSubtitleTrack subtitle={SUB} />
      </video>,
    )
    return { ...utils, track: () => utils.container.querySelector('track') }
  }
  const tick = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms))

  it('retries a 404 with backoff, then mounts the track and shows it once parsed', async () => {
    fetchMock.mockResolvedValueOnce(new Response('', { status: 404 }))
    fetchMock.mockRejectedValueOnce(new Error('offline'))
    fetchMock.mockResolvedValueOnce(new Response(VTT))
    const { track, unmount } = mount()
    await tick(0)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(track()).toBeNull()
    await tick(subtitleRetryDelayMs(0))
    expect(fetchMock).toHaveBeenCalledTimes(2)
    await tick(subtitleRetryDelayMs(1))

    expect(track()).toHaveAttribute('src', 'blob:http://localhost/1')
    expect(track()).toHaveAttribute('srclang', 'eng')
    expect(track()).toHaveAttribute('label', 'English')
    expect(textTrack.mode).toBe('hidden')
    act(() => void track()?.dispatchEvent(new Event('load')))
    expect(textTrack.mode).toBe('showing')

    await tick(60_000)
    expect(fetchMock).toHaveBeenCalledTimes(3)
    unmount()
    expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:http://localhost/1')
  })

  it('gives up after the bounded attempt budget, and stops at unmount', async () => {
    fetchMock.mockImplementation(() => Promise.resolve(new Response('', { status: 404 })))
    const first = mount()
    await tick(10 * 60_000)
    expect(fetchMock).toHaveBeenCalledTimes(MAX_SUBTITLE_LOAD_ATTEMPTS)
    first.unmount()

    const second = mount()
    await tick(0)
    const before = fetchMock.mock.calls.length
    second.unmount()
    await tick(10 * 60_000)
    expect(fetchMock).toHaveBeenCalledTimes(before)
  })

  it('swapping the subtitle leaves the <video> element and its source alone', async () => {
    fetchMock.mockImplementation(() => Promise.resolve(new Response(VTT)))
    const grant: StreamGrant = { delivery: 'progressive', url: '/api/media/stream/movie/9?t=tok' }
    const { rerender, container } = render(<IptvPlayer grant={grant} />)
    const video = screen.getByTestId('iptv-player-video')
    const load = vi.spyOn(HTMLMediaElement.prototype, 'load').mockImplementation(() => undefined)
    load.mockClear()
    for (const subtitle of [SUB, { ...SUB, url: 'http://api.test/subs/emb-3.vtt?t=TOK' }, null]) {
      rerender(<IptvPlayer grant={grant} subtitle={subtitle} />)
      await tick(0)
      expect(container.querySelectorAll('track')).toHaveLength(subtitle ? 1 : 0)
      expect(screen.getByTestId('iptv-player-video')).toBe(video)
      expect(video).not.toHaveAttribute('crossorigin')
    }
    expect(load).not.toHaveBeenCalled()
    load.mockRestore()
  })
})

describe('shiftCues', () => {
  it('moves title-time cues onto a session that starts at the resume point', () => {
    const cues = [
      { startTime: 10, endTime: 12 },
      { startTime: 58, endTime: 62 },
      { startTime: 70, endTime: 71 },
    ]
    const track = { cues, removeCue: (c: unknown) => cues.splice(cues.indexOf(c as (typeof cues)[0]), 1) }
    shiftCues(track as never, 60)
    expect(cues).toEqual([
      { startTime: 0, endTime: 2 },
      { startTime: 10, endTime: 11 },
    ])
  })
})

describe('IptvPlayer (mounted) — progressive direct play', () => {
  const progressiveGrant: StreamGrant = { delivery: 'progressive', url: '/api/media/stream/movie/9?t=tok' }

  it('escalates once the browser reports it cannot decode the file', () => {
    const onDeliveryStruggling = vi.fn()
    render(<IptvPlayer grant={progressiveGrant} onDeliveryStruggling={onDeliveryStruggling} />)
    const video = screen.getByTestId('iptv-player-video')

    // A network abort is not a decode failure: no escalation.
    Object.defineProperty(video, 'error', { configurable: true, value: { code: 2 } })
    video.dispatchEvent(new Event('error'))
    expect(onDeliveryStruggling).not.toHaveBeenCalled()

    Object.defineProperty(video, 'error', { configurable: true, value: { code: 3 } }) // MEDIA_ERR_DECODE
    video.dispatchEvent(new Event('error'))
    expect(onDeliveryStruggling).toHaveBeenCalledOnce()
  })

  it('selects the preferred audio language once the native tracks are known', () => {
    render(<IptvPlayer grant={progressiveGrant} preferredAudioLanguage="es" />)
    const video = screen.getByTestId('iptv-player-video')
    const tracks = [
      { label: 'English', language: 'en', enabled: true },
      { label: 'Español', language: 'spa', enabled: false },
    ]
    Object.defineProperty(video, 'audioTracks', {
      configurable: true,
      value: Object.assign({ length: 2 }, tracks),
    })
    act(() => {
      video.dispatchEvent(new Event('loadedmetadata'))
    })
    expect(tracks.map((t) => t.enabled)).toEqual([false, true])
  })
})
