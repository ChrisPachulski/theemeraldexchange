// @vitest-environment jsdom
//
// Tests for the compact member request status pill shown in DetailModal while
// an in-library title is not yet playable: distinct states, redaction of
// release filenames and raw errors, anonymous/permission/cross-item/other-user
// suppression, user/title switching without stale flashes, bounded polling
// (settled, hidden tab, poll cap), and DetailModal integration.

import '@testing-library/jest-dom/vitest'
import { act, cleanup, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import type { ReactNode } from 'react'
import { ApiError } from '../../lib/api/errors'
import { grabs, type GrabEvent, type GrabEventType } from '../../lib/api/grabs'
import type { AuthCtx, AuthUser } from '../../lib/auth/types'
import { RequestStatus } from './RequestStatus'
import { DetailModal } from './DetailModal'
import {
  REQUEST_STATUS_MAX_POLLS,
  REQUEST_STATUS_POLL_MS,
  describeRequestEvent,
  isValidArrItemId,
  selectLatestOwnEvent,
  type GrabEventRow,
} from './requestStatusModel'

const mockUseAuth = vi.fn<() => Partial<AuthCtx>>()
const mockUseSectionAccess = vi.fn<() => { live: boolean; downloads: boolean; arr: boolean }>()

vi.mock('../../lib/auth', () => ({
  useAuth: () => mockUseAuth(),
}))

vi.mock('../../lib/hooks/usePolicy', () => ({
  useConfirmedPolicy: () => ({ kid: false, maxContentRating: null, allowedSections: mockUseSectionAccess() }),
  useRatingGate: () => ({ capped: false, allows: () => true }),
}))

const ALICE: AuthUser = { sub: 'plex:alice', username: 'alice', role: 'user' }
const BOB: AuthUser = { sub: 'plex:bob', username: 'bob', role: 'user' }

let visibilityValue: DocumentVisibilityState = 'visible'

function setDocumentVisibility(next: DocumentVisibilityState) {
  visibilityValue = next
  document.dispatchEvent(new Event('visibilitychange'))
}

function makeEvent(overrides: Partial<GrabEventRow> = {}): GrabEventRow {
  return {
    ts: '2026-12-27T18:00:00Z',
    app: 'radarr',
    itemId: 42,
    type: 'grab_succeeded',
    sub: ALICE.sub,
    ...overrides,
  }
}

function makeQueryClient() {
  return new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
      },
    },
  })
}

function renderWithQuery(ui: ReactNode, qc = makeQueryClient()) {
  const result = render(<QueryClientProvider client={qc}>{ui}</QueryClientProvider>)
  return {
    ...result,
    qc,
    rerenderWithQuery: (next: ReactNode) =>
      result.rerender(<QueryClientProvider client={qc}>{next}</QueryClientProvider>),
  }
}

beforeAll(() => {
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    get: () => visibilityValue,
  })
  // jsdom may not implement native dialog showModal/close.
  if (typeof HTMLDialogElement !== 'undefined') {
    if (!HTMLDialogElement.prototype.showModal) {
      HTMLDialogElement.prototype.showModal = function showModal(this: HTMLDialogElement) {
        this.setAttribute('open', '')
      }
    }
    if (!HTMLDialogElement.prototype.close) {
      HTMLDialogElement.prototype.close = function close(this: HTMLDialogElement) {
        this.removeAttribute('open')
      }
    }
  }
})

beforeEach(() => {
  visibilityValue = 'visible'
  mockUseAuth.mockReturnValue({
    sessionState: 'authenticated',
    user: ALICE,
    role: ALICE.role,
    effectiveRole: ALICE.role,
    isAdmin: false,
  })
  mockUseSectionAccess.mockReturnValue({ live: true, downloads: true, arr: true })
})

afterEach(() => {
  cleanup()
  vi.useRealTimers()
  vi.restoreAllMocks()
})

