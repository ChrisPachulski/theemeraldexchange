// @vitest-environment jsdom
//
// The app-wide Search tab: one query fans out to the library, episodes, live
// channels and the Sonarr/Radarr lookup. These tests mount the real tab with
// the data hooks stubbed and check what it shows, in which order, what the
// rating cap hides, and where each result opens.

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const { openIntentMock, allShowsMock, searchEpisodesMock, plainSearchMock, momentsMock, limits } = vi.hoisted(() => ({
  momentsMock: vi.fn(),
  plainSearchMock: vi.fn(),
  openIntentMock: vi.fn(),
  allShowsMock: vi.fn(),
  searchEpisodesMock: vi.fn(),
  limits: { data: {} as Record<string, boolean> },
}))

const idle = { isFetching: false }

vi.mock('../../lib/router', () => ({ openIntent: openIntentMock }))
vi.mock('../../lib/api/media', () => ({
  mediaApi: { allShows: allShowsMock, searchEpisodes: searchEpisodesMock },
}))
vi.mock('../../lib/api/plainSearch', () => ({ plainSearch: plainSearchMock, PLAIN_SEARCH_MAX_CHARS: 500 }))
vi.mock('../../lib/api/moments', () => ({ searchMoments: momentsMock, MOMENTS_MAX_CHARS: 500 }))
vi.mock('../../lib/hooks/useDebounced', () => ({ useDebounced: <T,>(v: T) => v }))
vi.mock('../../lib/hooks/useLimits', () => ({ useLimits: () => limits }))
vi.mock('../../lib/hooks/usePolicy', () => ({
  useSectionAccess: () => ({ live: true, arr: true }),
  useRatingGate: () => ({ allows: (rating?: string | null) => rating !== 'R' }),
}))
vi.mock('../../lib/hooks/useRadarrLibrary', () => ({
  useRadarrLibrary: () => ({
    ...idle,
    data: [
      { id: 1, tmdbId: 101, title: 'Scooby-Doo 2: Monsters Unleashed', year: 2004, certification: 'PG', images: [] },
      { id: 2, tmdbId: 102, title: 'Scooby-Doo', year: 2002, certification: 'PG', images: [] },
      { id: 3, tmdbId: 103, title: 'Scooby-Doo: Curse of the Lake Monster', year: 2010, certification: 'R', images: [] },
      { id: 4, tmdbId: 104, title: 'Heat', year: 1995, certification: 'PG', images: [] },
    ],
  }),
}))
vi.mock('../../lib/hooks/useSonarrLibrary', () => ({
  useSonarrLibrary: () => ({
    ...idle,
    data: [{ id: 7, tvdbId: 701, title: 'Scooby-Doo, Where Are You!', year: 1969, network: 'CBS', images: [] }],
  }),
}))
vi.mock('../../lib/hooks/useMovieSearch', () => ({
  useMovieSearch: (q: string) => ({
    ...idle,
    data: !q.includes('scoo') ? [] : [
      { tmdbId: 102, title: 'Scooby-Doo', year: 2002, certification: 'PG', images: [] },
      { tmdbId: 105, title: 'Scooby-Doo on Zombie Island', year: 1998, certification: 'G', images: [] },
    ],
  }),
}))
vi.mock('../../lib/hooks/useSeriesSearch', () => ({
  useSeriesSearch: (q: string) => ({
    ...idle,
    data: !q.includes('scoo') ? [] : [{ tvdbId: 702, title: 'What’s New, Scooby-Doo?', year: 2002, certification: 'TV-Y7', images: [] }],
  }),
}))
vi.mock('../../lib/hooks/useIptvLive', () => ({
  useIptvLive: (_params: unknown, enabled: boolean) => ({
    ...idle,
    data: enabled
      ? { items: [{ stream_id: 501, num: 12, name: 'Boomerang', tv_archive: 1 }], total: 3 }
      : undefined,
  }),
}))
vi.mock('../../lib/hooks/useIptvEpg', () => ({ EPG_SEARCH_MIN_CHARS: 2 }))
vi.mock('../../lib/hooks/useMediaLibrary', async () => {
  const actual = await vi.importActual<typeof import('../../lib/hooks/useMediaLibrary')>(
    '../../lib/hooks/useMediaLibrary',
  )
  return {
    resumePosition: actual.resumePosition,
    useMediaWatch: () => ({
      data: new Map([['episode:9001', { positionSecs: 312, completed: false }]]),
    }),
  }
})
vi.mock('../../lib/hooks/useRecentlyAdded', () => ({ pickPoster: () => undefined }))
vi.mock('../iptv/ProgrammeResults', () => ({ ProgrammeResults: () => null }))
vi.mock('../media/MediaPlayer', () => ({
  MediaPlayer: (p: { kind: string; title: string; startPositionSecs?: number; autoResume?: boolean; onClose: () => void }) => (
    <div role="dialog" aria-label={p.title}>
      {p.autoResume ? `${p.kind} straight from` : 'resume at'} {p.startPositionSecs ?? 0}
      <button type="button" onClick={p.onClose}>
        Close player
      </button>
    </div>
  ),
}))

