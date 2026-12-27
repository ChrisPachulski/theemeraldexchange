// @vitest-environment jsdom
//
// Mounted tests for the app-drawn control bar. The bar exists because a
// resumed -ss session's MEDIA timeline starts at 0:00 — only an app bar can
// display absolute title time (hls.js's timelineOffset is broken on growing
// EVENT playlists; see MediaControls' doc block). These tests pin the two
// behaviors that make the bar correct: the offset arithmetic on display and
// the seek split (element seek in-session, re-grant below the floor).

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { useState } from 'react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { MediaControls } from './MediaControls'
import type { PicturePrepareStatus } from './useSubtitles'
import type { MediaEpisode } from '../../lib/api/media'
import type { Cut } from '../../lib/familyFilters'
import { setPlaybackPrefs } from '../../lib/playbackPrefs'

afterEach(cleanup)

function makeVideo(): HTMLVideoElement {
  const video = document.createElement('video')
  // jsdom's play() is unimplemented (no media pipeline); stub the promise API.
  Object.defineProperty(video, 'play', { value: vi.fn(() => Promise.resolve()) })
  document.body.appendChild(video)
  return video
}

describe('MediaControls', () => {
  it('displays absolute title time: offset + element position', () => {
    const video = makeVideo()
    video.currentTime = 42
    render(
      <MediaControls
        video={video}
        offsetSecs={600}
        totalDurationSecs={7200}
        onSeekBelowOffset={() => undefined}
      />,
    )

    expect(screen.getByLabelText('Playback position')).toHaveTextContent('10:42 / 2:00:00')

    video.currentTime = 100
    fireEvent(video, new Event('timeupdate'))
    expect(screen.getByLabelText('Playback position')).toHaveTextContent('11:40 / 2:00:00')
  })

  it('commits an in-session scrub as an element seek in session coordinates', () => {
    const video = makeVideo()
    const onSeekBelowOffset = vi.fn()
    render(
      <MediaControls
        video={video}
        offsetSecs={600}
        totalDurationSecs={7200}
        onSeekBelowOffset={onSeekBelowOffset}
      />,
    )

    fireEvent.change(screen.getByLabelText('Seek'), { target: { value: '700' } })

    expect(video.currentTime).toBe(100)
    expect(onSeekBelowOffset).not.toHaveBeenCalled()
  })

  it('hands a below-floor scrub to the owner for a re-grant', () => {
    const video = makeVideo()
    video.currentTime = 42
    const onSeekBelowOffset = vi.fn()
    render(
      <MediaControls
        video={video}
        offsetSecs={600}
        totalDurationSecs={7200}
        onSeekBelowOffset={onSeekBelowOffset}
      />,
    )

    fireEvent.change(screen.getByLabelText('Seek'), { target: { value: '300' } })

    expect(onSeekBelowOffset).toHaveBeenCalledExactlyOnceWith(300)
    expect(video.currentTime).toBe(42) // untouched — the re-grant remounts
  })

  it('toggles play/pause from the button and reflects element state', () => {
    const video = makeVideo()
    render(
      <MediaControls
        video={video}
        offsetSecs={0}
        totalDurationSecs={100}
        onSeekBelowOffset={() => undefined}
      />,
    )

    fireEvent.click(screen.getByRole('button', { name: 'Play' }))
    expect(video.play).toHaveBeenCalledOnce()

    // The element reports the transition; the button flips to Pause.
    Object.defineProperty(video, 'paused', { value: false, configurable: true })
    fireEvent(video, new Event('play'))
    expect(screen.getByRole('button', { name: 'Pause' })).toBeInTheDocument()
  })

  it('toggles mute on the element', () => {
    const video = makeVideo()
    render(
      <MediaControls
        video={video}
        offsetSecs={0}
        totalDurationSecs={100}
        onSeekBelowOffset={() => undefined}
      />,
    )

    fireEvent.click(screen.getByRole('button', { name: 'Mute' }))
    expect(video.muted).toBe(true)
    fireEvent(video, new Event('volumechange'))
    expect(screen.getByRole('button', { name: 'Unmute' })).toBeInTheDocument()
  })

  it('falls back to offset + element duration when the grant has no total', () => {
    const video = makeVideo()
    Object.defineProperty(video, 'duration', { value: 90, configurable: true })
    render(
      <MediaControls
        video={video}
        offsetSecs={600}
        totalDurationSecs={null}
        onSeekBelowOffset={() => undefined}
      />,
    )

    expect(screen.getByLabelText('Playback position')).toHaveTextContent('/ 11:30')
  })
})

