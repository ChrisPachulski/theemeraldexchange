// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { LocalSignIn } from './LocalSignIn'

function reply(status: number, body: unknown) {
  return new Response(JSON.stringify(body), { status })
}

function stubAssign() {
  const assign = vi.fn()
  vi.stubGlobal('location', { ...window.location, assign })
  return assign
}

function lastCall(fetchMock: ReturnType<typeof vi.fn>): [string, Record<string, unknown>] {
  const [url, init] = fetchMock.mock.calls.at(-1) as unknown as [string, RequestInit]
  return [url, JSON.parse(init.body as string) as Record<string, unknown>]
}

describe('LocalSignIn', () => {
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('signs a returning member in with name and password', async () => {
    const fetchMock = vi.fn(async () => reply(200, { status: 'authorized' }))
    vi.stubGlobal('fetch', fetchMock)
    const assign = stubAssign()
    render(<LocalSignIn idPrefix="t" />)

    fireEvent.click(screen.getByRole('button', { name: 'Sign in with a password' }))
    fireEvent.change(screen.getByLabelText('Your name'), { target: { value: ' Robin ' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'correct horse battery' } })
    fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))
    await waitFor(() => expect(assign).toHaveBeenCalledWith('/'))

    const [url, body] = lastCall(fetchMock)
    expect(url).toContain('/api/auth/local/login')
    expect(body).toEqual({ username: 'Robin', password: 'correct horse battery' })
    // No invite: there is nothing to create an account with.
    expect(screen.queryByRole('button', { name: /create a name/i })).not.toBeInTheDocument()
  })

  it('creates the account from an invite, and can switch to plain sign-in', async () => {
    const fetchMock = vi.fn(async () => reply(200, { status: 'authorized' }))
    vi.stubGlobal('fetch', fetchMock)
    const assign = stubAssign()
    render(<LocalSignIn idPrefix="t" inviteCode="INVITE-CODE" />)

    fireEvent.click(screen.getByRole('button', { name: 'Create a name and password' }))
    fireEvent.change(screen.getByLabelText('Pick a name'), { target: { value: 'sam' } })
    fireEvent.change(screen.getByLabelText('Pick a password'), { target: { value: 'short' } })
    fireEvent.click(screen.getByRole('button', { name: 'Create and sign in' }))
    expect(screen.getByRole('alert')).toHaveTextContent('at least 10 characters')
    expect(fetchMock).not.toHaveBeenCalled()

    fireEvent.change(screen.getByLabelText('Pick a password'), { target: { value: 'another long passphrase' } })
    fireEvent.click(screen.getByRole('button', { name: 'Create and sign in' }))
    await waitFor(() => expect(assign).toHaveBeenCalledWith('/'))
    const [url, body] = lastCall(fetchMock)
    expect(url).toContain('/api/auth/local/signup')
    expect(body).toEqual({ inviteCode: 'INVITE-CODE', username: 'sam', password: 'another long passphrase' })
  })

  it('lets an invited member who already has an account sign in instead', async () => {
    const fetchMock = vi.fn(async () => reply(200, { status: 'authorized' }))
    vi.stubGlobal('fetch', fetchMock)
    stubAssign()
    render(<LocalSignIn idPrefix="t" inviteCode="INVITE-CODE" />)
    fireEvent.click(screen.getByRole('button', { name: 'Create a name and password' }))
    fireEvent.click(screen.getByRole('button', { name: 'sign in instead' }))
    fireEvent.change(screen.getByLabelText('Your name'), { target: { value: 'sam' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'pw' } })
    fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))
    await waitFor(() => expect(fetchMock).toHaveBeenCalled())
    expect(lastCall(fetchMock)[0]).toContain('/api/auth/local/login')
  })

  it.each([
    [401, { error: 'invalid_credentials' }, 'do not match'],
    [429, { error: 'rate_limited' }, 'Too many tries'],
    [403, { status: 'denied', reason: 'invite_expired' }, 'invite has expired'],
    [409, { error: 'username_taken' }, 'name is taken'],
  ])('explains a %i refusal', async (status, body, copy) => {
    vi.stubGlobal('fetch', vi.fn(async () => reply(status, body)))
    const assign = stubAssign()
    render(<LocalSignIn idPrefix="t" />)
    fireEvent.click(screen.getByRole('button', { name: 'Sign in with a password' }))
    fireEvent.change(screen.getByLabelText('Your name'), { target: { value: 'robin' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'whatever it is' } })
    fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(copy)
    expect(assign).not.toHaveBeenCalled()
  })
})
