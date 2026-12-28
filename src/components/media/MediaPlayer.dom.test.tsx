// @vitest-environment jsdom
//
// Mounted-DOM tests for the stateful MediaPlayer. The static-markup suite
// (MediaPlayer.test.tsx) pins what every UI state LOOKS like, and
// playbackSession.test.ts pins the grant/heartbeat/stop controller in
// isolation — this file mounts the real component (jsdom, per-file override
// of the node default) and proves the two are actually WIRED together:
// grant → engine render, grant failure → readable error, heartbeat 404 →
// teardown + "Play again" re-grant, unmount/pagehide → mediaApi.stop. This
// surface has four historical production incidents behind it; the lifecycle
// wiring is exactly what static markup could not cover.

import '@testing-library/jest-dom/vitest'
import { act, fireEvent, render, screen, cleanup } from '@testing-library/react'
import { StrictMode, useState, type ReactElement } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { MediaPlayer } from './MediaPlayer'
import { HEARTBEAT_INTERVAL_MS } from './playbackSession'
import { AUTO_OPENING_SUBTITLE_WAIT_CAP_MS, PICTURE_SUBTITLE_WAIT_CAP_MS } from './usePictureSubtitleWait'
import { rememberShowSubtitle, setPictureSubtitleWait, setPlaybackPrefs, showTrackMemory } from '../../lib/playbackPrefs'
import { MAX_SUBTITLE_POLLS, subtitlePollDelayMs } from '../../lib/subtitleTracks'
import type { MediaEpisode, PlaybackGrant, PlaybackSubtitleTrack } from '../../lib/api/media'

const { auth, engineMounts, playbackMock, heartbeatMock, stopMock, flushWatchMock, markersMock, chaptersMock, subtitleTracksMock, preparePictureSubtitlesMock, reportMock, engineProps } = vi.hoisted(() => ({
  auth: { isAdmin: false, user: null as { sub?: string } | null },
  engineMounts: { count: 0 },
  playbackMock: vi.fn(),
  markersMock: vi.fn(),
  chaptersMock: vi.fn(),
  subtitleTracksMock: vi.fn(),
  preparePictureSubtitlesMock: vi.fn(),
  heartbeatMock: vi.fn(),
  stopMock: vi.fn(),
  flushWatchMock: vi.fn(),
  reportMock: vi.fn(),
  engineProps: {
    current: null as null | {
      grant: { url: string; delivery: string }
      onVideoElement?: (video: HTMLVideoElement | null) => void
      onPositionUpdate?: (positionSecs: number, durationSecs: number | null) => void
      onEnded?: () => void
      onDeliveryStruggling?: () => void
      subtitle?: { url: string; label: string; offsetSecs: number } | null
      onAudioLanguage?: (language: string | null) => void
    },
  },
}))

// Module-boundary mocks: the api client (network) and the watch-progress
// hook (react-query). IptvPlayer is stubbed too — the engine wiring has its
// own mounted suite (../player/IptvPlayer.dom.test.tsx); here we only need
// the grant the player was handed plus its onPositionUpdate callback (so the
// final-flush tests can place a known position into the player's ref).
vi.mock('../../lib/api/media', () => ({
  mediaApi: {
    playback: playbackMock,
    heartbeat: heartbeatMock,
    stop: stopMock,
    flushWatch: flushWatchMock,
    markers: markersMock,
    chapters: chaptersMock,
    subtitleTracks: subtitleTracksMock,
    preparePictureSubtitles: preparePictureSubtitlesMock,
  },
}))
vi.mock('../../lib/hooks/useMediaLibrary', () => ({
  useReportWatch: () => reportMock,
}))
// No family filter on: the filtered player has its own mounted suite
// (MediaPlayer.filters.dom.test.tsx).
vi.mock('../../lib/auth', () => ({ useAuth: () => auth }))
vi.mock('../../lib/hooks/usePolicy', () => ({
  useFamilyFilters: () => null,
}))
vi.mock('../player/IptvPlayer', () => ({
  default: (props: {
    grant: { url: string; delivery: string }
    onPositionUpdate?: (positionSecs: number, durationSecs: number | null) => void
    onDeliveryStruggling?: () => void
  }) => {
    engineMounts.count += 1
    engineProps.current = props
    return (
      <div data-testid="player-engine" data-delivery={props.grant.delivery} data-url={props.grant.url} />
    )
  },
}))

function hlsGrant(overrides: Partial<PlaybackGrant> = {}): PlaybackGrant {
  return {
    delivery: 'hls',
    url: 'https://api.example/api/transcode/session/abc/index.m3u8?t=tok',
    durationSecs: 5400,
    heartbeatUrl: 'https://api.example/api/transcode/session/abc/heartbeat?t=tok',
    stopUrl: 'https://api.example/api/transcode/session/abc/stop?t=tok',
    sessionId: 'abc',
    ...overrides,
  }
}

function progressiveGrant(): PlaybackGrant {
  return {
    delivery: 'progressive',
    url: 'https://api.example/api/media/stream/movie/9?t=tok',
    durationSecs: 7200,
    heartbeatUrl: null,
    stopUrl: null,
  }
}

/** Flush the microtask queue so a resolved grant promise commits its state. */
async function flush() {
  await act(async () => {
    await Promise.resolve()
  })
}

beforeEach(() => {
  auth.isAdmin = false
  auth.user = null
  engineMounts.count = 0
  playbackMock.mockReset()
  heartbeatMock.mockReset()
  stopMock.mockReset()
  flushWatchMock.mockReset()
  markersMock.mockReset()
  markersMock.mockResolvedValue([])
  chaptersMock.mockReset()
  chaptersMock.mockResolvedValue([])
  subtitleTracksMock.mockReset()
  preparePictureSubtitlesMock.mockReset()
  reportMock.mockReset()
  engineProps.current = null
})

afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

describe('MediaPlayer (mounted) — grant flow', () => {
  it('requests a grant on mount and renders the engine with the granted URL', async () => {
    const grant = progressiveGrant()
    playbackMock.mockResolvedValue(grant)

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)

    // Pre-grant: the starting state, no engine yet.
    expect(screen.getByText('Starting playback…')).toBeInTheDocument()
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()

    await flush()

    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(playbackMock).toHaveBeenCalledWith('movie', 9, undefined, undefined, false)
    const engine = screen.getByTestId('player-engine')
    expect(engine).toHaveAttribute('data-url', grant.url)
    expect(engine).toHaveAttribute('data-delivery', 'progressive')
    expect(screen.queryByText('Starting playback…')).not.toBeInTheDocument()
  })

  it('gates a resumable title behind the prompt, then forwards the chosen offset', async () => {
    playbackMock.mockResolvedValue(hlsGrant())

    render(<MediaPlayer kind="episode" id={42} title="S01E07" startPositionSecs={300} onClose={() => {}} />)
    await flush()

    // Nothing plays until the user picks resume-or-start-over.
    expect(playbackMock).not.toHaveBeenCalled()
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Resume from 5:00' }))
    await flush()

    expect(playbackMock).toHaveBeenCalledWith('episode', 42, undefined, 300, false)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
  })

  it('start-from-beginning grants a fresh session with no offset', async () => {
    playbackMock.mockResolvedValue(hlsGrant())

    render(<MediaPlayer kind="episode" id={42} title="S01E07" startPositionSecs={300} onClose={() => {}} />)
    fireEvent.click(screen.getByRole('button', { name: 'Start from beginning' }))
    await flush()

    expect(playbackMock).toHaveBeenCalledWith('episode', 42, undefined, undefined, false)
  })

  it('autoResume skips the prompt and grants at the resume offset', async () => {
    playbackMock.mockResolvedValue(hlsGrant())

    render(<MediaPlayer kind="episode" id={42} title="S01E07" startPositionSecs={300.7} autoResume onClose={() => {}} />)
    await flush()

    expect(screen.queryByRole('group', { name: 'Resume playback' })).not.toBeInTheDocument()
    expect(playbackMock).toHaveBeenCalledWith('episode', 42, undefined, 300, false)
  })

  it('escalates once: onDeliveryStruggling re-grants with forceHls at the captured position', async () => {
    // Progressive grant first; the escalated re-grant returns HLS.
    playbackMock
      .mockResolvedValueOnce(progressiveGrant())
      .mockResolvedValueOnce(hlsGrant())

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    expect(screen.getByTestId('player-engine')).toHaveAttribute('data-delivery', 'progressive')

    // The player reports the playhead, then the escalator fires.
    act(() => {
      engineProps.current?.onPositionUpdate?.(612.7, 7200)
      engineProps.current?.onDeliveryStruggling?.()
    })
    // Mid-swap: engine torn down, starting state shown.
    expect(screen.getByText('Starting playback…')).toBeInTheDocument()
    await flush()

    expect(playbackMock).toHaveBeenCalledTimes(2)
    expect(playbackMock).toHaveBeenLastCalledWith('movie', 9, undefined, 612, true)
    expect(screen.getByTestId('player-engine')).toHaveAttribute('data-delivery', 'hls')

    // Post-escalation progress must be offset by the captured position so
    // resume points don't regress (the HLS timeline restarts at the -ss bake).
    reportMock.mockClear()
    act(() => {
      engineProps.current?.onPositionUpdate?.(10, null)
    })
    expect(reportMock).toHaveBeenCalledWith(622, 5400, false)

    // One-way and once: a second call must not re-grant again.
    act(() => {
      engineProps.current?.onDeliveryStruggling?.()
    })
    await flush()
    expect(playbackMock).toHaveBeenCalledTimes(2)
  })

  it('shows a readable error (and no engine, no retry) when the grant fails', async () => {
    playbackMock.mockRejectedValue(new Error('Media /playback/movie/9 failed (503)'))

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    expect(screen.getByText('Media /playback/movie/9 failed (503)')).toBeInTheDocument()
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()
    // A grant failure is not a reaped session — no "Play again" re-grant offer.
    expect(screen.queryByRole('button', { name: 'Play again' })).not.toBeInTheDocument()
  })
})

