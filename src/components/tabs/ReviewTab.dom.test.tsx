// @vitest-environment jsdom
//
// The family-filter review screen: a list of titles, then one title's marks
// worked through by keyboard or pointer. The player is stubbed; what it is
// asked to do (start, own filters off) is what matters here.

import '@testing-library/jest-dom/vitest'
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { FilmReview, MarkPatch, ReviewFilms, ReviewMark } from '../../lib/contentReview'

const { api } = vi.hoisted(() => ({
  api: {
    reviewFilms: vi.fn(),
    reviewFilm: vi.fn(),
    updateMark: vi.fn(),
    deleteMark: vi.fn(),
    signOffCategories: vi.fn(),
    contentReports: vi.fn(),
  },
}))
vi.mock('../../lib/api/media', () => ({ mediaApi: api }))
vi.mock('../media/MediaPlayer', () => ({
  MediaPlayer: (p: { title: string; startPositionSecs?: number; autoResume?: boolean; reviewBar?: ReactNode; onClose: () => void }) => (
    <div role="dialog" aria-label={p.title} tabIndex={-1} data-start={p.startPositionSecs} data-review={String(p.reviewBar != null && p.autoResume)}>
      {p.reviewBar}
      <button type="button" onClick={p.onClose}>Close player</button>
    </div>
  ),
}))

import { ConfirmProvider } from '../confirm/ConfirmProvider'
import { ReviewTab } from './ReviewTab'

const mark = (id: number, over: Partial<ReviewMark> = {}): ReviewMark => ({
  id,
  category: 'violence',
  level: 2,
  start_ms: id * 60_000,
  end_ms: id * 60_000 + 14_000,
  action: 'skip',
  source: 'detected',
  confidence: 0.5,
  detector: 'clip-zs',
  note: null,
  status: 'suggested',
  ...over,
})

let server: FilmReview
function film(items: ReviewMark[], reviewed: string[] = []): FilmReview {
  return {
    title: 'The Film',
    auto: ['language'],
    analysis: {
      analyzer_version: '1', analyzed_at: '2026-01-01T00:00:00Z', duration_ms: 5_400_000, analysis_secs: 1,
      checked: ['violence', 'sex', 'language', 'flashing'], reviewed,
    },
    items,
  }
}

beforeEach(() => {
  // jsdom has no <dialog> methods.
  HTMLDialogElement.prototype.showModal = function () { this.open = true }
  HTMLDialogElement.prototype.close = function () { this.open = false }
  for (const fn of Object.values(api)) fn.mockReset()
  server = film([mark(1), mark(2), mark(3), mark(4, { category: 'sex' })])
  api.reviewFilm.mockImplementation(async () => structuredClone(server))
  api.contentReports.mockResolvedValue([])
  api.updateMark.mockImplementation(async (id: number, patch: MarkPatch) => {
    server.items = server.items.map((m) => (m.id === id ? { ...m, ...patch } : m))
    return { ok: true }
  })
  api.signOffCategories.mockImplementation(async (_k: string, _i: number, c: string[]) => {
    server.analysis!.reviewed.push(...c)
    return { ok: true, reviewed: [...server.analysis!.reviewed] }
  })
})
afterEach(() => {
  cleanup()
  window.location.hash = ''
})

function mount(hash = '#/review/movie/7') {
  window.location.hash = hash
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={qc}>
      <ConfirmProvider><ReviewTab /></ConfirmProvider>
    </QueryClientProvider>,
  )
}
const rows = () => within(screen.getByRole('list', { name: /marks$/ })).getAllByRole('listitem')
const current = () => rows().find((r) => r.getAttribute('aria-current') === 'true')!
const press = (key: string) => fireEvent.keyDown(document.activeElement!, { key })
const button = (name: string | RegExp) => screen.getByRole('button', { name })
const statusOf = (r: HTMLElement) => r.getAttribute('aria-label')!.split(', ').at(-1)

