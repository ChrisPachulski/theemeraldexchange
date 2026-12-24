import { describe, expect, it } from 'vitest'
import { PROTECTED } from '../../src/tv/authedImage'
import { isServed } from './servedRoutes'

// A paired TV has no cookie and an <img> sends no header, so every picture
// the API serves to signed-in members only must go through the authenticated
// image fetch (src/tv/authedImage.ts).
const IMAGE_ROUTES = [
  '/api/media/images/{kind}/{id}',
  '/api/media/photos/{id}/file',
  '/api/media/youtube/channel-art',
  '/api/media/youtube/videos/{id}/thumb',
]
const sample = (path: string) => `https://server.example.test${path.replace(/\{[^}]+\}/g, 'x1')}?w=300`

describe('protected image routes', () => {
  it('are the routes the server serves', () => {
    expect(IMAGE_ROUTES.filter((path) => !isServed('GET', path))).toEqual([])
  })

  it('every image route that needs a credential is fetched with the token', () => {
    for (const path of IMAGE_ROUTES) {
      expect(PROTECTED.test(sample(path)), path).toBe(true)
      expect(PROTECTED.test(sample(path).replace(/\?.*$/, '')), path).toBe(true)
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