describe('MediaPlayer (mounted) — damaged copied HLS', () => {
  const repairButton = () => screen.queryByRole('button', { name: 'Try video conversion' })
  function mediaError(code: number, seconds: number) {
    const video = document.createElement('video')
    video.currentTime = seconds
    act(() => engineProps.current?.onVideoElement?.(video))
    Object.defineProperty(video, 'error', { value: { code } })
    fireEvent.error(video)
    return video
  }

  it('offers one conversion from the failed title time and stops if that also fails', async () => {
    const copied = hlsGrant({ startSecs: 92.7, videoCopied: true })
    playbackMock.mockResolvedValueOnce(copied).mockResolvedValueOnce(hlsGrant({ startSecs: 96 }))
    render(<MediaPlayer kind="movie" id={9} title="Film" startPositionSecs={95} autoResume onClose={() => {}} />)
    await flush()
    expect(repairButton()).toBeNull()
    const failed = mediaError(3, 3.65)
    expect(screen.getByRole('alert')).toHaveTextContent(/decode/i)
    expect(repairButton()).toHaveFocus()
    expect(stopMock).toHaveBeenCalledExactlyOnceWith(copied.stopUrl)
    expect(screen.queryByTestId('player-engine')).toBeNull()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    act(() => engineProps.current?.onVideoElement?.(null))
    fireEvent.click(screen.getByRole('button', { name: 'Try video conversion' }))
    await flush()
    // The session actually started at 92.7. Floor 92.7 + 3.65, not 95 + 3.65.
    expect(playbackMock).toHaveBeenLastCalledWith('movie', 9, undefined, 96, 'reencode')
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(screen.getByRole('dialog')).toHaveFocus()
    fireEvent.error(failed)
    expect(screen.queryByRole('alert')).toBeNull()
    mediaError(3, 3.8)
    await flush()
    expect(screen.getByRole('alert')).toHaveTextContent(/decode/i)
    expect(repairButton()).toBeNull()
    expect(playbackMock).toHaveBeenCalledTimes(2)
  })

  it.each([
    ['a network failure', hlsGrant({ videoCopied: true }), 2],
    ['a rejected format', hlsGrant({ videoCopied: true }), 4],
    ['a progressive file', { ...progressiveGrant(), videoCopied: true }, 3],
    ['an unconfirmed copy', hlsGrant(), 3],
    ['an encode', hlsGrant({ videoCopied: false }), 3],
  ] as const)('leaves %s to the existing engine', async (_reason, grant, code) => {
    playbackMock.mockResolvedValue(grant)
    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    mediaError(code, 5)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(repairButton()).toBeNull()
    expect(stopMock).not.toHaveBeenCalled()
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })

  it('does not force conversion on a later retry or the next episode', async () => {
    vi.useFakeTimers()
    playbackMock.mockResolvedValueOnce(hlsGrant({ videoCopied: true })).mockResolvedValue(hlsGrant())
    heartbeatMock.mockResolvedValue(404)
    const episode = (id: number) => <MediaPlayer kind="episode" id={id} title="Episode" onClose={() => {}} />
    const { rerender } = render(episode(1))
    await flush()
    mediaError(3, 5)
    act(() => engineProps.current?.onVideoElement?.(null))
    fireEvent.click(screen.getByRole('button', { name: 'Try video conversion' }))
    await flush()
    expect(playbackMock).toHaveBeenLastCalledWith('episode', 1, undefined, 5, 'reencode')
    await act(() => vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS))
    fireEvent.click(screen.getByRole('button', { name: 'Play again' }))
    await flush()
    expect(playbackMock).toHaveBeenLastCalledWith('episode', 1, undefined, 5, false)
    playbackMock.mockResolvedValue(hlsGrant({ videoCopied: true }))
    rerender(episode(2))
    await flush()
    expect(playbackMock).toHaveBeenLastCalledWith('episode', 2, undefined, undefined, false)
    mediaError(3, 30)
    expect(repairButton()).toBeInTheDocument()
  })

  function activeVideo(seconds: number) {
    const video = document.createElement('video')
    video.currentTime = seconds
    Object.defineProperty(video, 'textTracks', { value: Object.assign(new EventTarget(), { length: 0 }) })
    act(() => engineProps.current?.onVideoElement?.(video))
    fireEvent.playing(video)
    return video
  }
  const decodeFail = (video: HTMLVideoElement, withErrorPause = false) => {
    Object.defineProperty(video, 'error', { value: { code: 3 } })
    if (withErrorPause) fireEvent.pause(video)
    fireEvent.error(video)
  }

  it('auto-recovers once during active playback after stop settles, keeps subtitles and focus, and stops on a second error', async () => {
    const spa = (url: string): PlaybackSubtitleTrack => ({
      key: 'emb-4', url, language: 'spa', title: null, forced: false, sdh: false, source: 'embedded', shifted: false,
    })
    const copied = hlsGrant({ startSecs: 92.7, videoCopied: true, subtitles: [spa('https://api.example/subs/spa-1.vtt')] })
    let resolveStop: () => void = () => {}
    let resolveReencode: (g: PlaybackGrant) => void = () => {}
    stopMock.mockReturnValueOnce(new Promise<void>((resolve) => { resolveStop = resolve }))
    playbackMock
      .mockResolvedValueOnce(copied)
      .mockImplementationOnce(() => new Promise<PlaybackGrant>((resolve) => { resolveReencode = resolve }))
    render(<MediaPlayer kind="movie" id={9} title="Film" startPositionSecs={95} autoResume onClose={() => {}} />)
    await flush()
    const video = activeVideo(3.65)
    fireEvent.click(screen.getByRole('radio', { name: 'Spanish', hidden: true }))
    screen.getByRole('button', { name: 'Subtitles: Spanish' }).focus()
    decodeFail(video, true)
    fireEvent.error(video)
    expect(stopMock).toHaveBeenCalledExactlyOnceWith(copied.stopUrl)
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(repairButton()).toBeNull()
    expect(screen.getByRole('status')).toHaveTextContent(/video conversion/i)
    expect(screen.getByRole('dialog')).toHaveFocus()
    await act(async () => { resolveStop(); await Promise.resolve() })
    expect(playbackMock).toHaveBeenLastCalledWith('movie', 9, undefined, 96, 'reencode')
    expect(screen.getByRole('status')).toHaveTextContent(/video conversion/i)
    resolveReencode(hlsGrant({ startSecs: 96, subtitles: [spa('https://api.example/subs/spa-2.vtt')] }))
    await flush()
    expect(engineProps.current?.subtitle?.url).toBe('https://api.example/subs/spa-2.vtt')
    expect(screen.queryByRole('status')).toBeNull()
    decodeFail(activeVideo(4.2))
    expect(screen.getByRole('alert')).toHaveTextContent(/decode/i)
    expect(repairButton()).toBeNull()
    expect(playbackMock).toHaveBeenCalledTimes(2)
  })

  it('keeps manual conversion when intentionally paused, hidden, or reviewing', async () => {
    playbackMock.mockResolvedValue(hlsGrant({ videoCopied: true }))
    const paused = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    const v1 = activeVideo(5)
    fireEvent.pause(v1)
    decodeFail(v1)
    expect(repairButton()).toBeInTheDocument()
    paused.unmount()

    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' })
    try {
      const hidden = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
      await flush()
      decodeFail(activeVideo(5))
      expect(repairButton()).toBeInTheDocument()
      hidden.unmount()
    } finally {
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' })
    }

    render(<MediaPlayer kind="movie" id={9} title="Film" reviewBar={<div>Review</div>} onClose={() => {}} />)
    await flush()
    decodeFail(activeVideo(5))
    expect(repairButton()).toBeInTheDocument()
    expect(playbackMock).toHaveBeenCalledTimes(3)
  })

  it('skips stale conversion grants after episode swap, unmount, or session loss', async () => {
    vi.useFakeTimers()
    const setTimeoutSpy = vi.spyOn(globalThis, 'setTimeout')
    const clearTimeoutSpy = vi.spyOn(globalThis, 'clearTimeout')
    const repairTimer = () => {
      const idx = setTimeoutSpy.mock.calls.findIndex(([, ms]) => ms === 3_000)
      return idx >= 0 ? setTimeoutSpy.mock.results[idx]?.value : undefined
    }
    try {
      let resolveStop1: () => void = () => {}
      let resolveStop2: () => void = () => {}
      stopMock
        .mockReturnValueOnce(new Promise<void>((resolve) => { resolveStop1 = resolve }))
        .mockReturnValueOnce(new Promise<void>((resolve) => { resolveStop2 = resolve }))
      playbackMock
        .mockResolvedValueOnce(hlsGrant({ videoCopied: true, stopUrl: 'https://api.example/stop/1' }))
        .mockResolvedValueOnce(hlsGrant({ videoCopied: true, stopUrl: 'https://api.example/stop/2' }))
      const ep = (id: number) => <MediaPlayer kind="episode" id={id} title={`Ep ${id}`} onClose={() => {}} />
      const { rerender, unmount } = render(ep(1))
      await flush()
      const v1 = activeVideo(5)
      setTimeoutSpy.mockClear()
      clearTimeoutSpy.mockClear()
      decodeFail(v1)
      const firstTimer = repairTimer()
      expect(firstTimer).toBeDefined()
      rerender(ep(2))
      expect(clearTimeoutSpy).toHaveBeenCalledWith(firstTimer)
      await flush()
      await act(() => vi.advanceTimersByTimeAsync(3_000))
      await act(async () => { resolveStop1(); await Promise.resolve() })
      expect(playbackMock).toHaveBeenLastCalledWith('episode', 2, undefined, undefined, false)
      expect(repairButton()).toBeNull()

      const v2 = activeVideo(6)
      setTimeoutSpy.mockClear()
      clearTimeoutSpy.mockClear()
      decodeFail(v2)
      const secondTimer = repairTimer()
      expect(secondTimer).toBeDefined()
      unmount()
      expect(clearTimeoutSpy).toHaveBeenCalledWith(secondTimer)
      await act(() => vi.advanceTimersByTimeAsync(3_000))
      await act(async () => { resolveStop2(); await Promise.resolve() })
      expect(playbackMock).toHaveBeenCalledTimes(2)

      heartbeatMock.mockResolvedValue(404)
      playbackMock.mockResolvedValueOnce(hlsGrant({ videoCopied: true }))
      render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
      await flush()
      const v3 = activeVideo(7)
      await act(() => vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS))
      decodeFail(v3)
      expect(playbackMock).toHaveBeenCalledTimes(3)
    } finally {
      setTimeoutSpy.mockRestore()
      clearTimeoutSpy.mockRestore()
    }
  })

  it('falls back to manual conversion if stop stalls for 3 seconds and ignores late stop settlement', async () => {
    vi.useFakeTimers()
    let resolveStop: () => void = () => {}
    stopMock.mockReturnValueOnce(new Promise<void>((resolve) => { resolveStop = resolve }))
    playbackMock
      .mockResolvedValueOnce(hlsGrant({ startSecs: 10, videoCopied: true }))
      .mockResolvedValueOnce(hlsGrant({ startSecs: 15 }))
    render(<MediaPlayer kind="movie" id={9} title="Film" startPositionSecs={12} autoResume onClose={() => {}} />)
    await flush()
    decodeFail(activeVideo(5.4))
    expect(screen.getByRole('status')).toHaveTextContent(/video conversion/i)
    await act(() => vi.advanceTimersByTimeAsync(2_999))
    expect(repairButton()).toBeNull()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    await act(() => vi.advanceTimersByTimeAsync(1))
    expect(screen.getByRole('alert')).toHaveTextContent(/too long to stop/i)
    expect(repairButton()).toHaveFocus()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    await act(async () => { resolveStop(); await Promise.resolve() })
    expect(playbackMock).toHaveBeenCalledTimes(1)
    fireEvent.click(screen.getByRole('button', { name: 'Try video conversion' }))
    await flush()
    expect(playbackMock).toHaveBeenCalledTimes(2)
    expect(playbackMock).toHaveBeenLastCalledWith('movie', 9, undefined, 15, 'reencode')
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
  })
})

