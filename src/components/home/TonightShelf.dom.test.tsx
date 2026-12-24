// @vitest-environment jsdom
//
// The Tonight row as a member meets it: five emphasized picks, the
// "who's watching?" picker (remembered on this device), and a click that
// plays the title and reports the room on screen.

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { TonightItem, TonightRow } from '../../lib/api/tonight'
import { ApiError } from '../../lib/api/errors'

const SUB = 'apple:me'
// Handles, as the server names people to the browser.
const ME = 'h-me'
const SAM = 'h-sam'

const { rowMock, playMock, playerMock } = vi.hoisted(() => ({
  rowMock: vi.fn(),
  playMock: vi.fn(),
  playerMock: vi.fn(),
}))

vi.mock('../../lib/api/tonight', () => ({
  tonightApi: { row: rowMock },
  postTonightPlay: playMock,
}))
vi.mock('../../lib/auth', () => ({ useAuth: () => ({ user: { sub: SUB } }) }))
vi.mock('../media/MediaPlayer', () => ({
  MediaPlayer: (props: { title: string; onClose: () => void }) => {
    playerMock(props)
    return <button type="button" onClick={props.onClose}>close {props.title}</button>
  },
}))

import { TonightShelf } from './TonightShelf'

function item(n: number, over: Partial<TonightItem> = {}): TonightItem {
  return {
    kind: 'movie',
    tmdbId: 500 + n,
    title: `Film ${n}`,
    year: 2020,
    posterPath: null,
    reason: `reason ${n}`,
    score: 1 - n / 10,
    resume: false,
    play: { mediaKind: 'movie', mediaId: n, season: null, episode: null, positionSecs: 0, durationSecs: 6000 },
    ...over,
  }
}

const household = [
  { id: ME, name: 'Alex' },
  { id: SAM, name: 'Sam' },
]

function answer(room: string[], items: TonightItem[], source: TonightRow['source'] = 'recommender'): TonightRow {
  return { items, source, room, household }
}

function mount(resuming?: ReadonlySet<string>) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <div className="home__shelves">
        <TonightShelf resuming={resuming} />
      </div>
    </QueryClientProvider>,
  )
}

beforeEach(() => {
  localStorage.clear()
  rowMock.mockReset()
  playMock.mockReset()
  playerMock.mockReset()
})
afterEach(cleanup)

