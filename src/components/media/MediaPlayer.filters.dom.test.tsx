// @vitest-environment jsdom
//
// Family filters in the mounted player: the person's filters and the film's
// content marks become a notice (shown from before playback starts) and a cut
// plan the control bar applies to the element. The engine is stubbed with a
// bare <video>, so these tests move the playhead and fire the media events a
// browser would; the stream itself is never involved, which is the point:
// the filters only steer the player.

import '@testing-library/jest-dom/vitest'
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { useEffect, useRef } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { MediaPlayer } from './MediaPlayer'
import { cast } from '../../lib/cast/cast'
import type { MediaEpisode, PlaybackGrant } from '../../lib/api/media'
import type { ContentMark, ContentMarks, FamilyFilters } from '../../lib/familyFilters'

const { playbackMock, stopMock, contentMarksMock, reportContentMock, addMarkMock, flushWatchMock, reportMock, filtersRef, adminRef, engine } = vi.hoisted(() => ({
  playbackMock: vi.fn(),
  stopMock: vi.fn(),
  contentMarksMock: vi.fn(),
  reportContentMock: vi.fn(),
  addMarkMock: vi.fn(),
  flushWatchMock: vi.fn(),
  reportMock: vi.fn(),
  filtersRef: { current: null as unknown },
  adminRef: { current: false },
  engine: {
    video: null as HTMLVideoElement | null,
    props: null as null | {
      grant: { url: string; delivery: string }
      onPositionUpdate?: (positionSecs: number, durationSecs: number | null) => void
      onSeekableEndUpdate?: (secs: number | null) => void
    },
  },
}))

vi.mock('../../lib/api/media', () => ({
  mediaApi: {
    playback: playbackMock,
    heartbeat: vi.fn(() => Promise.resolve(200)),
    stop: stopMock,
    flushWatch: flushWatchMock,
    markers: vi.fn(() => Promise.resolve([])),
    chapters: vi.fn(() => Promise.resolve([])),
    contentMarks: contentMarksMock,
    reportContent: reportContentMock,
    addMark: addMarkMock,
  },
}))
vi.mock('../../lib/hooks/useMediaLibrary', () => ({
  useReportWatch: () => reportMock,
}))
vi.mock('../../lib/auth', () => ({ useAuth: () => ({ isAdmin: adminRef.current }) }))
vi.mock('../../lib/hooks/usePolicy', () => ({
  useFamilyFilters: () => filtersRef.current as FamilyFilters | null,
}))
// The engine: a bare <video> handed to the owner, as IptvPlayer does.
vi.mock('../player/IptvPlayer', () => ({
  default: function EngineStub(props: {
    grant: { url: string; delivery: string }
    onVideoElement?: (video: HTMLVideoElement | null) => void
    onPositionUpdate?: (positionSecs: number, durationSecs: number | null) => void
    onSeekableEndUpdate?: (secs: number | null) => void
  }) {
    const ref = useRef<HTMLVideoElement | null>(null)
    const { onVideoElement } = props
    useEffect(() => {
      engine.props = props
    })
    useEffect(() => {
      const video = ref.current
      if (video) {
        let paused = false
        Object.defineProperty(video, 'paused', { configurable: true, get: () => paused })
        Object.defineProperty(video, 'play', { configurable: true, value: () => Promise.resolve() })
        Object.defineProperty(video, 'pause', {
          configurable: true,
          value: () => {
            paused = true
          },
        })
      }
      engine.video = video
      onVideoElement?.(video)
      return () => {
        engine.video = null
        onVideoElement?.(null)
      }
    }, [onVideoElement])
    return <video ref={ref} data-testid="player-engine" data-url={props.grant.url} />
  },
}))

const ALL: FamilyFilters = {
  violence: { action: 'skip', minLevel: 2 },
  sex: { action: 'skip', minLevel: 1 },
  language: { action: 'mute', minLevel: 2 },
  flashing: { action: 'skip', minLevel: 3 },
}

const mark = (category: string, level: number, start_ms: number, end_ms: number): ContentMark => ({
  category,
  level,
  start_ms,
  end_ms,
})

function checked(items: ContentMark[]): ContentMarks {
  return {
    analysis: { analyzer_version: '0.1.0', analyzed_at: '2026-01-01T00:00:00Z', duration_ms: 5_400_000, analysis_secs: 800, checked: ['violence', 'sex', 'language', 'flashing'] },
    items,
  }
}

const MARKS = checked([
  mark('violence', 3, 61_200, 75_840),
  mark('violence', 1, 200_000, 210_000), // below this person's level: left alone
  mark('language', 2, 120_000, 120_600),
])

