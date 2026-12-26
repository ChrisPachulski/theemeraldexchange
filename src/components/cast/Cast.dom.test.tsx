// @vitest-environment jsdom
//
// The casting surfaces as a person uses them: the player's Cast button, the
// panel and the bar, over the page's real controller (lib/cast/cast.ts) and the
// real receiver, joined by the stand-in Cast SDKs. The API is replaced at its
// client; the local player is a stub that says what it was asked to play.

import '@testing-library/jest-dom/vitest'
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi, type MockInstance } from 'vitest'
// @ts-expect-error plain ES module without types
import * as core from '../../../clients/chromecast/receiver/receiver-core.js'
import { installReceiverSdk, installSenderSdk, type CastPort, type FakeDevice, type SenderHooks } from '../../../clients/test/fake-cast'
import { ApiError } from '../../lib/api/errors'
import { iptvApi } from '../../lib/api/iptv'
import { mediaApi, type MediaEpisode, type PlaybackGrant, type WatchEntry } from '../../lib/api/media'
import { cast } from '../../lib/cast/cast'
import type { CastTitle } from '../../lib/cast/castController'
import { setPlaybackPrefs } from '../../lib/playbackPrefs'
import { CastButton } from './CastButton'
import { CastLayer } from './CastLayer'

vi.mock('../media/MediaPlayer', () => ({
  MediaPlayer: (p: { title: string; startPositionSecs?: number; episodes?: MediaEpisode[]; onPlayEpisode?: (ep: MediaEpisode) => void; onClose: () => void }) => (
    <div role="dialog" aria-label={p.title}>
      <p>from {Math.floor(p.startPositionSecs ?? 0)}</p>
      <button onClick={() => p.onPlayEpisode?.(p.episodes![2])}>local next</button>
      <button onClick={p.onClose}>close player</button>
    </div>
  ),
}))
const guide = vi.hoisted(() => ({ rows: [] as unknown[] }))
vi.mock('../../lib/hooks/useIptvEpg', () => ({ useIptvEpgGrid: () => ({ data: guide.rows, isLoading: false, error: null, refetch: vi.fn() }) }))

const EPISODES = [1, 2, 3].map((n) => ({ id: 100 + n, showId: 5, season: 1, episode: n, title: `Chapter ${n}`, airDate: null, fileId: n })) as MediaEpisode[]
const EPISODE: CastTitle = { source: 'media', kind: 'episode', id: 102, title: 'A Show — S01E02 · Chapter 2', episodes: EPISODES }
const FILM: CastTitle = { source: 'media', kind: 'movie', id: 42, title: 'A Film' }
const CHANNEL: CastTitle = { source: 'live', id: '9', title: 'News', guideCategoryIds: [21], favorites: [] }

let device: FakeDevice
let hooks: SenderHooks
let playback: MockInstance<typeof mediaApi.playback>
let saveWatch: MockInstance<typeof mediaApi.saveWatch>
let watchRows: WatchEntry[] = []
let grants = 0

const tick = (ms = 20) =>
  act(async () => {
    await vi.advanceTimersByTimeAsync(ms)
  })
const click = async (el: HTMLElement) => {
  fireEvent.click(el)
  await tick()
}
const button = (name: string | RegExp, within_: { getByRole: typeof screen.getByRole } = screen) => within_.getByRole('button', { name })
const panel = () => within(screen.getByRole('dialog', { name: 'Now casting' }))
const bar = () => within(screen.getByRole('region', { name: 'Now casting' }))
const slider = (name: string) => panel().getByRole<HTMLInputElement>('slider', { name })