describe('MediaPlayer (mounted) — heartbeat 404 (reaped transcode session)', () => {
  it('tears the player down, shows the session-lost error, and stops heartbeating', async () => {
    vi.useFakeTimers()
    playbackMock.mockResolvedValue(hlsGrant())
    heartbeatMock.mockResolvedValue(404)

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()

    // First heartbeat answers 404 → the transcoder reaped the session.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS)
    })

    expect(heartbeatMock).toHaveBeenCalledTimes(1)
    expect(heartbeatMock).toHaveBeenCalledWith(hlsGrant().heartbeatUrl)
    // The stream is a corpse: engine gone, re-grant-able error in its place.
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()
    expect(screen.getByText(/Playback session expired/)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Play again' })).toBeInTheDocument()

    // Heartbeats stopped — no more beats against the dead session.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS * 3)
    })
    expect(heartbeatMock).toHaveBeenCalledTimes(1)
    // The stop URL points at the same dead session — it must NOT be POSTed.
    expect(stopMock).not.toHaveBeenCalled()
  })

  it('"Play again" runs the grant flow again and restores the engine', async () => {
    vi.useFakeTimers()
    playbackMock.mockResolvedValue(hlsGrant())
    heartbeatMock.mockResolvedValue(404)

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    await act(async () => {
      await vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS)
    })
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()

    // Re-grant: a fresh session this time, with healthy heartbeats.
    playbackMock.mockResolvedValue(hlsGrant({ sessionId: 'def' }))
    heartbeatMock.mockResolvedValue(200)
    fireEvent.click(screen.getByRole('button', { name: 'Play again' }))
    await flush()

    expect(playbackMock).toHaveBeenCalledTimes(2)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(screen.queryByText(/Playback session expired/)).not.toBeInTheDocument()
  })

  it('keeps beating through a transient blip (non-404 / network failure)', async () => {
    vi.useFakeTimers()
    playbackMock.mockResolvedValue(hlsGrant())
    // A 503 and a network failure (undefined) are NOT a reaped session.
    heartbeatMock.mockResolvedValueOnce(503).mockResolvedValueOnce(undefined)

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    await act(async () => {
      await vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS * 2)
    })

    expect(heartbeatMock).toHaveBeenCalledTimes(2)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(screen.queryByText(/Playback session expired/)).not.toBeInTheDocument()
  })
})

describe('MediaPlayer (mounted) — stop lifecycle', () => {
  it('frees the transcoder slot on unmount (mediaApi.stop with the grant stopUrl)', async () => {
    const grant = hlsGrant()
    playbackMock.mockResolvedValue(grant)
    heartbeatMock.mockResolvedValue(200)

    const { unmount } = render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    expect(stopMock).not.toHaveBeenCalled()

    unmount()

    expect(stopMock).toHaveBeenCalledTimes(1)
    expect(stopMock).toHaveBeenCalledWith(grant.stopUrl)
  })

  it('frees the transcoder slot on pagehide (hard tab close skips React cleanup)', async () => {
    const grant = hlsGrant()
    playbackMock.mockResolvedValue(grant)
    heartbeatMock.mockResolvedValue(200)

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    fireEvent(window, new Event('pagehide'))

    expect(stopMock).toHaveBeenCalledTimes(1)
    expect(stopMock).toHaveBeenCalledWith(grant.stopUrl)
  })

  it('pagehide flushes the final watch position via keepalive before stopping the session', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    // Drive a position through the engine so the player's latest-position
    // ref holds a real resume point (progressive: absolute = reported).
    act(() => engineProps.current?.onPositionUpdate?.(540, 7200))

    fireEvent(window, new Event('pagehide'))

    expect(flushWatchMock).toHaveBeenCalledTimes(1)
    expect(flushWatchMock).toHaveBeenCalledWith({
      kind: 'movie',
      id: 9,
      positionSecs: 540,
      durationSecs: 7200,
      completed: false,
    })
  })

  it('numbers successive keepalive saves for the granted playback', async () => {
    playbackMock.mockResolvedValue({ ...progressiveGrant(), watchEpoch: 86 })
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    act(() => engineProps.current?.onPositionUpdate?.(500, 7200))
    fireEvent(window, new Event('pagehide'))
    fireEvent(window, new Event('pagehide'))
    expect(flushWatchMock.mock.calls.map(([entry]) => entry.order)).toEqual([
      { epoch: 86, sequence: 1 }, { epoch: 86, sequence: 2 },
    ])
  })

  it('closing the resume prompt cannot overwrite a newer watch row', async () => {
    const { unmount } = render(<MediaPlayer kind="movie" id={9} title="300" startPositionSecs={300} onClose={() => {}} />)
    await flush()
    fireEvent(window, new Event('pagehide'))
    unmount()
    expect(flushWatchMock).not.toHaveBeenCalled()
    expect(reportMock).not.toHaveBeenCalled()
  })

  it('an explicit end survives a stale last sample, pagehide and unmount', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    const { unmount } = render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    act(() => engineProps.current?.onPositionUpdate?.(4000, 7200))
    act(() => engineProps.current?.onEnded?.())
    fireEvent(window, new Event('pagehide'))
    unmount()
    expect(flushWatchMock).toHaveBeenCalledWith(expect.objectContaining({ completed: true }))
    expect(reportMock).toHaveBeenLastCalledWith(4000, 7200, true, true)
  })

  it('pagehide and unmount preserve a 95% crossing before the 30-second tail', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())

    const { unmount } = render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    act(() => engineProps.current?.onPositionUpdate?.(6900, 7200))
    fireEvent(window, new Event('pagehide'))

    unmount()
    expect(reportMock).toHaveBeenLastCalledWith(6900, 7200, true, true)
    expect(flushWatchMock).toHaveBeenCalledWith(
      expect.objectContaining({ completed: true }),
    )
  })

  it('pagehide does not flush when nothing has played yet (position 0)', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    fireEvent(window, new Event('pagehide'))

    expect(flushWatchMock).not.toHaveBeenCalled()
  })

  it('visibilitychange→hidden flushes progress but does NOT stop the session', async () => {
    const grant = hlsGrant()
    playbackMock.mockResolvedValue(grant)
    heartbeatMock.mockResolvedValue(200)

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    // HLS: the engine reports relative position; with no -ss baked here the
    // absolute position equals the reported one. The exact value matters less
    // than the contract: flush yes, stop no.
    act(() => engineProps.current?.onPositionUpdate?.(120, null))

    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => 'hidden',
    })
    fireEvent(document, new Event('visibilitychange'))

    expect(flushWatchMock).toHaveBeenCalledTimes(1)
    expect(stopMock).not.toHaveBeenCalled()

    // restore for other tests
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => 'visible',
    })
  })

  it('stops a grant that resolves after close instead of leaking the slot', async () => {
    const grant = hlsGrant()
    let resolveGrant: (g: PlaybackGrant) => void = () => {}
    playbackMock.mockReturnValue(
      new Promise<PlaybackGrant>((resolve) => {
        resolveGrant = resolve
      }),
    )

    const { unmount } = render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    unmount()
    resolveGrant(grant)
    await flush()

    // The session it just claimed is freed immediately (not left to the reaper).
    expect(stopMock).toHaveBeenCalledTimes(1)
    expect(stopMock).toHaveBeenCalledWith(grant.stopUrl)
  })
})

