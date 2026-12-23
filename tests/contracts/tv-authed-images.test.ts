import { readFileSync } from 'fs'
import { describe, expect, it } from 'vitest'
import { PROTECTED } from '../../src/tv/authedImage'

// A paired TV has no cookie and an <img> sends no header, so every picture
// the API serves to signed-in members only must go through the authenticated
// image fetch (src/tv/authedImage.ts). The list of such routes is read from
// the contract, not guessed: an image route added to the server shows up here.

type Operation = { security?: unknown[]; responses?: Record<string, { content?: Record<string, unknown> }> }
const spec = JSON.parse(readFileSync('contract/openapi.json', 'utf8')) as { paths: Record<string, Record<string, Operation>> }

const imageRoutes = Object.entries(spec.paths).flatMap(([path, ops]) => {
  const get = ops.get
  if (!get) return []
  const types = Object.values(get.responses ?? {}).flatMap((r) => Object.keys(r.content ?? {}))
  if (!types.some((t) => t.startsWith('image/'))) return []
  return [{ path, needsCredential: (get.security ?? []).length > 0 }]
})
const sample = (path: string) => `https://server.example.test${path.replace(/\{[^}]+\}/g, 'x1')}?w=300`

describe('protected image routes', () => {
  it('the contract has image routes of both kinds to check against', () => {
    expect(imageRoutes.filter((r) => r.needsCredential).map((r) => r.path).sort()).toEqual([
      '/api/media/images/{kind}/{id}',
      '/api/media/photos/{id}/file',
      '/api/media/youtube/channel-art',
      '/api/media/youtube/videos/{id}/thumb',
    ])
  })

  it('every image route that needs a credential is fetched with the token', () => {
    for (const route of imageRoutes.filter((r) => r.needsCredential)) {
      expect(PROTECTED.test(sample(route.path)), route.path).toBe(true)
      expect(PROTECTED.test(sample(route.path).replace(/\?.*$/, '')), route.path).toBe(true)
    }
  })

  it('public artwork and non-image routes are left to the browser', () => {
    for (const url of [
      'https://server.example.test/api/media/images/tmdb/abc.jpg?w=300',
      'https://image.example.test/t/p/w500/abc.jpg',
      '/api/media/youtube/videos',
      '/api/media/youtube/videos/9/thumbnails',
      '/api/media/photos/3/file/extra',
      '/api/media/images/album',
      '/kraken-poster.jpg',
    ])
      expect(PROTECTED.test(url), url).toBe(false)
  })
})