function progressiveGrant(): PlaybackGrant {
  return {
    delivery: 'progressive',
    url: 'https://api.example/api/media/stream/movie/9?t=tok',
    durationSecs: 5400,
    heartbeatUrl: null,
    stopUrl: null,
  }
}

function hlsGrant(): PlaybackGrant {
  return {
    delivery: 'hls',
    url: 'https://api.example/api/transcode/session/abc/index.m3u8?t=tok',
    durationSecs: 5400,
    heartbeatUrl: 'https://api.example/api/transcode/session/abc/heartbeat?t=tok',
    stopUrl: 'https://api.example/api/transcode/session/abc/stop?t=tok',
    sessionId: 'abc',
  }
}

async function flush() {
  await act(async () => {
    await Promise.resolve()
    await Promise.resolve()
  })
}

/** Move the playhead (session secs) and fire the event a browser would. */
function playheadTo(secs: number, event = 'timeupdate') {
  const video = engine.video
  if (!video) throw new Error('no video mounted')
  act(() => {
    video.currentTime = secs
    fireEvent(video, new Event(event))
  })
}

/** The family-filter popover. Closed popovers are hidden, and a hidden
 *  element has no accessible name to query by. */
function filterMenu(): HTMLElement {
  const menu = document.querySelector<HTMLElement>('[popover][aria-label="Family filters"]')
  if (!menu) throw new Error('no family-filter menu')
  return menu
}
const banner = () => document.querySelector('.media-filter-notice')

beforeEach(() => {
  playbackMock.mockReset()
  stopMock.mockReset()
  contentMarksMock.mockReset()
  contentMarksMock.mockResolvedValue(MARKS)
  reportContentMock.mockReset()
  reportContentMock.mockResolvedValue({ ok: true })
  addMarkMock.mockReset()
  addMarkMock.mockResolvedValue({ ok: true, id: 1 })
  flushWatchMock.mockReset()
  reportMock.mockReset()
  adminRef.current = false
  filtersRef.current = ALL
  engine.video = null
  engine.props = null
})

afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

describe('MediaPlayer family filters: notice', () => {
  it('shows what will be skipped and muted before playback starts', async () => {
    // The grant never resolves: playback has not started.
    playbackMock.mockReturnValue(new Promise(() => {}))
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    expect(screen.getByText('Starting playback…')).toBeInTheDocument()
    expect(screen.queryByTestId('player-engine')).not.toBeInTheDocument()
    expect(
      screen.getByText('Will skip 1 violent moment (15 s) and mute language once. A help, not a guarantee.'),
    ).toBeInTheDocument()
    expect(contentMarksMock).toHaveBeenCalledExactlyOnceWith('movie', 9)
  })

  it('says so when the film has not been checked', async () => {
    contentMarksMock.mockResolvedValue({ analysis: null, items: [] })
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    expect(banner()).toHaveTextContent('This film has not been checked. Nothing will be skipped.')
    // Playback is not held back.
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
  })

  it('names the unreviewed categories of an analyzed film nobody has reviewed', async () => {
    const unreviewed = checked([])
    unreviewed.analysis!.checked = ['language']
    contentMarksMock.mockResolvedValue(unreviewed)
    playbackMock.mockReturnValue(new Promise(() => {}))
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    expect(banner()).toHaveTextContent('Not checked for violence, sex and flashing lights.')
  })

  it('says so when the marks cannot be loaded, and still plays', async () => {
    contentMarksMock.mockRejectedValue(new Error('404'))
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    expect(banner()).toHaveTextContent('Family filters could not be loaded. Nothing will be skipped.')
    expect(screen.getByTestId('player-engine')).toBeInTheDocument()
  })

  it('does nothing at all for a person with no filter on', async () => {
    filtersRef.current = null
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    expect(contentMarksMock).not.toHaveBeenCalled()
    expect(banner()).toBeNull()
    expect(screen.queryByRole('button', { name: 'Family filters' })).not.toBeInTheDocument()
    playheadTo(65)
    expect(engine.video?.currentTime).toBe(65)
  })

  it('does not ask for marks on music', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="track" id={4} title="Song" onClose={() => {}} />)
    await flush()
    expect(contentMarksMock).not.toHaveBeenCalled()
  })

  it('never changes the stream URL', async () => {
    const grant = progressiveGrant()
    playbackMock.mockResolvedValue(grant)
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    playheadTo(61.2)
    playheadTo(120.1)

    expect(screen.getByTestId('player-engine')).toHaveAttribute('data-url', grant.url)
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })
})