describe('MediaPlayer (mounted) — retry resumes where playback stopped', () => {
  it('"Play again" after a reaped session re-grants at the last position', async () => {
    vi.useFakeTimers()
    playbackMock.mockResolvedValue(hlsGrant())
    heartbeatMock.mockResolvedValue(404)

    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    act(() => engineProps.current?.onPositionUpdate?.(300.6, null))
    await act(async () => {
      await vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS)
    })

    heartbeatMock.mockResolvedValue(200)
    fireEvent.click(screen.getByRole('button', { name: 'Play again' }))
    await flush()

    expect(playbackMock).toHaveBeenLastCalledWith('movie', 9, undefined, 300, false)
  })

  it('fetches the title\'s Skip Intro / Credits markers once', async () => {
    playbackMock.mockResolvedValue(hlsGrant())
    render(<MediaPlayer kind="episode" id={42} title="S01E07" onClose={() => {}} />)
    await flush()
    expect(markersMock).toHaveBeenCalledExactlyOnceWith('episode', 42)
  })

  it('a Quality change mid-play re-grants at the current position', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    act(() => engineProps.current?.onPositionUpdate?.(1234.5, 7200))
    expect(playbackMock).toHaveBeenCalledTimes(1)

    act(() => setPlaybackPrefs({ maxBitrate: 4_000_000 }))
    await flush()
    expect(playbackMock).toHaveBeenCalledTimes(2)
    expect(playbackMock).toHaveBeenLastCalledWith('movie', 9, undefined, 1234, false)
    localStorage.clear()
  })

  it('fetches the title\'s chapters once', async () => {
    playbackMock.mockResolvedValue(hlsGrant())
    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    expect(chaptersMock).toHaveBeenCalledExactlyOnceWith('movie', 9)
  })
})

describe('MediaPlayer (mounted) — binge flow', () => {
  const ep = (id: number, episode: number): MediaEpisode => ({
    id,
    showId: 5,
    season: 1,
    episode,
    title: `Episode ${episode}`,
    airDate: null,
    fileId: id,
  })
  const episodes = [ep(1, 1), ep(2, 2), ep(3, 3), ep(4, 4)]
  // HLS grant of a 1500 s episode, keyed by episode so stops are attributable.
  const grantFor = (id: number) =>
    hlsGrant({ durationSecs: 1500, stopUrl: `https://api.example/stop/${id}`, heartbeatUrl: null })

  function Harness({ onPlayEpisode }: { onPlayEpisode: (e: MediaEpisode) => void }) {
    const [id, setId] = useState(1)
    return (
      <MediaPlayer
        kind="episode"
        id={id}
        title={`Ep ${id}`}
        episodes={episodes}
        onPlayEpisode={(e) => {
          onPlayEpisode(e)
          setId(e.id)
        }}
        onClose={() => {}}
      />
    )
  }

  beforeEach(() => {
    playbackMock.mockImplementation((_kind: string, id: number) => Promise.resolve(grantFor(id)))
  })

  it('arms Up Next in the last 30 s and swaps the next episode in place on Play now', async () => {
    const onPlayEpisode = vi.fn()
    render(<Harness onPlayEpisode={onPlayEpisode} />)
    await flush()
    const dialog = screen.getByRole('dialog')

    act(() => engineProps.current?.onPositionUpdate?.(1400, null))
    expect(screen.queryByRole('group', { name: 'Up next' })).not.toBeInTheDocument()
    act(() => engineProps.current?.onPositionUpdate?.(1475, null))
    expect(screen.getByRole('group', { name: 'Up next' })).toHaveTextContent('S01E02 · Episode 2')

    const playNow = screen.getByRole('button', { name: 'Play now' })
    playNow.focus()
    fireEvent.click(playNow)
    await flush()

    expect(onPlayEpisode).toHaveBeenCalledExactlyOnceWith(episodes[1])
    // Same modal node (fullscreen survives), outgoing session stopped and
    // flushed as completed, fresh grant for the new episode.
    expect(screen.getByRole('dialog')).toBe(dialog)
    expect(stopMock).toHaveBeenCalledWith('https://api.example/stop/1')
    expect(reportMock).toHaveBeenCalledWith(1475, 1500, true, true)
    expect(playbackMock).toHaveBeenLastCalledWith('episode', 2, undefined, undefined, false)
    expect(screen.queryByRole('group', { name: 'Up next' })).not.toBeInTheDocument()
    // The clicked button is gone; focus stays inside the dialog.
    expect(document.activeElement).toBe(dialog)
  })

  it('"Watch credits" dismisses the card for this episode', async () => {
    render(<Harness onPlayEpisode={vi.fn()} />)
    await flush()
    act(() => engineProps.current?.onPositionUpdate?.(1475, null))
    fireEvent.click(screen.getByRole('button', { name: 'Watch credits' }))
    act(() => engineProps.current?.onPositionUpdate?.(1480, null))
    expect(screen.queryByRole('group', { name: 'Up next' })).not.toBeInTheDocument()
  })

  it('a seek back out of the last 30 s cancels the armed countdown', async () => {
    vi.useFakeTimers()
    const onPlayEpisode = vi.fn()
    render(<Harness onPlayEpisode={onPlayEpisode} />)
    await flush()

    act(() => engineProps.current?.onPositionUpdate?.(1475, null))
    expect(screen.getByRole('group', { name: 'Up next' })).toBeInTheDocument()
    act(() => engineProps.current?.onPositionUpdate?.(100, null))
    expect(screen.queryByRole('group', { name: 'Up next' })).not.toBeInTheDocument()
    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000)
    })
    expect(onPlayEpisode).not.toHaveBeenCalled()
  })

  it('auto-advances on countdown, then gates the third unattended advance', async () => {
    vi.useFakeTimers()
    const onPlayEpisode = vi.fn()
    render(<Harness onPlayEpisode={onPlayEpisode} />)
    await flush()

    for (const expected of [episodes[1], episodes[2]]) {
      act(() => engineProps.current?.onPositionUpdate?.(1475, null))
      await act(async () => {
        await vi.advanceTimersByTimeAsync(12_000)
      })
      expect(onPlayEpisode).toHaveBeenLastCalledWith(expected)
      await flush()
    }

    act(() => engineProps.current?.onPositionUpdate?.(1475, null))
    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000)
    })
    expect(onPlayEpisode).toHaveBeenCalledTimes(2)
    expect(screen.getByRole('group', { name: 'Still watching?' })).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Keep watching' }))
    expect(onPlayEpisode).toHaveBeenLastCalledWith(episodes[3])
  })
})

