// @vitest-environment jsdom
import '@testing-library/jest-dom/vitest'
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { RecordingSkip } from './RecordingSkip'
import { dvrApi } from '../../lib/api/dvr'

function makeVideo(bufferedTo: number) {
  const video = document.createElement('video')
  const state = { to: bufferedTo }
  Object.defineProperty(video, 'buffered', {
    get: () => ({ length: 1, start: () => 0, end: () => state.to }),
  })
  return { video, state }
}

const at = (video: HTMLVideoElement, secs: number) => {
  video.currentTime = secs
  fireEvent(video, new Event('timeupdate'))
}

describe('RecordingSkip', () => {
  afterEach(cleanup)
  beforeEach(() => {
    vi.spyOn(dvrApi, 'markers').mockResolvedValue([{ type: 'ad', startSecs: 300.2, endSecs: 420.6 }])
  })

  it('offers Skip Ads inside a break and jumps to its end', async () => {
    const { video } = makeVideo(900)
    render(<RecordingSkip video={video} recordingId="r1" />)
    await act(async () => undefined)
    at(video, 299)
    expect(screen.queryByRole('button')).toBeNull()
    at(video, 301)
    fireEvent.click(screen.getByRole('button', { name: 'Skip Ads' }))
    expect(video.currentTime).toBe(420.6)
    expect(screen.queryByRole('button')).toBeNull()
  })

  it('waits until the end of the break is loaded', async () => {
    const { video, state } = makeVideo(400)
    render(<RecordingSkip video={video} recordingId="r1" />)
    await act(async () => undefined)
    at(video, 301)
    expect(screen.queryByRole('button')).toBeNull()
    state.to = 500
    fireEvent(video, new Event('progress'))
    expect(screen.getByRole('button', { name: 'Skip Ads' })).toBeInTheDocument()
  })

  it('shows nothing when the server has no markers route', async () => {
    vi.spyOn(dvrApi, 'markers').mockRejectedValue(new Error('404'))
    const { video } = makeVideo(900)
    render(<RecordingSkip video={video} recordingId="r1" />)
    await act(async () => undefined)
    at(video, 301)
    expect(screen.queryByRole('button')).toBeNull()
  })
})
