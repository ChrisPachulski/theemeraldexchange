// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from 'vitest'
import { fetchSetupStatus, passwordError, usernameError } from './setupStatus'

let packaged = false
vi.mock('../../tv/packaged', () => ({ isPackagedClient: () => packaged }))

function reply(status: number, body: unknown) {
  return new Response(JSON.stringify(body), { status })
}

describe('fetchSetupStatus', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('reads the server answer', async () => {
    const fetchMock = vi.fn(async (url: string) => {
      void url
      return reply(200, { claimed: false, local: false })
    })
    vi.stubGlobal('fetch', fetchMock)
    expect(await fetchSetupStatus()).toEqual({ claimed: false, local: false })
    expect(fetchMock.mock.calls[0][0]).toContain('/api/setup/status')
    vi.stubGlobal('fetch', vi.fn(async () => reply(200, { claimed: true, local: true })))
    expect(await fetchSetupStatus()).toEqual({ claimed: true, local: true })
  })

  it('is not asked by a packaged TV, which can only pair', async () => {
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)
    packaged = true
    expect(await fetchSetupStatus()).toEqual({ claimed: true, local: false })
    packaged = false
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('falls back to an ordinary claimed server when the answer is missing or odd', async () => {
    const claimed = { claimed: true, local: false }
    for (const answer of [
      () => reply(404, { error: 'not_found' }),
      () => reply(200, { claimed: 'no' }),
      () => reply(200, null),
      () => new Response('<!doctype html>', { status: 200 }),
    ]) {
      vi.stubGlobal('fetch', vi.fn(async () => answer()))
      expect(await fetchSetupStatus()).toEqual(claimed)
    }
    vi.stubGlobal('fetch', vi.fn(async () => Promise.reject(new Error('offline'))))
    expect(await fetchSetupStatus()).toEqual(claimed)
  })
})

describe('local account rules', () => {
  it('match the server', () => {
    expect(usernameError(' Robin.H_1-x ')).toBeNull()
    for (const bad of ['', 'ab', 'has space', 'naïve', 'a@b.c', 'x'.repeat(33)]) {
      expect(usernameError(bad)).toMatch(/3 to 32/)
    }
    expect(passwordError('123456789')).toMatch(/at least 10/)
    expect(passwordError('1234567890')).toBeNull()
    expect(passwordError('p'.repeat(257))).toMatch(/at most 256/)
  })
})
