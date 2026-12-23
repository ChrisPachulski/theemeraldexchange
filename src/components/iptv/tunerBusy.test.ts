import { describe, expect, it, vi } from 'vitest'
import { ApiError } from '../../lib/api/errors'
import { hintLikelyWatch } from '../../lib/liveHint'
import { busyAdvice, busyHeadline, busySentence, holderChannel, holderUse, tunerBusyFromError } from './tunerBusy'

const holder = { purpose: 'live' as const, channel: 1, title: '5.1 KEX', sinceMs: 0, idle: false }
const busy = (details: Record<string, unknown>) => tunerBusyFromError(new ApiError(503, 'x', 'tuner_busy', details))!

describe('tunerBusy', () => {
  it('reads the 503 body and ignores other errors', () => {
    expect(busy({ devices: [{ tunerCount: 2 }, { tunerCount: 2 }], holders: [holder], external: true })).toEqual({
      tunerCount: 4,
      holders: [holder],
      external: true,
    })
    expect(busy({})).toEqual({ tunerCount: 0, holders: [], external: false })
    expect(tunerBusyFromError(new ApiError(503, 'x', 'remux_warming'))).toBeNull()
    expect(tunerBusyFromError(new Error('net'))).toBeNull()
  })

  it('says who holds the tuners and what to do', () => {
    expect([1, 2, 3, 0].map((n) => busyHeadline(busy({ devices: [{ tunerCount: n }] })))).toEqual([
      'The antenna tuner is in use',
      'Both antenna tuners are in use',
      'All 3 antenna tuners are in use',
      'All antenna tuners are in use',
    ])
    expect(holderUse({ ...holder, purpose: 'record' })).toMatch(/^Recording since/)
    expect(holderUse({ ...holder, purpose: 'preview' })).toBe('Guide preview')
    expect(holderUse({ ...holder, idle: true })).toBe('Paused or left open')
    expect(holderChannel({ ...holder, title: null })).toBe('Another channel')
    const ours = busy({ devices: [{ tunerCount: 1 }], holders: [holder] })
    expect(busyAdvice(ours)).toMatch(/^Stop one of these/)
    expect(busySentence(ours)).toMatch(/^The antenna tuner is in use: 5\.1 KEX \(being watched since .*\)\.$/)
    expect(busySentence(busy({ devices: [{ tunerCount: 2 }], external: true }))).toContain('Another app or TV')
  })
})

describe('hintLikelyWatch', () => {
  it('posts once and swallows a server without the route', async () => {
    const fetchMock = vi.fn().mockResolvedValue(new Response('{}', { status: 404 }))
    vi.stubGlobal('fetch', fetchMock)
    vi.stubGlobal('window', { location: { origin: 'http://localhost' }, dispatchEvent: vi.fn() })
    hintLikelyWatch(7)
    await new Promise((r) => setTimeout(r))
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual(['http://localhost/api/iptv/stream/live/7/hint'])
  })
})
