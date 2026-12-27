// @vitest-environment jsdom
//
// Mounted tests for the "Your AI key" card. useUserApiKey is mocked at
// the module boundary (its own behavior is covered in
// useUserApiKey.dom.test.tsx); these pin the UI contract: masked
// fingerprint display (never the key), mode gating, accurate messaging,
// confirmed key clearing, legacy browser-key removal and save/replace flows.

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryCache, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiKeySettings } from './ApiKeySettings'
import { ConfirmProvider } from '../confirm/ConfirmProvider'
import type { RecommendationRankingMode } from '../../lib/recommendationMode'

const {
  useUserApiKeyMock,
  setKeyMock,
  clearKeyMock,
  clearLegacyDeviceKeyMock,
  useAuthMock,
} = vi.hoisted(() => ({
  useUserApiKeyMock: vi.fn(),
  setKeyMock: vi.fn(),
  clearKeyMock: vi.fn(),
  clearLegacyDeviceKeyMock: vi.fn(),
  useAuthMock: vi.fn(),
}))

vi.mock('../../lib/hooks/useUserApiKey', () => ({ useUserApiKey: useUserApiKeyMock }))
vi.mock('../../lib/auth', () => ({ useAuth: useAuthMock }))

function mount(
  qc = new QueryClient({ defaultOptions: { queries: { retry: false } } }),
  rankingMode: RecommendationRankingMode = 'external',
) {
  return render(
    <QueryClientProvider client={qc}>
      <ConfirmProvider>
        <ApiKeySettings rankingMode={rankingMode} />
      </ConfirmProvider>
    </QueryClientProvider>,
  )
}

function keyHookState(over: Record<string, unknown> = {}) {
  return {
    hasKey: false,
    fingerprint: null,
    loading: false,
    hasLegacyDeviceKey: false,
    setKey: setKeyMock,
    clearKey: clearKeyMock,
    clearLegacyDeviceKey: clearLegacyDeviceKeyMock,
    ...over,
  }
}

beforeEach(() => {
  useAuthMock.mockReturnValue({ user: { sub: 'plex:alice' } })
  setKeyMock.mockResolvedValue(undefined)
  clearKeyMock.mockResolvedValue(undefined)
  clearLegacyDeviceKeyMock.mockReset()
  // jsdom lacks <dialog> showModal/close; ConfirmModal relies on both.
  if (!HTMLDialogElement.prototype.showModal) {
    HTMLDialogElement.prototype.showModal = function () { this.open = true }
  }
  if (!HTMLDialogElement.prototype.close) {
    HTMLDialogElement.prototype.close = function () {
      this.open = false
      this.dispatchEvent(new Event('close'))
    }
  }
  // The usage panel fetches /api/usage/me when a key is set.
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => new Response(JSON.stringify(null), { status: 200 })),
  )
})

afterEach(() => {
  cleanup()
  vi.clearAllMocks()
  vi.unstubAllGlobals()
})

