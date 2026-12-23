import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { iptvApi } from '../../lib/api/iptv'
import { WARM_REST_MS, warmChannel } from './warmChannel'

const TUNER = 9_000_100_005_001

beforeEach(() => void vi.useFakeTimers())
afterEach(() => {
  vi.useRealTimers()
  vi.restoreAllMocks()
})

it('warms the tuner channel the pointer rests on, and nothing it passes over', () => {
  const warm = vi.spyOn(iptvApi, 'warmLive').mockResolvedValue(undefined)
  warmChannel(TUNER)
  warmChannel(TUNER + 1)
  warmChannel(12345) // A provider channel: nothing to hold, and it ends the wait.
  vi.advanceTimersByTime(WARM_REST_MS)
  expect(warm).not.toHaveBeenCalled()
  warmChannel(TUNER)
  vi.advanceTimersByTime(WARM_REST_MS)
  warmChannel(TUNER)
  vi.advanceTimersByTime(WARM_REST_MS)
  expect(warm.mock.calls).toEqual([[TUNER]])
})
