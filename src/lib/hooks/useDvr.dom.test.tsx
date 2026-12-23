// @vitest-environment jsdom
import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { DvrRecording, DvrRuleOptions } from '../api/dvr'
import { useCreateRule, useDeleteRecording, useLaterAirings, useRulePreview, useTakeLaterAiring } from './useDvr'

const fetchMock = vi.fn()
const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })
const calls = () => fetchMock.mock.calls.map(([url, init]) => `${init.method ?? 'GET'} ${new URL(url).pathname}`)

const rec = (over: Partial<DvrRecording> = {}): DvrRecording => ({
  id: 'old',
  channel_stream_id: 7,
  channel_name: 'KEX',
  title: 'Garden Hour',
  start_utc: '2026-10-10T20:00:00Z',
  stop_utc: '2026-10-10T21:00:00Z',
  status: 'scheduled',
  file_path: null,
  error: null,
  created_at: '',
  updated_at: '',
  priority: 10,
  pad_start_secs: 120,
  pad_stop_secs: 600,
  rule_id: null,
  ...over,
})
const AIRING = { channel_stream_id: 8, channel_name: 'WAVE', title: 'Garden Hour', start_utc: '2026-10-12T20:00:00Z', stop_utc: '2026-10-12T21:00:00Z' }

let qc: QueryClient
const wrapper = ({ children }: { children: ReactNode }) => <QueryClientProvider client={qc}>{children}</QueryClientProvider>
beforeEach(() => {
  qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  fetchMock.mockReset()
  vi.stubGlobal('fetch', fetchMock)
})
afterEach(cleanup)

describe('useTakeLaterAiring', () => {
  const take = async (old: DvrRecording, conflict: DvrRecording['conflict']) => {
    fetchMock.mockImplementation(async (_url: string, init: RequestInit) =>
      init.method === 'POST' ? json({ recording: rec({ ...AIRING, id: 'new', conflict }) }, 201) : json({ status: 'cancelled' }),
    )
    const { result } = renderHook(() => useTakeLaterAiring(), { wrapper })
    let taken: DvrRecording | null = null
    await act(async () => {
      taken = await result.current.mutateAsync({ rec: old, airing: AIRING })
    })
    return taken as DvrRecording | null
  }

  it('schedules the new airing with the same options before dropping the old one', async () => {
    expect(await take(rec(), null)).toMatchObject({ id: 'new' })
    expect(calls()).toEqual(['POST /api/dvr/recordings', 'DELETE /api/dvr/recordings/old', 'DELETE /api/dvr/recordings/old'])
    expect(JSON.parse(fetchMock.mock.calls[0][1].body)).toEqual({ ...AIRING, priority: 10, pad_start_secs: 120, pad_stop_secs: 600 })
  })

  it('leaves a rule’s cancelled row, which tells the rule not to schedule it again', async () => {
    await take(rec({ rule_id: 'r' }), null)
    expect(calls().filter((c) => c.startsWith('DELETE'))).toHaveLength(1)
  })

  it('keeps the old recording when the new airing has no tuner either', async () => {
    expect(await take(rec(), { lost_to: 'x', lost_to_title: 'X', reason: 'no_tuner' })).toBeNull()
    expect(calls().filter((c) => c.endsWith('/old'))).toEqual([])
    expect(calls().filter((c) => c.endsWith('/new'))).toHaveLength(2)
  })
})

it('stopping a running recording sends one DELETE (a second would race the recorder)', async () => {
  fetchMock.mockImplementation(async () => json({ status: 'cancelled' }))
  const { result } = renderHook(() => useDeleteRecording(), { wrapper })
  await act(() => result.current.mutateAsync(rec({ status: 'recording' })))
  expect(calls()).toEqual(['DELETE /api/dvr/recordings/old'])
})

it('later airings are the same title only, after this one, soonest first', async () => {
  const hit = (title: string, start_utc: string) => ({ streamId: 1, channelName: 'K', programme: { title, start_utc, stop_utc: start_utc } })
  fetchMock.mockImplementation(async () =>
    json({
      total: 4,
      hits: [
        hit('Garden Hour', '2026-10-14T20:00:00Z'),
        hit('garden hour', '2026-10-12T20:00:00Z'),
        hit('Garden Hour Extra', '2026-10-13T20:00:00Z'),
        hit('Garden Hour', '2026-10-10T20:30:00Z'),
      ],
    }),
  )
  const { result } = renderHook(() => useLaterAirings(rec()), { wrapper })
  await waitFor(() => expect(result.current.data).toBeDefined())
  expect(result.current.data?.map((h) => h.programme.start_utc)).toEqual(['2026-10-12T20:00:00Z', '2026-10-14T20:00:00Z'])
})

it('record series falls back to the title when the programme left the guide', async () => {
  const options: DvrRuleOptions = { any_channel: false, new_only: true, keep_last: null, priority: 0, pad_start_secs: 60, pad_stop_secs: 180 }
  fetchMock.mockResolvedValueOnce(json({ error: 'programme_not_found' }, 404))
  fetchMock.mockResolvedValue(json({ rule: { id: 'r' }, recordings: [] }, 201))
  const { result } = renderHook(() => useCreateRule(), { wrapper })
  await act(() => result.current.mutateAsync({ from: AIRING, options }))
  expect(calls()).toEqual(['POST /api/dvr/rules/from-programme', 'POST /api/dvr/rules'])
  expect(JSON.parse(fetchMock.mock.calls[1][1].body)).toMatchObject({ title: 'Garden Hour', channel_stream_id: 8, new_only: true })
})

it('a refused preview is not retried, and one already asked for is not asked again', async () => {
  fetchMock.mockImplementation(async () => json({ airings: [] }))
  const input = { title: 'X', channel_stream_id: 1, any_channel: false, new_only: true, priority: 0 }
  const { result, rerender } = renderHook((p) => useRulePreview(p), { wrapper, initialProps: input })
  await waitFor(() => expect(result.current.isSuccess).toBe(true))
  rerender({ ...input, new_only: false })
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  rerender(input)
  await new Promise((r) => setTimeout(r, 20))
  expect(fetchMock).toHaveBeenCalledTimes(2)
  fetchMock.mockImplementation(async () => json({ error: 'rate_limited' }, 429))
  rerender({ ...input, priority: 10 })
  await waitFor(() => expect(result.current.isError).toBe(true))
  expect(fetchMock).toHaveBeenCalledTimes(3)
})