// One page, one SDK, as in a browser: the controller joins it once.
beforeAll(async () => {
  vi.useFakeTimers()
  const toSender: Array<(m: never) => void> = []
  const toReceiver: Array<(m: never) => void> = []
  const port = (to: typeof toSender, from: typeof toSender): CastPort => ({
    post: (m) => {
      const raw = JSON.stringify(m)
      queueMicrotask(() => to.forEach((fn) => fn(JSON.parse(raw) as never)))
    },
    on: (fn) => from.push(fn),
  })
  const tv = { setInterval: (fn: () => void, ms: number) => setInterval(fn, ms) } as unknown as { __device: FakeDevice; cast: unknown }
  installReceiverSdk(tv, port(toSender, toReceiver))
  core
    .createReceiver({
      cast: tv.cast,
      fetch: async () => ({ ok: true, status: 200, text: async () => `#EXTM3U\n${'#EXTINF:6,\ns.ts\n'.repeat(1000)}`, json: async () => ({}) }),
    })
    .start()
  installSenderSdk(globalThis, port(toReceiver, toSender))
  device = tv.__device
  hooks = (globalThis as unknown as { __sender: SenderHooks }).__sender
  window.__EXCHANGE_CONFIG__ = { castAppId: 'ABCD1234' }
})
afterAll(() => {
  vi.useRealTimers()
  delete window.__EXCHANGE_CONFIG__
})

beforeEach(() => {
  hooks.pick = 'device'
  device.audio = []
  watchRows = []
  playback = vi.spyOn(mediaApi, 'playback').mockImplementation(async (): Promise<PlaybackGrant> => {
    const s = `${window.location.origin}/api/transcode/session/s${++grants}`
    return {
      delivery: 'hls',
      watchEpoch: 321,
      url: `${s}/index.m3u8?t=tok`,
      heartbeatUrl: `${s}/heartbeat?t=tok`,
      stopUrl: `${s}/stop?t=tok`,
      durationSecs: 3600,
      subtitle: { url: `${s}/sub.vtt?t=tok`, language: 'en', forced: false },
    }
  })
  saveWatch = vi.spyOn(mediaApi, 'saveWatch').mockResolvedValue({ ok: true })
  vi.spyOn(mediaApi, 'watch').mockImplementation(async () => watchRows)
  vi.spyOn(mediaApi, 'flushWatch').mockImplementation(() => undefined)
  vi.spyOn(mediaApi, 'stop').mockResolvedValue(undefined)
  vi.spyOn(iptvApi, 'grantLive').mockImplementation(async (id) => ({
    url: `${window.location.origin}/api/iptv/stream/live/${id}/remux/index.m3u8?t=tok`,
    delivery: 'hls',
    sessionId: `live:${id}`,
  }))
  vi.spyOn(iptvApi, 'killSession').mockResolvedValue(undefined as never)
})
afterEach(async () => {
  await act(async () => {
    void cast.stopCasting()
    await vi.advanceTimersByTimeAsync(50)
    cast.takeLocal()
    cast.dismiss()
  })
  cleanup()
  localStorage.clear()
  window.location.hash = ''
  vi.restoreAllMocks()
})

function layer() {
  const client = new QueryClient()
  render(
    <QueryClientProvider client={client}>
      <CastLayer sub="local:me" />
    </QueryClientProvider>,
  )
  return client
}

async function casting(title: CastTitle, start = 0) {
  const client = layer()
  await act(async () => {
    void cast.connect()
    await vi.advanceTimersByTimeAsync(20)
    void cast.play(title, start, { openPanel: true })
    await vi.advanceTimersByTimeAsync(100)
  })
  return client
}

describe('the Cast button', () => {
  it('shows itself once a device is there, and hands over only when one was picked', async () => {
    const onConnected = vi.fn()
    hooks.setDevices(false)
    render(<CastButton onConnected={onConnected} />)
    await tick()
    expect(screen.queryByRole('button')).toBeNull()
    act(() => hooks.setDevices(true))
    hooks.pick = 'cancel'
    await click(button('Cast to a TV'))
    expect(onConnected).not.toHaveBeenCalled()
    expect(screen.queryByRole('alert')).toBeNull()
    hooks.pick = 'timeout'
    await click(button('Cast to a TV'))
    expect(screen.getByRole('alert')).toHaveTextContent('Couldn’t connect to that device')
    hooks.pick = 'device'
    fireEvent.click(button('Cast to a TV'))
    expect(button('Cast to a TV')).toBeDisabled()
    fireEvent.click(button('Cast to a TV'))
    await tick()
    expect(onConnected).toHaveBeenCalledTimes(1)
  })
})