describe('MediaPlayer family filters: playback', () => {
  it('skips a cut on direct play by seeking the element to its end', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    playheadTo(30)
    expect(engine.video?.currentTime).toBe(30)
    playheadTo(61.2)
    expect(engine.video?.currentTime).toBe(75.84)
    expect(screen.getByText('[ Skipped by filter ]')).toBeInTheDocument()
    // A mark below the person's level is not a cut.
    playheadTo(205)
    expect(engine.video?.currentTime).toBe(205)
  })

  it('lands a seek into a cut at the cut end', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    playheadTo(70, 'seeking')
    expect(engine.video?.currentTime).toBe(75.84)
  })

  it('mutes for a language span and restores the sound after it', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    playheadTo(120.1)
    expect(engine.video?.muted).toBe(true)
    expect(screen.getByText('[ Muted by filter ]')).toBeInTheDocument()
    playheadTo(120.7)
    expect(engine.video?.muted).toBe(false)
    expect(screen.queryByText('[ Muted by filter ]')).not.toBeInTheDocument()
  })

  it('skips on an HLS session by an element seek when the cut end is already transcoded', async () => {
    playbackMock.mockResolvedValue(hlsGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    act(() => engine.props?.onSeekableEndUpdate?.(300))

    playheadTo(61.2)
    expect(engine.video?.currentTime).toBe(75.84)
    expect(playbackMock).toHaveBeenCalledTimes(1)
  })

  it('re-grants an HLS session past the cut when its end is not transcoded yet', async () => {
    playbackMock.mockResolvedValue(hlsGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    // ffmpeg has produced 62 s; the cut ends at 75.84 s.
    act(() => engine.props?.onSeekableEndUpdate?.(62))

    playheadTo(61.2)
    await flush()

    // One new session, starting at the first whole second past the cut.
    expect(playbackMock).toHaveBeenCalledTimes(2)
    expect(playbackMock).toHaveBeenLastCalledWith('movie', 9, undefined, 76, false)
  })

  it('ends the film when a cut runs to its end, without looping', async () => {
    contentMarksMock.mockResolvedValue(checked([mark('violence', 3, 5_300_000, 5_400_000)]))
    playbackMock.mockResolvedValue(hlsGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    playheadTo(5300)
    playheadTo(5300.2)
    playheadTo(5301)

    expect(screen.getByRole('group', { name: 'Finished' })).toBeInTheDocument()
    expect(stopMock).toHaveBeenCalledTimes(1)
    expect(playbackMock).toHaveBeenCalledTimes(1)
    expect(engine.video?.currentTime).toBe(5301)
  })

  it('fetches the marks once per title', async () => {
    playbackMock.mockResolvedValue(hlsGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    act(() => engine.props?.onSeekableEndUpdate?.(62))
    // A re-grant (new session, same title) does not fetch them again.
    playheadTo(61.2)
    await flush()
    expect(contentMarksMock).toHaveBeenCalledTimes(1)
  })
})

describe('MediaPlayer family filters: reports', () => {
  it('"Missed one" posts the position where the viewer opened the menu', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    playheadTo(300.5)
    fireEvent.click(screen.getByRole('button', { name: 'Family filters' }))
    // Playback runs on while they choose.
    playheadTo(304)
    const menu = filterMenu()
    fireEvent.click(within(menu).getByRole('button', { name: 'Missed one', hidden: true }))
    await flush()

    expect(reportContentMock).toHaveBeenCalledExactlyOnceWith({
      kind: 'movie',
      id: 9,
      report: 'missed',
      positionMs: 300_500,
      category: undefined,
    })
    expect(within(menu).getByText('Noted. Thank you.')).toBeInTheDocument()
  })

  it('"Should not have cut" names the cut that was just applied', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    playheadTo(61.2)
    playheadTo(77)
    fireEvent.click(screen.getByRole('button', { name: 'Family filters' }))
    const menu = filterMenu()
    fireEvent.click(within(menu).getByRole('button', { name: 'Should not have cut', hidden: true }))
    await flush()

    expect(reportContentMock).toHaveBeenCalledExactlyOnceWith({
      kind: 'movie',
      id: 9,
      report: 'wrong_cut',
      positionMs: 77_000,
      category: 'violence',
    })
  })

  it('says when a report could not be sent', async () => {
    reportContentMock.mockRejectedValue(new Error('offline'))
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    fireEvent.click(screen.getByRole('button', { name: 'Family filters' }))
    const menu = filterMenu()
    fireEvent.click(within(menu).getByRole('button', { name: 'Missed one', hidden: true }))
    await flush()

    expect(within(menu).getByText('Could not send the report. Try again.')).toBeInTheDocument()
  })

  it('offers the reports on an unchecked film too', async () => {
    contentMarksMock.mockResolvedValue({ analysis: null, items: [] })
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    const menu = filterMenu()
    expect(within(menu).getByRole('button', { name: 'Missed one', hidden: true })).toBeInTheDocument()
    expect(within(menu).getByText('This film has not been checked. Nothing will be skipped.')).toBeInTheDocument()
  })
})

