// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { Walkthrough } from './Walkthrough'

// A provider-less install: the owner claimed it, nothing else is configured.
vi.mock('../../lib/auth', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../lib/auth')>()),
  useAuth: () => ({
    signIn: vi.fn(),
    activeSignIn: null,
    signInError: null,
    discoveredServers: null,
    authMethods: { plex: false, apple: false, google: false, workos: false },
  }),
}))
vi.mock('../atmosphere/Kraken', () => ({ Kraken: () => null }))
vi.mock('../atmosphere/EmeraldMark', () => ({ EmeraldMark: () => null }))
vi.mock('../search/TrendingRow', () => ({ TrendingRow: () => null }))
vi.mock('../auth/AppleSignInButton', () => ({ AppleSignInButton: () => null }))

class IntersectionObserverStub {
  observe() {}
  disconnect() {}
}

describe('Walkthrough local sign-in', () => {
  beforeEach(() => {
    vi.stubGlobal('IntersectionObserver', IntersectionObserverStub)
  })

  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('offers the password form in both sign-in blocks when the server has local accounts', () => {
    render(<Walkthrough localSignIn />)
    expect(screen.getAllByRole('button', { name: 'Sign in with a password' })).toHaveLength(2)
    expect(screen.queryByRole('button', { name: /Plex/ })).not.toBeInTheDocument()
  })

  it('offers account creation when an invite is attached', () => {
    render(<Walkthrough localSignIn initialInviteCode={'B'.repeat(22)} />)
    expect(screen.getAllByRole('button', { name: 'Create a name and password' })).toHaveLength(2)
  })

  it('keeps the page unchanged when the server has none', () => {
    render(<Walkthrough />)
    expect(screen.queryByRole('button', { name: /password/i })).not.toBeInTheDocument()
  })
})