describe('the panel', () => {
  it('says what plays where, and its transport drives the TV', async () => {
    await casting(EPISODE, 600)
    expect(panel().getByRole('status')).toHaveTextContent('Playing on Living Room TV')
    expect(panel().getByRole('heading')).toHaveTextContent('A Show — S01E02 · Chapter 2')
    expect(slider('Seek')).toHaveAttribute('aria-valuetext', '10:00 of 1:00:00')

    await click(button('Pause', panel()))
    expect(device.state).toBe('PAUSED')
    expect(panel().getByRole('status')).toHaveTextContent('Paused on Living Room TV')
    await click(button('Forward 30 seconds', panel()))
    expect(device.time).toBeCloseTo(30, 0)
    await click(button('Back 10 seconds', panel()))
    expect(device.time).toBeCloseTo(20, 0)
    await click(button('Play', panel()))
    expect(device.state).toBe('PLAYING')
  })

  it('seeks once, where the slider is let go', async () => {
    await casting(EPISODE, 600)
    await click(button('Pause', panel()))
    fireEvent.change(slider('Seek'), { target: { value: '700' } })
    fireEvent.change(slider('Seek'), { target: { value: '900' } })
    await tick()
    expect(device.time).toBeLessThan(5)
    // The readout follows the thumb meanwhile.
    expect(slider('Seek')).toHaveAttribute('aria-valuetext', '15:00 of 1:00:00')
    fireEvent.pointerUp(slider('Seek'))
    await tick()
    expect(device.time).toBeCloseTo(300, 0)
    // Letting go of nothing is not a seek.
    fireEvent.blur(slider('Seek'))
    await tick()
    expect(device.time).toBeCloseTo(300, 0)
    expect(playback).toHaveBeenCalledTimes(1)
  })

  it('sets the TV’s volume and mute', async () => {
    await casting(FILM)
    fireEvent.change(slider('TV volume'), { target: { value: '0.25' } })
    await tick()
    expect(device.volume).toBe(0.25)
    expect(slider('TV volume')).toHaveAttribute('aria-valuetext', '25%')
    await click(button('Mute the TV', panel()))
    expect(device.muted).toBe(true)
    await click(button('Unmute the TV', panel()))
    expect(device.muted).toBe(false)
  })

  it('offers audio only when there is a choice, and switches tracks', async () => {
    await casting(FILM)
    expect(panel().queryByRole('combobox', { name: 'Audio' })).toBeNull()
    device.audio = [
      { trackId: 1, language: 'en', name: 'English' },
      { trackId: 2, language: 'fr', name: null },
    ]
    await act(async () => {
      void cast.play({ ...FILM, id: 43 })
      await vi.advanceTimersByTimeAsync(50)
    })
    const audio = panel().getByRole<HTMLSelectElement>('combobox', { name: 'Audio' })
    expect(Array.from(audio.options, (o) => o.text)).toEqual(['English', 'French'])
    fireEvent.change(audio, { target: { value: '2' } })
    await tick()
    expect(device.activeAudio).toBe(2)
    const subtitles = panel().getByRole<HTMLSelectElement>('combobox', { name: 'Subtitles' })
    expect(Array.from(subtitles.options, (o) => o.text)).toEqual(['Off', 'English'])
    fireEvent.change(subtitles, { target: { value: subtitles.options[1].value } })
    await tick()
    expect(device.activeText).toHaveLength(1)
    expect(device.activeAudio).toBe(2)
    fireEvent.change(subtitles, { target: { value: '' } })
    await tick()
    expect(device.activeText).toEqual([])
  })

  it('steps through episodes, starting each at its own resume point', async () => {
    watchRows = [{ mediaKind: 'episode', mediaId: 101, positionSecs: 90, completed: false } as WatchEntry]
    await casting(EPISODE)
    await click(button('Previous episode', panel()))
    expect(panel().getByRole('heading')).toHaveTextContent('A Show — S01E01 · Chapter 1')
    expect(playback).toHaveBeenLastCalledWith('episode', 101, expect.anything(), 90, undefined)
    expect(button('Previous episode', panel())).toBeDisabled()
    await click(button('Next episode', panel()))
    await click(button('Next episode', panel()))
    expect(panel().getByRole('heading')).toHaveTextContent('S01E03')
    expect(button('Next episode', panel())).toBeDisabled()
  })

  it('a film has no episode buttons', async () => {
    await casting(FILM)
    expect(panel().queryByRole('button', { name: /episode/i })).toBeNull()
  })

  it('closes to the bar by button, Escape or the backdrop, not by a click inside', async () => {
    await casting(FILM)
    fireEvent.click(panel().getByRole('heading'))
    expect(screen.queryByRole('dialog', { name: 'Now casting' })).not.toBeNull()
    await click(button('Keep browsing', panel()))
    await click(button(/Open casting controls: A Film/, bar()))
    fireEvent.keyDown(screen.getByRole('dialog', { name: 'Now casting' }), { key: 'Escape' })
    await click(button(/Open casting controls/, bar()))
    fireEvent.click(screen.getByRole('dialog', { name: 'Now casting' }).parentElement!)
    expect(bar().getByText('A Film')).toBeInTheDocument()
  })

  it('takes focus back when the player it replaced returns it to the page', async () => {
    render(<button>opener</button>)
    await casting(FILM)
    act(() => cast.setPanel(false))
    act(() => cast.setPanel(true))
    screen.getByText('opener').focus()
    await tick(60)
    expect(document.activeElement).toBe(screen.getByRole('dialog', { name: 'Now casting' }))
  })
})