describe('MediaPlayer for an admin', () => {
  it('plays a mark under review whole, and leaves no watch progress', async () => {
    adminRef.current = true
    playbackMock.mockResolvedValue(progressiveGrant())
    const { unmount } = render(
      <MediaPlayer kind="movie" id={9} title="300" startPositionSecs={56} autoResume reviewBar={<p>Judging</p>} onClose={() => {}} />,
    )
    await flush()
    expect(screen.getByText('Judging')).toBeInTheDocument()
    expect(contentMarksMock).not.toHaveBeenCalled()
    expect(banner()).toBeNull()

    // Inside the 61 s cut this admin's own filters would make.
    playheadTo(65)
    expect(engine.video?.currentTime).toBe(65)
    act(() => engine.props?.onPositionUpdate?.(65, 5400))
    window.dispatchEvent(new Event('pagehide'))
    unmount()
    expect(reportMock).not.toHaveBeenCalled()
    expect(flushWatchMock).not.toHaveBeenCalled()
  })

  it('adds a mark by hand at the current position, with no filter of their own', async () => {
    adminRef.current = true
    filtersRef.current = null
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()

    playheadTo(100)
    fireEvent.click(screen.getByRole('button', { name: 'Family filters' }))
    const form = within(filterMenu())
    // Nothing to report on when nothing is filtered.
    expect(form.queryByRole('button', { name: 'Missed one', hidden: true })).not.toBeInTheDocument()
    fireEvent.change(form.getByLabelText('Category'), { target: { value: 'sex' } })
    fireEvent.change(form.getByLabelText('Level'), { target: { value: '3' } })
    playheadTo(112.5)
    fireEvent.click(form.getByRole('button', { name: 'End now', hidden: true }))
    fireEvent.click(form.getByRole('button', { name: 'Add mark', hidden: true }))
    await flush()

    expect(addMarkMock).toHaveBeenCalledExactlyOnceWith('movie', 9, { category: 'sex', level: 3, startMs: 100_000, endMs: 112_500 })
    expect(form.getByText(/Added for everyone/)).toBeInTheDocument()
  })

  it('does not offer that to a member', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    expect(within(filterMenu()).queryByRole('button', { name: 'Add mark', hidden: true })).not.toBeInTheDocument()
  })
})

describe('MediaPlayer family filters: autoplay', () => {
  const ep = (id: number, episode: number): MediaEpisode => ({
    id,
    showId: 1,
    season: 1,
    episode,
    title: `Episode ${episode}`,
    airDate: null,
    fileId: id,
  })
  const episodes = [ep(41, 1), ep(42, 2)]

  it('does not stand in the way of Up Next', async () => {
    playbackMock.mockResolvedValue(progressiveGrant())
    const onPlayEpisode = vi.fn()
    render(
      <MediaPlayer kind="episode" id={41} title="S01E01" episodes={episodes} onPlayEpisode={onPlayEpisode} onClose={() => {}} />,
    )
    await flush()
    expect(banner()).not.toBeNull()

    act(() => engine.props?.onPositionUpdate?.(5385, 5400))
    fireEvent.click(within(screen.getByRole('group', { name: 'Up next' })).getByRole('button', { name: 'Play now' }))
    expect(onPlayEpisode).toHaveBeenCalledExactlyOnceWith(episodes[1])
  })

  it('arms Up Next when a cut runs to the end of an episode', async () => {
    contentMarksMock.mockResolvedValue(checked([mark('violence', 3, 5_300_000, 5_400_000)]))
    playbackMock.mockResolvedValue(progressiveGrant())
    render(
      <MediaPlayer kind="episode" id={41} title="S01E01" episodes={episodes} onPlayEpisode={() => {}} onClose={() => {}} />,
    )
    await flush()

    playheadTo(5300)
    expect(screen.getByRole('group', { name: 'Up next' })).toBeInTheDocument()
  })
})

describe('MediaPlayer family filters: casting', () => {
  it('a filtered title plays here even while a device is connected: the device would play it whole', async () => {
    vi.spyOn(cast, 'connected').mockReturnValue(true)
    const toDevice = vi.spyOn(cast, 'play').mockResolvedValue(undefined as never)
    playbackMock.mockResolvedValue(progressiveGrant())
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    expect(toDevice).not.toHaveBeenCalled()
    expect(playbackMock).toHaveBeenCalledOnce()
    cleanup()

    filtersRef.current = null
    render(<MediaPlayer kind="movie" id={9} title="300" onClose={() => {}} />)
    await flush()
    expect(toDevice).toHaveBeenCalledOnce()
    vi.restoreAllMocks()
  })
})