describe('requestStatusModel', () => {
  it('validates only positive safe integer item IDs', () => {
    expect(isValidArrItemId(1)).toBe(true)
    expect(isValidArrItemId(9999)).toBe(true)
    expect(isValidArrItemId(0)).toBe(false)
    expect(isValidArrItemId(-3)).toBe(false)
    expect(isValidArrItemId(1.5)).toBe(false)
    expect(isValidArrItemId(Number.NaN)).toBe(false)
    expect(isValidArrItemId(Number.POSITIVE_INFINITY)).toBe(false)
    expect(isValidArrItemId(Number.MAX_SAFE_INTEGER + 1)).toBe(false)
    expect(isValidArrItemId('42')).toBe(false)
    expect(isValidArrItemId(null)).toBe(false)
  })

  it('maps every GrabEventType without claiming an active or ready download', () => {
    const allTypes: GrabEventType[] = [
      'grab_started',
      'search_failed',
      'no_releases',
      'no_matching_releases',
      'all_rejected_by_cap',
      'all_rejected_by_profile',
      'planned_size_exceeds_free_space',
      'grab_succeeded',
      'grab_failed',
      'grab_unconfirmed',
    ]

    for (const type of allTypes) {
      const view = describeRequestEvent({ type })
      expect(view.state).toBe(type)
      expect(view.label.length).toBeGreaterThan(0)
      expect(view.label).not.toMatch(/downloading|ready|playable|—|!/i)
      expect(view.settled).toBe(type !== 'grab_started')
    }

    expect(describeRequestEvent({ type: 'grab_started' }).label).toBe('Finding a release')
    expect(describeRequestEvent({ type: 'grab_succeeded' }).label).toBe('Request sent')
    expect(describeRequestEvent({ type: 'no_matching_releases' }).label).toBe('No matching release')
  })

  it('picks the latest matching own event and ignores cross-item, cross-app, and other-user rows', () => {
    const events: GrabEventRow[] = [
      makeEvent({ ts: '2026-12-27T18:05:00Z', itemId: 99, type: 'grab_failed' }),
      makeEvent({ ts: '2026-12-27T18:06:00Z', app: 'sonarr', type: 'grab_failed' }),
      makeEvent({ ts: '2026-12-27T18:07:00Z', sub: BOB.sub, type: 'grab_failed' }),
      makeEvent({ ts: '2026-12-27T18:01:00Z', type: 'grab_started' }),
      makeEvent({ ts: '2026-12-27T18:02:00Z', type: 'no_matching_releases' }),
      // Unknown event type from a newer server should not crash or win.
      makeEvent({ ts: '2026-12-27T18:09:00Z', type: 'future_event' as GrabEventType }),
    ]

    const picked = selectLatestOwnEvent(events, 'radarr', 42, ALICE.sub)
    expect(picked?.type).toBe('no_matching_releases')
  })

  it('ignores legacy rows and rows with malformed subject attribution', () => {
    const legacy: GrabEvent = {
      ts: '2026-12-27T18:01:00Z',
      app: 'sonarr',
      itemId: 7,
      type: 'grab_succeeded',
    }
    const malformed: GrabEventRow = {
      ...legacy,
      ts: '2026-12-27T18:05:00Z',
      sub: null,
    }
    expect(selectLatestOwnEvent([malformed, legacy], 'sonarr', 7, ALICE.sub)).toBeNull()
  })
})