describe('the bar', () => {
  it('controls the TV while browsing and lifts the page’s bottom chrome', async () => {
    await casting(FILM, 1800)
    act(() => cast.setPanel(false))
    expect(document.documentElement).toHaveAttribute('data-casting')
    await click(button('Pause', bar()))
    expect(device.state).toBe('PAUSED')
    expect(bar().getByRole('status')).toHaveTextContent('Paused on Living Room TV')
    await click(button('Play', bar()))
    expect(device.state).toBe('PLAYING')
    await click(button('Stop casting', bar()))
    expect(screen.queryByRole('region', { name: 'Now casting' })).toBeNull()
    expect(document.documentElement).not.toHaveAttribute('data-casting')
  })

  it('refreshes Continue watching after each saved resume point', async () => {
    const client = await casting(FILM, 60)
    const refreshed = vi.spyOn(client, 'invalidateQueries')
    await tick(11_000)
    expect(saveWatch).toHaveBeenCalledWith(expect.objectContaining({
      kind: 'movie', id: 42, order: { epoch: 321, sequence: 1 },
    }))
    window.dispatchEvent(new Event('pagehide'))
    expect(mediaApi.flushWatch).toHaveBeenCalledWith(expect.objectContaining({ order: { epoch: 321, sequence: 2 } }))
    expect(refreshed).toHaveBeenCalledWith({ queryKey: ['media', 'watch'] })
  })

  it('connected with nothing on, it asks for something to watch', async () => {
    layer()
    await act(async () => {
      void cast.connect()
      await vi.advanceTimersByTimeAsync(20)
    })
    expect(bar().getByText('Pick something to watch')).toBeInTheDocument()
    expect(bar().getByRole('status')).toHaveTextContent('Connected to Living Room TV')
    expect(bar().queryByRole('button', { name: /Resume|Replay/ })).toBeNull()
  })
})

