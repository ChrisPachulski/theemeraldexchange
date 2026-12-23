// @vitest-environment jsdom
//
// The Recordings screen and the antenna setup, mounted over a stubbed fetch:
// who sees which controls, and what the screens say when things go wrong.
import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactElement } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ConfirmProvider } from '../confirm/ConfirmProvider'
import { AntennaSettings } from './AntennaSettings'
import { RecordingsPanel } from './RecordingsPanel'
import { SeriesRules } from './SeriesRules'

const auth = vi.hoisted(() => ({ isAdmin: true }))
vi.mock('../../lib/auth', () => ({ useAuth: () => auth }))

const at = (h: number) => new Date(Date.now() + h * 3_600_000).toISOString()
const rec = (id: string, over: object = {}) => ({
  id, title: id, channel_stream_id: 1, channel_name: 'KEX', start_utc: at(1), stop_utc: at(2), status: 'scheduled', file_path: null, error: null, ...over,
})
const RULE = {
  id: 'r1', title: 'Harbor Lights', series_id: null, channel_stream_id: 1, channel_name: 'KEX', any_channel: false, new_only: true,
  keep_last: null, priority: 0, pad_start_secs: 60, pad_stop_secs: 180, enabled: true, scheduled: 1, recorded: 2,
}

let routes: Record<string, unknown>
const fetchMock = vi.fn(async (url: string, init: RequestInit = {}) => {
  const key = `${init.method ?? 'GET'} ${new URL(url).pathname}`
  const body = routes[key]
  return new Response(JSON.stringify(body ?? { error: 'nope' }), { status: body ? 200 : 500 })
})

function mount(ui: ReactElement) {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={qc}><ConfirmProvider>{ui}</ConfirmProvider></QueryClientProvider>)
}

beforeEach(() => {
  auth.isAdmin = true
  routes = { 'GET /api/dvr/rules': { rules: [RULE] } }
  fetchMock.mockClear()
  vi.stubGlobal('fetch', fetchMock)
  HTMLDialogElement.prototype.showModal ??= function () { this.open = true }
  HTMLDialogElement.prototype.close ??= function () { this.open = false }
})
afterEach(cleanup)

const conflict = { lost_to: 'Game', lost_to_title: 'Game', reason: 'no_tuner' }
const panel = () => mount(<RecordingsPanel onClose={vi.fn()} onPlay={vi.fn()} />)

describe('RecordingsPanel', () => {
  it('shows conflicts before the schedule, with controls for admins only', async () => {
    routes['GET /api/dvr/recordings'] = { recordings: [rec('Garden', { conflict }), rec('Game')] }
    panel()
    const card = await screen.findByRole('article', { name: 'Garden' })
    expect(card).toHaveTextContent('because the only tuner is in use')
    expect(card.compareDocumentPosition(screen.getAllByText('Game')[0]) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(within(card).getAllByRole('button')).toHaveLength(2)
    cleanup()
    auth.isAdmin = false
    panel()
    expect(within(await screen.findByRole('article', { name: 'Garden' })).queryAllByRole('button')).toEqual([])
  })

  it('opens on finished recordings when nothing is scheduled', async () => {
    routes['GET /api/dvr/recordings'] = {
      recordings: [rec('Marathon', { status: 'completed', file_path: '/x', partial: true, gap_secs: 60, gaps: [] })],
    }
    panel()
    expect(await screen.findByText('1 minute is missing.')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: /Marathon/ }))
    expect(screen.getByRole('button', { name: 'Play' })).toBeEnabled()
    expect(screen.queryByRole('combobox', { name: 'Priority' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: /All recordings/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Upcoming' }))
    expect(screen.getByText(/Nothing is scheduled/)).toBeInTheDocument()
  })

  it('a refused priority change says why', async () => {
    routes['GET /api/dvr/recordings'] = { recordings: [rec('News', { priority: 3 })] }
    panel()
    fireEvent.click(await screen.findByRole('button', { name: /News/ }))
    const priority = screen.getByRole('combobox', { name: 'Priority' })
    expect(priority).toHaveDisplayValue('Custom (3)')
    fireEvent.change(priority, { target: { value: '10' } })
    expect(await screen.findByRole('alert')).toHaveTextContent('Couldn’t save the change.')
  })
})

describe('SeriesRules', () => {
  it('members read the rules without controls', async () => {
    auth.isAdmin = false
    mount(<SeriesRules />)
    expect(await screen.findByText('1 scheduled · 2 recorded')).toBeInTheDocument()
    expect(screen.queryAllByRole('button')).toEqual([])
  })

  it('a failed preview does not block saving', async () => {
    mount(<SeriesRules />)
    fireEvent.click(await screen.findByRole('button', { name: 'Edit' }))
    expect(await screen.findByText(/You can still save/)).toBeInTheDocument()
    routes['PATCH /api/dvr/rules/r1'] = { rule: RULE }
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await vi.waitFor(() => expect(screen.queryByRole('button', { name: 'Save' })).toBeNull())
    expect(screen.getByRole('button', { name: 'Edit' })).toHaveFocus()
  })
})

describe('AntennaSettings', () => {
  it('says when the server does not search by itself, and when a tuner is off', async () => {
    routes['GET /api/iptv/tuners'] = { devices: [], discover: false }
    routes['POST /api/iptv/tuners/discover'] = { devices: [], discover: false, found: [] }
    mount(<AntennaSettings onClose={vi.fn()} />)
    fireEvent.click(await screen.findByRole('button', { name: 'Find tuners' }))
    expect(await screen.findByText(/Add the tuner by its address/)).toBeInTheDocument()
    cleanup()
    routes['GET /api/iptv/tuners'] = {
      discover: true,
      devices: [{ deviceId: 'D', name: null, model: null, tunerCount: 1, channels: 0, enabledChannels: 0, skippedProtected: 1, online: false, tuners: [] }],
    }
    routes['GET /api/iptv/tuners/D/lineup'] = { channels: [], skippedProtected: 1 }
    mount(<AntennaSettings onClose={vi.fn()} />)
    expect(await screen.findByText(/Not answering right now/)).toBeInTheDocument()
    expect(await screen.findByText(/No channels yet/)).toBeInTheDocument()
    expect(screen.getByText('1 channel was left out because it is encrypted and cannot be played.')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Scan for channels' })).toBeDisabled()
  })
})
