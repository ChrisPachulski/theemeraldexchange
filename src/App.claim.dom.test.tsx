// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, render, screen } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, describe, expect, it, vi } from 'vitest'
import App from './App'

vi.mock('./components/walkthrough/Walkthrough', () => ({
  Walkthrough: ({ localSignIn }: { localSignIn?: boolean }) => (
    <div data-local={String(localSignIn)}>Public walkthrough</div>
  ),
}))
vi.mock('./components/auth/ClaimServer', () => ({
  ClaimServer: () => <div>Claim screen</div>,
}))

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status })
}

// `setup` is what /api/setup/status answers; an unclaimed server answers 503
// to everything else, a claimed one 401 to an anonymous /api/me.
function stubServer(setup: { claimed: boolean; local: boolean } | 'unreachable') {
  const unclaimed = setup !== 'unreachable' && !setup.claimed
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.endsWith('/api/setup/status')) {
        if (setup === 'unreachable') throw new Error('offline')
        return json(setup)
      }
      if (unclaimed) return json({ error: 'server_unclaimed' }, 503)
      if (url.endsWith('/api/me')) return json({ error: 'unauthenticated' }, 401)
      if (url.endsWith('/api/auth/methods')) {
        return json({ plex: false, apple: false, google: false, workos: false })
      }
      throw new Error(`unexpected fetch: ${url}`)
    }),
  )
}

function renderApp() {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  render(
    <QueryClientProvider client={queryClient}>
      <App />
    </QueryClientProvider>,
  )
}

describe('AuthGate first-run claim', () => {
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('shows the claim screen, not sign-in, on an unclaimed server', async () => {
    stubServer({ claimed: false, local: false })
    renderApp()
    expect(await screen.findByText('Claim screen')).toBeInTheDocument()
    expect(screen.queryByText('Public walkthrough')).not.toBeInTheDocument()
    expect(screen.queryByText('Session unavailable')).not.toBeInTheDocument()
  })

  it('shows sign-in with the password form on a claimed server with local accounts', async () => {
    stubServer({ claimed: true, local: true })
    renderApp()
    expect(await screen.findByText('Public walkthrough')).toHaveAttribute('data-local', 'true')
    expect(screen.queryByText('Claim screen')).not.toBeInTheDocument()
  })

  it('shows plain sign-in when the server has no local accounts or cannot say', async () => {
    stubServer({ claimed: true, local: false })
    renderApp()
    expect(await screen.findByText('Public walkthrough')).toHaveAttribute('data-local', 'false')
    cleanup()
    stubServer('unreachable')
    renderApp()
    expect(await screen.findByText('Public walkthrough')).toHaveAttribute('data-local', 'false')
    expect(screen.queryByText('Claim screen')).not.toBeInTheDocument()
  })
})
