// @vitest-environment jsdom
import { cleanup, render, screen } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

type QueueRecord = {
  title?: string
  statusMessages?: { messages: string[] }[]
  added?: string
  id: number
  trackedDownloadState?: string
  status?: string
}

const h = vi.hoisted(() => ({
  clearStuckSonarr: vi.fn(async () => ({ removed: 0 })),
  clearStuckRadarr: vi.fn(async () => ({ removed: 0 })),
  sonarrRecords: [] as QueueRecord[],
  radarrRecords: [] as QueueRecord[],
  admin: true,
}))

vi.mock('../../lib/api/sab', () => ({
  sab: {
    queue: vi.fn(),
    pauseItem: vi.fn(),
    resumeItem: vi.fn(),
    deleteItem: vi.fn(),
  },
}))
vi.mock('../../lib/api/sonarr', () => ({ sonarr: { clearStuck: h.clearStuckSonarr } }))
vi.mock('../../lib/api/radarr', () => ({ radarr: { clearStuck: h.clearStuckRadarr } }))
vi.mock('../../lib/hooks/useDownloadQueue', () => ({
  useDownloadQueue: () => ({
    isPending: false,
    error: null,
    data: {
      queue: {
        slots: [],
        speed: '0',
        size: '0',
        sizeleft: '0',
        paused: false,
        diskspace1: '100',
      },
    },
  }),
  useSonarrQueue: () => ({ dataUpdatedAt: Date.parse("2026-06-01"), data: { records: h.sonarrRecords } }),
  useRadarrQueue: () => ({ data: { records: h.radarrRecords } }),
}))
vi.mock('../../lib/hooks/useSonarrLibrary', () => ({ useSonarrLibrary: () => ({ data: [] }) }))
vi.mock('../../lib/hooks/useRecentlyAdded', () => ({ useRecentlyAdded: () => [] }))
vi.mock('../downloads/GrabActivityPanel', () => ({ GrabActivityPanel: () => null }))
vi.mock('../downloads/UsageDashboard', () => ({ UsageDashboard: () => null }))
vi.mock('../../lib/auth', () => ({ useAuth: () => ({ isAdmin: h.admin }) }))
vi.mock('../confirm/useConfirm', () => ({ useConfirm: () => vi.fn() }))

import { DownloadsTab } from './DownloadsTab'

function mount() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <DownloadsTab />
    </QueryClientProvider>,
  )
}

function setQueues(sonarr: QueueRecord[], radarr: QueueRecord[]) {
  h.sonarrRecords.splice(0, h.sonarrRecords.length, ...sonarr)
  h.radarrRecords.splice(0, h.radarrRecords.length, ...radarr)
}

beforeEach(() => {
  h.clearStuckSonarr.mockClear()
  h.clearStuckRadarr.mockClear()
  h.admin = true
  setQueues([], [])
})
afterEach(cleanup)

describe('Import review', () => {
  it('leaves normal pending imports alone', () => {
    setQueues([{ id: 1, trackedDownloadState: 'importPending' }], [])
    mount()
    expect(screen.queryByText(/Import review/)).toBeNull()
  })

  it('surfaces an overdue pending import', () => {
    setQueues([{ id: 2, trackedDownloadState: 'importPending', added: '2026-05-01' }], [])
    mount()
    expect(screen.getByText(/Check delayed import/)).toBeTruthy()
  })

  it('groups blocked files without a destructive retry', () => {
    const blocked = { id: 1, trackedDownloadState: 'importBlocked', status: 'completed' }
    setQueues([{ ...blocked, title: 'Show', statusMessages: [{ messages: ['matched to series by ID'] }] }],
              [{ ...blocked, title: 'Film' }])
    mount()
    expect(screen.getByText('Import review (2)').closest('details')?.open).toBe(false)
    expect(screen.getByText(/Sonarr · Check episode numbering/)).toBeTruthy()
    expect(screen.getByText(/Radarr · Check the file/)).toBeTruthy()
    expect(screen.queryByText('Clear blocked')).toBeNull()
    expect(h.clearStuckSonarr).not.toHaveBeenCalled()
    expect(h.clearStuckRadarr).not.toHaveBeenCalled()
  })

  it('keeps review details private to admins', () => {
    h.admin = false
    setQueues([], [{ id: 2, trackedDownloadState: 'importBlocked', title: 'Private' }])
    mount()
    expect(screen.queryByText('Private')).toBeNull()
  })
})
