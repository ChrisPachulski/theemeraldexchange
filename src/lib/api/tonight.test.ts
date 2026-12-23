import { beforeEach, describe, expect, it, vi } from 'vitest'
import { postTonightPlay, tonightApi, type TonightItem } from './tonight'
import { ApiError } from './errors'

const fetchMock = vi.fn()

beforeEach(() => {
  fetchMock.mockReset()
  globalThis.fetch = fetchMock as typeof fetch
  const windowTarget = new EventTarget() as EventTarget & { location: { origin: string } }
  windowTarget.location = { origin: 'http://localhost' }
  vi.stubGlobal('window', windowTarget)
})

const item: TonightItem = {
  kind: 'tv',
  tmdbId: 1399,
  title: 'Harbour',
  year: 2022,
  posterPath: null,
  reason: 'next up · S2 E4',
  score: 0.4,
  resume: true,
  play: { mediaKind: 'episode', mediaId: 77, season: 2, episode: 4, positionSecs: 0, durationSecs: 1500 },
}

describe('tonightApi.row', () => {
  it('asks for the room and sends the local clock offset', async () => {
    const body = { items: [], source: 'recent', room: ['a:1', 'b:2'], household: [] }
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify(body), { status: 200 }))
    await expect(tonightApi.row(['a:1', 'b:2'])).resolves.toEqual(body)
    const url = new URL(String(fetchMock.mock.calls[0][0]), 'http://localhost')
    expect(url.pathname).toBe('/api/tonight')
    expect(url.searchParams.get('members')).toBe('a:1,b:2')
    expect(url.searchParams.get('tz')).toBe(String(new Date().getTimezoneOffset()))
    expect(fetchMock.mock.calls[0][1]).toMatchObject({ credentials: 'include' })
  })

  it('omits members for the default room and throws a typed error on refusal', async () => {
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify({ error: 'unknown_member' }), { status: 403 }))
    const err = await tonightApi.row([]).catch((e: unknown) => e)
    expect(new URL(String(fetchMock.mock.calls[0][0]), 'http://localhost').searchParams.has('members')).toBe(false)
    expect(err).toBeInstanceOf(ApiError)
    expect((err as ApiError).status).toBe(403)
  })
})

describe('postTonightPlay', () => {
  it('reports the title, the room on screen and the rank', () => {
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 200 }))
    expect(postTonightPlay({ item, room: ['a:1', 'b:2'], rank: 3, source: 'recommender' })).toBeUndefined()
    const [url, init] = fetchMock.mock.calls[0]
    expect(String(url)).toContain('/api/tonight/event')
    expect(init).toMatchObject({ method: 'POST', credentials: 'include' })
    expect(JSON.parse(String(init.body))).toEqual({
      kind: 'tv',
      tmdbId: 1399,
      mediaKind: 'episode',
      mediaId: 77,
      room: ['a:1', 'b:2'],
      rank: 3,
      source: 'recommender',
      tz: new Date().getTimezoneOffset(),
    })
  })

  it('never throws when the network is down', async () => {
    fetchMock.mockRejectedValueOnce(new Error('offline'))
    expect(() => postTonightPlay({ item, room: ['a:1'], rank: 0, source: 'recent' })).not.toThrow()
    await Promise.resolve()
  })
})