// ── Subtitle menu ────────────────────────────────────────────────────
describe('MediaControls subtitle menu', () => {
  const OPTIONS = [
    { key: 'emb-2', name: 'English', origin: null },
    { key: 'emb-3', name: 'English · SDH', origin: null },
    { key: 'gen-1', name: 'Spanish', origin: 'Auto-generated' },
  ]

  function Bar({ initial = null, pending = false, status, picturesUnavailable, picturePrepareStatus, options = OPTIONS, onPick, onRetry, onPreparePicture }: {
    initial?: string | null
    pending?: boolean
    status?: 'idle' | 'checking' | 'pending' | 'failed' | 'exhausted'
    picturesUnavailable?: boolean
    picturePrepareStatus?: PicturePrepareStatus
    options?: typeof OPTIONS
    onPick?: (key: string | null) => void
    onRetry?: () => void
    onPreparePicture?: () => void
  }) {
    const [selectedKey, setSelectedKey] = useState(initial)
    const [video] = useState(makeVideo)
    const onSelect = (key: string | null) => {
      setSelectedKey(key)
      onPick?.(key)
    }
    return (
      <MediaControls
        video={video}
        offsetSecs={0}
        totalDurationSecs={3600}
        onSeekBelowOffset={() => undefined}
        subtitles={{
          options,
          selectedKey,
          pending,
          status,
          picturesUnavailable,
          picturePrepareStatus,
          onSelect,
          onRetry,
          onPreparePicture,
        }}
      />
    )
  }
  // jsdom has no popover support: the menu is in the DOM but counts as hidden.
  const popover = () => radios()[0].closest<HTMLElement>('[popover]')!
  const radios = () => screen.getAllByRole('radio', { hidden: true })

  it('shows no button without tracks, and one while tracks are being prepared', () => {
    const { rerender } = render(<Bar options={[]} />)
    expect(screen.queryByRole('button', { name: /^Subtitles/ })).toBeNull()
    rerender(<Bar options={[]} pending />)
    expect(screen.getByRole('button', { name: 'Subtitles: Off' })).toBeInTheDocument()
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent('Preparing more subtitles…')
  })

  it('distinguishes failed, exhausted, operator-prepared and checking states, keeping retry separate from radios', () => {
    const onRetry = vi.fn()
    const { rerender } = render(<Bar options={[]} status="failed" onRetry={onRetry} />)
    expect(screen.getByRole('button', { name: 'Subtitles: Off' })).toBeInTheDocument()
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent('Subtitles are temporarily unavailable.')
    const group = screen.getByRole('radiogroup', { name: 'Subtitle track', hidden: true })
    const retryBtn = screen.getByRole('button', { name: 'Retry', hidden: true })
    expect(group.contains(retryBtn)).toBe(false)
    expect(document.activeElement).not.toBe(retryBtn)

    const hide = vi.fn()
    popover().hidePopover = hide
    fireEvent.click(retryBtn)
    expect(onRetry).toHaveBeenCalledTimes(1)
    expect(hide).not.toHaveBeenCalled()

    rerender(<Bar options={[]} status="checking" onRetry={onRetry} />)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent('Checking for subtitles…')
    const checkingBtn = screen.getByRole('button', { name: 'Checking…', hidden: true })
    expect(checkingBtn).toHaveAttribute('aria-disabled', 'true')
    fireEvent.click(checkingBtn)
    expect(onRetry).toHaveBeenCalledTimes(1)

    rerender(<Bar options={[]} status="exhausted" onRetry={onRetry} />)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(
      'Subtitles are still preparing. Check again in a moment.',
    )
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toBeInTheDocument()

    rerender(<Bar options={[]} status="idle" picturesUnavailable onRetry={onRetry} />)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(
      'Some picture subtitles need server preparation before you can use them.',
    )
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toBeInTheDocument()

    // Without a valid recheck handler, no retry button renders.
    rerender(<Bar options={[]} status="idle" picturesUnavailable />)
    expect(screen.queryByRole('button', { name: /Check again|Retry/, hidden: true })).toBeNull()

    // Genuinely empty settled list hides the subtitle button.
    rerender(<Bar options={[]} status="idle" onRetry={onRetry} />)
    expect(screen.queryByRole('button', { name: /^Subtitles/ })).toBeNull()
  })

  it('offers explicit picture subtitle preparation alongside Check again with loading and error states', () => {
    const onRetry = vi.fn()
    const onPreparePicture = vi.fn()
    const { rerender } = render(
      <Bar options={[]} status="idle" picturesUnavailable onRetry={onRetry} onPreparePicture={onPreparePicture} />,
    )
    const group = screen.getByRole('radiogroup', { name: 'Subtitle track', hidden: true })
    const prepareBtn = screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true })
    const checkBtn = screen.getByRole('button', { name: 'Check again', hidden: true })
    expect(group.contains(prepareBtn)).toBe(false)
    expect(checkBtn).toBeInTheDocument()
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(
      'Preparing subtitles scans the whole video and can take a few minutes. Pause now to catch the opening lines.',
    )

    const hide = vi.fn()
    popover().hidePopover = hide
    fireEvent.click(prepareBtn)
    expect(onPreparePicture).toHaveBeenCalledTimes(1)
    expect(hide).not.toHaveBeenCalled()

    rerender(
      <Bar
        options={[]}
        status="idle"
        picturesUnavailable
        picturePrepareStatus="requesting"
        onRetry={onRetry}
        onPreparePicture={onPreparePicture}
      />,
    )
    const loadingBtn = screen.getByRole('button', { name: 'Preparing…', hidden: true })
    expect(loadingBtn).toHaveAttribute('aria-disabled', 'true')
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toHaveAttribute('aria-disabled', 'true')
    fireEvent.click(loadingBtn)
    fireEvent.click(screen.getByRole('button', { name: 'Check again', hidden: true }))
    expect(onPreparePicture).toHaveBeenCalledTimes(1)
    expect(onRetry).not.toHaveBeenCalled()

    rerender(
      <Bar
        options={[]}
        status="idle"
        picturesUnavailable
        picturePrepareStatus="disabled"
        onRetry={onRetry}
        onPreparePicture={onPreparePicture}
      />,
    )
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/turned off/i)
    expect(screen.queryByRole('button', { name: /Prepare picture subtitles|Preparing/, hidden: true })).toBeNull()
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toBeInTheDocument()

    rerender(
      <Bar
        options={[]}
        status="idle"
        picturesUnavailable
        picturePrepareStatus="busy"
        onRetry={onRetry}
        onPreparePicture={onPreparePicture}
      />,
    )
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/busy/i)
    expect(screen.getByRole('button', { name: 'Prepare picture subtitles', hidden: true })).toBeInTheDocument()

    rerender(
      <Bar
        options={[]}
        status="idle"
        picturesUnavailable
        picturePrepareStatus="done"
        onRetry={onRetry}
        onPreparePicture={onPreparePicture}
      />,
    )
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(/No readable picture subtitles/i)
    expect(screen.queryByRole('button', { name: /Prepare picture subtitles/, hidden: true })).toBeNull()
    expect(screen.getByRole('button', { name: 'Check again', hidden: true })).toBeInTheDocument()

    rerender(
      <Bar
        options={[]}
        status="pending"
        picturesUnavailable
        picturePrepareStatus="done"
        onRetry={onRetry}
        onPreparePicture={onPreparePicture}
      />,
    )
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent(
      'Preparing picture subtitles… This can take a few minutes when the server is busy.',
    )
    expect(screen.queryByRole('button', { name: /Prepare picture subtitles/, hidden: true })).toBeNull()

    rerender(<Bar options={[]} status="pending" picturesUnavailable onRetry={onRetry} onPreparePicture={onPreparePicture} />)
    expect(screen.getByRole('status', { hidden: true })).toHaveTextContent('Preparing more subtitles…')
    expect(screen.queryByRole('button', { name: /Prepare picture subtitles/, hidden: true })).toBeNull()
  })

  it('is a named radio group of Off plus every track, each read with its origin', () => {
    render(<Bar initial="emb-3" />)
    expect(screen.getByRole('radiogroup', { name: 'Subtitle track', hidden: true })).toBeInTheDocument()
    expect(radios().map((r) => r.closest('label')?.textContent)).toEqual([
      'Off ',
      'English ',
      'English · SDH ',
      'Spanish Auto-generated',
    ])
    expect(screen.getByRole('radio', { name: 'Spanish Auto-generated', hidden: true })).not.toBeChecked()
    expect(screen.getByRole('radio', { name: 'English · SDH', hidden: true })).toBeChecked()
    // One group, so the arrow keys move within it.
    expect(new Set(radios().map((r) => r.getAttribute('name'))).size).toBe(1)
  })

  it('the button opens the menu and names the choice; picking applies it', () => {
    const onPick = vi.fn()
    render(<Bar onPick={onPick} />)
    const button = screen.getByRole('button', { name: 'Subtitles: Off' })
    expect(button).toHaveAttribute('popovertarget', popover().id)
    expect(button).not.toHaveClass('media-controls__button--active')

    fireEvent.click(radios()[2])
    expect(onPick).toHaveBeenLastCalledWith('emb-3')
    expect(screen.getByRole('button', { name: 'Subtitles: English · SDH' })).toHaveClass(
      'media-controls__button--active',
    )
    fireEvent.click(radios()[0])
    expect(onPick).toHaveBeenLastCalledWith(null)
  })

  it('a tap on a row, or Enter, closes the menu; arrow-key changes leave it open', () => {
    render(<Bar />)
    const hide = vi.fn()
    popover().hidePopover = hide
    // What an arrow key does to a radio group.
    fireEvent.click(radios()[1])
    expect(hide).not.toHaveBeenCalled()
    fireEvent.keyDown(radios()[1], { key: 'Enter' })
    expect(hide).toHaveBeenCalledTimes(1)
    fireEvent.click(screen.getByText('Spanish', { selector: '.subtitle-menu__name' }))
    expect(hide).toHaveBeenCalledTimes(2)
    expect(radios()[3]).toBeChecked()
  })
})