// ── Subtitles ────────────────────────────────────────────────────────
//
// The engine stub shows which track the player was handed (`subtitle`); the
// menu itself is covered in MediaControls.dom.test.tsx.
describe('MediaPlayer (mounted) — subtitles', () => {
  const LIST_URL = 'https://api.example/subtitles?t=tok'
  const track = (key: string, over: Partial<PlaybackSubtitleTrack> = {}): PlaybackSubtitleTrack => ({
    key,
    url: `https://api.example/subs/${key}.vtt?t=tok`,
    language: 'eng',
    title: null,
    forced: false,
    sdh: false,
    source: 'embedded',
    shifted: false,
    ...over,
  })
  const EN = track('emb-2')
  const SDH = track('emb-3', { sdh: true })
  const ES = track('emb-4', { language: 'spa' })
  const ep = (id: number): MediaEpisode => ({
    id, showId: 5, season: 1, episode: id, title: null, airDate: null, fileId: id,
  })
  const shown = () => engineProps.current?.subtitle?.url ?? null
  const mount = (props: { id?: number; startPositionSecs?: number } = {}) =>
    render(
      <MediaPlayer
        kind="episode"
        id={props.id ?? 1}
        title="S"
        episodes={[ep(1), ep(2)]}
        onPlayEpisode={() => {}}
        startPositionSecs={props.startPositionSecs}
        autoResume
        onClose={() => {}}
      />,
    )
  const tick = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms))
  /** The engine stub renders no <video>; hand the player one, as it would. */
  const attachVideo = (ownTracks: Array<Partial<TextTrack>> = []) => {
    const props = engineProps.current as unknown as { onVideoElement: (v: HTMLVideoElement) => void }
    const video = document.createElement('video')
    const list = Object.assign(new EventTarget(), { length: ownTracks.length }, ownTracks)
    Object.defineProperty(video, 'textTracks', { value: list })
    act(() => props.onVideoElement(video))
    return list as unknown as EventTarget
  }
  const radio = (name: string) => screen.getByRole('radio', { name, hidden: true })

  beforeEach(() => {
    vi.useFakeTimers()
    localStorage.clear()
  })
  afterEach(() => localStorage.clear())

  it('falls back to the single legacy track when the list is absent or empty', async () => {
    setPlaybackPrefs({ subtitleMode: 'always' })
    const subtitle = { url: 'https://api.example/subtitles.vtt?t=tok', language: 'eng', forced: false }
    for (const subtitles of [undefined, []]) {
      playbackMock.mockResolvedValue(hlsGrant({ subtitle, subtitles }))
      const { unmount } = mount()
      await tick(0)
      expect(shown()).toBe(subtitle.url)
      unmount()
    }
    playbackMock.mockResolvedValue(hlsGrant({ subtitle, subtitles: [EN] }))
    mount()
    await tick(0)
    expect(shown()).toBe(EN.url)
    expect(subtitleTracksMock).not.toHaveBeenCalled()
  })

  it('picks from the menu, remembers the variant for the show, and keeps it across a re-grant', async () => {
    playbackMock.mockResolvedValue({ ...progressiveGrant(), subtitles: [EN, SDH, ES] })
    mount()
    await tick(0)
    expect(shown()).toBeNull()
    attachVideo()
    fireEvent.click(radio('English · SDH'))
    expect(shown()).toBe(SDH.url)
    expect(showTrackMemory(5)).toEqual({ subtitleLanguage: 'eng', subtitleSdh: true })
    // The engine keeps its grant object: a new one would rebuild it.
    const grantBefore = engineProps.current?.grant
    fireEvent.click(radio('Spanish'))
    expect(engineProps.current?.grant).toBe(grantBefore)

    // The stall escalation re-grants; that session names its tracks anew.
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [track('x-1'), track('x-2', { language: 'spa' })] }))
    act(() => engineProps.current?.onDeliveryStruggling?.())
    await tick(0)
    expect(shown()).toBe('https://api.example/subs/x-2.vtt?t=tok')

    fireEvent.click(radio('Off'))
    expect(shown()).toBeNull()
    expect(showTrackMemory(5)).toEqual({ subtitleOff: true })
  })

  it('asks for late tracks until the list is complete, without disturbing the engine', async () => {
    setPlaybackPrefs({ subtitleMode: 'always' })
    heartbeatMock.mockResolvedValue(204)
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: true })
      .mockResolvedValueOnce({ tracks: [], pending: false, failed: true })
      .mockResolvedValueOnce({ tracks: [track('gen-1', { source: 'generated' })], pending: true })
      .mockResolvedValue({ tracks: [track('gen-1', { source: 'generated', url: 'https://api.example/new' }), EN], pending: false })
    mount()
    await tick(0)
    attachVideo()
    const grantBefore = engineProps.current?.grant
    await tick(0)
    expect(screen.getByRole('button', { name: 'Subtitles: Off' })).toBeInTheDocument()
    await tick(1000)
    await tick(2000)
    // A known track keeps its URL, so the one on screen would not reload.
    expect(shown()).toBe('https://api.example/subs/gen-1.vtt?t=tok')
    expect(radio('English Auto-generated')).toBeChecked()
    await tick(4000)
    // A person's track arrived and the viewer had not chosen: take it.
    expect(shown()).toBe(EN.url)
    expect(engineProps.current?.grant).toBe(grantBefore)
    expect(playbackMock).toHaveBeenCalledTimes(1)
    await tick(600_000)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(4)
  })

  it('explains unprepared picture subtitles without claiming a job is running', async () => {
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: false })
    mount()
    await tick(0)
    attachVideo()
    await tick(0)
    expect(screen.getByRole('button', { name: 'Subtitles: Off' })).toBeInTheDocument()
    expect(screen.getByText(/picture subtitles/i)).toBeInTheDocument()
    expect(screen.queryByText(/Preparing more subtitles/)).not.toBeInTheDocument()
  })

  it('removes the picture subtitle notice when the prepared track is available', async () => {
    playbackMock.mockResolvedValue(hlsGrant({
      subtitles: [track('ocr-1', { source: 'ocr' })], pictureSubtitleCount: 1,
    }))
    mount()
    await tick(0)
    attachVideo()
    expect(screen.queryByText(/picture subtitles/i)).not.toBeInTheDocument()
  })

  it('hides the subtitle button when the settled list is genuinely empty and no pictures are missing', async () => {
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: false })
    mount()
    await tick(0)
    attachVideo()
    await tick(0)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(1)
    expect(screen.queryByRole('button', { name: /^Subtitles/ })).toBeNull()
  })

  it('keeps an accessible retry state after bounded failures, deduplicates clicks, and applies a late forced track without re-granting', async () => {
    heartbeatMock.mockResolvedValue(200)
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockRejectedValue(new Error('network down'))
    mount()
    await tick(0)
    attachVideo()
    const grantBefore = engineProps.current?.grant

    await tick(15_000)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(5)
    expect(screen.getByRole('button', { name: 'Subtitles: Off' })).toBeInTheDocument()
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent('Subtitles are temporarily unavailable.')

    const forced = track('ocr-2', { source: 'ocr', forced: true })
    let resolveRetry: (v: { tracks: PlaybackSubtitleTrack[]; pending: boolean }) => void = () => undefined
    subtitleTracksMock.mockImplementationOnce(
      () => new Promise((resolve) => { resolveRetry = resolve }),
    )

    const retryBtn = screen.getByRole('button', { name: 'Retry', hidden: true })
    fireEvent.click(retryBtn)
    fireEvent.click(screen.getByRole('button', { name: 'Checking…', hidden: true }))
    await tick(0)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(6)

    resolveRetry({ tracks: [EN, forced], pending: false })
    await tick(0)
    expect(shown()).toBe(forced.url)
    expect(screen.getByRole('button', { name: 'Subtitles: English · Forced' })).toBeInTheDocument()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(engineProps.current?.grant).toBe(grantBefore)
    expect(screen.queryByRole('button', { name: /Retry|Check again|Checking/, hidden: true })).toBeNull()
  })

  it('keeps existing tracks and explicit Off across poll exhaustion and retry', async () => {
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], subtitlesUrl: LIST_URL, heartbeatUrl: null }))
    subtitleTracksMock.mockResolvedValue({ tracks: [ES], pending: true })
    mount()
    await tick(0)
    attachVideo()
    await tick(0)
    expect(radio('Spanish')).toBeInTheDocument()

    // Pick another track first so switching to Off fires onChange and records explicit Off.
    fireEvent.click(radio('Spanish'))
    expect(shown()).toBe(ES.url)
    expect(screen.getByRole('button', { name: 'Subtitles: Spanish' })).toBeInTheDocument()
    fireEvent.click(radio('Off'))
    expect(shown()).toBeNull()
    expect(showTrackMemory(5)).toEqual({ subtitleOff: true })

    const pollBudgetMs = Array.from({ length: MAX_SUBTITLE_POLLS }, (_, i) => subtitlePollDelayMs(i)).reduce(
      (sum, ms) => sum + ms,
      0,
    )
    await tick(pollBudgetMs)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(MAX_SUBTITLE_POLLS)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(
      'Subtitles are still preparing. Check again in a moment.',
    )
    expect(radio('Spanish')).toBeInTheDocument()

    const forced = track('ocr-2', { source: 'ocr', forced: true })
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [EN, forced], pending: false })
    fireEvent.click(screen.getByRole('button', { name: 'Check again', hidden: true }))
    await tick(0)

    expect(radio('Spanish')).toBeInTheDocument()
    expect(radio('English')).toBeInTheDocument()
    expect(radio('English · Forced Read from images')).toBeInTheDocument()
    expect(radio('Off')).toBeChecked()
    expect(screen.getByRole('button', { name: 'Subtitles: Off' })).toBeInTheDocument()
    expect(shown()).toBeNull()
    expect(showTrackMemory(5)).toEqual({ subtitleOff: true })
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })

  it('preserves a viewer-selected track and its URL across failures and user retry', async () => {
    setPlaybackPrefs({ subtitleMode: 'always' })
    heartbeatMock.mockResolvedValue(200)
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [ES], pending: true })
      .mockResolvedValue({ tracks: [], pending: false, failed: true })
    mount()
    await tick(0)
    attachVideo()
    await tick(0)
    fireEvent.click(radio('Spanish'))
    expect(shown()).toBe(ES.url)
    expect(screen.getByRole('button', { name: 'Subtitles: Spanish' })).toBeInTheDocument()

    await tick(31_000)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent('Subtitles are temporarily unavailable.')
    expect(shown()).toBe(ES.url)

    subtitleTracksMock.mockResolvedValueOnce({
      tracks: [track(ES.key, { language: 'spa', url: 'https://api.example/subs/reissued.vtt' }), EN],
      pending: false,
    })
    fireEvent.click(screen.getByRole('button', { name: 'Retry', hidden: true }))
    await tick(0)

    expect(radio('English')).not.toBeChecked()
    expect(radio('Spanish')).toBeChecked()
    expect(screen.getByRole('button', { name: 'Subtitles: Spanish' })).toBeInTheDocument()
    expect(showTrackMemory(5)).toEqual({ subtitleLanguage: 'spa' })
    // Original track object/URL stays intact so cues do not reload.
    expect(shown()).toBe(ES.url)
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })

  it('lets the viewer recheck unprepared picture tracks only when subtitlesUrl is valid', async () => {
    const ocrTrack = track('ocr-1', { source: 'ocr' })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [ocrTrack], pending: false })
    const { unmount } = mount()
    await tick(0)
    attachVideo()
    await tick(0)

    const checkAgain = screen.getByRole('button', { name: 'Check again', hidden: true })
    fireEvent.click(checkAgain)
    await tick(0)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(2)
    expect(radio('English Read from images')).toBeInTheDocument()
    expect(screen.queryByText(/picture subtitles/i)).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Check again', hidden: true })).toBeNull()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    unmount()

    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: null }))
    mount()
    await tick(0)
    attachVideo()
    expect(screen.getByText(/picture subtitles/i)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Check again', hidden: true })).toBeNull()
  })

  it('aborts an in-flight retry and ignores its late result on title switch', async () => {
    const listUrl1 = 'https://api.example/subtitles/1?t=tok'
    const listUrl2 = 'https://api.example/subtitles/2?t=tok'
    heartbeatMock.mockResolvedValue(200)
    playbackMock
      .mockResolvedValueOnce(hlsGrant({ subtitles: [], subtitlesUrl: listUrl1 }))
      .mockResolvedValueOnce(hlsGrant({ subtitles: [ES], subtitlesUrl: listUrl2 }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: false, failed: true })

    const { rerender } = render(
      <MediaPlayer kind="episode" id={1} title="E1" episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    await tick(0)
    attachVideo()
    await tick(15_000)

    let resolveStale: (v: { tracks: PlaybackSubtitleTrack[]; pending: boolean }) => void = () => undefined
    let retrySignal: AbortSignal | undefined
    subtitleTracksMock.mockImplementationOnce((_url: string, opts?: { signal?: AbortSignal }) => {
      retrySignal = opts?.signal
      return new Promise((resolve) => { resolveStale = resolve })
    })
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [ES], pending: false })

    fireEvent.click(screen.getByRole('button', { name: 'Retry', hidden: true }))
    await tick(0)
    expect(retrySignal?.aborted).toBe(false)

    rerender(
      <MediaPlayer kind="episode" id={2} title="E2" episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    await tick(0)
    expect(retrySignal?.aborted).toBe(true)

    resolveStale({ tracks: [EN], pending: false })
    await tick(0)
    expect(screen.queryByRole('radio', { name: 'English', hidden: true })).toBeNull()
    expect(radio('Spanish')).toBeInTheDocument()
  })

  it('a late track does not override the viewer, and closing the player stops asking', async () => {
    setPlaybackPrefs({ subtitleMode: 'always' })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [ES], subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValue({ tracks: [ES, EN], pending: true })
    const { unmount } = mount()
    await tick(0)
    attachVideo()
    fireEvent.click(radio('Spanish'))
    await tick(1000)
    expect(radio('English')).not.toBeChecked()
    expect(shown()).toBe(ES.url)
    unmount()
    await tick(600_000)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(2)
  })

  it('a forced track that turns up during playback shows unasked', async () => {
    const forced = track('ocr-2', { source: 'ocr', forced: true })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: true })
      .mockResolvedValue({ tracks: [track('ocr-3', { source: 'ocr' }), forced], pending: false })
    mount()
    await tick(0)
    attachVideo()
    expect(shown()).toBeNull()
    await tick(1000)
    expect(shown()).toBe(forced.url)
  })

  it('foreign-audio mode follows the audio language the engine reports', async () => {
    setPlaybackPrefs({ subtitleMode: 'foreignOnly' })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [EN] }))
    mount()
    await tick(0)
    expect(shown()).toBeNull()
    act(() => engineProps.current?.onAudioLanguage?.('jpn'))
    expect(shown()).toBe(EN.url)
    act(() => engineProps.current?.onAudioLanguage?.('eng'))
    expect(shown()).toBeNull()
  })

  it('a resumed HLS session shifts the cues by its start; direct play does not', async () => {
    setPlaybackPrefs({ subtitleMode: 'always' })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [EN] }))
    const { unmount } = mount({ startPositionSecs: 600 })
    await tick(0)
    expect(engineProps.current?.subtitle?.offsetSecs).toBe(600)
    unmount()
    // The session began at the segment before: its start wins.
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [EN], startSecs: 598.5 }))
    const snapped = mount({ startPositionSecs: 600 })
    await tick(0)
    expect(engineProps.current?.subtitle?.offsetSecs).toBe(598.5)
    snapped.unmount()
    playbackMock.mockResolvedValue({ ...progressiveGrant(), subtitles: [EN] })
    mount({ startPositionSecs: 600 })
    await tick(0)
    expect(engineProps.current?.subtitle?.offsetSecs).toBe(0)
  })

  // Safari lists the subtitles inside an HLS manifest or an mp4 by itself.
  it('hides the browser\'s own copies of offered tracks, and offers them when there is nothing else', async () => {
    const own = { kind: 'subtitles' as const, language: 'eng', label: '', mode: 'showing' as TextTrackMode }
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [EN] }))
    const { unmount } = mount()
    await tick(0)
    const list = attachVideo([own])
    expect(own.mode).toBe('disabled')
    expect(screen.getAllByRole('radio', { hidden: true })).toHaveLength(2) // Off, English
    own.mode = 'showing'
    act(() => void list.dispatchEvent(new Event('change')))
    expect(own.mode).toBe('disabled')
    unmount()

    playbackMock.mockResolvedValue(progressiveGrant())
    mount()
    await tick(0)
    attachVideo([own])
    fireEvent.click(radio('English'))
    expect(own.mode).toBe('showing')
    expect(shown()).toBeNull()
    fireEvent.click(radio('Off'))
    expect(own.mode).toBe('disabled')
  })

  it('never starts picture preparation without a click, and hides the button when ineligible, pending, or already read', async () => {
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [], pending: true })
    const first = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await tick(0)
    attachVideo()
    await tick(0)
    expect(screen.getByText(/Preparing more subtitles/)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
    first.unmount()

    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: null }))
    const noUrl = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await tick(0)
    attachVideo()
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    noUrl.unmount()

    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [], pending: false })
    const music = render(<MediaPlayer kind="track" id={3} title="Song" onClose={() => {}} />)
    await tick(0)
    attachVideo()
    await tick(0)
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    music.unmount()

    // Already-read OCR track with remaining non-primary image tracks must not show an endless prepare button.
    playbackMock.mockResolvedValue(hlsGrant({
      subtitles: [track('ocr-1', { source: 'ocr' })],
      pictureSubtitleCount: 3,
      subtitlesUrl: LIST_URL,
    }))
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [track('ocr-1', { source: 'ocr' })], pending: false })
    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await tick(0)
    attachVideo()
    await tick(0)
    fireEvent.click(radio('Off'))
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
  })

  it('starts on-demand picture preparation on click, suppresses duplicates, polls same grant, and stops showing the button once read', async () => {
    heartbeatMock.mockResolvedValue(200)
    const forced = track('ocr-2', { source: 'ocr', forced: true })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 3, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [], pending: true })
      .mockResolvedValueOnce({ tracks: [forced], pending: false })

    let resolvePrepare: (v: { pending: boolean }) => void = () => undefined
    preparePictureSubtitlesMock.mockImplementationOnce(
      () => new Promise<{ pending: boolean }>((resolve) => { resolvePrepare = resolve }),
    )

    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await tick(0)
    const props = engineProps.current as unknown as { onVideoElement: (v: HTMLVideoElement) => void }
    const video = document.createElement('video')
    const pauseSpy = vi.spyOn(video, 'pause').mockImplementation(() => undefined)
    const playSpy = vi.spyOn(video, 'play').mockResolvedValue(undefined)
    Object.defineProperty(video, 'textTracks', { value: Object.assign(new EventTarget(), { length: 0 }) })
    act(() => props.onVideoElement(video))
    await tick(0)
    const grantBefore = engineProps.current?.grant

    const prepareBtn = screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true })
    fireEvent.click(prepareBtn)
    fireEvent.click(screen.getByRole('button', { name: 'Preparing…', hidden: true }))
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledWith('movie', 9, expect.objectContaining({ signal: expect.any(AbortSignal) }))
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/Starting subtitle preparation/)

    resolvePrepare({ pending: true })
    await tick(0)
    await tick(0)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(2)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(
      'Preparing picture subtitles… This can take a few minutes when the server is busy.',
    )
    expect(shown()).toBeNull()

    await tick(1000)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(3)
    expect(shown()).toBe(forced.url)
    expect(screen.getByRole('button', { name: 'Subtitles: English · Forced' })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(engineProps.current?.grant).toBe(grantBefore)
    expect(pauseSpy).not.toHaveBeenCalled()
    expect(playSpy).not.toHaveBeenCalled()
  })

  it('handles 200 ready by rechecking the same grant and preserving explicit Off when a forced track arrives', async () => {
    const forced = track('ocr-2', { source: 'ocr', forced: true })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [ES], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [ES], pending: false })
      .mockResolvedValueOnce({ tracks: [ES, forced], pending: false })
    preparePictureSubtitlesMock.mockResolvedValueOnce({ pending: false })

    mount()
    await tick(0)
    attachVideo()
    await tick(0)
    const grantBefore = engineProps.current?.grant

    fireEvent.click(radio('Spanish'))
    fireEvent.click(radio('Off'))
    expect(showTrackMemory(5)).toEqual({ subtitleOff: true })

    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    await tick(0)
    await tick(0)

    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(2)
    expect(radio('English · Forced Read from images')).toBeInTheDocument()
    expect(radio('Off')).toBeChecked()
    expect(shown()).toBeNull()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(engineProps.current?.grant).toBe(grantBefore)
  })

  it('shows precise busy/disabled/unavailable feedback and lets the viewer retry after busy', async () => {
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: false })
    preparePictureSubtitlesMock
      .mockRejectedValueOnce({ status: 429, code: 'picture_read_busy' })
      .mockRejectedValueOnce({ status: 409, code: 'picture_read_disabled' })

    const first = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await tick(0)
    attachVideo()
    await tick(0)

    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    await tick(0)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/busy/i)

    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    await tick(0)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/turned off/i)
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toBeInTheDocument()
    first.unmount()

    preparePictureSubtitlesMock.mockRejectedValueOnce({ status: 422, code: 'picture_read_unavailable' })
    const unavail = render(<MediaPlayer kind="video" id={12} title="Clip" onClose={() => {}} />)
    await tick(0)
    attachVideo()
    await tick(0)
    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    await tick(0)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/unavailable for this title or server/i)
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toBeInTheDocument()
    unavail.unmount()

    // Legacy 404 route stops retrying prepare and keeps Check again.
    preparePictureSubtitlesMock.mockRejectedValueOnce({ status: 404, code: 'not_found' })
    const legacy = render(<MediaPlayer kind="movie" id={15} title="Old" onClose={() => {}} />)
    await tick(0)
    attachVideo()
    await tick(0)
    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    await tick(0)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/unavailable for this title or server/i)
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toBeInTheDocument()
    legacy.unmount()

    // A 202 run that settles with no OCR tracks does not re-offer Prepare; Check again still picks up late tracks and keeps Off.
    const lateForced = track('ocr-9', { source: 'ocr', forced: true })
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [ES], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [ES], pending: false })
      .mockResolvedValueOnce({ tracks: [ES], pending: true })
      .mockResolvedValueOnce({ tracks: [ES], pending: false })
      .mockResolvedValueOnce({ tracks: [ES, lateForced], pending: false })
    preparePictureSubtitlesMock.mockResolvedValueOnce({ pending: true })
    mount()
    await tick(0)
    attachVideo()
    await tick(0)
    fireEvent.click(radio('Spanish'))
    fireEvent.click(radio('Off'))
    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    await tick(0)
    await tick(0)
    await tick(1000)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/No readable picture subtitles/i)
    expect(screen.queryByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Check again', hidden: true }))
    await tick(0)
    expect(radio('English · Forced Read from images')).toBeInTheDocument()
    expect(screen.queryByText(/No readable picture subtitles/i)).toBeNull()
    expect(radio('Off')).toBeChecked()
    expect(shown()).toBeNull()
  })

  it('aborts and ignores stale prepare-picture responses across episode switch and unmount', async () => {
    const listUrl1 = 'https://api.example/subtitles/1?t=tok'
    const listUrl2 = 'https://api.example/subtitles/2?t=tok'
    playbackMock
      .mockResolvedValueOnce(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: listUrl1 }))
      .mockResolvedValueOnce(hlsGrant({ subtitles: [ES], pictureSubtitleCount: 1, subtitlesUrl: listUrl2 }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [ES], pending: false })

    let resolveStale1: (v: { pending: boolean }) => void = () => undefined
    let resolveStale2: (v: { pending: boolean }) => void = () => undefined
    let signal1: AbortSignal | undefined
    let signal2: AbortSignal | undefined
    preparePictureSubtitlesMock
      .mockImplementationOnce((_k: string, _id: number, opts?: { signal?: AbortSignal }) => {
        signal1 = opts?.signal
        return new Promise<{ pending: boolean }>((resolve) => { resolveStale1 = resolve })
      })
      .mockImplementationOnce((_k: string, _id: number, opts?: { signal?: AbortSignal }) => {
        signal2 = opts?.signal
        return new Promise<{ pending: boolean }>((resolve) => { resolveStale2 = resolve })
      })

    const { rerender, unmount } = render(
      <MediaPlayer kind="episode" id={1} title="E1" episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    await tick(0)
    attachVideo()
    await tick(0)

    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    expect(signal1?.aborted).toBe(false)

    rerender(
      <MediaPlayer kind="episode" id={2} title="E2" episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    await tick(0)
    await tick(0)
    expect(signal1?.aborted).toBe(true)

    resolveStale1({ pending: true })
    await tick(0)
    await tick(0)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(2)
    expect(radio('Spanish')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true }))
    expect(signal2?.aborted).toBe(false)
    unmount()
    expect(signal2?.aborted).toBe(true)
    resolveStale2({ pending: false })
    await tick(0)
    expect(subtitleTracksMock).toHaveBeenCalledTimes(2)
  })
})