describe('RequestStatus component', () => {
  it('renders distinct member-friendly labels and redacts release filenames and raw errors', async () => {
    const byItem = vi.spyOn(grabs, 'byItem')

    const cases: Array<{ event: GrabEventRow; expected: string }> = [
      {
        event: makeEvent({ type: 'grab_started' }),
        expected: 'Finding a release',
      },
      {
        event: makeEvent({
          type: 'grab_succeeded',
          release: {
            title: 'Dune.Part.Two.2024.2160p.REMUX-SECRET.mkv',
            sizeBytes: 9_000_000_000,
            qualityWeight: 99,
          },
        }),
        expected: 'Request sent',
      },
      {
        event: makeEvent({ type: 'no_matching_releases' }),
        expected: 'No matching release',
      },
      {
        event: makeEvent({
          type: 'grab_failed',
          status: 502,
          error: 'Indexer secret-host.lan returned 502 Bad Gateway',
          release: {
            title: 'Leak.Test.1080p.WEB-DL.mkv',
            sizeBytes: 4_000_000_000,
            qualityWeight: 50,
          },
        }),
        expected: "Request couldn't be sent",
      },
    ]

    for (const [idx, c] of cases.entries()) {
      const id = 100 + idx
      byItem.mockResolvedValueOnce([{ ...c.event, itemId: id }])
      const { container } = renderWithQuery(<RequestStatus app="radarr" itemId={id} open />)

      const status = await screen.findByRole('status')
      expect(status).toHaveTextContent(c.expected)
      expect(container.textContent).not.toContain('REMUX-SECRET')
      expect(container.textContent).not.toContain('secret-host.lan')
      expect(container.textContent).not.toContain('Leak.Test')
      expect(container.textContent).not.toContain('502')
      cleanup()
    }
  })

  it('suppresses querying and rendering when anonymous, denied arr access, closed, or given an invalid itemId', () => {
    const byItem = vi.spyOn(grabs, 'byItem').mockResolvedValue([makeEvent()])

    // Anonymous viewer
    mockUseAuth.mockReturnValue({
      sessionState: 'anonymous',
      user: null,
      role: null,
      effectiveRole: null,
      isAdmin: false,
    })
    const anon = renderWithQuery(<RequestStatus app="radarr" itemId={42} open />)
    expect(anon.container).toBeEmptyDOMElement()
    cleanup()

    // Authenticated, but arr section denied by policy
    mockUseAuth.mockReturnValue({
      sessionState: 'authenticated',
      user: ALICE,
      role: 'user',
      effectiveRole: 'user',
      isAdmin: false,
    })
    mockUseSectionAccess.mockReturnValue({ live: true, downloads: true, arr: false })
    const denied = renderWithQuery(<RequestStatus app="radarr" itemId={42} open />)
    expect(denied.container).toBeEmptyDOMElement()
    cleanup()

    // Allowed, but detail sheet closed or itemId invalid
    mockUseSectionAccess.mockReturnValue({ live: true, downloads: true, arr: true })
    const closed = renderWithQuery(<RequestStatus app="radarr" itemId={42} open={false} />)
    expect(closed.container).toBeEmptyDOMElement()
    cleanup()

    const invalid = renderWithQuery(<RequestStatus app="sonarr" itemId={0} open />)
    expect(invalid.container).toBeEmptyDOMElement()
    cleanup()

    expect(byItem).not.toHaveBeenCalled()
  })

  it('suppresses cross-item, cross-app, and other-user events returned by the endpoint', async () => {
    const byItem = vi.spyOn(grabs, 'byItem').mockResolvedValue([
      makeEvent({ itemId: 999, type: 'grab_succeeded' }),
      makeEvent({ app: 'sonarr', itemId: 42, type: 'grab_succeeded' }),
      makeEvent({ app: 'radarr', itemId: 42, sub: BOB.sub, type: 'grab_succeeded' }),
    ])

    const { container } = renderWithQuery(<RequestStatus app="radarr" itemId={42} open />)

    await waitFor(() => expect(byItem).toHaveBeenCalledTimes(1))
    expect(container).toBeEmptyDOMElement()
  })

  it('omits status cleanly when there are no events or when the API is unsupported (404)', async () => {
    const byItem = vi.spyOn(grabs, 'byItem')

    byItem.mockResolvedValueOnce([])
    const empty = renderWithQuery(<RequestStatus app="sonarr" itemId={12} open />)
    await waitFor(() => expect(byItem).toHaveBeenCalledTimes(1))
    expect(empty.container).toBeEmptyDOMElement()
    cleanup()

    byItem.mockRejectedValueOnce(new ApiError(404, 'Not Found'))
    const unsupported = renderWithQuery(<RequestStatus app="sonarr" itemId={13} open />)
    await waitFor(() => expect(byItem).toHaveBeenCalledTimes(2))
    expect(unsupported.container).toBeEmptyDOMElement()
  })

  it('clears the previous status immediately when switching titles or switching users', async () => {
    let resolveSecondTitle!: (events: GrabEvent[]) => void
    const secondTitlePending = new Promise<GrabEvent[]>((resolve) => {
      resolveSecondTitle = resolve
    })

    const byItem = vi
      .spyOn(grabs, 'byItem')
      .mockResolvedValueOnce([makeEvent({ itemId: 10, type: 'grab_succeeded' })])
      .mockReturnValueOnce(secondTitlePending)

    const { rerenderWithQuery } = renderWithQuery(<RequestStatus app="radarr" itemId={10} open />)
    expect(await screen.findByRole('status')).toHaveTextContent('Request sent')

    // Switch to another title whose response is still in flight: no stale flash.
    rerenderWithQuery(<RequestStatus app="radarr" itemId={11} open />)
    expect(screen.queryByRole('status')).not.toBeInTheDocument()

    resolveSecondTitle([makeEvent({ itemId: 11, type: 'no_matching_releases' })])
    expect(await screen.findByRole('status')).toHaveTextContent('No matching release')

    // Switch to another user on the same title: Alice's status clears immediately.
    byItem.mockResolvedValueOnce([])
    mockUseAuth.mockReturnValue({
      sessionState: 'authenticated',
      user: BOB,
      role: 'user',
      effectiveRole: 'user',
      isAdmin: false,
    })
    rerenderWithQuery(<RequestStatus app="radarr" itemId={11} open />)
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
    await waitFor(() => expect(byItem).toHaveBeenCalledTimes(3))
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
  })

  it('polls while finding a release, pauses when hidden, and stops once settled', async () => {
    vi.useFakeTimers()

    const byItem = vi
      .spyOn(grabs, 'byItem')
      .mockResolvedValueOnce([makeEvent({ app: 'sonarr', itemId: 55, type: 'grab_started' })])
      .mockResolvedValueOnce([makeEvent({ app: 'sonarr', itemId: 55, type: 'grab_started' })])
      .mockResolvedValueOnce([
        makeEvent({ app: 'sonarr', itemId: 55, ts: '2026-12-27T18:01:00Z', type: 'grab_succeeded' }),
        makeEvent({ app: 'sonarr', itemId: 55, ts: '2026-12-27T18:00:00Z', type: 'grab_started' }),
      ])

    renderWithQuery(<RequestStatus app="sonarr" itemId={55} open />)

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0)
    })
    expect(byItem).toHaveBeenCalledTimes(1)
    expect(screen.getByRole('status')).toHaveTextContent('Finding a release')

    // Hide the tab: polling must pause across multiple intervals.
    act(() => setDocumentVisibility('hidden'))
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REQUEST_STATUS_POLL_MS * 3)
    })
    expect(byItem).toHaveBeenCalledTimes(1)

    // Tab visible again: resumes polling.
    act(() => setDocumentVisibility('visible'))
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REQUEST_STATUS_POLL_MS)
    })
    expect(byItem).toHaveBeenCalledTimes(2)
    expect(screen.getByRole('status')).toHaveTextContent('Finding a release')

    // Include the batched observer notification after the settled poll.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REQUEST_STATUS_POLL_MS + 1)
    })
    expect(byItem).toHaveBeenCalledTimes(3)
    expect(screen.getByRole('status')).toHaveTextContent('Request sent')

    await act(async () => {
      await vi.advanceTimersByTimeAsync(REQUEST_STATUS_POLL_MS * 4)
    })
    expect(byItem).toHaveBeenCalledTimes(3)
  })

  it('stops polling after the bounded poll cap even when grab_started never settles', async () => {
    vi.useFakeTimers()

    const byItem = vi
      .spyOn(grabs, 'byItem')
      .mockResolvedValue([makeEvent({ app: 'sonarr', itemId: 77, type: 'grab_started' })])

    renderWithQuery(<RequestStatus app="sonarr" itemId={77} open />)

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0)
    })
    expect(byItem).toHaveBeenCalledTimes(1)

    for (let i = 0; i < REQUEST_STATUS_MAX_POLLS + 5; i++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(REQUEST_STATUS_POLL_MS)
      })
    }

    // 1 initial fetch + REQUEST_STATUS_MAX_POLLS bounded polls.
    expect(byItem).toHaveBeenCalledTimes(REQUEST_STATUS_MAX_POLLS + 1)
  })
})

