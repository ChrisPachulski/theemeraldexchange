// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { TrendingRow } from './TrendingRow'
import {
  flushSeen,
  rememberImpressions,
  resetRecommenderEvents,
} from '../../lib/api/recommenderEvents'

afterEach(cleanup)

describe('TrendingRow suggestion errors', () => {
  it('renders only an exact unauthenticated 401 as an expired session', () => {
    render(
      <TrendingRow
        items={[]}
        onPick={() => {}}
        error={{ status: 401, code: 'unauthenticated' }}
      />,
    )

    expect(screen.getByText('Session expired')).toBeInTheDocument()
    expect(screen.getByText(/signing out and back in/i)).toBeInTheDocument()
  })

  it('does not render an upstream 401 as an expired browser session', () => {
    render(
      <TrendingRow
        items={[]}
        onPick={() => {}}
        error={{
          status: 401,
          code: 'upstream_unauthorized',
          message: 'The upstream credentials were rejected.',
        }}
      />,
    )

    expect(screen.getByText('Couldn’t load suggestions')).toBeInTheDocument()
    expect(screen.getByText(/upstream credentials were rejected/i)).toBeInTheDocument()
    expect(screen.queryByText(/session expired/i)).not.toBeInTheDocument()
  })

  it('renders a forbidden 403 as denied access rather than an expired session', () => {
    render(
      <TrendingRow
        items={[]}
        onPick={() => {}}
        error={{ status: 403, code: 'forbidden' }}
      />,
    )

    expect(screen.getByText('Access denied')).toBeInTheDocument()
    expect(screen.getByText(/permission to load these suggestions/i)).toBeInTheDocument()
    expect(screen.queryByText(/session expired/i)).not.toBeInTheDocument()
  })
})

// jsdom has no IntersectionObserver: this one records what is watched and
// lets a test say which cards came into view.
class FakeObserver {
  static instances: FakeObserver[] = []
  watched = new Set<Element>()
  disconnected = false
  cb: IntersectionObserverCallback
  options?: IntersectionObserverInit
  constructor(cb: IntersectionObserverCallback, options?: IntersectionObserverInit) {
    this.cb = cb
    this.options = options
    FakeObserver.instances.push(this)
  }
  observe(el: Element) {
    this.watched.add(el)
  }
  unobserve(el: Element) {
    this.watched.delete(el)
  }
  disconnect() {
    this.disconnected = true
    this.watched.clear()
  }
  show(el: Element, ratio = 1) {
    this.cb(
      [{ target: el, isIntersecting: ratio > 0, intersectionRatio: ratio } as IntersectionObserverEntry],
      this as unknown as IntersectionObserver,
    )
  }
}

describe('TrendingRow visibility reports', () => {
  const IMP = '0123456789abcdef0123456789abcdef'
  const fetchMock = vi.fn()
  const card = (id: number, impressionId?: string) => ({
    id,
    title: `Title ${id}`,
    posterPath: null,
    ...(impressionId ? { impressionId } : {}),
  })
  const caption = (title: string) => screen.getByText(title, { selector: '.trending__title' })
  const wrapOf = (title: string) => caption(title).closest('.trending__card-wrap')!
  const seenBodies = () =>
    fetchMock.mock.calls
      .filter(([url]) => String(url).includes('/api/recommender/seen'))
      .map(([, init]) => JSON.parse(String(init.body)))

  beforeEach(() => {
    FakeObserver.instances = []
    vi.stubGlobal('IntersectionObserver', FakeObserver)
    fetchMock.mockReset()
    fetchMock.mockResolvedValue(new Response(null, { status: 204 }))
    vi.stubGlobal('fetch', fetchMock)
    resetRecommenderEvents()
  })

  it('watches only cards with an impression id and reports each once it is half visible', () => {
    const items = [card(1, IMP), card(2, IMP), card(3)]
    rememberImpressions('movie', items)
    const { rerender } = render(<TrendingRow items={items} onPick={() => {}} />)
    const io = FakeObserver.instances.at(-1)!
    expect(io.options?.threshold).toBe(0.5)
    expect(io.watched.has(wrapOf('Title 1'))).toBe(true)
    expect(io.watched.has(wrapOf('Title 2'))).toBe(true)
    expect(io.watched.has(wrapOf('Title 3'))).toBe(false)

    // A sliver is not seen; half is.
    io.show(wrapOf('Title 1'), 0.2)
    flushSeen()
    expect(seenBodies()).toEqual([])
    io.show(wrapOf('Title 1'), 0.6)
    expect(io.watched.has(wrapOf('Title 1'))).toBe(false)
    flushSeen()
    expect(seenBodies()).toEqual([{ kind: 'movie', impressionId: IMP, tmdbIds: [1] }])

    // A re-render re-attaches the refs; an already reported card stays quiet.
    rerender(<TrendingRow items={items} onPick={() => {}} />)
    io.show(wrapOf('Title 1'), 1)
    io.show(wrapOf('Title 2'), 1)
    flushSeen()
    expect(seenBodies()).toEqual([
      { kind: 'movie', impressionId: IMP, tmdbIds: [1] },
      { kind: 'movie', impressionId: IMP, tmdbIds: [2] },
    ])
  })

  it('renders the same markup with or without an impression id, and stops watching on unmount', () => {
    const plain = render(<TrendingRow items={[card(1)]} onPick={() => {}} />)
    const plainHtml = plain.container.innerHTML
    plain.unmount()
    rememberImpressions('movie', [card(1, IMP)])
    const tracked = render(<TrendingRow items={[card(1, IMP)]} onPick={() => {}} />)
    expect(tracked.container.innerHTML).toBe(plainHtml)
    const io = FakeObserver.instances.at(-1)!
    tracked.unmount()
    expect(io.disconnected).toBe(true)
  })

  it('renders without IntersectionObserver support', () => {
    vi.stubGlobal('IntersectionObserver', undefined)
    render(<TrendingRow items={[card(1, IMP)]} onPick={() => {}} />)
    expect(caption('Title 1')).toBeInTheDocument()
  })
})
