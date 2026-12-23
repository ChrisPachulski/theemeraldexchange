// @vitest-environment jsdom
//
// The raw MPEG-TS branch, with mpegts.js replaced by an event bus: what a live
// feed that ends, and a play() that is interrupted, do to the picture.
import { act, cleanup, render } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import IptvPlayer from './IptvPlayer'
import type { StreamGrant } from '../../lib/api/iptv'

const { FakePlayer, players } = vi.hoisted(() => {
  class FakePlayer {
    handlers = new Map<string, Array<() => void>>()
    playResult: () => Promise<void> = () => Promise.resolve()
    load = vi.fn()
    unload = vi.fn()
    // Not a vi.fn(): a spy handles the promise it returns, and hides the leak.
    plays = 0
    play() {
      this.plays += 1
      return this.playResult()
    }
    attachMediaElement = vi.fn()
    detachMediaElement = vi.fn()
    destroy = vi.fn()
    on(event: string, handler: () => void) {
      this.handlers.set(event, [...(this.handlers.get(event) ?? []), handler])
    }
    emit(event: string) {
      this.handlers.get(event)?.forEach((h) => h())
    }
  }
  return { FakePlayer, players: [] as InstanceType<typeof FakePlayer>[] }
})
vi.mock('mpegts.js', () => ({
  default: {
    isSupported: () => true,
    Events: { ERROR: 'error', LOADING_COMPLETE: 'loading_complete' },
    ErrorTypes: {},
    createPlayer: () => {
      const p = new FakePlayer()
      p.playResult = nextPlay
      players.push(p)
      return p
    },
  },
}))
let nextPlay: () => Promise<void> = () => Promise.resolve()

const LIVE: StreamGrant = { delivery: 'mpegts', url: '/api/iptv/stream/live/9.ts?t=tok' }

async function mount(props: Partial<React.ComponentProps<typeof IptvPlayer>> = {}) {
  render(<IptvPlayer grant={LIVE} autoPlay {...props} />)
  await act(async () => {
    await vi.advanceTimersByTimeAsync(0)
    await vi.dynamicImportSettled()
  })
  return players[0]
}
const tick = (ms: number) =>
  act(async () => {
    await vi.advanceTimersByTimeAsync(ms)
  })

beforeEach(() => {
  vi.useFakeTimers()
  players.length = 0
  nextPlay = () => Promise.resolve()
  HTMLMediaElement.prototype.pause = vi.fn()
  HTMLMediaElement.prototype.load = vi.fn()
})
afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

describe('a raw live feed that ends without an error', () => {
  it('is dialed again, like one that broke', async () => {
    const player = await mount()
    expect(player.load).toHaveBeenCalledTimes(1)
    player.emit('loading_complete')
    await tick(600)
    expect(player.unload).toHaveBeenCalledTimes(1)
    expect(player.load).toHaveBeenCalledTimes(2)
    expect(player.plays).toBe(2)
  })

  it('that ends again goes to the server remux, whose answer names an off-air channel', async () => {
    const onDeliveryStruggling = vi.fn()
    const player = await mount({ onDeliveryStruggling })
    player.emit('loading_complete')
    await tick(600)
    expect(onDeliveryStruggling).not.toHaveBeenCalled()
    player.emit('loading_complete')
    expect(onDeliveryStruggling).toHaveBeenCalledTimes(1)
  })

  it('does not touch a programme that is meant to end (catch-up, a recording)', async () => {
    const onEnded = vi.fn()
    const onDeliveryStruggling = vi.fn()
    const player = await mount({ finite: true, onEnded, onDeliveryStruggling })
    player.emit('loading_complete')
    await tick(5_000)
    expect(player.load).toHaveBeenCalledTimes(1)
    act(() => void document.querySelector('video')!.dispatchEvent(new Event('ended')))
    expect(onEnded).toHaveBeenCalledTimes(1)
    expect(onDeliveryStruggling).not.toHaveBeenCalled()
  })
})

it('a play() interrupted by a channel change is not an unhandled error', async () => {
  const unhandled = vi.fn()
  process.on('unhandledRejection', unhandled)
  nextPlay = () => Promise.reject(new DOMException('The play() request was interrupted by a call to pause().', 'AbortError'))
  const player = await mount()
  player.emit('error')
  await tick(600)
  expect(player.plays).toBe(2)
  vi.useRealTimers()
  await new Promise((r) => setTimeout(r, 20))
  process.off('unhandledRejection', unhandled)
  expect(unhandled).not.toHaveBeenCalled()
})
