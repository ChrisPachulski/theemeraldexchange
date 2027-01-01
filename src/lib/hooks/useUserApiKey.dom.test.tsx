// @vitest-environment jsdom
//
// Mounted-hook tests for useUserApiKey — the server-side BYO-key flow.
// The settings API client is mocked at the module boundary; localStorage
// is jsdom's real implementation, seeded per test with keys an older
// version left there in plaintext.

import { act, renderHook, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { ReactNode } from 'react'
import { useUserApiKey } from './useUserApiKey'

const { getInfoMock, putKeyMock, deleteKeyMock, useAuthMock } = vi.hoisted(() => ({
  getInfoMock: vi.fn(),
  putKeyMock: vi.fn(),
  deleteKeyMock: vi.fn(),
  useAuthMock: vi.fn(),
}))

vi.mock('../api/settings', () => ({
  getAnthropicKeyInfo: getInfoMock,
  putAnthropicKey: putKeyMock,
  deleteAnthropicKey: deleteKeyMock,
}))
vi.mock('../auth', () => ({ useAuth: useAuthMock }))

const SUB = 'plex:1'
const SCOPED = `eex.apiKey.${SUB}`
const LEGACY = 'eex.apiKey'

function wrapper({ children }: { children: ReactNode }) {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return <QueryClientProvider client={qc}>{children}</QueryClientProvider>
}

function wrapperWithClient(qc: QueryClient) {
  return function StableWrapper({ children }: { children: ReactNode }) {
    return <QueryClientProvider client={qc}>{children}</QueryClientProvider>
  }
}

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise
    reject = rejectPromise
  })
  return { promise, resolve, reject }
}

beforeEach(() => {
  localStorage.clear()
  useAuthMock.mockReturnValue({ user: { sub: SUB, username: 'guest' } })
  getInfoMock.mockResolvedValue({ set: false })
  putKeyMock.mockResolvedValue({ set: true, last4: 'abcd' })
  deleteKeyMock.mockResolvedValue({ set: false })
})

afterEach(() => {
  vi.clearAllMocks()
})

describe('useUserApiKey — server state', () => {
  it('reflects a stored key as hasKey + masked fingerprint, never the key', async () => {
    getInfoMock.mockResolvedValue({ set: true, last4: 'wxyz' })
    const { result } = renderHook(() => useUserApiKey(), { wrapper })
    await waitFor(() => expect(result.current.hasKey).toBe(true))
    expect(result.current.fingerprint).toBe('wxyz')
    expect(JSON.stringify(result.current)).not.toContain('sk-ant-')
  })

  it('reports no key when the server has none', async () => {
    const { result } = renderHook(() => useUserApiKey(), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))
    expect(result.current.hasKey).toBe(false)
    expect(result.current.fingerprint).toBeNull()
  })
})