import { SearchTab } from './SearchTab'

function mount() {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={qc}>
      <SearchTab />
    </QueryClientProvider>,
  )
}

function search(q: string) {
  fireEvent.change(screen.getByRole('searchbox', { name: 'Search everything' }), { target: { value: q } })
}

function titlesIn(section: string): string[] {
  return within(screen.getByRole('region', { name: section }))
    .getAllByRole('button')
    .map((b) => b.textContent ?? '')
}

beforeEach(() => {
  sessionStorage.clear()
  limits.data = {}
  allShowsMock.mockResolvedValue([{ id: 7, title: 'Scooby-Doo, Where Are You!', contentRating: 'TV-Y' }])
  searchEpisodesMock.mockResolvedValue({
    items: [
      { id: 9001, showId: 7, season: 1, episode: 3, title: 'Hassle in the Castle' },
      { id: 9002, showId: 99, season: 2, episode: 1, title: 'Not a show we know' },
    ],
    total: 2,
  })
})

afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})

const suggestion = (tmdbId: number, title: string, more: object = {}) => ({
  tmdbId,
  kind: 'movie',
  title,
  year: 2001,
  runtime: 88,
  posterPath: null,
  certification: 'PG',
  why: ['comedy', '88 min'],
  ...more,
})
const FUNNY = 'something funny under 90 minutes'
const funnyAnswer = {
  scope: 'you',
  parsed: { runtime: { min: null, max: 89 }, tone: [{ genre: 'comedy', weight: 1 }], watched: false },
  results: [
    suggestion(104, 'Heat'),
    suggestion(900, 'Airplane!'),
    suggestion(901, 'Too Strong', { certification: 'R' }),
    suggestion(902, 'A Show', { kind: 'tv' }),
  ],
}