describe('one title', () => {
  it('is worked through with the keyboard: approve, reject, undo, move', async () => {
    mount()
    await screen.findByText('The Film')
    // Straight on the first suggestion, ready for a key.
    await waitFor(() => expect(document.activeElement).toBe(rows()[0]))
    expect(rows()[0]).toHaveAccessibleName('1:00.0, violence, moderate, 14 s, to review')

    press('a')
    expect(statusOf(rows()[0])).toBe('approved')
    expect(document.activeElement).toBe(rows()[1])
    press('r')
    expect(statusOf(rows()[1])).toBe('rejected')
    expect(document.activeElement).toBe(rows()[2])

    press('u')
    expect(statusOf(rows()[1])).toBe('to review')
    expect(document.activeElement).toBe(rows()[1])
    press('ArrowDown')
    expect(document.activeElement).toBe(rows()[2])
    press('ArrowUp')
    press('ArrowUp')
    expect(document.activeElement).toBe(rows()[0])
    press('3')
    expect(rows()[0]).toHaveAccessibleName(/strong/)

    await waitFor(() => expect(api.updateMark).toHaveBeenCalledTimes(4))
    // In order for each mark (different marks save side by side).
    const saved = (id: number) => api.updateMark.mock.calls.filter((c) => c[0] === id).map((c) => c[1])
    expect(saved(1)).toEqual([{ status: 'approved' }, { level: 3 }])
    expect(saved(2)).toEqual([{ status: 'rejected' }, { status: 'suggested' }])
  })

  it('leaves the keys alone in a field and with a modifier', async () => {
    mount()
    await screen.findByText('The Film')
    fireEvent.keyDown(rows()[0], { key: 'a', metaKey: true })
    fireEvent.keyDown(within(rows()[0]).getByLabelText('Level'), { key: 'a' })
    expect(statusOf(rows()[0])).toBe('to review')
  })

  it('plays from 5 s before with the filters off, and takes the answer there', async () => {
    mount()
    await screen.findByText('The Film')
    await waitFor(() => expect(document.activeElement).toBe(rows()[0]))
    press(' ')
    const player = screen.getByRole('dialog', { name: 'The Film' })
    expect(player).toHaveAttribute('data-start', '55')
    expect(player).toHaveAttribute('data-review', 'true')
    // Arrows belong to the player now.
    fireEvent.keyDown(player, { key: 'ArrowDown' })
    expect(current()).toBe(rows()[0])
    fireEvent.keyDown(player, { key: 'a' })
    expect(screen.queryByRole('dialog', { name: 'The Film' })).not.toBeInTheDocument()
    expect(statusOf(rows()[0])).toBe('approved')
    expect(document.activeElement).toBe(rows()[1])
  })

  it('adjusts start and end, and refuses an end before the start', async () => {
    mount()
    await screen.findByText('The Film')
    fireEvent.click(within(rows()[0]).getByRole('button', { name: 'Times' }))
    const start = screen.getByLabelText('Start')
    fireEvent.change(start, { target: { value: '1:02.5' } })
    fireEvent.keyDown(start, { key: 'Enter' })
    fireEvent.click(button('End half a second later'))
    await waitFor(() => expect(api.updateMark).toHaveBeenCalledTimes(2))
    expect(api.updateMark.mock.calls).toEqual([[1, { start_ms: 62_500 }], [1, { end_ms: 74_500 }]])

    const end = screen.getByLabelText('End')
    fireEvent.change(end, { target: { value: '0:30' } })
    fireEvent.blur(end)
    expect(screen.getByText('The end must come after the start.')).toBeInTheDocument()
    expect(api.updateMark).toHaveBeenCalledTimes(2)
  })

  it('approves a whole category after a confirm, as one undo', async () => {
    mount()
    await screen.findByText('The Film')
    fireEvent.click(button('Approve all'))
    expect(api.updateMark).not.toHaveBeenCalled()
    const dialog = screen.getByText('Approve all 3 suggestions in violence?').closest('dialog')!
    await act(async () => fireEvent.click(within(dialog).getByRole('button', { name: 'Approve all' })))
    expect(rows().map(statusOf)).toEqual(['approved', 'approved', 'approved'])
    await waitFor(() => expect(api.updateMark).toHaveBeenCalledTimes(3))
    // The other category is untouched.
    expect(server.items.find((m) => m.id === 4)?.status).toBe('suggested')

    fireEvent.click(button('Undo'))
    expect(rows().map(statusOf)).toEqual(['to review', 'to review', 'to review'])
    await waitFor(() => expect(api.updateMark).toHaveBeenCalledTimes(6))
  })

  it('signs a category off only when nothing waits, then moves on', async () => {
    server = film([mark(1), mark(4, { category: 'sex' })])
    mount()
    await screen.findByText('The Film')
    const done = button('Done with violence')
    expect(done).toHaveAttribute('aria-disabled', 'true')
    expect(done).toHaveAccessibleDescription('1 still waiting for a decision.')
    fireEvent.click(done)
    expect(api.signOffCategories).not.toHaveBeenCalled()

    fireEvent.click(within(rows()[0]).getByRole('button', { name: 'Reject' }))
    await waitFor(() => expect(button('Done with violence')).toHaveAttribute('aria-disabled', 'false'))
    // Still here, not whisked off to the next category unsigned.
    expect(screen.getByRole('tab', { name: 'Violence' })).toHaveAttribute('aria-selected', 'true')
    fireEvent.click(button('Done with violence'))
    await screen.findByText('Violence is signed off.')
    expect(api.signOffCategories).toHaveBeenCalledExactlyOnceWith('movie', 7, ['violence'])
    expect(screen.getByRole('tab', { name: /^Sex/ })).toHaveAttribute('aria-selected', 'true')
  })

  it('shows what the server has when a decision could not be saved', async () => {
    api.updateMark.mockRejectedValue(new Error('offline'))
    mount()
    await screen.findByText('The Film')
    fireEvent.click(within(rows()[0]).getByRole('button', { name: 'Approve' }))
    expect(statusOf(rows()[0])).toBe('approved')
    await screen.findByText('One change was not saved. The list shows what the server has.')
    await waitFor(() => expect(statusOf(rows()[0])).toBe('to review'))
    expect(button('Undo')).toHaveAttribute('aria-disabled', 'true')
  })

  it("lists viewers' reports in time order as places to look", async () => {
    api.contentReports.mockResolvedValue([
      { id: 9, kind: 'missed', position_ms: 90_000, category: null, created_at: '2026-01-01T00:00:00Z' },
      { id: 10, kind: 'missed', position_ms: 95_000, category: 'sex', created_at: '2026-01-01T00:00:00Z' },
    ])
    mount()
    await waitFor(() => expect(rows()).toHaveLength(4))
    const report = rows()[1]
    expect(report).toHaveAccessibleName('1:30.0, a viewer reported something missed')
    fireEvent.click(within(report).getByRole('button', { name: /Play from before/, hidden: true }))
    expect(screen.getByRole('dialog', { name: 'The Film' })).toHaveAttribute('data-start', '85')
  })

  it('removes a mark added by hand instead of rejecting it', async () => {
    server = film([mark(1, { source: 'manual', status: 'approved' })])
    api.deleteMark.mockResolvedValue({ ok: true })
    mount()
    await screen.findByText('Added by hand')
    expect(screen.queryByRole('button', { name: 'Reject' })).not.toBeInTheDocument()
    fireEvent.click(button('Remove'))
    const dialog = screen.getByText('Remove this mark?').closest('dialog')!
    await act(async () => fireEvent.click(within(dialog).getByRole('button', { name: 'Remove' })))
    expect(api.deleteMark).toHaveBeenCalledExactlyOnceWith(1)
    expect(screen.getByText('Nothing was found for violence.')).toBeInTheDocument()
  })
})