describe('useUserApiKey — keys left in the browser', () => {
  it.each([{}, { dropStaleCopy: true }])('never uploads a browser key by itself (%o)', async (options) => {
    localStorage.setItem(SCOPED, 'sk-ant-local-key-abcd')
    localStorage.setItem(LEGACY, 'sk-ant-legacy-key-efgh')
    const { result } = renderHook(() => useUserApiKey(options), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))
    await act(async () => {})
    expect(putKeyMock).not.toHaveBeenCalled()
    expect(localStorage.getItem(SCOPED)).toBe('sk-ant-local-key-abcd')
    expect(localStorage.getItem(LEGACY)).toBe('sk-ant-legacy-key-efgh')
    expect(result.current.hasLocalKey).toBe(true)
    expect(result.current.hasLegacyDeviceKey).toBe(true)
    expect(JSON.stringify(result.current)).not.toMatch(/sk-ant-|abcd|efgh/)
  })

  it('copies only this account’s key when asked, then removes it here', async () => {
    localStorage.setItem(SCOPED, '  sk-ant-local-key-abcd ')
    localStorage.setItem(LEGACY, 'sk-ant-unscoped-other')
    localStorage.setItem('eex.apiKey.plex:2', 'sk-ant-other-member')
    const { result } = renderHook(() => useUserApiKey(), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))
    await act(() => result.current.copyLocalKey())
    expect(putKeyMock).toHaveBeenCalledExactlyOnceWith(
      'sk-ant-local-key-abcd',
      expect.objectContaining({ expectedSub: SUB, signal: expect.any(AbortSignal) }),
    )
    await waitFor(() => expect(result.current.fingerprint).toBe('abcd'))
    expect(result.current.hasLocalKey).toBe(false)
    expect(localStorage.getItem(SCOPED)).toBeNull()
    expect(localStorage.getItem(LEGACY)).toBe('sk-ant-unscoped-other')
    expect(localStorage.getItem('eex.apiKey.plex:2')).toBe('sk-ant-other-member')
  })

  it('keeps the browser key when the server refuses the copy', async () => {
    localStorage.setItem(SCOPED, 'sk-ant-local-key-abcd')
    putKeyMock.mockRejectedValue(new Error('server down'))
    const { result } = renderHook(() => useUserApiKey(), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))
    await expect(result.current.copyLocalKey()).rejects.toThrow('server down')
    expect(localStorage.getItem(SCOPED)).toBe('sk-ant-local-key-abcd')
  })

  it('has nothing to copy when no browser key exists', async () => {
    const { result } = renderHook(() => useUserApiKey(), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))
    expect(result.current.hasLocalKey).toBe(false)
    await expect(result.current.copyLocalKey()).rejects.toThrow('no longer holds a key')
    expect(putKeyMock).not.toHaveBeenCalled()
  })

  it('explicitly removes only eex.apiKey via clearLegacyDeviceKey without server calls', async () => {
    localStorage.setItem(LEGACY, 'sk-ant-legacy-key-abcd')
    localStorage.setItem(SCOPED, 'sk-ant-scoped-keep')
    localStorage.setItem('eex.apiKey.plex:2', 'sk-ant-other-keep')
    const { result } = renderHook(() => useUserApiKey({}), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))
    expect(result.current.hasLegacyDeviceKey).toBe(true)

    act(() => result.current.clearLegacyDeviceKey())

    expect(result.current.hasLegacyDeviceKey).toBe(false)
    expect(localStorage.getItem(LEGACY)).toBeNull()
    expect(localStorage.getItem(SCOPED)).toBe('sk-ant-scoped-keep')
    expect(localStorage.getItem('eex.apiKey.plex:2')).toBe('sk-ant-other-keep')
    expect(putKeyMock).not.toHaveBeenCalled()
    expect(deleteKeyMock).not.toHaveBeenCalled()
  })

  it('throws a short error without claiming success when browser storage blocks legacy removal', async () => {
    localStorage.setItem(LEGACY, 'sk-ant-legacy-key-abcd')
    const removeSpy = vi.spyOn(Storage.prototype, 'removeItem').mockImplementationOnce(() => {
      throw new DOMException('SecurityError')
    })
    const { result } = renderHook(() => useUserApiKey({}), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))

    expect(() => act(() => result.current.clearLegacyDeviceKey())).toThrow(
      'Could not remove the browser key because browser storage is blocked.',
    )
    expect(result.current.hasLegacyDeviceKey).toBe(true)
    expect(localStorage.getItem(LEGACY)).toBe('sk-ant-legacy-key-abcd')
    removeSpy.mockRestore()
  })

  it('does not overwrite a key already stored server-side; drops only the matching scoped slot', async () => {
    getInfoMock.mockResolvedValue({ set: true, last4: 'srvr' })
    localStorage.setItem(SCOPED, 'sk-ant-stale-local-copy')
    localStorage.setItem(LEGACY, 'sk-ant-unscoped-keep')
    localStorage.setItem('eex.apiKey.plex:2', 'sk-ant-other-keep')
    const { result } = renderHook(() => useUserApiKey({ dropStaleCopy: true }), { wrapper })
    await waitFor(() => expect(localStorage.getItem(SCOPED)).toBeNull())
    expect(putKeyMock).not.toHaveBeenCalled()
    expect(localStorage.getItem(LEGACY)).toBe('sk-ant-unscoped-keep')
    expect(localStorage.getItem('eex.apiKey.plex:2')).toBe('sk-ant-other-keep')
    await waitFor(() => expect(result.current.fingerprint).toBe('srvr'))
  })
})