// Keyboard operability of the custom control path: the app-drawn bar replaces
// the native controls, so the conventional player keys must work while the
// player is mounted, without stealing keys from form fields or buttons.
describe('MediaControls keyboard shortcuts', () => {
  function makeKeyVideo(): HTMLVideoElement {
    const video = makeVideo()
    Object.defineProperty(video, 'pause', { value: vi.fn() })
    Object.defineProperty(video, 'requestFullscreen', {
      value: vi.fn(() => Promise.resolve()),
    })
    return video
  }

  it('Space and k toggle play/pause', () => {
    const video = makeKeyVideo()
    render(
      <MediaControls video={video} offsetSecs={0} totalDurationSecs={100} onSeekBelowOffset={() => undefined} />,
    )
    fireEvent.keyDown(document, { key: ' ' })
    expect(video.play).toHaveBeenCalledTimes(1)
    Object.defineProperty(video, 'paused', { value: false, configurable: true })
    fireEvent.keyDown(document, { key: 'k' })
    expect(video.pause).toHaveBeenCalledTimes(1)
  })

  it('ArrowRight/ArrowLeft seek 10s in absolute title time (re-grants below the session floor)', () => {
    const video = makeKeyVideo()
    video.currentTime = 42
    const onSeekBelowOffset = vi.fn()
    render(
      <MediaControls video={video} offsetSecs={600} totalDurationSecs={7200} onSeekBelowOffset={onSeekBelowOffset} />,
    )
    fireEvent.keyDown(document, { key: 'ArrowRight' })
    expect(video.currentTime).toBe(52)
    video.currentTime = 5
    fireEvent.keyDown(document, { key: 'ArrowLeft' })
    expect(onSeekBelowOffset).toHaveBeenCalledExactlyOnceWith(595)
  })

  it('m mutes, f requests fullscreen, ArrowUp/ArrowDown step the volume', () => {
    const video = makeKeyVideo()
    render(
      <MediaControls video={video} offsetSecs={0} totalDurationSecs={100} onSeekBelowOffset={() => undefined} />,
    )
    fireEvent.keyDown(document, { key: 'm' })
    expect(video.muted).toBe(true)
    fireEvent.keyDown(document, { key: 'ArrowDown' })
    expect(video.volume).toBeCloseTo(0.9)
    fireEvent.keyDown(document, { key: 'ArrowUp' })
    expect(video.volume).toBeCloseTo(1)
    fireEvent.keyDown(document, { key: 'f' })
    expect(video.requestFullscreen).toHaveBeenCalledTimes(1)
  })

  it('leaves keys typed into form fields and pressed on buttons alone', () => {
    const video = makeKeyVideo()
    render(
      <div>
        <input aria-label="Search" />
        <MediaControls video={video} offsetSecs={0} totalDurationSecs={100} onSeekBelowOffset={() => undefined} />
      </div>,
    )
    fireEvent.keyDown(screen.getByLabelText('Search'), { key: ' ' })
    fireEvent.keyDown(screen.getByLabelText('Mute'), { key: ' ' })
    expect(video.play).not.toHaveBeenCalled()
    expect(video.muted).toBe(false)
  })
})

