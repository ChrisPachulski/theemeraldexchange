// @vitest-environment jsdom
import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '../api/errors'
import { tunerError } from '../api/tuners'
import { useSetTunerChannel, useTunerLineup, useTunerScan } from './useTuners'

const fetchMock = vi.fn()
const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })
const LINEUP = { channels: [{ streamId: 5, guideNumber: '5.1', name: 'KEX', hd: true, atsc3: false, enabled: true }], skippedProtected: 0 }
const scan = (inProgress: boolean) => ({ inProgress, possible: true, progress: 50, found: 3, source: 'Antenna', sourceList: ['Antenna'] })

let qc: QueryClient
const wrapper = ({ children }: { children: ReactNode }) => <QueryClientProvider client={qc}>{children}</QueryClientProvider>

beforeEach(() => {
  qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  fetchMock.mockReset()
  vi.stubGlobal('fetch', fetchMock)
})
afterEach(cleanup)

describe('useTunerScan', () => {
  it('follows a scan already running and fetches the lineup again when it ends', async () => {
    let running = true
    fetchMock.mockImplementation(async (url: string) => json(url.endsWith('/scan') ? scan(running) : LINEUP))
    const { result } = renderHook(() => useTunerScan('D 1'), { wrapper })
    await waitFor(() => expect(result.current.scanning).toBe(true))
    expect(result.current.finish.data).toBeUndefined()
    running = false
    await waitFor(() => expect(result.current.finish.data).toEqual(LINEUP), { timeout: 4_000 })
    const posts = fetchMock.mock.calls.filter(([, init]) => init.method === 'POST')
    expect(posts.map(([url]) => new URL(url).pathname)).toEqual(['/api/iptv/tuners/D%201/lineup'])
  })
})

describe('useSetTunerChannel', () => {
  it('moves the switch at once and puts it back when the server refuses', async () => {
    let refuse: (r: Response) => void = () => undefined
    fetchMock.mockImplementation((_url: string, init: RequestInit) =>
      init.method === 'PUT' ? new Promise<Response>((r) => (refuse = r)) : Promise.resolve(json(LINEUP)),
    )
    const { result } = renderHook(() => ({ lineup: useTunerLineup('D1'), set: useSetTunerChannel('D1') }), { wrapper })
    await waitFor(() => expect(result.current.lineup.data).toBeDefined())
    act(() => result.current.set.mutate({ streamId: 5, enabled: false }))
    await waitFor(() => expect(result.current.lineup.data?.channels[0].enabled).toBe(false))
    act(() => refuse(json({ error: 'unknown_channel' }, 404)))
    await waitFor(() => expect(result.current.set.error).toBeTruthy())
    expect(result.current.lineup.data?.channels[0].enabled).toBe(true)
  })
})

describe('tunerError', () => {
  it('has words for every code the API documents', () => {
    const codes = ['bad_host', 'tuner_unreachable', 'not_a_tuner', 'tuner_in_use', 'scan_not_possible', 'unknown_device']
    const words = codes.map((c) => tunerError(new ApiError(409, 'raw', c)))
    expect(new Set(words).size).toBe(codes.length)
    expect(words.join()).not.toContain('raw')
    expect(tunerError(new ApiError(403, 'x'))).toMatch(/admin/)
    expect(tunerError(new Error('x'))).toMatch(/Try again/)
  })
})