describe('TonightShelf', () => {
  it('emphasizes the first five and shows why each is there', async () => {
    rowMock.mockResolvedValue(answer([ME], [1, 2, 3, 4, 5, 6, 7].map((n) => item(n))))
    const { container } = mount()
    await screen.findByRole('button', { name: /Film 1/ })
    // Nothing remembered: the server picks the default room.
    expect(rowMock).toHaveBeenCalledWith([], expect.anything())
    expect(container.querySelectorAll('.tonight__lead')).toHaveLength(5)
    expect(container.querySelectorAll('.trending__card-wrap')).toHaveLength(7)
    expect(screen.getByText('reason 6')).toBeInTheDocument()
    expect(screen.getByText('05')).toBeInTheDocument()
    expect(screen.queryByText('06')).not.toBeInTheDocument()
  })

  it('defaults to the signed-in member and remembers the picked room', async () => {
    rowMock.mockImplementation((room: string[]) => Promise.resolve(answer(room.length ? room : [ME], [item(1)])))
    const first = mount()
    const who = await screen.findByRole('group', { name: 'Who’s watching?' })
    const you = within(who).getByRole('button', { name: 'You' })
    expect(you).toHaveAttribute('aria-pressed', 'true')
    expect(you).toBeDisabled()
    const sam = within(who).getByRole('button', { name: 'Sam' })
    expect(sam).toHaveAttribute('aria-pressed', 'false')

    fireEvent.click(sam)
    await waitFor(() => expect(rowMock).toHaveBeenLastCalledWith([ME, SAM], expect.anything()))
    await waitFor(() =>
      expect(screen.getByRole('button', { name: 'Sam' })).toHaveAttribute('aria-pressed', 'true'),
    )
    first.unmount()

    // A later visit starts from the remembered room.
    rowMock.mockClear()
    mount()
    await screen.findByRole('button', { name: /Film 1/ })
    expect(rowMock).toHaveBeenCalledWith([ME, SAM], expect.anything())
  })

  it('falls back to the member alone when the remembered room is refused', async () => {
    localStorage.setItem(`eex.tonight.room:${SUB}`, JSON.stringify([ME, 'h-gone']))
    rowMock.mockImplementation((room: string[]) =>
      room.length > 0
        ? Promise.reject(new ApiError(403, 'Tonight: 403', 'unknown_member'))
        : Promise.resolve(answer([ME], [item(1)])),
    )
    mount()
    await screen.findByRole('button', { name: /Film 1/ })
    expect(rowMock).toHaveBeenNthCalledWith(1, [ME, 'h-gone'], expect.anything())
    expect(rowMock).toHaveBeenNthCalledWith(2, [], expect.anything())
    expect(screen.getByRole('button', { name: 'Sam' })).toHaveAttribute('aria-pressed', 'false')
  })

  it('plays a card and reports the room on screen with it', async () => {
    const show = item(2, {
      kind: 'tv',
      title: 'Harbour',
      reason: 'next up · S2 E4',
      play: { mediaKind: 'episode', mediaId: 77, season: 2, episode: 4, positionSecs: 300, durationSecs: 1500 },
    })
    localStorage.setItem(`eex.tonight.room:${SUB}`, JSON.stringify([ME, SAM]))
    rowMock.mockResolvedValue(answer([ME, SAM], [item(1), show]))
    mount()
    fireEvent.click(await screen.findByRole('button', { name: /Harbour/ }))
    expect(playMock).toHaveBeenCalledWith({ item: show, room: [ME, SAM], rank: 1, source: 'recommender' })
    await screen.findByRole('button', { name: 'close Harbour · S2 · E4' })
    expect(playerMock.mock.calls[0][0]).toMatchObject({
      kind: 'episode',
      id: 77,
      startPositionSecs: 300,
      autoResume: true,
    })
    // Closing the player refreshes the row: what was watched should move.
    rowMock.mockClear()
    fireEvent.click(screen.getByRole('button', { name: 'close Harbour · S2 · E4' }))
    await waitFor(() => expect(rowMock).toHaveBeenCalled())
  })

  it('leaves a title already under Continue watching to that row', async () => {
    rowMock.mockResolvedValue(answer([ME], [item(1), item(2), item(3)]))
    const first = mount(new Set(['movie:501', 'play:movie:2']))
    fireEvent.click(await screen.findByRole('button', { name: /Film 3/ }))
    expect(screen.queryByText('Film 1')).not.toBeInTheDocument()
    expect(screen.queryByText('Film 2')).not.toBeInTheDocument()
    expect(screen.getByText('01')).toBeInTheDocument()
    // The play still reports the server's own rank.
    expect(playMock).toHaveBeenCalledWith(expect.objectContaining({ rank: 2 }))
    first.unmount()

    mount(new Set(['movie:501', 'movie:502', 'movie:503']))
    expect(await screen.findByText(/all under Continue watching/)).toBeInTheDocument()
  })

  it('shows nothing on a server that does not have the row yet', async () => {
    rowMock.mockRejectedValue(new ApiError(404, 'Tonight: 404'))
    const { container } = mount()
    await waitFor(() => expect(rowMock).toHaveBeenCalled())
    await waitFor(() => expect(screen.queryByRole('status')).not.toBeInTheDocument())
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(container.querySelector('.home__shelves')).toBeEmptyDOMElement()
  })

  it('stays quiet without a library and offers a retry when the row fails', async () => {
    rowMock.mockResolvedValue(answer([ME], [], 'none'))
    const first = mount()
    await waitFor(() => expect(rowMock).toHaveBeenCalled())
    await waitFor(() => expect(screen.queryByRole('status')).not.toBeInTheDocument())
    expect(screen.queryByRole('region', { name: 'Tonight' })).not.toBeInTheDocument()
    first.unmount()

    rowMock.mockRejectedValue(new ApiError(502, 'Tonight: 502'))
    mount()
    expect(await screen.findByRole('alert')).toHaveTextContent('Couldn’t load Tonight.')
    rowMock.mockResolvedValue(answer([ME], [item(1)], 'recent'))
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
    expect(await screen.findByRole('button', { name: /Film 1/ })).toBeInTheDocument()
  })
})