// ── Player parity with the Apple app (skip, markers, episodes, prefs) ──
describe('MediaControls parity controls', () => {
  afterEach(() => localStorage.clear())

  const ep = (id: number, episode: number): MediaEpisode => ({
    id,
    showId: 5,
    season: 1,
    episode,
    title: `E${episode}`,
    airDate: null,
    fileId: id,
  })

  it('back 10 / forward 30 buttons seek in title time, clamped to the title', () => {
    const video = makeVideo()
    video.currentTime = 50
    render(<MediaControls video={video} offsetSecs={0} totalDurationSecs={100} onSeekBelowOffset={() => undefined} />)
    fireEvent.click(screen.getByRole('button', { name: 'Forward 30 seconds' }))
    expect(video.currentTime).toBe(80)
    fireEvent.click(screen.getByRole('button', { name: 'Back 10 seconds' }))
    expect(video.currentTime).toBe(70)
    video.currentTime = 90
    fireEvent.click(screen.getByRole('button', { name: 'Forward 30 seconds' }))
    expect(video.currentTime).toBe(100)
  })

  it('offers Skip Intro inside the marker window and seeks to its end', () => {
    const video = makeVideo()
    video.currentTime = 5
    render(
      <MediaControls
        video={video}
        offsetSecs={0}
        totalDurationSecs={1500}
        onSeekBelowOffset={() => undefined}
        markers={[{ type: 'intro', startSecs: 0, endSecs: 20 }, { type: 'credits', startSecs: 1400, endSecs: 1500 }]}
      />,
    )
    fireEvent.click(screen.getByRole('button', { name: 'Skip Intro' }))
    expect(video.currentTime).toBe(20)
    fireEvent(video, new Event('timeupdate'))
    expect(screen.queryByRole('button', { name: /Skip/ })).toBeNull()
    video.currentTime = 1450
    fireEvent(video, new Event('timeupdate'))
    expect(screen.getByRole('button', { name: 'Skip Credits' })).toBeInTheDocument()
  })

  it('offers Skip Recap, and hands over to Skip Intro where the two meet', () => {
    const video = makeVideo()
    video.currentTime = 3
    render(
      <MediaControls
        video={video}
        offsetSecs={0}
        totalDurationSecs={1500}
        onSeekBelowOffset={() => undefined}
        markers={[{ type: 'intro', startSecs: 41.5, endSecs: 80 }, { type: 'recap', startSecs: 0, endSecs: 41.5 }]}
      />,
    )
    fireEvent.click(screen.getByRole('button', { name: 'Skip Recap' }))
    expect(video.currentTime).toBe(41.5)
    fireEvent(video, new Event('timeupdate'))
    expect(screen.getByRole('button', { name: 'Skip Intro' })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Skip Recap' })).toBeNull()
  })

  it('previous/next episode buttons follow the queue ends', () => {
    const onPick = vi.fn()
    const episodes = [ep(1, 1), ep(2, 2)]
    render(
      <MediaControls
        video={makeVideo()}
        offsetSecs={0}
        totalDurationSecs={100}
        onSeekBelowOffset={() => undefined}
        episodeNav={{ episodes, currentId: 1, prev: null, next: episodes[1], onPick }}
      />,
    )
    expect(screen.getByRole('button', { name: 'Previous episode' })).toBeDisabled()
    fireEvent.click(screen.getByRole('button', { name: 'Next episode' }))
    expect(onPick).toHaveBeenCalledExactlyOnceWith(episodes[1])
  })

  it('applies the persisted speed to the element and its default rate', () => {
    setPlaybackPrefs({ speed: 1.5 })
    const video = makeVideo()
    render(<MediaControls video={video} offsetSecs={0} totalDurationSecs={100} onSeekBelowOffset={() => undefined} />)
    expect(video.playbackRate).toBe(1.5)
    expect(video.defaultPlaybackRate).toBe(1.5)
  })

  it('lists embedded chapters (untitled ones numbered) and seeks through the session split', () => {
    const video = makeVideo()
    const onSeekBelowOffset = vi.fn()
    const chapters = [
      { title: 'Opening', startSecs: 0, endSecs: 300 },
      { title: null, startSecs: 1200, endSecs: 1800 },
    ]
    render(
      <MediaControls
        video={video}
        offsetSecs={600}
        totalDurationSecs={1800}
        onSeekBelowOffset={onSeekBelowOffset}
        chapters={chapters}
      />,
    )
    // The settings popover is closed (hidden) until its button opens it.
    const list = screen.getByRole('region', { name: 'Chapters', hidden: true })
    // In-session: an element seek in session coordinates.
    fireEvent.click(within(list).getByRole('button', { name: /Chapter 2\s*20:00/, hidden: true }))
    expect(video.currentTime).toBe(600)
    // Before this session's -ss floor: a re-grant at the chapter start.
    fireEvent.click(within(list).getByRole('button', { name: /Opening\s*0:00/, hidden: true }))
    expect(onSeekBelowOffset).toHaveBeenCalledWith(0)
  })

  it('shows no Chapters list when the file has none', () => {
    render(
      <MediaControls video={makeVideo()} offsetSecs={0} totalDurationSecs={100} onSeekBelowOffset={() => undefined} chapters={[]} />,
    )
    expect(screen.queryByRole('region', { name: 'Chapters', hidden: true })).toBeNull()
  })
})

describe('MediaControls family filters', () => {
  const familyFilter = (cuts: Cut[]) => ({
    cuts,
    notice: 'Will mute language once. A help, not a guarantee.',
    onReport: vi.fn(() => Promise.resolve()),
    onCutReachesEnd: vi.fn(),
  })
  const bar = (video: HTMLVideoElement, filter: ReturnType<typeof familyFilter> | null, offsetSecs = 0) =>
    render(
      <MediaControls
        video={video}
        offsetSecs={offsetSecs}
        totalDurationSecs={5400}
        onSeekBelowOffset={() => undefined}
        familyFilter={filter}
      />,
    )

  it('offers no family-filter control when the person has no filter on', () => {
    bar(makeVideo(), null)
    expect(screen.queryByRole('button', { name: 'Family filters' })).not.toBeInTheDocument()
  })

  it('offers the control, with the notice and both reports, while filters are on', () => {
    bar(makeVideo(), familyFilter([]))
    expect(screen.getByRole('button', { name: 'Family filters' })).toBeInTheDocument()
    const menu = document.querySelector<HTMLElement>('[popover][aria-label="Family filters"]')!
    expect(menu).toHaveTextContent('Will mute language once. A help, not a guarantee.')
    expect(within(menu).getByRole('button', { name: 'Missed one', hidden: true })).toBeInTheDocument()
    expect(within(menu).getByRole('button', { name: 'Should not have cut', hidden: true })).toBeInTheDocument()
  })

  it('reports in absolute title time on an offset session', () => {
    const video = makeVideo()
    const filter = familyFilter([])
    bar(video, filter, 600)
    video.currentTime = 42.25
    fireEvent.click(screen.getByRole('button', { name: 'Family filters' }))
    const menu = document.querySelector<HTMLElement>('[popover][aria-label="Family filters"]')!
    fireEvent.click(within(menu).getByRole('button', { name: 'Missed one', hidden: true }))
    expect(filter.onReport).toHaveBeenCalledExactlyOnceWith('missed', 642_250, undefined)
  })

  it('shows the muted state on the mute button and gives the sound back after the span', () => {
    const video = makeVideo()
    bar(video, familyFilter([{ startMs: 60_000, endMs: 62_000, action: 'mute', categories: ['language'] }]))

    video.currentTime = 60.5
    fireEvent(video, new Event('timeupdate'))
    fireEvent(video, new Event('volumechange'))
    expect(video.muted).toBe(true)
    expect(screen.getByRole('button', { name: 'Unmute' })).toBeInTheDocument()
    expect(screen.getByRole('status')).toHaveTextContent('[ Muted by filter ]')

    video.currentTime = 62
    fireEvent(video, new Event('timeupdate'))
    fireEvent(video, new Event('volumechange'))
    expect(video.muted).toBe(false)
    expect(screen.getByRole('button', { name: 'Mute' })).toBeInTheDocument()
    expect(screen.getByRole('status')).toHaveTextContent('')
  })

  it('lets the viewer unmute a filtered span with the mute button, and stays out of the way', () => {
    const video = makeVideo()
    bar(video, familyFilter([{ startMs: 60_000, endMs: 62_000, action: 'mute', categories: ['language'] }]))
    video.currentTime = 60.5
    fireEvent(video, new Event('timeupdate'))
    fireEvent(video, new Event('volumechange'))

    fireEvent.click(screen.getByRole('button', { name: 'Unmute' }))
    fireEvent(video, new Event('volumechange'))
    video.currentTime = 61
    fireEvent(video, new Event('timeupdate'))

    expect(video.muted).toBe(false)
    expect(screen.getByRole('status')).toHaveTextContent('')
  })

  it('restores the sound when the bar unmounts mid-span (session swap)', () => {
    const video = makeVideo()
    const utils = bar(video, familyFilter([{ startMs: 60_000, endMs: 62_000, action: 'mute', categories: ['language'] }]))
    video.currentTime = 60.5
    fireEvent(video, new Event('timeupdate'))
    expect(video.muted).toBe(true)
    utils.unmount()
    expect(video.muted).toBe(false)
  })
})

describe('MediaControls seek preview', () => {
  const PLAYLIST =
    '#EXTM3U\n#EXT-X-I-FRAMES-ONLY\n#EXTINF:10.000000,\nthumb_00000.ts?t=T\n#EXTINF:10.000000,\nthumb_00001.ts?t=T\n#EXT-X-ENDLIST\n'
  afterEach(() => vi.unstubAllGlobals())

  function renderBar(trickplayUrl?: string) {
    const utils = render(
      <MediaControls
        video={makeVideo()}
        offsetSecs={0}
        totalDurationSecs={20}
        onSeekBelowOffset={() => undefined}
        trickplayUrl={trickplayUrl}
      />,
    )
    const scrubber = screen.getByLabelText('Seek')
    scrubber.getBoundingClientRect = () => ({ left: 0, width: 100 }) as DOMRect
    const preview = () => utils.container.querySelector('.media-controls__preview')
    return { scrubber, preview }
  }

  it('floats the trick-play frame under the pointer above the scrubber', async () => {
    vi.stubGlobal('fetch', vi.fn(() => Promise.resolve({ ok: true, text: () => Promise.resolve(PLAYLIST) })))
    const { scrubber, preview } = renderBar('http://api.test/s/iframe.m3u8?t=T')

    // 75% of a 20 s title is 0:15, inside the second thumbnail's span.
    await waitFor(() => {
      fireEvent.pointerMove(scrubber, { clientX: 75 })
      expect(preview()).toHaveTextContent('0:15')
    })
    await waitFor(() =>
      expect(preview()?.querySelector('img')).toHaveAttribute('src', 'http://api.test/s/thumb_00001.jpg?t=T'),
    )

    fireEvent.pointerLeave(scrubber)
    expect(preview()).toBeNull()
  })

  it('shows nothing without a trick-play playlist (copy-remux, direct play)', () => {
    const fetchSpy = vi.fn()
    vi.stubGlobal('fetch', fetchSpy)
    const { scrubber, preview } = renderBar()
    fireEvent.pointerMove(scrubber, { clientX: 75 })
    expect(preview()).toBeNull()
    expect(fetchSpy).not.toHaveBeenCalled()
  })
})
