// @vitest-environment jsdom
//
// The policy hooks. The rating cap and section limits never apply to an
// admin (their policy is not even consulted), but family filters do: an
// admin who set filters on their own account gets them in their own viewing.

import { renderHook, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useFamilyFilters, usePolicy, useRatingGate, useSectionAccess } from './usePolicy'
import { OPEN_POLICY, type Policy } from '../parentalGate'

const { useAuthMock } = vi.hoisted(() => ({ useAuthMock: vi.fn() }))
vi.mock('../auth', () => ({ useAuth: useAuthMock }))

const fetchMock = vi.fn()

function wrapper() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>
}

function servePolicy(policy: Policy) {
  fetchMock.mockImplementation(() => Promise.resolve(new Response(JSON.stringify(policy))))
}

const FILTERED: Policy = {
  maxContentRating: 'PG',
  allowedSections: { live: false, downloads: true, arr: true },
  kid: false,
  filters: { violence: { action: 'skip', minLevel: 2 }, language: { action: 'mute', minLevel: 1 } },
}

beforeEach(() => {
  fetchMock.mockReset()
  vi.stubGlobal('fetch', fetchMock)
})
afterEach(() => {
  vi.unstubAllGlobals()
})

describe('useFamilyFilters', () => {
  it("returns a member's filters from GET /api/policy", async () => {
    useAuthMock.mockReturnValue({ role: 'user' })
    servePolicy(FILTERED)
    const { result } = renderHook(() => useFamilyFilters(), { wrapper: wrapper() })

    expect(result.current).toBeNull()
    await waitFor(() => expect(result.current).toEqual(FILTERED.filters))
    expect(String(fetchMock.mock.calls[0][0])).toContain('/api/policy')
    expect(fetchMock.mock.calls[0][1]).toEqual({ credentials: 'include' })
  })

  it('reads the policy for an admin too', async () => {
    useAuthMock.mockReturnValue({ role: 'admin' })
    servePolicy(FILTERED)
    const { result } = renderHook(() => useFamilyFilters(), { wrapper: wrapper() })

    await waitFor(() => expect(result.current).toEqual(FILTERED.filters))
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('is null when no category is on, when the policy has no filters, and when the read fails', async () => {
    useAuthMock.mockReturnValue({ role: 'user' })
    servePolicy({ ...FILTERED, filters: { violence: { action: 'off', minLevel: 2 } } })
    const off = renderHook(() => useFamilyFilters(), { wrapper: wrapper() })
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
    await waitFor(() => expect(off.result.current).toBeNull())

    servePolicy(OPEN_POLICY)
    const none = renderHook(() => useFamilyFilters(), { wrapper: wrapper() })
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
    expect(none.result.current).toBeNull()

    fetchMock.mockImplementation(() => Promise.resolve(new Response('{}', { status: 500 })))
    const failed = renderHook(() => useFamilyFilters(), { wrapper: wrapper() })
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(3))
    expect(failed.result.current).toBeNull()
  })

  it('does not fetch while signed out', () => {
    useAuthMock.mockReturnValue({ role: null })
    renderHook(() => useFamilyFilters(), { wrapper: wrapper() })
    expect(fetchMock).not.toHaveBeenCalled()
  })
})

describe('usePolicy with filters in play', () => {
  it('still never fetches a policy for an admin on its own', () => {
    useAuthMock.mockReturnValue({ role: 'admin' })
    const { result } = renderHook(() => usePolicy(), { wrapper: wrapper() })
    expect(result.current).toBe(OPEN_POLICY)
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it("keeps an admin unrestricted even once their policy is cached for the filters", async () => {
    useAuthMock.mockReturnValue({ role: 'admin' })
    servePolicy(FILTERED)
    const { result } = renderHook(
      () => ({ filters: useFamilyFilters(), policy: usePolicy(), gate: useRatingGate(), sections: useSectionAccess() }),
      { wrapper: wrapper() },
    )

    await waitFor(() => expect(result.current.filters).toEqual(FILTERED.filters))
    expect(result.current.policy).toBe(OPEN_POLICY)
    expect(result.current.gate.capped).toBe(false)
    expect(result.current.gate.allows('R')).toBe(true)
    expect(result.current.sections).toEqual({ live: true, downloads: true, arr: true })
  })

  it("applies a member's cap and sections as before, from the one shared read", async () => {
    useAuthMock.mockReturnValue({ role: 'user' })
    servePolicy(FILTERED)
    const { result } = renderHook(
      () => ({ filters: useFamilyFilters(), gate: useRatingGate(), sections: useSectionAccess() }),
      { wrapper: wrapper() },
    )

    await waitFor(() => expect(result.current.gate.capped).toBe(true))
    expect(result.current.gate.allows('R')).toBe(false)
    expect(result.current.gate.allows('PG')).toBe(true)
    expect(result.current.sections.live).toBe(false)
    expect(result.current.filters).toEqual(FILTERED.filters)
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })
})
