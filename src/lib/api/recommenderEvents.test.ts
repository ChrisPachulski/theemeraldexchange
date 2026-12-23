import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import {
  SEEN_FLUSH_MS,
  flushSeen,
  impressionIdFor,
  isImpressionId,
  postClickEvent,
  rememberImpressions,
  reportSeen,
  resetRecommenderEvents,
  withImpression,
} from './recommenderEvents'
import { SESSION_EXPIRED_EVENT } from '../queryClient'

const fetchMock = vi.fn()
let clock = 10_000

beforeEach(() => {
  clock += 3_000
  vi.spyOn(Date, 'now').mockReturnValue(clock)
  fetchMock.mockReset()
  globalThis.fetch = fetchMock as typeof fetch
  const windowTarget = new EventTarget() as EventTarget & {
    location: { origin: string }
  }
  windowTarget.location = { origin: 'http://localhost' }
  vi.stubGlobal('window', windowTarget)
  resetRecommenderEvents()
})

describe('postClickEvent', () => {
  it('POSTs a clicked signal for a movie and returns void synchronously', () => {
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 204 }))

    const ret = postClickEvent('movie', 603)

    expect(ret).toBeUndefined()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    const [url, init] = fetchMock.mock.calls[0]
    expect(String(url)).toContain('/api/recommender/event')
    expect(init).toMatchObject({
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
    })
    expect(init.body).toBe(JSON.stringify({ kind: 'movie', tmdbId: 603, signal: 'clicked' }))
  })

  it('sends kind=tv for a tv click', () => {
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 204 }))

    postClickEvent('tv', 1396)

    const body = JSON.parse(String(fetchMock.mock.calls[0][1].body))
    expect(body.kind).toBe('tv')
  })

  it('swallows network errors without throwing or producing an unhandled rejection', async () => {
    fetchMock.mockRejectedValueOnce(new Error('network down'))

    expect(() => postClickEvent('movie', 603)).not.toThrow()
    expect(fetchMock).toHaveBeenCalledTimes(1)

    // Flush the rejected-promise microtask. The internal .catch(() => {})
    // must absorb it; an unhandled rejection here would fail the run.
    await Promise.resolve()
    await Promise.resolve()
  })

  it('dispatches session expiry when the swallowed response is an unauthenticated 401', async () => {
    const listener = vi.fn()
    window.addEventListener(SESSION_EXPIRED_EVENT, listener)
    fetchMock.mockResolvedValueOnce(
      new Response(JSON.stringify({ error: 'unauthenticated' }), {
        status: 401,
        headers: { 'Content-Type': 'application/json' },
      }),
    )

    postClickEvent('movie', 603)
    await vi.waitFor(() => expect(listener).toHaveBeenCalledTimes(1))
  })

  it('does not dispatch when an upstream failure happens to use HTTP 401', async () => {
    const listener = vi.fn()
    window.addEventListener(SESSION_EXPIRED_EVENT, listener)
    fetchMock.mockResolvedValueOnce(
      new Response(JSON.stringify({ error: 'upstream_unauthorized' }), {
        status: 401,
        headers: { 'Content-Type': 'application/json' },
      }),
    )

    postClickEvent('movie', 603)
    await new Promise((resolve) => setTimeout(resolve, 0))

    expect(listener).not.toHaveBeenCalled()
  })

  it('uses the actual HTTP status even if the JSON body contains a status field', async () => {
    const listener = vi.fn()
    window.addEventListener(SESSION_EXPIRED_EVENT, listener)
    fetchMock.mockResolvedValueOnce(
      new Response(JSON.stringify({ error: 'unauthenticated', status: 502 }), {
        status: 401,
        headers: { 'Content-Type': 'application/json' },
      }),
    )

    postClickEvent('movie', 603)

    await vi.waitFor(() => expect(listener).toHaveBeenCalledTimes(1))
  })

  it('does not dispatch session expiry for a forbidden 403', async () => {
    const listener = vi.fn()
    window.addEventListener(SESSION_EXPIRED_EVENT, listener)
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 403 }))

    postClickEvent('movie', 603)
    await Promise.resolve()
    await Promise.resolve()

    expect(listener).not.toHaveBeenCalled()
  })
})

const IMP_A = '0123456789abcdef0123456789abcdef'
const IMP_B = 'ffffffffffffffffffffffffffffffff'
const bodyOf = (call: number) => JSON.parse(String(fetchMock.mock.calls[call][1].body))