describe('MediaPlayer (mounted) — wait for picture subtitles', () => {
  const LIST_URL = 'https://api.example/subtitles?t=tok'
  const track = (key: string, over: Partial<PlaybackSubtitleTrack> = {}): PlaybackSubtitleTrack => ({
    key,
    url: `https://api.example/subs/${key}.vtt?t=tok`,
    language: 'eng',
    title: null,
    forced: false,
    sdh: false,
    source: 'embedded',
    shifted: false,
    ...over,
  })
  const EN = track('emb-2')
  const ES = track('emb-4', { language: 'spa' })
  const FORCED = track('ocr-2', { source: 'ocr', forced: true })
  const ep = (id: number): MediaEpisode => ({
    id, showId: 5, season: 1, episode: id, title: `Episode ${id}`, airDate: null, fileId: id,
  })
  const tick = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms))
  const shown = () => engineProps.current?.subtitle?.url ?? null

  beforeEach(() => {
    vi.useFakeTimers()
    localStorage.clear()
    heartbeatMock.mockResolvedValue(200)
  })
  afterEach(() => localStorage.clear())

  it('does not wait by default or when only another user opted in', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:2002', true)
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: false })

    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()

    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(engineMounts.count).toBe(1)
    await tick(0)
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
  })

  it.each([0, 120])('opens matching forced captions on the first grant at %is', async (start) => {
    auth.user = { sub: 'plex:1001' }
    playbackMock.mockResolvedValue(hlsGrant({
      subtitles: [], pictureSubtitleCount: 1, forcedPictureSubtitleLanguages: ['eng'], subtitlesUrl: LIST_URL, startSecs: start, durationSecs: 180,
    }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [], pending: true })
      .mockResolvedValueOnce({ tracks: [FORCED], pending: false })
    preparePictureSubtitlesMock.mockResolvedValueOnce({ pending: true })
    render(<MediaPlayer kind="movie" id={9} title="Film" startPositionSecs={start} autoResume={start > 0} onClose={() => {}} />)
    await flush()
    await tick(0)
    await tick(0)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)
    expect(engineMounts.count).toBe(0)
    await tick(1000)
    expect(shown()).toBe(FORCED.url)
    expect(engineMounts.count).toBe(1)
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })

  it('starts automatically at the opening deadline when forced pictures stay pending', async () => {
    auth.user = { sub: 'plex:1001' }
    playbackMock.mockResolvedValue(hlsGrant({
      subtitles: [], pictureSubtitleCount: 1, forcedPictureSubtitleLanguages: ['eng'], subtitlesUrl: LIST_URL,
    }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: true })
    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    await tick(AUTO_OPENING_SUBTITLE_WAIT_CAP_MS - 1)
    expect(engineMounts.count).toBe(0)
    await tick(1)
    expect(engineMounts.count).toBe(1)
    expect(screen.queryByRole('button', { name: 'Play now' })).not.toBeInTheDocument()
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })

  it('skips the opening wait when the forced subtitle language does not match', async () => {
    auth.user = { sub: 'plex:1001' }
    playbackMock.mockResolvedValue(hlsGrant({
      subtitles: [], pictureSubtitleCount: 1, forcedPictureSubtitleLanguages: ['jpn'], subtitlesUrl: LIST_URL,
    }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: false })
    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    await tick(0)
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
  })

  it('holds mounting the engine with zero watch saves until forced captions are ready on the same grant', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)
    playbackMock.mockResolvedValue(
      hlsGrant({ watchEpoch: 44, subtitles: [], pictureSubtitleCount: 2, subtitlesUrl: LIST_URL }),
    )
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [], pending: true })
      .mockResolvedValueOnce({ tracks: [FORCED], pending: false })

    let resolvePrepare: (v: { pending: boolean }) => void = () => undefined
    preparePictureSubtitlesMock.mockImplementationOnce(
      () => new Promise<{ pending: boolean }>((resolve) => { resolvePrepare = resolve }),
    )

    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()

    // Synchronously held before initial GET: zero engine renders, zero watch saves, accessible Play now outside aria-busy.
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()
    expect(engineMounts.count).toBe(0)
    expect(reportMock).not.toHaveBeenCalled()
    expect(flushWatchMock).not.toHaveBeenCalled()
    expect(screen.getByRole('dialog')).toHaveClass('iptv-player-modal--subtitle-wait')
    expect(screen.getByRole('status')).toHaveAttribute('aria-busy', 'true')
    const playNowBtn = screen.getByRole('button', { name: 'Play now' })
    expect(playNowBtn).toHaveFocus()
    expect(playNowBtn.closest('[aria-busy]')).toBeNull()

    // Initial GET settles idle -> exactly one on-demand POST on the same grant.
    await tick(0)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledWith('movie', 9, expect.objectContaining({ signal: expect.any(AbortSignal) }))
    expect(engineMounts.count).toBe(0)

    // Heartbeats keep the transcode grant alive while preparing.
    await tick(HEARTBEAT_INTERVAL_MS)
    expect(heartbeatMock).toHaveBeenCalledTimes(1)
    expect(engineMounts.count).toBe(0)

    resolvePrepare({ pending: true })
    await tick(0)
    await tick(0)
    expect(screen.getByRole('status')).toHaveTextContent(/Preparing picture subtitles/i)
    expect(engineMounts.count).toBe(0)

    // Forced track arrives -> mounts engine on the same grant with forced captions active.
    await tick(1000)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(screen.getByRole('dialog')).not.toHaveClass('iptv-player-modal--subtitle-wait')
    expect(engineMounts.count).toBe(1)
    expect(shown()).toBe(FORCED.url)
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)
    expect(screen.getByRole('dialog')).toHaveFocus()

    // Normal watch order stays intact once playback begins.
    act(() => engineProps.current?.onPositionUpdate?.(30, null))
    fireEvent(window, new Event('pagehide'))
    expect(flushWatchMock).toHaveBeenCalledWith(expect.objectContaining({ order: { epoch: 44, sequence: 1 } }))
  })

  it('starts immediately on quick text ready and waits on already-pending extraction without duplicating POST', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)

    // Quick text ready on first GET -> starts with default Off preserved and zero prepare POST.
    playbackMock.mockResolvedValueOnce(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [EN], pending: false })
    const quick = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    expect(engineMounts.count).toBe(0)
    await tick(0)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(shown()).toBeNull()
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    quick.unmount()

    // Server extraction already pending -> waits on existing poll without calling prepare-picture.
    engineMounts.count = 0
    playbackMock.mockResolvedValueOnce(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: true })
      .mockResolvedValueOnce({ tracks: [FORCED], pending: false })
    render(<MediaPlayer kind="video" id={12} title="Clip" onClose={() => {}} />)
    await flush()
    await tick(0)
    expect(engineMounts.count).toBe(0)
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
    await tick(1000)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(shown()).toBe(FORCED.url)
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()
  })

  it('never stalls excluded cases and preserves previously chosen show language', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: false })

    // Already served tracks, invalid/absent subtitlesUrl, music, review, and explicit show Off.
    const checkNoHold = async (grant: PlaybackGrant, el: ReactElement) => {
      engineMounts.count = 0
      playbackMock.mockResolvedValueOnce(grant)
      const view = render(el)
      await flush()
      expect(screen.getByTestId('player-engine')).toBeInTheDocument()
      expect(engineMounts.count).toBeGreaterThan(0)
      await tick(0)
      view.unmount()
    }

    await checkNoHold(
      hlsGrant({ subtitles: [EN], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }),
      <MediaPlayer kind="movie" id={9} title="Served" onClose={() => {}} />,
    )
    await checkNoHold(
      hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: null }),
      <MediaPlayer kind="movie" id={9} title="NoUrl" onClose={() => {}} />,
    )
    await checkNoHold(
      hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: 'javascript:alert(1)' }),
      <MediaPlayer kind="movie" id={9} title="BadUrl" onClose={() => {}} />,
    )
    await checkNoHold(
      hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }),
      <MediaPlayer kind="track" id={3} title="Song" onClose={() => {}} />,
    )
    await checkNoHold(
      hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }),
      <MediaPlayer kind="movie" id={9} title="Review" reviewBar={<div>Review</div>} onClose={() => {}} />,
    )
    rememberShowSubtitle(5, null)
    await checkNoHold(
      hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }),
      <MediaPlayer kind="episode" id={1} title="Ep1" episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()

    // Previously chosen show language is preserved when ready tracks arrive.
    rememberShowSubtitle(5, 'spa')
    engineMounts.count = 0
    playbackMock.mockResolvedValueOnce(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [EN, ES], pending: false })
    preparePictureSubtitlesMock.mockResolvedValueOnce({ pending: false })
    render(<MediaPlayer kind="episode" id={1} title="Ep1" episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />)
    await flush()
    expect(engineMounts.count).toBe(0)
    await tick(0)
    await tick(0)
    await tick(0)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(shown()).toBe(ES.url)
  })

  it('asks resume choice first and never holds quality changes, retries, or in-place episode swaps', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [FORCED], pending: false })
      .mockResolvedValue({ tracks: [], pending: false })
    preparePictureSubtitlesMock.mockResolvedValue({ pending: false })

    const { rerender } = render(
      <MediaPlayer kind="episode" id={1} title="Ep 1" startPositionSecs={300} episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    await flush()
    expect(screen.getByRole('button', { name: 'Resume from 5:00' })).toBeInTheDocument()
    expect(playbackMock).not.toHaveBeenCalled()
    expect(preparePictureSubtitlesMock).not.toHaveBeenCalled()

    fireEvent.click(screen.getByRole('button', { name: 'Resume from 5:00' }))
    await flush()
    expect(engineMounts.count).toBe(0)
    await tick(0)
    await tick(0)
    await tick(0)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(shown()).toBe(FORCED.url)
    expect(engineProps.current?.subtitle?.offsetSecs).toBe(300)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)

    // Quality change re-grant does not hold or call prepare again.
    act(() => setPlaybackPrefs({ maxBitrate: 4_000_000 }))
    await flush()
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    await tick(0)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)

    // In-place episode swap (e.g. autoplay-next) does not hold or call prepare again.
    rerender(
      <MediaPlayer kind="episode" id={2} title="Ep 2" episodes={[ep(1), ep(2)]} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    await flush()
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    await tick(0)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)
  })

  it('lets the viewer click Play now immediately while keeping background subtitle selection intact', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)
    playbackMock.mockResolvedValue(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [], pending: true })
      .mockResolvedValueOnce({ tracks: [FORCED], pending: false })
    preparePictureSubtitlesMock.mockResolvedValueOnce({ pending: true })

    render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    await tick(0)
    await tick(0)
    await tick(0)
    expect(engineMounts.count).toBe(0)

    fireEvent.click(screen.getByRole('button', { name: 'Play now' }))
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(shown()).toBeNull()

    // Background poll finishes and applies the forced track on the same grant.
    await tick(1000)
    expect(shown()).toBe(FORCED.url)
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })

  it('shows non-claiming terminal state with explicit Play now on errors, empty result, and wait cap timeout', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)

    for (const err of [
      { status: 429, code: 'picture_read_busy', match: /busy/i },
      { status: 409, code: 'picture_read_disabled', match: /turned off/i },
      { status: 422, code: 'picture_read_unavailable', match: /unavailable/i },
    ]) {
      engineMounts.count = 0
      playbackMock.mockResolvedValueOnce(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
      subtitleTracksMock.mockResolvedValueOnce({ tracks: [], pending: false })
      preparePictureSubtitlesMock.mockRejectedValueOnce({ status: err.status, code: err.code })

      const view = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
      await flush()
      await tick(0)
      await flush()
      const status = screen.getByRole('status')
      expect(status).toHaveTextContent(err.match)
      expect(status).not.toHaveAttribute('aria-busy')
      expect(engineMounts.count).toBe(0)

      fireEvent.click(screen.getByRole('button', { name: 'Play now' }))
      expect(screen.getByTestId('player-engine')).toBeInTheDocument()
      view.unmount()
    }
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(3)

    // Empty settled result after POST does not spin or loop.
    engineMounts.count = 0
    playbackMock.mockResolvedValueOnce(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL }))
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [], pending: false })
    preparePictureSubtitlesMock.mockResolvedValueOnce({ pending: false })
    const emptyView = render(<MediaPlayer kind="movie" id={10} title="Empty" onClose={() => {}} />)
    await flush()
    await tick(0)
    await tick(0)
    await tick(0)
    expect(screen.getByRole('status')).toHaveTextContent(/No readable picture subtitles/i)
    expect(screen.getByRole('status')).not.toHaveAttribute('aria-busy')
    expect(engineMounts.count).toBe(0)
    emptyView.unmount()

    // Wait cap timeout ends busy wait and offers explicit Play now.
    engineMounts.count = 0
    playbackMock.mockResolvedValueOnce(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL, heartbeatUrl: null }))
    subtitleTracksMock.mockResolvedValue({ tracks: [], pending: true })
    render(<MediaPlayer kind="movie" id={11} title="Slow" onClose={() => {}} />)
    await flush()
    await tick(0)
    expect(screen.getByRole('status')).toHaveAttribute('aria-busy', 'true')
    await tick(PICTURE_SUBTITLE_WAIT_CAP_MS)
    expect(screen.getByRole('status')).toHaveTextContent(/taking longer than expected/i)
    expect(screen.getByRole('status')).not.toHaveAttribute('aria-busy')
    expect(engineMounts.count).toBe(0)
    fireEvent.click(screen.getByRole('button', { name: 'Play now' }))
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
  })

  it('cleans up on unmount and account change, drops stale replies, and avoids duplicate POST under StrictMode', async () => {
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)

    // Unmount during in-flight POST aborts signal, frees slot, and writes zero watch progress.
    const grant1 = hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL })
    let signal1: AbortSignal | undefined
    let resolve1: (v: { pending: boolean }) => void = () => undefined
    playbackMock.mockResolvedValueOnce(grant1)
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [], pending: false })
    preparePictureSubtitlesMock.mockImplementationOnce((_k: string, _id: number, opts?: { signal?: AbortSignal }) => {
      signal1 = opts?.signal
      return new Promise((resolve) => { resolve1 = resolve })
    })
    const first = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={() => {}} />)
    await flush()
    await tick(0)
    expect(signal1?.aborted).toBe(false)
    first.unmount()
    expect(signal1?.aborted).toBe(true)
    expect(stopMock).toHaveBeenCalledWith(grant1.stopUrl)
    expect(reportMock).not.toHaveBeenCalled()
    expect(flushWatchMock).not.toHaveBeenCalled()
    resolve1({ pending: true })
    await tick(0)

    // Account change mid-wait fails closed: unmounts before engine can mount, aborts stale work,
    // releases slot, writes no watch progress, requests no new grant, and calls onClose once.
    const grant2 = hlsGrant({
      subtitles: [],
      pictureSubtitleCount: 1,
      subtitlesUrl: LIST_URL,
      stopUrl: 'https://api.example/stop/switch-wait',
    })
    let signal2: AbortSignal | undefined
    let resolve2: (v: { pending: boolean }) => void = () => undefined
    engineMounts.count = 0
    playbackMock.mockClear()
    stopMock.mockClear()
    reportMock.mockClear()
    flushWatchMock.mockClear()
    playbackMock.mockResolvedValueOnce(grant2)
    subtitleTracksMock.mockResolvedValueOnce({ tracks: [], pending: false })
    preparePictureSubtitlesMock.mockImplementationOnce((_k: string, _id: number, opts?: { signal?: AbortSignal }) => {
      signal2 = opts?.signal
      return new Promise((resolve) => { resolve2 = resolve })
    })
    const onCloseWait = vi.fn()
    const switched = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={onCloseWait} />)
    await flush()
    await tick(0)
    expect(signal2?.aborted).toBe(false)
    expect(engineMounts.count).toBe(0)

    auth.user = { sub: 'plex:2002' }
    switched.rerender(<MediaPlayer kind="movie" id={9} title="Film" onClose={onCloseWait} />)
    expect(signal2?.aborted).toBe(true)
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()
    expect(engineMounts.count).toBe(0)
    expect(stopMock).toHaveBeenCalledExactlyOnceWith(grant2.stopUrl)
    expect(onCloseWait).toHaveBeenCalledTimes(1)
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(reportMock).not.toHaveBeenCalled()
    expect(flushWatchMock).not.toHaveBeenCalled()

    // Stale prepare reply and re-renders cannot remount or grant under the new user.
    resolve2({ pending: true })
    await tick(0)
    switched.rerender(<MediaPlayer kind="movie" id={9} title="Film" onClose={onCloseWait} />)
    expect(engineMounts.count).toBe(0)
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(onCloseWait).toHaveBeenCalledTimes(1)
    switched.unmount()

    // Account change during active playback fails closed: releases slot, writes no watch progress, no new grant.
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', false)
    const activeGrant = hlsGrant({ stopUrl: 'https://api.example/stop/switch-active' })
    playbackMock.mockClear()
    stopMock.mockClear()
    reportMock.mockClear()
    flushWatchMock.mockClear()
    playbackMock.mockResolvedValueOnce(activeGrant)
    const onCloseActive = vi.fn()
    const active = render(<MediaPlayer kind="movie" id={9} title="Film" onClose={onCloseActive} />)
    await flush()
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    act(() => engineProps.current?.onPositionUpdate?.(120, null))
    reportMock.mockClear()
    flushWatchMock.mockClear()

    auth.user = { sub: 'plex:2002' }
    active.rerender(<MediaPlayer kind="movie" id={9} title="Film" onClose={onCloseActive} />)
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()
    expect(stopMock).toHaveBeenCalledExactlyOnceWith(activeGrant.stopUrl)
    expect(onCloseActive).toHaveBeenCalledTimes(1)
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(reportMock).not.toHaveBeenCalled()
    expect(flushWatchMock).not.toHaveBeenCalled()
    active.unmount()

    // StrictMode mount sends at most one prepare-picture POST for the active grant.
    auth.user = { sub: 'plex:1001' }
    setPictureSubtitleWait('plex:1001', true)
    preparePictureSubtitlesMock.mockClear()
    playbackMock.mockImplementation(() =>
      Promise.resolve(hlsGrant({ subtitles: [], pictureSubtitleCount: 1, subtitlesUrl: LIST_URL })),
    )
    subtitleTracksMock
      .mockResolvedValueOnce({ tracks: [], pending: false })
      .mockResolvedValueOnce({ tracks: [FORCED], pending: false })
    preparePictureSubtitlesMock.mockResolvedValue({ pending: false })
    render(
      <StrictMode>
        <MediaPlayer kind="movie" id={9} title="StrictFilm" onClose={() => {}} />
      </StrictMode>,
    )
    await flush()
    await tick(0)
    await tick(0)
    await tick(0)
    expect(preparePictureSubtitlesMock).toHaveBeenCalledTimes(1)
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
    expect(shown()).toBe(FORCED.url)
  })
})