describe('useUserApiKey — mutations', () => {
  it('clearKey DELETEs and drops the fingerprint', async () => {
    getInfoMock.mockResolvedValue({ set: true, last4: 'wxyz' })
    const { result } = renderHook(() => useUserApiKey(), { wrapper })
    await waitFor(() => expect(result.current.hasKey).toBe(true))
    await result.current.clearKey()
    expect(deleteKeyMock).toHaveBeenCalledWith(
      expect.objectContaining({ expectedSub: SUB, signal: expect.any(AbortSignal) }),
    )
    await waitFor(() => expect(result.current.hasKey).toBe(false))
    expect(result.current.fingerprint).toBeNull()
  })

  it.each([
    { operation: 'copy', call: (api: ReturnType<typeof useUserApiKey>) => api.copyLocalKey() },
    { operation: 'delete', call: (api: ReturnType<typeof useUserApiKey>) => api.clearKey() },
  ])('does not issue a stale $operation after the principal changes', async ({ call }) => {
    let currentSub = 'plex:old'
    localStorage.setItem('eex.apiKey.plex:old', 'sk-ant-old-key-old1')
    useAuthMock.mockImplementation(() => ({
      user: { sub: currentSub, username: currentSub },
    }))
    const { result, rerender } = renderHook(() => useUserApiKey(), { wrapper })
    await waitFor(() => expect(result.current.loading).toBe(false))
    const staleApi = result.current

    currentSub = 'plex:new'
    rerender()
    await expect(call(staleApi)).rejects.toMatchObject({ name: 'AbortError' })

    expect(putKeyMock).not.toHaveBeenCalled()
    expect(deleteKeyMock).not.toHaveBeenCalled()
  })

  it.each([
    {
      operation: 'copy',
      run: (api: ReturnType<typeof useUserApiKey>) => api.copyLocalKey(),
      mock: putKeyMock,
    },
    {
      operation: 'delete',
      run: (api: ReturnType<typeof useUserApiKey>) => api.clearKey(),
      mock: deleteKeyMock,
    },
  ])('aborts an in-flight $operation and ignores its completion after account switch', async ({
    run,
    mock,
  }) => {
    const pending = deferred<{ set: boolean; last4?: string }>()
    let currentSub = 'plex:old'
    localStorage.setItem('eex.apiKey.plex:old', 'sk-ant-old-key-old1')
    let signal: AbortSignal | undefined
    useAuthMock.mockImplementation(() => ({
      user: { sub: currentSub, username: currentSub },
    }))
    mock.mockImplementation((...args: unknown[]) => {
      const options = args.at(-1) as { signal?: AbortSignal }
      signal = options.signal
      return pending.promise
    })
    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    const { result, rerender } = renderHook(() => useUserApiKey(), {
      wrapper: wrapperWithClient(qc),
    })
    await waitFor(() => expect(result.current.loading).toBe(false))
    const operation = run(result.current)
    await waitFor(() => expect(mock).toHaveBeenCalled())

    currentSub = 'plex:new'
    rerender()
    await waitFor(() => expect(signal?.aborted).toBe(true))
    pending.resolve({ set: true, last4: 'old1' })

    await expect(operation).rejects.toMatchObject({ name: 'AbortError' })
    expect(localStorage.getItem('eex.apiKey.plex:old')).toBe('sk-ant-old-key-old1')
    expect(qc.getQueryData(['settings', 'anthropic-key', 'plex:new'])).not.toEqual({
      set: true,
      last4: 'old1',
    })
  })
})