describe('ApiKeySettings — key set', () => {
  beforeEach(() => {
    useUserApiKeyMock.mockReturnValue(keyHookState({ hasKey: true, fingerprint: 'wxyz' }))
  })

  it('allows a saved key to be cleared in local ranking mode after confirmation', async () => {
    mount(undefined, 'local')
    expect(useUserApiKeyMock).toHaveBeenCalledWith({ migrate: false })
    expect(screen.getByText(/ranks recommendations locally and no longer uses this key/i)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Replace' })).toBeNull()
    expect(screen.queryByPlaceholderText('sk-ant-…')).toBeNull()

    fireEvent.click(screen.getByRole('button', { name: 'Clear' }))
    const dialog = screen.getByRole('dialog')
    const cancel = within(dialog).getByRole('button', { name: 'Cancel' })
    expect(cancel).toHaveFocus()
    fireEvent.click(cancel)
    expect(clearKeyMock).not.toHaveBeenCalled()

    fireEvent.click(screen.getByRole('button', { name: 'Clear' }))
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Clear key' }))
    await waitFor(() => expect(clearKeyMock).toHaveBeenCalledOnce())
    expect(setKeyMock).not.toHaveBeenCalled()
  })

  it('allows a saved key to be cleared with accurate messaging when external ranking is disabled', async () => {
    mount(undefined, 'disabled')
    expect(useUserApiKeyMock).toHaveBeenCalledWith({ migrate: false })
    expect(screen.getByText(/not enabled on this server, so this key is not used/i)).toBeInTheDocument()
    expect(screen.queryByText(/ranks recommendations locally/i)).toBeNull()
    expect(screen.queryByRole('button', { name: 'Replace' })).toBeNull()
    expect(screen.queryByPlaceholderText('sk-ant-…')).toBeNull()

    fireEvent.click(screen.getByRole('button', { name: 'Clear' }))
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Clear key' }))
    await waitFor(() => expect(clearKeyMock).toHaveBeenCalledOnce())
    expect(setKeyMock).not.toHaveBeenCalled()
  })

  it('shows the masked fingerprint and never a full key', () => {
    const { container } = mount()
    expect(useUserApiKeyMock).toHaveBeenCalledWith({ migrate: true })
    expect(screen.getByText('wxyz')).toBeInTheDocument()
    expect(screen.getByText('saved to your account')).toBeInTheDocument()
    expect(container.textContent).not.toContain('sk-ant-wxyz')
    expect(screen.queryByPlaceholderText('sk-ant-…')).not.toBeInTheDocument()
  })

  it('Replace reveals the entry form and submits a new key', async () => {
    mount()
    fireEvent.click(screen.getByRole('button', { name: 'Replace' }))
    const input = screen.getByPlaceholderText('sk-ant-…')
    fireEvent.change(input, { target: { value: 'sk-ant-new-key-1234' } })
    fireEvent.click(screen.getByRole('button', { name: 'Replace', hidden: false }))
    await waitFor(() => expect(setKeyMock).toHaveBeenCalledWith('sk-ant-new-key-1234'))
  })

  it('Clear requires confirmation and surfaces failure without leaking keys', async () => {
    clearKeyMock.mockRejectedValueOnce(new Error('failed for sk-ant-secret-9999'))
    mount()
    fireEvent.click(screen.getByRole('button', { name: 'Clear' }))
    const dialog = screen.getByRole('dialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Clear key' }))
    const alert = await within(dialog).findByRole('alert')
    expect(alert).toHaveTextContent('Could not complete the key request.')
    expect(alert.textContent).not.toContain('sk-ant-')
  })

  it('surfaces a usage 401 as a status-carrying query error', async () => {
    const errors: unknown[] = []
    const qc = new QueryClient({
      queryCache: new QueryCache({ onError: (error) => errors.push(error) }),
      defaultOptions: { queries: { retry: false } },
    })
    vi.mocked(fetch).mockResolvedValueOnce(
      new Response(JSON.stringify({ error: 'unauthenticated' }), {
        status: 401,
        headers: { 'Content-Type': 'application/json' },
      }),
    )

    mount(qc)

    await waitFor(() => expect(errors[0]).toMatchObject({ status: 401 }))
  })

  it('keeps the empty usage fallback for an upstream 5xx response', async () => {
    const errors: unknown[] = []
    const qc = new QueryClient({
      queryCache: new QueryCache({ onError: (error) => errors.push(error) }),
      defaultOptions: { queries: { retry: false } },
    })
    vi.mocked(fetch).mockResolvedValueOnce(new Response(null, { status: 502 }))

    mount(qc)

    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(1))
    expect(screen.getByText('Set · 0 calls · $0.00')).toBeInTheDocument()
    expect(errors).toEqual([])
  })
})

