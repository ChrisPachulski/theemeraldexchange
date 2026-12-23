import { describe, expect, it } from 'vitest'
import { handle } from './mediaCoreMock.js'
import { MOVIES } from './fixtures.js'

// In-process tests against the mock's Fetch handler — no listening socket.
// These pin the CONTRACT the gateway's media proxy and the SPA
// (src/lib/api/media.ts) depend on; a shape drift here is the loud signal that
// the mock fell behind media-core.

const app = {
  request: (path: string, init?: RequestInit) => handle(new Request(`http://mock${path}`, init)),
}

describe('media-core mock', () => {
  it('paginates /movies and reports the full total (fetchAllPages contract)', async () => {
    // 12 fixtures; page of 5 at offset 10 → the last 2 rows, but total stays 12.
    const res = await app.request('/api/media/movies?limit=5&offset=10')
    expect(res.status).toBe(200)
    const body = (await res.json()) as { items: unknown[]; total: number }
    expect(body.total).toBe(MOVIES.length)
    // offset 10 of 12 → exactly 2 remaining even though limit=5 was asked.
    expect(body.items.length).toBe(2)

    // And a first page honors the limit exactly.
    const firstPage = await app.request('/api/media/movies?limit=5&offset=0')
    const firstBody = (await firstPage.json()) as { items: unknown[]; total: number }
    expect(firstBody.items.length).toBe(5)
    expect(firstBody.total).toBe(MOVIES.length)
  })

  it('narrows /movies by the q substring filter (case-insensitive)', async () => {
    const res = await app.request('/api/media/movies?q=the%20matrix')
    expect(res.status).toBe(200)
    const body = (await res.json()) as {
      items: { title: string }[]
      total: number
    }
    expect(body.total).toBe(1)
    expect(body.items[0].title).toBe('The Matrix')

    // A needle matching nothing → empty, total 0.
    const none = await app.request('/api/media/movies?q=zzzznotitle')
    const noneBody = (await none.json()) as { items: unknown[]; total: number }
    expect(noneBody.total).toBe(0)
    expect(noneBody.items.length).toBe(0)
  })

  it('grants direct-play for a known movie and 404s an unknown id', async () => {
    const ok = await app.request('/api/media/play/movie/1/grant', { method: 'POST' })
    expect(ok.status).toBe(200)
    const grant = (await ok.json()) as {
      directPlay: boolean
      file: { duration_secs: number }
    }
    expect(grant.directPlay).toBe(true)
    expect(typeof grant.file.duration_secs).toBe('number')
    expect(grant.file.duration_secs).toBeGreaterThan(0)

    const missing = await app.request('/api/media/play/movie/999999/grant', {
      method: 'POST',
    })
    expect(missing.status).toBe(404)
  })

  it('round-trips a watch upsert: POST then GET reflects the row', async () => {
    const upsert = await app.request('/api/media/watch', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        media_kind: 'movie',
        media_id: 8,
        position_secs: 123,
        duration_secs: 6000,
        completed: false,
      }),
    })
    expect(upsert.status).toBe(200)
    expect((await upsert.json()) as { ok: boolean }).toEqual({ ok: true })

    const list = await app.request('/api/media/watch')
    const body = (await list.json()) as {
      items: { media_kind: string; media_id: number; position_secs: number }[]
    }
    const row = body.items.find((r) => r.media_kind === 'movie' && r.media_id === 8)
    expect(row).toBeDefined()
    expect(row?.position_secs).toBe(123)
  })

  it('serves /stream with a real 206 for a Range request', async () => {
    const res = await app.request('/api/media/stream/movie/1', {
      headers: { range: 'bytes=0-99' },
    })
    expect(res.status).toBe(206)
    expect(res.headers.get('content-range')).toMatch(/^bytes 0-99\/\d+$/)
    expect(res.headers.get('accept-ranges')).toBe('bytes')
    const buf = await res.arrayBuffer()
    expect(buf.byteLength).toBe(100)
  })

  it('serves a placeholder for every artwork route', async () => {
    for (const path of ['/api/media/images/tmdb/abc.jpg?w=342', '/api/media/images/album/3']) {
      const res = await app.request(path)
      expect(res.status).toBe(200)
      expect(res.headers.get('content-type')).toBe('image/svg+xml')
    }
  })

  it('serves content marks for the checked movie and "not checked" for the rest', async () => {
    const checked = await app.request('/api/media/content-marks?media_kind=movie&media_id=1')
    expect(checked.status).toBe(200)
    const body = (await checked.json()) as {
      analysis: { duration_ms: number } | null
      items: { category: string; start_ms: number; end_ms: number; action: string }[]
    }
    expect(body.analysis?.duration_ms).toBe(10_000)
    expect(body.items.map((i) => `${i.category}:${i.action}`)).toEqual(['violence:skip', 'language:mute'])
    // Ordered by start, as media-core answers.
    expect(body.items[0].start_ms).toBeLessThan(body.items[1].start_ms)

    const unchecked = await app.request('/api/media/content-marks?media_kind=movie&media_id=2')
    expect(await unchecked.json()).toEqual({ analysis: null, items: [] })
  })

  it('keeps suggestions from the player until they are approved and signed off', async () => {
    const send = (method: string, path: string, body: unknown) =>
      app.request(`/api/media/content-marks${path}`, {
        method,
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body),
      })
    type Marks = { analysis: { checked: string[] }; items: { id: number }[] }
    const player = async () =>
      (await (await app.request('/api/media/content-marks?media_kind=movie&media_id=1')).json()) as Marks
    const signOff = () => send('POST', '/reviewed', { media_kind: 'movie', media_id: 1, categories: ['violence'] })

    expect((await player()).analysis.checked).toEqual(['language'])
    const review = await app.request('/api/media/content-marks/review?media_kind=movie&media_id=1')
    const { items } = (await review.json()) as { items: { id: number; status: string }[] }
    expect(items.filter((m) => m.status === 'suggested').map((m) => m.id)).toEqual([3, 4])

    expect((await signOff()).status).toBe(409)
    expect((await send('PUT', '/3', { status: 'approved', end_ms: 5500 })).status).toBe(200)
    expect((await signOff()).status).toBe(200)
    const after = await player()
    expect(after.items.map((m) => m.id)).toEqual([1, 3, 2])
    expect(after.analysis.checked).toEqual(['violence', 'language'])

    // Undone: the suggestion and the "not checked" come back.
    await send('PUT', '/3', { status: 'suggested', end_ms: 5800 })
    expect((await player()).analysis.checked).toEqual(['language'])
  })

  it('stores a content report and counts it per kind', async () => {
    const post = (body: unknown) =>
      app.request('/api/media/content-reports', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body),
      })
    const ok = await post({ media_kind: 'movie', media_id: 3, kind: 'missed', position_ms: 4200 })
    expect(await ok.json()).toEqual({ ok: true })
    expect((await post({ media_kind: 'movie', media_id: 3, kind: 'nope', position_ms: 1 })).status).toBe(400)

    const res = await app.request('/api/media/content-reports?media_kind=movie&media_id=3')
    const body = (await res.json()) as { missed: number; wrong_cut: number; items: { position_ms: number }[] }
    expect(body.missed).toBe(1)
    expect(body.wrong_cut).toBe(0)
    expect(body.items[0].position_ms).toBe(4200)
  })

  it('404s an unknown stream id and an unimplemented route loudly', async () => {
    const missing = await app.request('/api/media/stream/movie/424242')
    expect(missing.status).toBe(404)

    const gap = await app.request('/api/media/some/unimplemented/route')
    expect(gap.status).toBe(404)
    const body = (await gap.json()) as { error: string }
    expect(body.error).toBe('mock_unimplemented')
  })
})