describe('SearchTab in plain words', () => {
  beforeEach(() => {
    limits.data = { plainSearchEnabled: true }
    searchEpisodesMock.mockResolvedValue({ items: [], total: 0 })
  })

  it('is off unless the server says so', () => {
    limits.data = {}
    mount()
    search(FUNNY)
    expect(plainSearchMock).not.toHaveBeenCalled()
    expect(screen.queryByRole('region', { name: 'Suggestions' })).not.toBeInTheDocument()
  })

  it('shows what was understood, why each title fits, and opens it', async () => {
    plainSearchMock.mockResolvedValue(funnyAnswer)
    mount()
    search(FUNNY)
    // The space is held while the answer loads, above everything else.
    const region = screen.getByRole('region', { name: 'Suggestions' })
    expect(region).toHaveAttribute('aria-busy', 'true')
    expect(within(region).queryAllByRole('button')).toHaveLength(0)
    expect(within(region).getByRole('status')).toHaveTextContent('Looking for suggestions')

    const heat = await within(region).findByRole('button', { name: /Heat/ })
    expect(plainSearchMock.mock.calls[0][0]).toBe(FUNNY)
    expect(
      within(within(region).getByRole('list', { name: 'Understood as' }))
        .getAllByRole('listitem')
        .map((li) => li.textContent),
    ).toEqual(['comedy', 'under 90 minutes', 'not seen by you'])
    expect(within(region).getByRole('status')).toHaveTextContent('3 suggestions')
    expect(heat).toHaveTextContent('In library')
    expect(heat).toHaveTextContent('Comedy, 88 min')
    expect(region).not.toHaveTextContent('Too Strong')

    fireEvent.click(heat)
    expect(openIntentMock).toHaveBeenCalledWith('movies', 4)
    fireEvent.click(within(region).getByRole('button', { name: /Airplane/ }))
    expect(openIntentMock).toHaveBeenCalledWith('movies', 'tmdb:900')
    fireEvent.click(within(region).getByRole('button', { name: /A Show/ }))
    expect(openIntentMock).toHaveBeenCalledWith('tv', 'tmdb:902')
  })

  it('keeps a plain title search as it was', async () => {
    plainSearchMock.mockResolvedValue({ scope: 'you', parsed: { title: { title: 'Heat' } }, results: [suggestion(900, 'Ronin')] })
    mount()
    search('heat')
    expect(titlesIn('Movies').join()).toContain('Heat')
    await vi.waitFor(() => expect(plainSearchMock).toHaveBeenCalled())
    await Promise.resolve()
    expect(screen.queryByRole('region', { name: 'Suggestions' })).not.toBeInTheDocument()
  })

  it('puts suggestions after the title matches when both answer, without repeats', async () => {
    plainSearchMock.mockResolvedValue({
      scope: 'you',
      parsed: { like: [{ title: 'Scooby-Doo' }] },
      results: [suggestion(102, 'Scooby-Doo'), suggestion(900, 'Airplane!')],
    })
    mount()
    search('scooby')
    const region = await screen.findByRole('region', { name: 'Suggestions' })
    expect(within(region).getAllByRole('button')).toHaveLength(1)
    const regions = screen.getAllByRole('region').map((r) => r.getAttribute('aria-label'))
    expect(regions.indexOf('Suggestions')).toBe(regions.length - 1)
  })

  it('falls back to the title search alone, and stops holding space, when it fails', async () => {
    plainSearchMock.mockRejectedValue(new Error('503'))
    mount()
    search(FUNNY)
    expect(screen.getByRole('region', { name: 'Suggestions' })).toBeInTheDocument()
    await vi.waitFor(() => expect(screen.queryByRole('region', { name: 'Suggestions' })).not.toBeInTheDocument())
    expect(screen.getByRole('region', { name: 'Channels' })).toBeInTheDocument()
    expect(screen.queryByText(/503/)).not.toBeInTheDocument()
    search(FUNNY + ' please')
    expect(screen.queryByRole('region', { name: 'Suggestions' })).not.toBeInTheDocument()
  })

  it('says so when nothing fits, and shows the rest on request', async () => {
    plainSearchMock.mockResolvedValue({ ...funnyAnswer, results: [] })
    mount()
    search(FUNNY)
    expect(await screen.findByText(/No titles fit all of that/)).toBeInTheDocument()

    plainSearchMock.mockResolvedValue({
      ...funnyAnswer,
      results: Array.from({ length: 9 }, (_, i) => suggestion(900 + i, `Title ${i}`)),
    })
    search(FUNNY + ' please')
    fireEvent.click(await screen.findByRole('button', { name: 'Show all 9' }))
    expect(screen.getAllByRole('button', { name: /Title \d/ })).toHaveLength(9)
  })
})

const moment = (id: number, more: object = {}) => ({
  kind: 'movie',
  id,
  title: 'Heat',
  year: 1995,
  season: null,
  episode: null,
  episodeTitle: null,
  line: 'I do what I do best.',
  startSecs: 3725,
  fidelity: 'exact',
  ...more,
})
const LINE = 'you broke my heart'

