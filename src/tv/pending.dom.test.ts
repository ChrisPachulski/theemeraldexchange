// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest'

type Pending = typeof import('./pending')
let pending: Pending
let settle: Array<(r: Response) => void>

beforeEach(async () => {
  vi.resetModules()
  settle = []
  window.fetch = vi.fn(() => new Promise<Response>((resolve) => settle.push(resolve))) as unknown as typeof fetch
  pending = await import('./pending')
  pending.installPendingTracker()
})

const answer = async () => {
  settle.shift()?.(new Response('{}'))
  await Promise.resolve()
  await Promise.resolve()
}

describe('API quiet tracker', () => {
  it('is busy while an API call is in flight and for a short quiet after it', async () => {
    const t0 = Date.now()
    expect(pending.apiQuiet(t0 + 1000)).toBe(true)
    void window.fetch('/api/media/watch')
    expect(pending.apiQuiet(Date.now() + 5000)).toBe(false)
    await answer()
    const done = Date.now()
    expect(pending.apiQuiet(done + 100)).toBe(false)
    expect(pending.apiQuiet(done + 300)).toBe(true)
  })

  it('counts Request and URL inputs, and nothing that is not an API call', () => {
    void window.fetch('/assets/chunk.js')
    void window.fetch('https://cdn.example.test/poster.jpg')
    expect(pending.apiQuiet(Date.now() + 1000)).toBe(true)
    void window.fetch(new URL('http://localhost/api/limits'))
    expect(pending.apiQuiet(Date.now() + 1000)).toBe(false)
  })

  it('does not count artwork fetched for an <img>', () => {
    pending.untracked(() => void window.fetch('/api/media/images/album/3'))
    expect(pending.apiQuiet(Date.now() + 1000)).toBe(true)
    // Only the synchronous call is exempt.
    void window.fetch('/api/media/images/album/3')
    expect(pending.apiQuiet(Date.now() + 1000)).toBe(false)
  })

  it('does not wait for calls that were under way well before the screen opened', () => {
    void window.fetch('/api/media/playback/movie/4') // never answers
    const opened = Date.now() + 2000
    expect(pending.apiQuiet(opened + 500, 250, opened)).toBe(true)
    expect(pending.apiQuiet(opened + 500, 250)).toBe(false)
  })

  it('a rejected or throwing fetch still ends', async () => {
    const boom = vi.fn(() => Promise.reject(new Error('down')))
    vi.resetModules()
    window.fetch = boom as unknown as typeof fetch
    const fresh = await import('./pending')
    fresh.installPendingTracker()
    fresh.installPendingTracker() // idempotent
    await window.fetch('/api/me').catch(() => undefined)
    expect(fresh.apiQuiet(Date.now() + 1000)).toBe(true)
    expect(boom).toHaveBeenCalledTimes(1)
    fresh.resetPendingTracker()
  })
})
