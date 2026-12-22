// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ClaimServer } from './ClaimServer'

vi.mock('../atmosphere/Kraken', () => ({ Kraken: () => null }))

function reply(status: number, body: unknown, headers: Record<string, string> = {}) {
  return new Response(JSON.stringify(body), { status, headers })
}

function fill(code: string, name: string, password: string, repeat = password) {
  fireEvent.change(screen.getByLabelText('Claim code'), { target: { value: code } })
  fireEvent.change(screen.getByLabelText('Your name'), { target: { value: name } })
  fireEvent.change(screen.getByLabelText('Password'), { target: { value: password } })
  fireEvent.change(screen.getByLabelText('Password again'), { target: { value: repeat } })
  fireEvent.click(screen.getByRole('button', { name: 'Claim this server' }))
}

describe('ClaimServer', () => {
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('posts the code, name and password, then hands off to the app', async () => {
    const fetchMock = vi.fn(async () => reply(200, { status: 'authorized' }))
    vi.stubGlobal('fetch', fetchMock)
    const onClaimed = vi.fn()
    render(<ClaimServer onClaimed={onClaimed} />)

    expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('Claim this server.')
    fill(' k7qm-2x9d ', ' Robin ', 'correct horse battery')
    await waitFor(() => expect(onClaimed).toHaveBeenCalledTimes(1))

    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toContain('/api/setup/claim')
    expect(init.method).toBe('POST')
    expect(init.credentials).toBe('include')
    expect(JSON.parse(init.body as string)).toEqual({
      code: 'K7QM-2X9D',
      username: 'Robin',
      password: 'correct horse battery',
    })
  })

  it('reloads into the app when no handler is given', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => reply(200, { status: 'authorized' })))
    const assign = vi.fn()
    vi.stubGlobal('location', { ...window.location, assign })
    render(<ClaimServer />)
    fill('K7QM-2X9D', 'robin', 'correct horse battery')
    await waitFor(() => expect(assign).toHaveBeenCalledWith('/'))
  })

  it('catches a bad name, a short password and a mismatch before any request', () => {
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)
    render(<ClaimServer />)

    fill('', 'robin', 'correct horse battery')
    expect(screen.getByRole('alert')).toHaveTextContent('Enter the claim code')
    fill('K7QM-2X9D', 'r', 'correct horse battery')
    expect(screen.getByRole('alert')).toHaveTextContent('3 to 32 letters')
    fill('K7QM-2X9D', 'robin', 'short')
    expect(screen.getByRole('alert')).toHaveTextContent('at least 10 characters')
    fill('K7QM-2X9D', 'robin', 'correct horse battery', 'correct horse batterx')
    expect(screen.getByRole('alert')).toHaveTextContent('do not match')
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it.each([
    [403, { error: 'invalid_code' }, {}, 'That code is not right'],
    [403, { error: 'code_expired' }, {}, 'has expired'],
    [429, { error: 'claim_locked' }, { 'retry-after': '540' }, 'locked for 9 minutes'],
    [410, { error: 'already_claimed' }, {}, 'already has an owner'],
    [400, { error: 'weak_password' }, {}, 'at least 10 characters'],
    [500, { error: 'internal' }, {}, 'could not finish the claim'],
  ])('explains a %i refusal and lets the owner retry', async (status, body, headers, copy) => {
    vi.stubGlobal('fetch', vi.fn(async () => reply(status, body, headers)))
    const onClaimed = vi.fn()
    render(<ClaimServer onClaimed={onClaimed} />)
    fill('K7QM-2X9D', 'robin', 'correct horse battery')
    expect(await screen.findByRole('alert')).toHaveTextContent(copy)
    expect(onClaimed).not.toHaveBeenCalled()
    expect(screen.getByRole('button', { name: 'Claim this server' })).toBeEnabled()
  })

  it('says so when the server cannot be reached', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => Promise.reject(new Error('offline'))))
    render(<ClaimServer />)
    fill('K7QM-2X9D', 'robin', 'correct horse battery')
    expect(await screen.findByRole('alert')).toHaveTextContent('Could not reach the server')
  })
})