describe('SearchTab with remembered lines', () => {
  beforeEach(() => {
    limits.data = { momentsEnabled: true }
    searchEpisodesMock.mockResolvedValue({ items: [], total: 0 })
  })

  it('is off unless the server says so, and never asks for a name', () => {
    mount()
    search('scooby doo')
    limits.data = {}
    search(LINE)
    expect(momentsMock).not.toHaveBeenCalled()
    expect(screen.queryByRole('region', { name: 'Moments' })).not.toBeInTheDocument()
  })

  it('holds the row, then shows line, title and time, and plays from there without asking', async () => {
    momentsMock.mockResolvedValue([
      moment(4),
      moment(9001, {
        kind: 'episode',
        title: 'Scooby-Doo, Where Are You!',
        season: 1,
        episode: 3,
        episodeTitle: 'Hassle in the Castle',
        startSecs: 62,
      }),
    ])
    mount()
    search(LINE)
    const region = screen.getByRole('region', { name: 'Moments' })
    expect(region).toHaveAttribute('aria-busy', 'true')
    expect(within(region).queryAllByRole('button')).toHaveLength(0)
    expect(within(region).getByRole('status')).toHaveTextContent('Looking for the line')
    expect(screen.getAllByRole('region').map((r) => r.getAttribute('aria-label'))[1]).toBe('Moments')

    const [film, episode] = await within(region).findAllByRole('button')
    expect(momentsMock.mock.calls[0][0]).toBe(LINE)
    expect(within(region).getByRole('status')).toHaveTextContent('2 moments')
    expect(film).toHaveAccessibleName('Heat 1995 “I do what I do best.” Play from 1:02:05')
    expect(episode).toHaveAccessibleName(/Where Are You! S1 E3 .* Play from 1:02$/)

    fireEvent.click(film)
    let player = screen.getByRole('dialog', { name: 'Heat' })
    expect(player).toHaveTextContent('movie straight from 3725')
    fireEvent.click(within(player).getByRole('button', { name: 'Close player' }))
    fireEvent.click(episode)
    player = screen.getByRole('dialog', { name: 'Scooby-Doo, Where Are You!: Hassle in the Castle' })
    expect(player).toHaveTextContent('episode straight from 62')
  })

  it('goes last, and only when found, while a library title matches', async () => {
    momentsMock.mockResolvedValue([])
    mount()
    search('scooby doo where')
    await vi.waitFor(() => expect(momentsMock).toHaveBeenCalled())
    await Promise.resolve()
    expect(screen.queryByRole('region', { name: 'Moments' })).not.toBeInTheDocument()

    // A guess is not worth a place below real matches.
    momentsMock.mockResolvedValue([moment(4, { fidelity: 'guess' })])
    search('scooby doo where a')
    await vi.waitFor(() => expect(momentsMock).toHaveBeenCalledTimes(2))
    await Promise.resolve()
    expect(screen.queryByRole('region', { name: 'Moments' })).not.toBeInTheDocument()

    momentsMock.mockResolvedValue([moment(4)])
    search('scooby doo where are')
    await screen.findByRole('region', { name: 'Moments' })
    const regions = screen.getAllByRole('region').map((r) => r.getAttribute('aria-label'))
    expect(regions.indexOf('Moments')).toBe(regions.length - 1)
  })

  it('calls guesses what they are', async () => {
    momentsMock.mockResolvedValue([moment(4, { fidelity: 'guess' })])
    mount()
    search(LINE)
    expect(await screen.findByText('closest lines')).toBeInTheDocument()
    expect(within(screen.getByRole('region', { name: 'Moments' })).getByRole('status')).toHaveTextContent(
      'No such line. 1 moment like it',
    )
  })

  it('says so when nobody says it, and keeps out of the way when it fails', async () => {
    momentsMock.mockResolvedValue([])
    mount()
    search(LINE)
    expect(await screen.findByText(/No line like that/)).toBeInTheDocument()

    momentsMock.mockRejectedValue(new Error('502'))
    search(LINE + ' again')
    await vi.waitFor(() => expect(screen.queryByRole('region', { name: 'Moments' })).not.toBeInTheDocument())
    expect(screen.getByRole('region', { name: 'Channels' })).toBeInTheDocument()
    // No space is held for the next one either.
    search(LINE + ' and again')
    expect(screen.queryByRole('region', { name: 'Moments' })).not.toBeInTheDocument()
  })
})