describe('DetailModal requestStatus integration', () => {
  it('renders requestStatus alongside unavailableNote and existing controls when unplayable, and suppresses it when playable', async () => {
    const byItem = vi
      .spyOn(grabs, 'byItem')
      .mockResolvedValue([makeEvent({ app: 'radarr', itemId: 88, type: 'grab_succeeded' })])

    const { rerenderWithQuery } = renderWithQuery(
      <DetailModal
        open
        onClose={() => {}}
        kind="Movie"
        title="Dune"
        metaStrip={[]}
        meta={[]}
        inLibrary
        canRemove
        onRemove={() => {}}
        unavailableNote="Awaiting download"
        requestStatus={<RequestStatus app="radarr" itemId={88} open />}
      />,
    )

    expect(screen.getByText('Awaiting download')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Remove from library' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Close detail view' })).toBeInTheDocument()
    expect(await screen.findByText('Request sent')).toBeInTheDocument()
    expect(byItem).toHaveBeenCalledTimes(1)

    // Once playable, DetailModal suppresses requestStatus even if passed.
    rerenderWithQuery(
      <DetailModal
        open
        onClose={() => {}}
        kind="Movie"
        title="Dune"
        metaStrip={[]}
        meta={[]}
        inLibrary
        canRemove
        onRemove={() => {}}
        onPlayDirect={() => {}}
        requestStatus={<RequestStatus app="radarr" itemId={88} open />}
      />,
    )

    expect(screen.getByRole('button', { name: 'Play Direct here' })).toBeInTheDocument()
    expect(screen.queryByText('Request sent')).not.toBeInTheDocument()
  })
})
