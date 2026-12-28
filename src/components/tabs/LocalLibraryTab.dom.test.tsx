// @vitest-environment jsdom
import '@testing-library/jest-dom/vitest'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { OPEN_POLICY, type Policy } from '../../lib/parentalGate'

const { api, confirmedPolicy } = vi.hoisted(() => ({
  api: {
    allMovies: vi.fn(), allShows: vi.fn(), episodes: vi.fn(), watch: vi.fn(),
    scanStatus: vi.fn(), startScan: vi.fn(), collections: vi.fn(), collection: vi.fn(),
  },
  confirmedPolicy: vi.fn<() => Policy | undefined>(),
}))
vi.mock('../../lib/api/media', () => ({ mediaApi: api }))
vi.mock('../../lib/auth', () => ({ useAuth: () => ({ isAdmin: true, role: 'admin', user: { sub: 'local:owner' } }) }))
vi.mock('../../lib/hooks/usePolicy', () => ({
  useConfirmedPolicy: confirmedPolicy,
  useRatingGate: () => ({ allows: (rating?: string | null) => rating !== 'R' }),
}))
vi.mock('../media/MediaPlayer', () => ({
  MediaPlayer: (p: { kind: string; id: number; title: string }) => (
    <div role="dialog" aria-label={p.title}>{`${p.kind} ${p.id}`}</div>
  ),
}))

import { LocalLibraryTab } from './LocalLibraryTab'

const mount = (kind: 'movies' | 'tv') =>
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <LocalLibraryTab kind={kind} />
    </QueryClientProvider>,
  )
const title = (id: number, name: string, over = {}) => ({
  id, tmdbId: null, title: name, year: 2019, contentRating: null, posterPath: null, overview: null, ...over,
})

beforeEach(() => {
  confirmedPolicy.mockReturnValue(undefined)
  api.collections.mockResolvedValue([])
  api.watch.mockResolvedValue({ items: [], total: 0 })
  api.scanStatus.mockResolvedValue({ scanning: false, unreadable: 0, unreadableSample: null })
})
afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})

describe('LocalLibraryTab', () => {
  it('plays a movie that has no TMDB id, in one tap', async () => {
    api.allMovies.mockResolvedValue([title(4, 'Night Harbor'), title(5, 'Not for kids', { contentRating: 'R' })])
    mount('movies')
    fireEvent.click(await screen.findByRole('button', { name: /Night Harbor/ }))
    expect(screen.getByRole('dialog', { name: 'Night Harbor' })).toHaveTextContent('movie 4')
    expect(screen.queryByText('Not for kids')).toBeNull()
  })

  it('opens a show on its episodes and plays the picked one', async () => {
    api.allShows.mockResolvedValue([title(7, 'Paper Lanterns')])
    api.episodes.mockResolvedValue({ items: [{ id: 70, showId: 7, season: 1, episode: 2, title: 'Dusk' }], total: 1 })
    mount('tv')
    fireEvent.click(await screen.findByRole('button', { name: /Paper Lanterns/ }))
    fireEvent.click(await screen.findByRole('button', { name: /Dusk/ }))
    expect(screen.getByRole('dialog', { name: /Dusk/ })).toHaveTextContent('episode 70')
  })

  it('plays episodes after opening a show from an imported collection', async () => {
    confirmedPolicy.mockReturnValue(OPEN_POLICY)
    api.allShows.mockResolvedValue([title(7, 'Paper Lanterns'), title(8, 'Harbor')])
    api.collections.mockResolvedValue([{ id: 5, name: 'Weekend TV', itemCount: 2, showCount: 1 }])
    api.collection.mockResolvedValue([{ mediaKind: 'show', mediaId: 7 }, { mediaKind: 'movie', mediaId: 8 }])
    api.episodes.mockResolvedValue({ items: [{ id: 70, showId: 7, season: 1, episode: 2, title: 'Dusk' }], total: 1 })

    mount('tv')
    fireEvent.click(await screen.findByRole('button', { name: 'Weekend TV' }))
    fireEvent.click(await screen.findByRole('button', { name: /Paper Lanterns/ }))
    expect(screen.queryByRole('button', { name: /Harbor/ })).toBeNull()
    fireEvent.click(await screen.findByRole('button', { name: /Dusk/ }))
    expect(screen.getByRole('dialog', { name: /Dusk/ })).toHaveTextContent('episode 70')
  })

  it('says plainly when the server may not read the folder', async () => {
    api.allMovies.mockResolvedValue([])
    api.scanStatus.mockResolvedValue({ scanning: false, unreadable: 3, unreadableSample: '/media/Movies' })
    mount('movies')
    expect(await screen.findByRole('alert')).toHaveTextContent(/not allowed to read 3 files or folders/)
    expect(screen.getByText('First one: /media/Movies')).toBeInTheDocument()
  })

  it('an empty folder is called empty', async () => {
    api.allMovies.mockResolvedValue([])
    mount('movies')
    expect(await screen.findByText(/No movies in your media folder yet/)).toBeInTheDocument()
    api.startScan.mockResolvedValue(undefined)
    fireEvent.click(screen.getByRole('button', { name: 'Look again' }))
    expect(api.startScan).toHaveBeenCalledOnce()
  })
})