describe('SearchTab', () => {
  it('shows a hint, not results, until the query is long enough', () => {
    mount()
    search('s')
    expect(screen.getByText(/live channels and programs, and titles to add/)).toBeInTheDocument()
    expect(screen.queryByRole('region', { name: 'Movies' })).not.toBeInTheDocument()
  })

  it('ranks the exact title first, hides rated-out titles, and opens movies in their tab', () => {
    mount()
    search('scooby doo')
    const movies = titlesIn('Movies')
    expect(movies[0]).toContain('Scooby-Doo2002')
    expect(movies[1]).toContain('Monsters Unleashed')
    expect(movies.join()).not.toContain('Lake Monster')
    expect(movies.join()).not.toContain('Heat')

    fireEvent.click(screen.getByRole('button', { name: /Monsters Unleashed/ }))
    expect(openIntentMock).toHaveBeenCalledWith('movies', 1)
    fireEvent.click(screen.getByRole('button', { name: /Where Are You/ }))
    expect(openIntentMock).toHaveBeenCalledWith('tv', 7)
  })

  it('tunes a channel in the Live tab and counts what it left out', () => {
    mount()
    search('boomerang')
    const channels = screen.getByRole('region', { name: 'Channels' })
    expect(within(channels).getByText('1 of 3')).toBeInTheDocument()
    expect(within(channels).getByText(/Catch-up/)).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Watch Boomerang live' }))
    expect(openIntentMock).toHaveBeenCalledWith('live', 501)
  })

  it('offers only titles not already in the library, opening them with Add', () => {
    mount()
    search('scooby')
    const discover = titlesIn('Not in your library')
    expect(discover).toHaveLength(2)
    expect(discover.join()).toContain('Zombie Island')
    expect(discover.join()).toContain('What’s New')

    fireEvent.click(screen.getByRole('button', { name: /Zombie Island/ }))
    expect(openIntentMock).toHaveBeenCalledWith('movies', 'tmdb:105')
    fireEvent.click(screen.getByRole('button', { name: /What’s New/ }))
    expect(openIntentMock).toHaveBeenCalledWith('tv', 'tvdb:702')
  })

  it('plays an episode in place from where it was left, dropping episodes of unknown shows', async () => {
    mount()
    search('castle')
    const episode = await screen.findByRole('button', { name: /Hassle in the Castle/ })
    expect(screen.queryByText('Not a show we know')).not.toBeInTheDocument()

    fireEvent.click(episode)
    const player = screen.getByRole('dialog', { name: 'Scooby-Doo, Where Are You!: Hassle in the Castle' })
    expect(player).toHaveTextContent('resume at 312')
    fireEvent.click(within(player).getByRole('button', { name: 'Close player' }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('leaves live TV out when it is switched off and says when nothing matched', async () => {
    limits.data = { iptvEnabled: false }
    searchEpisodesMock.mockResolvedValue({ items: [], total: 0 })
    mount()
    expect(screen.getByRole('searchbox', { name: 'Search everything' })).toHaveAttribute(
      'placeholder',
      'Movies, shows & episodes',
    )
    search('zzzz')
    expect(await screen.findByText('No results for “zzzz”.')).toBeInTheDocument()
    expect(screen.queryByRole('region', { name: 'Channels' })).not.toBeInTheDocument()
  })

  it('keeps the query across a trip out of the tab and back', () => {
    const first = mount()
    search('heat')
    first.unmount()
    mount()
    expect(screen.getByRole('searchbox', { name: 'Search everything' })).toHaveValue('heat')
  })
})