describe('the list of titles', () => {
  const films: ReviewFilms = {
    auto: ['language'],
    films: [
      { media_kind: 'movie', media_id: 7, title: 'The Film', suggested: 12, approved: 1, rejected: 0, checked: ['violence', 'language'], reviewed: [], analyzed_at: '' },
      { media_kind: 'episode', media_id: 8, title: 'Test Show S01E02', suggested: 0, approved: 1, rejected: 4, checked: ['violence', 'sex', 'language'], reviewed: ['sex'], analyzed_at: '' },
      { media_kind: 'movie', media_id: 9, title: 'Other', suggested: 0, approved: 0, rejected: 0, checked: ['language'], reviewed: [], analyzed_at: '' },
    ],
  }

  it('says what each title still needs and links to it', async () => {
    api.reviewFilms.mockResolvedValue(films)
    mount('#/review')
    const links = await screen.findAllByRole('link')
    expect(links.map((l) => l.getAttribute('href'))).toEqual(['#/review/movie/7', '#/review/episode/8', '#/review/movie/9'])
    expect(links[0]).toHaveTextContent('12 to review')
    expect(links[1]).toHaveTextContent('To sign off: violence')
    expect(links[2]).toHaveTextContent('Reviewed')
    expect(screen.getByText('1 title has suggestions waiting.')).toBeInTheDocument()
  })

  it('opens narrowed to the show it was reached from', async () => {
    api.reviewFilms.mockResolvedValue(films)
    mount('#/review?q=Test%20Show')
    expect(await screen.findAllByRole('link')).toHaveLength(1)
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'nope' } })
    fireEvent.click(button('Show all titles'))
    expect(screen.getAllByRole('link')).toHaveLength(3)
  })
})
