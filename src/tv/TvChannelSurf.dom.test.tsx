// @vitest-environment jsdom
//
// Channel up / down on the remote.
import { act, cleanup, render } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { TvChannelSurf } from './TvChannelSurf'

const guide = vi.hoisted(() => ({ rows: [] as unknown[], asked: [] as Array<{ enabled?: boolean }> }))
vi.mock('../lib/hooks/useIptvEpg', () => ({
  useIptvEpgGrid: (_from: string, _to: string, opts: { enabled?: boolean }) => {
    guide.asked.push(opts)
    return { data: guide.rows }
  },
}))

const channel = (stream_id: number) => ({ stream_id, name: `CH ${stream_id}`, num: stream_id, epg_channel_id: 'c', programmes: [{ title: 'x', start_utc: new Date().toISOString(), stop_utc: new Date(Date.now() + 36e5).toISOString() }] })
const press = (detail: number) => act(() => void window.dispatchEvent(new CustomEvent('eex:tv-channel', { detail })))
const surf = (current: number, onPick: (row: { stream_id: number }) => void, categoryIds = [1]) => (
  <TvChannelSurf categoryIds={categoryIds} favorites={new Set()} currentStreamId={current} onPick={onPick} />
)

beforeEach(() => {
  guide.rows = [channel(1), channel(2), channel(3)]
  guide.asked = []
})
afterEach(cleanup)

it('goes one channel up or down in guide order, from the channel playing now, and wraps', () => {
  const onPick = vi.fn()
  const { rerender } = render(surf(2, onPick))
  press(1)
  press(-1)
  rerender(surf(3, onPick))
  press(1)
  rerender(surf(1, onPick))
  press(-1)
  expect(onPick.mock.calls.map(([row]) => row.stream_id)).toEqual([3, 1, 1, 3])
})

it('does nothing with nowhere to go, and nothing after the player closed', () => {
  const onPick = vi.fn()
  guide.rows = [channel(1)]
  const { unmount } = render(surf(1, onPick))
  press(1)
  unmount()
  guide.rows = [channel(1), channel(2)]
  press(1)
  expect(onPick).not.toHaveBeenCalled()
})

it('asks for no guide when no categories are chosen', () => {
  render(surf(1, vi.fn(), []))
  expect(guide.asked.every((o) => o.enabled === false)).toBe(true)
})