describe('coming back to this browser', () => {
  it('Stop casting opens the local player at the TV’s position, with the show’s episodes', async () => {
    watchRows = [{ mediaKind: 'episode', mediaId: 103, positionSecs: 12, completed: false } as WatchEntry]
    await casting(EPISODE, 600)
    await tick(5_000)
    await click(button('Stop casting', panel()))
    expect(device.state).toBe('IDLE')
    const player = screen.getByRole('dialog', { name: 'A Show — S01E02 · Chapter 2' })
    expect(player).toHaveTextContent('from 605')
    await click(screen.getByText('local next'))
    expect(screen.getByRole('dialog', { name: 'A Show — S01E03 · Chapter 3' })).toHaveTextContent('from 12')
    await click(screen.getByText('close player'))
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it('a channel goes back through the Live tab', async () => {
    await casting(CHANNEL)
    await click(button('Stop casting', panel()))
    expect(window.location.hash).toBe('#/live/9')
    expect(iptvApi.killSession).toHaveBeenCalledWith('live:9')
    expect(cast.getSnapshot().local).toBeNull()
  })

  it('a TV that vanishes offers Play here, or can be dismissed', async () => {
    await casting(FILM, 600)
    act(() => device.shutdown())
    await tick()
    expect(bar().getByRole('status')).toHaveTextContent('Living Room TV stopped casting')
    await click(button('Play here', bar()))
    expect(screen.getByRole('dialog', { name: 'A Film' })).toHaveTextContent('from 600')
    await click(screen.getByText('close player'))

    cleanup()
    await casting(FILM, 600)
    act(() => device.shutdown())
    await tick()
    await click(button(/Open casting controls/, bar()))
    expect(panel().queryByRole('slider', { name: 'TV volume' })).toBeNull()
    await click(button('Dismiss', panel()))
    expect(screen.queryByRole('region')).toBeNull()
    expect(screen.queryByRole('dialog')).toBeNull()
  })
})

describe('when the title is over or fails', () => {
  it('a refused title says why; Try again starts it, Play here gives up on the TV', async () => {
    playback.mockRejectedValueOnce(new ApiError(429, 'x'))
    await casting(FILM, 30)
    expect(panel().getByRole('alert')).toHaveTextContent('All playback slots are in use')
    expect(panel().getByRole('status')).toHaveTextContent('Couldn’t play on Living Room TV')
    await click(button('Try again', panel()))
    expect(panel().queryByRole('alert')).toBeNull()
    expect(device.state).toBe('PLAYING')

    playback.mockRejectedValueOnce(new ApiError(404, 'x'))
    act(() => device.end('CANCELLED'))
    await tick()
    await click(button('Resume', panel()))
    await click(button('Play here', panel()))
    expect(screen.getByRole('dialog', { name: 'A Film' })).toBeInTheDocument()
  })

  it('at the end of a film it offers Replay from the start', async () => {
    await casting(FILM, 600)
    act(() => device.end('FINISHED'))
    await tick()
    expect(panel().getByRole('status')).toHaveTextContent('Finished on Living Room TV')
    await click(button('Replay', panel()))
    expect(playback).toHaveBeenLastCalledWith('movie', 42, expect.anything(), 0, undefined)
  })

  it('with autoplay off, the next episode is one press away', async () => {
    setPlaybackPrefs({ autoplayNext: false })
    await casting(EPISODE)
    act(() => device.end('FINISHED'))
    await tick()
    expect(playback).toHaveBeenCalledTimes(1)
    await click(button('Play S01E03', panel()))
    expect(panel().getByRole('heading')).toHaveTextContent('S01E03')
    setPlaybackPrefs({ autoplayNext: true })
  })
})

describe('live channels', () => {
  it('has no timeline, and changes channel from the guide', async () => {
    const row = (stream_id: number, name: string) => ({ stream_id, name, num: stream_id, epg_channel_id: 'c', programmes: [{ channel_id: 'c', start_utc: new Date(Date.now() - 6e5).toISOString(), stop_utc: new Date(Date.now() + 6e5).toISOString(), title: 'On now', description: null }] })
    guide.rows = [row(9, 'News'), row(10, 'Sports')]
    await casting(CHANNEL)
    expect(panel().queryByRole('slider', { name: 'Seek' })).toBeNull()
    expect(panel().queryByRole('button', { name: /seconds/ })).toBeNull()
    await click(button('Change channel', panel()))
    await click(button('Close guide', panel()))
    expect(panel().queryByRole('region', { name: 'Channel guide' })).toBeNull()
    await click(button('Change channel', panel()))
    await click(panel().getByTitle('Switch to Sports'))
    expect(panel().getByRole('heading', { level: 2 })).toHaveTextContent('Sports')
    expect(iptvApi.grantLive).toHaveBeenLastCalledWith('10')
    expect(panel().queryByRole('region', { name: 'Channel guide' })).toBeNull()
  })
})