describe('impression registry', () => {
  it('accepts only the server id shape', () => {
    expect(isImpressionId(IMP_A)).toBe(true)
    for (const bad of [undefined, null, 42, '', 'abc', IMP_A.toUpperCase(), `${IMP_A}0`, IMP_A.slice(1), `${IMP_A.slice(0, 31)}g`]) {
      expect(isImpressionId(bad)).toBe(false)
    }
  })

  it('remembers the current lineup per kind and forgets the previous one', () => {
    rememberImpressions('movie', [
      { id: 603, impressionId: IMP_A },
      { id: 604, impressionId: 'not-an-id' },
      { id: 605 },
    ])
    expect(impressionIdFor('movie', 603)).toBe(IMP_A)
    expect(impressionIdFor('movie', 604)).toBeUndefined()
    expect(impressionIdFor('movie', 605)).toBeUndefined()
    // Same TMDB id, other kind: a different title.
    expect(impressionIdFor('tv', 603)).toBeUndefined()

    rememberImpressions('movie', [{ id: 700, impressionId: IMP_B }])
    expect(impressionIdFor('movie', 603)).toBeUndefined()
    expect(impressionIdFor('movie', 700)).toBe(IMP_B)
  })

  it('withImpression adds the id only for a title on the strip', () => {
    rememberImpressions('tv', [{ id: 1396, impressionId: IMP_A }])
    expect(withImpression('tv', { tmdbId: 1396, title: 'x' })).toEqual({
      tmdbId: 1396,
      title: 'x',
      impressionId: IMP_A,
    })
    const untouched = { tmdbId: 9, title: 'y' }
    expect(withImpression('tv', untouched)).toBe(untouched)
    expect(withImpression('movie', { tmdbId: 1396 })).toEqual({ tmdbId: 1396 })
    expect(withImpression('tv', { title: 'no id' })).toEqual({ title: 'no id' })
  })

  it('a click on a strip card carries its impression id; the old shape otherwise', () => {
    fetchMock.mockResolvedValue(new Response(null, { status: 204 }))
    rememberImpressions('movie', [{ id: 603, impressionId: IMP_A }])
    postClickEvent('movie', 603)
    expect(bodyOf(0)).toEqual({ kind: 'movie', tmdbId: 603, signal: 'clicked', impressionId: IMP_A })
    postClickEvent('movie', 604)
    expect(fetchMock.mock.calls[1][1].body).toBe(
      JSON.stringify({ kind: 'movie', tmdbId: 604, signal: 'clicked' }),
    )
  })
})

describe('reportSeen', () => {
  beforeEach(() => {
    vi.useFakeTimers()
    fetchMock.mockResolvedValue(new Response(null, { status: 204 }))
  })
  afterEach(() => {
    vi.useRealTimers()
  })

  it('batches one request per impression and reports a card once', () => {
    rememberImpressions('movie', [
      { id: 1, impressionId: IMP_A },
      { id: 2, impressionId: IMP_A },
    ])
    rememberImpressions('tv', [{ id: 1, impressionId: IMP_B }])
    reportSeen(IMP_A, 1)
    reportSeen(IMP_A, 2)
    reportSeen(IMP_A, 1)
    reportSeen(IMP_B, 1)
    expect(fetchMock).not.toHaveBeenCalled()

    vi.advanceTimersByTime(SEEN_FLUSH_MS)
    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(String(fetchMock.mock.calls[0][0])).toContain('/api/recommender/seen')
    expect(fetchMock.mock.calls[0][1]).toMatchObject({ method: 'POST', credentials: 'include', keepalive: true })
    expect(bodyOf(0)).toEqual({ kind: 'movie', impressionId: IMP_A, tmdbIds: [1, 2] })
    expect(bodyOf(1)).toEqual({ kind: 'tv', impressionId: IMP_B, tmdbIds: [1] })

    // Seen again later (scrolled away and back, remount): nothing new to say.
    reportSeen(IMP_A, 1)
    reportSeen(IMP_A, 2)
    vi.advanceTimersByTime(SEEN_FLUSH_MS * 2)
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })

  it('reports the same title again under a new impression', () => {
    rememberImpressions('movie', [{ id: 1, impressionId: IMP_A }])
    reportSeen(IMP_A, 1)
    flushSeen()
    rememberImpressions('movie', [{ id: 1, impressionId: IMP_B }])
    reportSeen(IMP_B, 1)
    flushSeen()
    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(bodyOf(1)).toEqual({ kind: 'movie', impressionId: IMP_B, tmdbIds: [1] })
  })

  it('ignores malformed and unknown impressions, and a lineup replaced before the flush', () => {
    reportSeen('nope', 1)
    reportSeen(IMP_A, 1)
    rememberImpressions('movie', [{ id: 1, impressionId: IMP_A }])
    reportSeen(IMP_A, 1)
    rememberImpressions('movie', [{ id: 1, impressionId: IMP_B }])
    vi.advanceTimersByTime(SEEN_FLUSH_MS)
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('flushSeen sends at once and swallows failures', async () => {
    fetchMock.mockReset()
    fetchMock.mockRejectedValue(new Error('network down'))
    rememberImpressions('movie', [{ id: 7, impressionId: IMP_A }])
    reportSeen(IMP_A, 7)
    expect(() => flushSeen()).not.toThrow()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    vi.advanceTimersByTime(SEEN_FLUSH_MS)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    await Promise.resolve()
    await Promise.resolve()
  })
})