describe('ApiKeySettings — no key', () => {
  beforeEach(() => {
    useUserApiKeyMock.mockReturnValue(keyHookState())
  })

  it('stays hidden when rankingMode is local, disabled or omitted', () => {
    for (const mode of ['local', 'disabled'] as const) {
      const view = mount(undefined, mode)
      expect(view.container.firstChild).toBeNull()
      expect(useUserApiKeyMock).toHaveBeenCalledWith({ migrate: false })
      view.unmount()
    }
    const defaultView = render(
      <QueryClientProvider client={new QueryClient()}>
        <ConfirmProvider>
          <ApiKeySettings />
        </ConfirmProvider>
      </QueryClientProvider>,
    )
    expect(defaultView.container.firstChild).toBeNull()
  })

  it('discloses Anthropic recipient, public candidates, aggregate genres, local filtering, encryption, and cost in external mode', () => {
    mount(undefined, 'external')
    const notice = screen.getByText(/public candidate titles/i)
    expect(notice).toHaveTextContent(/Anthropic/)
    expect(notice).toHaveTextContent(/aggregate genre preferences/i)
    expect(notice).toHaveTextContent(/paid API key/i)
    expect(notice).toHaveTextContent(/household library, rejected titles, liked titles and recent suggestions locally/i)
    expect(notice).toHaveTextContent(/no private title lists/i)
    expect(notice).toHaveTextContent(/stored encrypted/i)
    expect(notice).not.toHaveTextContent(/sends Anthropic the household library/i)
  })

  it('shows the entry form and saves a pasted key', async () => {
    mount()
    const input = screen.getByPlaceholderText('sk-ant-…')
    fireEvent.change(input, { target: { value: 'sk-ant-first-key-1234' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(setKeyMock).toHaveBeenCalledWith('sk-ant-first-key-1234'))
  })

  // 2026-10-16 review item 30: with no key on either account, nothing the
  // reset keyed on changed, so the typed key carried over to the next account.
  it('drops an unsaved draft when the account changes', () => {
    const view = mount()
    fireEvent.change(screen.getByPlaceholderText('sk-ant-…'), { target: { value: 'sk-ant-alice-draft' } })
    useAuthMock.mockReturnValue({ user: { sub: 'plex:bob' } })
    view.rerender(
      <QueryClientProvider client={new QueryClient()}>
        <ConfirmProvider>
          <ApiKeySettings rankingMode="external" />
        </ConfirmProvider>
      </QueryClientProvider>,
    )
    expect(screen.getByPlaceholderText('sk-ant-…')).toHaveValue('')
  })

  it('rejects a paste without the sk-ant- prefix before any request', () => {
    mount()
    fireEvent.change(screen.getByPlaceholderText('sk-ant-…'), {
      target: { value: 'not-a-key' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(screen.getByText('Key should start with "sk-ant-".')).toBeInTheDocument()
    expect(setKeyMock).not.toHaveBeenCalled()
  })

  it('surfaces a server rejection from setKey and formats external_ranking_disabled', async () => {
    setKeyMock.mockRejectedValueOnce(new Error('invalid_key'))
    mount()
    fireEvent.change(screen.getByPlaceholderText('sk-ant-…'), {
      target: { value: 'sk-ant-rejected-key' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(screen.getByText('invalid_key')).toBeInTheDocument())

    setKeyMock.mockRejectedValueOnce(
      Object.assign(new Error('403'), { status: 403, code: 'external_ranking_disabled' }),
    )
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(
        screen.getByText('External recommendations are not enabled on this server.'),
      ).toBeInTheDocument(),
    )
  })

  it('confirms removal of an old browser-only key with Cancel focused first, and surfaces storage errors', async () => {
    useUserApiKeyMock.mockReturnValue(keyHookState({ hasLegacyDeviceKey: true }))
    const view = mount(undefined, 'disabled')
    const card = view.container.querySelector('.api-key-settings') as HTMLElement
    expect(screen.queryByPlaceholderText('sk-ant-…')).toBeNull()
    expect(screen.getByText(/stored only in this browser/i)).toBeInTheDocument()

    // Cancel leaves the browser key untouched.
    fireEvent.click(within(card).getByRole('button', { name: 'Remove browser key' }))
    const dialog = screen.getByRole('dialog')
    const cancel = within(dialog).getByRole('button', { name: 'Cancel' })
    expect(cancel).toHaveFocus()
    fireEvent.click(cancel)
    expect(clearLegacyDeviceKeyMock).not.toHaveBeenCalled()

    // Storage failure shows an error alert instead of claiming success.
    clearLegacyDeviceKeyMock.mockImplementationOnce(() => {
      throw new Error('Could not remove the browser key because browser storage is blocked.')
    })
    fireEvent.click(within(card).getByRole('button', { name: 'Remove browser key' }))
    fireEvent.click(
      within(screen.getByRole('dialog')).getByRole('button', { name: 'Remove browser key' }),
    )
    expect(
      await within(screen.getByRole('dialog')).findByRole('alert'),
    ).toHaveTextContent('browser storage is blocked')

    // Confirm removes only the legacy browser key.
    fireEvent.click(
      within(screen.getByRole('dialog')).getByRole('button', { name: 'Remove browser key' }),
    )
    await waitFor(() => expect(clearLegacyDeviceKeyMock).toHaveBeenCalledTimes(2))
    expect(setKeyMock).not.toHaveBeenCalled()
    expect(clearKeyMock).not.toHaveBeenCalled()
  })

  it('refuses confirmed browser-key removal if the signed-in account changed', async () => {
    useUserApiKeyMock.mockReturnValue(keyHookState({ hasLegacyDeviceKey: true }))
    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    const view = mount(qc, 'disabled')
    const card = view.container.querySelector('.api-key-settings') as HTMLElement

    fireEvent.click(within(card).getByRole('button', { name: 'Remove browser key' }))
    useAuthMock.mockReturnValue({ user: { sub: 'plex:bob' } })
    view.rerender(
      <QueryClientProvider client={qc}>
        <ConfirmProvider>
          <ApiKeySettings rankingMode="disabled" />
        </ConfirmProvider>
      </QueryClientProvider>,
    )

    fireEvent.click(
      within(screen.getByRole('dialog')).getByRole('button', { name: 'Remove browser key' }),
    )
    expect(
      await within(screen.getByRole('dialog')).findByRole('alert'),
    ).toHaveTextContent(/signed-in account changed/i)
    expect(clearLegacyDeviceKeyMock).not.toHaveBeenCalled()
  })
})
