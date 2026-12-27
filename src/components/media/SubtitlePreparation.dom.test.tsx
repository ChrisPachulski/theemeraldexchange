// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { StrictMode, type ReactElement } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { buildSubtitleEnvConfig, parseSubtitleSchedule, type SubtitleSchedule } from '../../lib/subtitlePreparation'
import { PlaybackSettings, PlaybackSettingsFields } from './PlaybackSettings'
import { SubtitlePreparation } from './SubtitlePreparation'

type MockUser = { sub?: string; username: string; role: 'admin' | 'user' } | null

const mocks = vi.hoisted(() => ({
  auth: {
    user: { sub: 'plex:1001', username: 'Admin', role: 'admin' } as MockUser,
    role: 'admin' as 'admin' | 'user',
    effectiveRole: 'admin' as 'admin' | 'user',
    isAdmin: true,
  },
  limits: { mediaEnabled: true as boolean | undefined },
}))

vi.mock('../../lib/auth', () => ({ useAuth: () => mocks.auth }))
vi.mock('../../lib/hooks/useLimits', () => ({ useLimits: () => ({ data: mocks.limits }) }))

const originalClipboard = Object.getOwnPropertyDescriptor(navigator, 'clipboard')
const SAMPLE_COVERAGE = {
  files: 42,
  text_track: 20,
  image_only: 9,
  no_track: 13,
  prepared: 30,
  with_full_track: 24,
  awaiting_generation: 3,
  failed: 3,
  offered_by_source: { embedded: 17, ocr: 7 },
  files_by_language: { eng: 24 },
  tracks_by_sync: { verified: 21, shifted: 3 },
  offset_ms_median: 15,
  offset_ms_worst: 210,
}

const DEFAULT_SCHEDULE: SubtitleSchedule = {
  mode: 'inherit',
  window: null,
  timezone: 'UTC+00:00',
  available: true,
}

function urlOf(input: string | URL | Request): string {
  if (typeof input === 'string') return input
  if (input instanceof URL) return input.toString()
  return input.url
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

function renderWithQuery(ui: ReactElement) {
  const view = render(<StrictMode>{ui}</StrictMode>)
  return {
    ...view,
    rerenderWithQuery: (next: ReactElement) => view.rerender(<StrictMode>{next}</StrictMode>),
  }
}

function setClipboard(value: unknown) {
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value })
}

beforeEach(() => {
  mocks.auth = {
    user: { sub: 'plex:1001', username: 'Admin', role: 'admin' },
    role: 'admin',
    effectiveRole: 'admin',
    isAdmin: true,
  }
  mocks.limits = { mediaEnabled: true }
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  vi.clearAllMocks()
  Object.defineProperty(
    navigator,
    'clipboard',
    originalClipboard ?? { configurable: true, value: undefined },
  )
})

describe('PlaybackSettings admin gate', () => {
  it('fails closed with zero requests for non-admin, View As, missing user.sub, and media off', () => {
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)

    const cases = [
      {
        auth: { user: { sub: 'plex:2', username: 'Guest', role: 'user' as const }, role: 'user' as const, effectiveRole: 'user' as const, isAdmin: false },
        limits: { mediaEnabled: true },
      },
      {
        auth: { user: { sub: 'plex:1', username: 'Admin', role: 'admin' as const }, role: 'admin' as const, effectiveRole: 'user' as const, isAdmin: false },
        limits: { mediaEnabled: true },
      },
      {
        auth: { user: { username: 'Admin', role: 'admin' as const }, role: 'admin' as const, effectiveRole: 'admin' as const, isAdmin: true },
        limits: { mediaEnabled: true },
      },
      {
        auth: { user: { sub: 'plex:1', username: 'Admin', role: 'admin' as const }, role: 'admin' as const, effectiveRole: 'admin' as const, isAdmin: true },
        limits: { mediaEnabled: false },
      },
      {
        auth: { user: { sub: 'plex:1', username: 'Admin', role: 'admin' as const }, role: 'admin' as const, effectiveRole: 'admin' as const, isAdmin: true },
        limits: { mediaEnabled: undefined },
      },
    ]

    const { rerenderWithQuery } = renderWithQuery(<PlaybackSettings />)
    for (const c of cases) {
      mocks.auth = c.auth
      mocks.limits = c.limits
      rerenderWithQuery(<PlaybackSettings />)
      expect(screen.queryByText('Subtitle preparation')).not.toBeInTheDocument()
    }
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('keeps PlaybackSettingsFields player-only and makes zero requests while closed', () => {
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)

    render(<PlaybackSettingsFields />)
    expect(screen.queryByText('Subtitle preparation')).not.toBeInTheDocument()
    cleanup()

    renderWithQuery(<PlaybackSettings />)
    expect(screen.getByText('Subtitle preparation')).toBeInTheDocument()
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('offers Wait for picture subtitles only to signed-in media users, isolates by user sub, and makes zero requests', () => {
    localStorage.clear()
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)

    render(<PlaybackSettingsFields />)
    expect(screen.queryByLabelText('Wait for picture subtitles')).not.toBeInTheDocument()
    cleanup()

    mocks.auth = {
      user: { sub: 'plex:2001', username: 'Member', role: 'user' },
      role: 'user',
      effectiveRole: 'user',
      isAdmin: false,
    }
    const { rerenderWithQuery } = renderWithQuery(<PlaybackSettings />)
    const box = screen.getByLabelText('Wait for picture subtitles') as HTMLInputElement
    expect(box).not.toBeChecked()
    expect(box).toHaveAccessibleDescription(/whole file and take a few minutes/i)
    expect(screen.queryByText('Subtitle preparation')).not.toBeInTheDocument()

    fireEvent.click(box)
    expect(box).toBeChecked()

    // Switching signed-in user must not inherit the prior user's consent.
    mocks.auth = {
      user: { sub: 'plex:2002', username: 'Other', role: 'user' },
      role: 'user',
      effectiveRole: 'user',
      isAdmin: false,
    }
    rerenderWithQuery(<PlaybackSettings />)
    expect(screen.getByLabelText('Wait for picture subtitles')).not.toBeChecked()

    // Returning to the first user keeps their choice on this device.
    mocks.auth = {
      user: { sub: 'plex:2001', username: 'Member', role: 'user' },
      role: 'user',
      effectiveRole: 'user',
      isAdmin: false,
    }
    rerenderWithQuery(<PlaybackSettings />)
    expect(screen.getByLabelText('Wait for picture subtitles')).toBeChecked()

    // Missing sub, signed out, or media disabled hides the option.
    for (const next of [
      { auth: { user: null, role: 'user' as const, effectiveRole: 'user' as const, isAdmin: false }, limits: { mediaEnabled: true } },
      { auth: { user: { username: 'NoSub', role: 'user' as const }, role: 'user' as const, effectiveRole: 'user' as const, isAdmin: false }, limits: { mediaEnabled: true } },
      { auth: { user: { sub: 'plex:2001', username: 'Member', role: 'user' as const }, role: 'user' as const, effectiveRole: 'user' as const, isAdmin: false }, limits: { mediaEnabled: false } },
    ]) {
      mocks.auth = next.auth
      mocks.limits = next.limits
      rerenderWithQuery(<PlaybackSettings />)
      expect(screen.queryByLabelText('Wait for picture subtitles')).not.toBeInTheDocument()
    }
    expect(fetchMock).not.toHaveBeenCalled()
    localStorage.clear()
  })
})

describe('SubtitlePreparation coverage, schedule and isolation', () => {
  it('fetches coverage and schedule with credentials on open, shows loading, and renders confirmed state and counts only', async () => {
    let resolveCoverage!: (value: Response) => void
    let resolveSchedule!: (value: Response) => void
    const fetchMock = vi.fn((input: string | URL | Request) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) {
        return new Promise<Response>((resolve) => { resolveCoverage = resolve })
      }
      if (url.endsWith('/api/media/subtitles/schedule')) {
        return new Promise<Response>((resolve) => { resolveSchedule = resolve })
      }
      throw new Error(`unexpected fetch ${url}`)
    })
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<PlaybackSettings />)
    fireEvent.click(screen.getByText('Subtitle preparation'))

    expect(screen.getByText('Loading subtitle schedule...')).toBeInTheDocument()
    expect(screen.getByText('Checking library subtitle status...')).toBeInTheDocument()
    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringMatching(/\/api\/media\/subtitles\/coverage$/),
      expect.objectContaining({ credentials: 'include', signal: expect.any(AbortSignal) }),
    )
    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringMatching(/\/api\/media\/subtitles\/schedule$/),
      expect.objectContaining({ credentials: 'include', signal: expect.any(AbortSignal) }),
    )

    resolveCoverage(jsonResponse(SAMPLE_COVERAGE))
    resolveSchedule(jsonResponse({
      mode: 'window',
      window: '23:17-06:01',
      timezone: 'UTC+00:00',
      available: true,
    }))

    expect(await screen.findByText('Library files')).toBeInTheDocument()
    expect(await screen.findByText('23:17-06:01 (custom)')).toBeInTheDocument()
    expect(screen.getByText('Server clock').nextElementSibling).toHaveTextContent('UTC+00:00')
    expect(screen.getByLabelText('Start time')).toHaveValue('23:17')
    expect(screen.getByLabelText('End time')).toHaveValue('06:01')

    for (const [label, count] of [
      ['Library files', '42'],
      ['Picture-only tracks', '9'],
      ['Checked', '30'],
      ['Full subtitles ready', '24'],
      ['Failed', '3'],
    ]) {
      expect(screen.getByText(label).nextElementSibling).toHaveTextContent(count)
    }
    expect(screen.getByText(/current preparation record, including files without a full track or with errors/i)).toBeInTheDocument()
    expect(screen.queryByText(/offered_by_source|offset_ms_worst|210/)).not.toBeInTheDocument()
  })

  it('distinguishes empty library from error and recovers on Retry', async () => {
    let coverageCalls = 0
    const fetchMock = vi.fn((input: string | URL | Request) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) {
        coverageCalls += 1
        return Promise.resolve(
          coverageCalls === 1
            ? new Response('down', { status: 503 })
            : jsonResponse({ files: 0, image_only: 0, prepared: 0, with_full_track: 0, failed: 0 }),
        )
      }
      return Promise.resolve(jsonResponse(DEFAULT_SCHEDULE))
    })
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))

    expect(await screen.findByRole('alert')).toHaveTextContent('Subtitle status is unavailable right now.')
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }))

    expect(await screen.findByText('No movies or episodes are indexed in the library yet.')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Retry' })).not.toBeInTheDocument()
    expect(coverageCalls).toBe(2)
  })

  it('aborts pending GETs and PUTs and drops stale data on account switch', async () => {
    let resolveCoverage!: (value: Response) => void
    let resolveSchedule!: (value: Response) => void
    let coverageSignal: AbortSignal | undefined
    let scheduleSignal: AbortSignal | undefined
    const fetchMock = vi.fn((input: string | URL | Request, init?: RequestInit) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) {
        if (!coverageSignal) {
          coverageSignal = init?.signal ?? undefined
          return new Promise<Response>((resolve) => { resolveCoverage = resolve })
        }
        return Promise.resolve(jsonResponse({ files: 5, image_only: 1, prepared: 2, with_full_track: 2, failed: 0 }))
      }
      if (!scheduleSignal) {
        scheduleSignal = init?.signal ?? undefined
        return new Promise<Response>((resolve) => { resolveSchedule = resolve })
      }
      return Promise.resolve(jsonResponse({ mode: 'off', window: null, timezone: 'UTC+00:00', available: true }))
    })
    vi.stubGlobal('fetch', fetchMock)

    const { rerenderWithQuery } = renderWithQuery(<PlaybackSettings />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    expect(fetchMock).toHaveBeenCalledTimes(2)

    mocks.auth = {
      user: { sub: 'plex:2002', username: 'Admin Two', role: 'admin' },
      role: 'admin',
      effectiveRole: 'admin',
      isAdmin: true,
    }
    rerenderWithQuery(<PlaybackSettings />)

    expect(coverageSignal?.aborted).toBe(true)
    expect(scheduleSignal?.aborted).toBe(true)
    resolveCoverage(jsonResponse(SAMPLE_COVERAGE))
    resolveSchedule(jsonResponse({ mode: 'window', window: '23:17-06:01', timezone: 'UTC+00:00', available: true }))
    expect(screen.queryByText('42')).not.toBeInTheDocument()
    expect(screen.queryByText('23:17-06:01 (custom)')).not.toBeInTheDocument()
    expect(fetchMock).toHaveBeenCalledTimes(2)

    fireEvent.click(screen.getByText('Subtitle preparation'))
    expect(await screen.findByText('5')).toBeInTheDocument()
    expect(await screen.findByText('Disabled')).toBeInTheDocument()
    expect(screen.queryByText('42')).not.toBeInTheDocument()
  })

  it('aborts an in-flight schedule PUT on account switch', async () => {
    let putSignal: AbortSignal | undefined
    let resolvePut!: (value: Response) => void
    const fetchMock = vi.fn((input: string | URL | Request, init?: RequestInit) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) return Promise.resolve(jsonResponse(SAMPLE_COVERAGE))
      if (init?.method === 'PUT') {
        putSignal = init.signal ?? undefined
        return new Promise<Response>((resolve) => { resolvePut = resolve })
      }
      return Promise.resolve(jsonResponse(DEFAULT_SCHEDULE))
    })
    vi.stubGlobal('fetch', fetchMock)

    const { rerenderWithQuery } = renderWithQuery(<PlaybackSettings />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    await screen.findByRole('button', { name: 'Save' })

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '23:17' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '06:01' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(putSignal?.aborted).toBe(false)

    mocks.auth = {
      user: { sub: 'plex:2002', username: 'Admin Two', role: 'admin' },
      role: 'admin',
      effectiveRole: 'admin',
      isAdmin: true,
    }
    rerenderWithQuery(<PlaybackSettings />)

    expect(putSignal?.aborted).toBe(true)
    resolvePut(jsonResponse({ mode: 'window', window: '23:17-06:01', timezone: 'UTC+00:00', available: true }))
    expect(screen.queryByText(/Saved custom window/)).not.toBeInTheDocument()
  })
})

describe('SubtitlePreparation live schedule', () => {
  it('saves minute-precision overnight window, disables, and resets to server default with exact PUT payloads', async () => {
    const putBodies: unknown[] = []
    let currentSchedule: SubtitleSchedule = {
      mode: 'inherit',
      window: null,
      timezone: 'America/Los_Angeles',
      available: true,
    }

    const fetchMock = vi.fn((input: string | URL | Request, init?: RequestInit) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) {
        return Promise.resolve(jsonResponse(SAMPLE_COVERAGE))
      }
      if (init?.method === 'PUT') {
        const parsed = JSON.parse(String(init.body)) as Record<string, unknown>
        putBodies.push(parsed)
        if (parsed.mode === 'window') {
          currentSchedule = { mode: 'window', window: String(parsed.window), timezone: 'America/Los_Angeles', available: true }
        } else if (parsed.mode === 'off') {
          currentSchedule = { mode: 'off', window: null, timezone: 'America/Los_Angeles', available: true }
        } else {
          currentSchedule = { mode: 'inherit', window: '01:30-05:45', timezone: 'America/Los_Angeles', available: true }
        }
        return Promise.resolve(jsonResponse(currentSchedule))
      }
      return Promise.resolve(jsonResponse(currentSchedule))
    })
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))

    expect(await screen.findByText('Disabled (server default)')).toBeInTheDocument()
    expect(screen.getByText('Server clock').nextElementSibling).toHaveTextContent('America/Los_Angeles')

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '23:17' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '06:01' } })

    // Server-confirmed state stays separate from unsaved draft until PUT succeeds.
    expect(screen.getByText('Active schedule').nextElementSibling).toHaveTextContent('Disabled (server default)')
    expect(screen.getByText(/Unsaved draft\./)).toBeInTheDocument()
    expect(screen.getByText(/Runs overnight across midnight on the server clock \(America\/Los_Angeles\)/)).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(await screen.findByText('23:17-06:01 (custom)')).toBeInTheDocument()
    expect(screen.getByText('Saved custom window 23:17-06:01 (America/Los_Angeles).')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Disable' }))
    expect(await screen.findByText('Disabled')).toBeInTheDocument()
    expect(screen.getByText('Background subtitle preparation disabled.')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Use server default' }))
    expect(await screen.findByText('01:30-05:45 (server default)')).toBeInTheDocument()
    expect(screen.getByLabelText('Start time')).toHaveValue('01:30')
    expect(screen.getByLabelText('End time')).toHaveValue('05:45')

    expect(putBodies).toEqual([
      { mode: 'window', window: '23:17-06:01' },
      { mode: 'off' },
      { mode: 'inherit' },
    ])
  })

  it('rejects malformed remote schedule payloads and blocks saving until valid state loads', async () => {
    for (const bad of [
      null,
      [],
      { mode: 'window', window: null, timezone: 'UTC+00:00', available: true },
      { mode: 'off', window: '01:00-07:00', timezone: 'UTC+00:00', available: true },
      { mode: 'window', window: '02:00-02:00', timezone: 'UTC+00:00', available: true },
      { mode: 'window', window: '25:00-06:00', timezone: 'UTC+00:00', available: true },
      { mode: 'bogus', window: null, timezone: 'UTC+00:00', available: true },
      { mode: 'inherit', window: null, timezone: '   ', available: true },
      { mode: 'inherit', window: null, timezone: 'UTC+00:00', available: 'yes' },
    ]) {
      expect(parseSubtitleSchedule(bad)).toBeNull()
    }

    let scheduleCalls = 0
    const fetchMock = vi.fn((input: string | URL | Request) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) return Promise.resolve(jsonResponse(SAMPLE_COVERAGE))
      scheduleCalls += 1
      if (scheduleCalls === 1) {
        return Promise.resolve(jsonResponse({ mode: 'window', window: null, timezone: 'UTC+00:00', available: true }))
      }
      return Promise.resolve(jsonResponse(DEFAULT_SCHEDULE))
    })
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))

    expect(await screen.findByRole('alert')).toHaveTextContent('Server returned an invalid subtitle schedule.')
    expect(screen.queryByRole('button', { name: 'Save' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Disable' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Use server default' })).not.toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Retry schedule' }))
    expect(await screen.findByRole('button', { name: 'Save' })).toBeEnabled()
    expect(scheduleCalls).toBe(2)
  })

  it('disables live schedule mutations when transcoder scheduling is unavailable', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn((input: string | URL | Request) =>
        Promise.resolve(
          urlOf(input).endsWith('/coverage')
            ? jsonResponse(SAMPLE_COVERAGE)
            : jsonResponse({ mode: 'inherit', window: null, timezone: 'UTC+00:00', available: false }),
        ),
      ),
    )

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))

    expect(await screen.findByText('Live scheduling is not configured on the transcoder.')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Disable' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Use server default' })).toBeDisabled()
  })

  it('prevents racing saves, keeps confirmed state and draft on failed PUT, and retries cleanly', async () => {
    let putCalls = 0
    let resolveFirstPut!: (value: Response) => void
    const fetchMock = vi.fn((input: string | URL | Request, init?: RequestInit) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) return Promise.resolve(jsonResponse(SAMPLE_COVERAGE))
      if (init?.method === 'PUT') {
        putCalls += 1
        if (putCalls === 1) {
          return new Promise<Response>((resolve) => { resolveFirstPut = resolve })
        }
        return Promise.resolve(jsonResponse({
          mode: 'window',
          window: '22:45-05:15',
          timezone: 'UTC+00:00',
          available: true,
        }))
      }
      return Promise.resolve(jsonResponse({
        mode: 'inherit',
        window: '01:00-07:00',
        timezone: 'UTC+00:00',
        available: true,
      }))
    })
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    expect(await screen.findByText('01:00-07:00 (server default)')).toBeInTheDocument()

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '22:45' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '05:15' } })

    const saveButton = screen.getByRole('button', { name: 'Save' })
    const disableButton = screen.getByRole('button', { name: 'Disable' })
    const defaultButton = screen.getByRole('button', { name: 'Use server default' })

    fireEvent.click(saveButton)
    expect(saveButton).toBeDisabled()
    expect(disableButton).toBeDisabled()
    expect(defaultButton).toBeDisabled()
    fireEvent.click(saveButton)
    fireEvent.click(disableButton)
    expect(putCalls).toBe(1)

    resolveFirstPut(jsonResponse({ error: 'failed' }, 500))
    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('Could not save the subtitle schedule right now.')
    expect(screen.getByText('Active schedule').nextElementSibling).toHaveTextContent('01:00-07:00 (server default)')
    expect(screen.getByLabelText('Start time')).toHaveValue('22:45')
    expect(screen.getByLabelText('End time')).toHaveValue('05:15')

    fireEvent.click(within(alert).getByRole('button', { name: 'Retry save' }))
    expect(await screen.findByText('22:45-05:15 (custom)')).toBeInTheDocument()
    expect(putCalls).toBe(2)
  })

  it('rejects a valid-looking PUT response with wrong mode or different window instead of showing false success', async () => {
    let putCalls = 0
    vi.stubGlobal(
      'fetch',
      vi.fn((input: string | URL | Request, init?: RequestInit) => {
        const url = urlOf(input)
        if (url.endsWith('/api/media/subtitles/coverage')) return Promise.resolve(jsonResponse(SAMPLE_COVERAGE))
        if (init?.method === 'PUT') {
          putCalls += 1
          return Promise.resolve(
            jsonResponse(
              putCalls === 1
                ? { mode: 'window', window: '01:00-07:00', timezone: 'UTC+00:00', available: true }
                : { mode: 'off', window: null, timezone: 'UTC+00:00', available: true },
            ),
          )
        }
        return Promise.resolve(jsonResponse(DEFAULT_SCHEDULE))
      }),
    )

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    await screen.findByText('Disabled (server default)')

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '23:17' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '06:01' } })

    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('Server returned a different subtitle schedule than requested.')
    expect(screen.queryByText(/Saved custom window/)).not.toBeInTheDocument()
    expect(screen.getByText('Active schedule').nextElementSibling).toHaveTextContent('Disabled (server default)')
    expect(screen.getByLabelText('Start time')).toHaveValue('23:17')

    fireEvent.click(screen.getByRole('button', { name: 'Retry save' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('Server returned a different subtitle schedule than requested.')
    expect(screen.getByText('Active schedule').nextElementSibling).toHaveTextContent('Disabled (server default)')
    expect(putCalls).toBe(2)
  })

  it('keeps fallback .env times editable when GET schedule fails without enabling live save', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn((input: string | URL | Request) =>
        Promise.resolve(
          urlOf(input).endsWith('/coverage')
            ? jsonResponse(SAMPLE_COVERAGE)
            : new Response('not found', { status: 404 }),
        ),
      ),
    )
    const writeText = vi.fn().mockResolvedValue(undefined)
    setClipboard({ writeText })

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    await screen.findByText('Subtitle schedule is unavailable right now.')

    expect(screen.queryByRole('button', { name: 'Save' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Disable' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Use server default' })).not.toBeInTheDocument()

    fireEvent.click(screen.getByText('Advanced startup settings (.env)'))
    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '23:17' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '06:01' } })

    const expected = 'MEDIA_SUBTITLE_WINDOW=23:17-06:01\nTRANSCODER_OCR_THREADS=1\nTRANSCODER_SUBCACHE_MAX_MB=4096'
    expect(screen.getByLabelText('Suggested .env lines')).toHaveValue(expected)
    fireEvent.click(screen.getByRole('button', { name: 'Copy .env lines' }))
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(expected))
    expect(screen.queryByRole('button', { name: 'Save' })).not.toBeInTheDocument()
  })

  it('reloads confirmed schedule when closed and reopened', async () => {
    let scheduleGets = 0
    let persisted: SubtitleSchedule = DEFAULT_SCHEDULE
    const fetchMock = vi.fn((input: string | URL | Request, init?: RequestInit) => {
      const url = urlOf(input)
      if (url.endsWith('/api/media/subtitles/coverage')) return Promise.resolve(jsonResponse(SAMPLE_COVERAGE))
      if (init?.method === 'PUT') {
        const body = JSON.parse(String(init.body)) as { mode: 'window'; window: string }
        persisted = { mode: 'window', window: body.window, timezone: 'UTC+00:00', available: true }
        return Promise.resolve(jsonResponse(persisted))
      }
      scheduleGets += 1
      return Promise.resolve(jsonResponse(persisted))
    })
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    const summary = screen.getByText('Subtitle preparation')
    fireEvent.click(summary)
    await screen.findByText('Disabled (server default)')

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '23:17' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '06:01' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(await screen.findByText('23:17-06:01 (custom)')).toBeInTheDocument()

    // Close and reopen: fresh GET loads persisted server schedule.
    fireEvent.click(summary)
    expect(screen.queryByText('23:17-06:01 (custom)')).not.toBeInTheDocument()

    fireEvent.click(summary)
    expect(await screen.findByText('23:17-06:01 (custom)')).toBeInTheDocument()
    expect(screen.getByLabelText('Start time')).toHaveValue('23:17')
    expect(screen.getByLabelText('End time')).toHaveValue('06:01')
    expect(scheduleGets).toBe(2)
  })
})

describe('SubtitlePreparation advanced .env builder and clipboard', () => {
  it('validates minute-precision cross-midnight windows and rejects equal or unsafe values', () => {
    expect(
      buildSubtitleEnvConfig({ startTime: '23:17', endTime: '06:01', ocrThreads: 2, cacheMaxMb: 8192 }),
    ).toEqual({
      ok: true,
      crossesMidnight: true,
      lines: 'MEDIA_SUBTITLE_WINDOW=23:17-06:01\nTRANSCODER_OCR_THREADS=2\nTRANSCODER_SUBCACHE_MAX_MB=8192',
    })
    for (const bad of [
      { startTime: '02:00', endTime: '02:00', ocrThreads: 1, cacheMaxMb: 4096 },
      { startTime: '01:00\nX=1', endTime: '07:00', ocrThreads: 1, cacheMaxMb: 4096 },
      { startTime: '01:00', endTime: '07:00', ocrThreads: 3, cacheMaxMb: 4096 },
      { startTime: '01:00', endTime: '07:00', ocrThreads: 1, cacheMaxMb: 99999 },
    ]) {
      expect(buildSubtitleEnvConfig(bad).ok).toBe(false)
    }
  })

  it('keeps workers, cache, and .env under Advanced, guards equal times, and handles clipboard success and denial', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn((input: string | URL | Request) =>
        Promise.resolve(
          urlOf(input).endsWith('/coverage')
            ? jsonResponse(SAMPLE_COVERAGE)
            : jsonResponse(DEFAULT_SCHEDULE),
        ),
      ),
    )
    const writeText = vi.fn().mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error('denied'))
    setClipboard({ writeText })

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    await screen.findByText('Library files')
    await screen.findByRole('button', { name: 'Save' })

    // Advanced resource controls stay collapsed until opened.
    expect(screen.queryByLabelText('OCR workers')).not.toBeInTheDocument()
    fireEvent.click(screen.getByText('Advanced startup settings (.env)'))

    expect(screen.getByText(/startup transcoder settings and are not changed by Save/i)).toBeInTheDocument()
    expect(screen.getByText(/schedule does not change playback settings/i)).toBeInTheDocument()
    expect(screen.queryByText(/Live first-play OCR/i)).not.toBeInTheDocument()
    const snippet = screen.getByLabelText('Suggested .env lines') as HTMLTextAreaElement
    const copyButton = screen.getByRole('button', { name: 'Copy .env lines' })
    expect(snippet).toHaveAttribute('readonly')
    expect(snippet.value).not.toContain('TRANSCODER_PLAY_OCR_MBPS')

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '02:00' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '02:00' } })
    expect(screen.getByRole('alert')).toHaveTextContent('Start and end times must be different.')
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled()
    expect(copyButton).toBeDisabled()
    expect(snippet.value).toBe('')

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '23:17' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '06:01' } })
    fireEvent.change(screen.getByLabelText('OCR workers'), { target: { value: '2' } })
    fireEvent.change(screen.getByLabelText('Subtitle cache limit'), { target: { value: '8192' } })

    const expected = 'MEDIA_SUBTITLE_WINDOW=23:17-06:01\nTRANSCODER_OCR_THREADS=2\nTRANSCODER_SUBCACHE_MAX_MB=8192'
    expect(snippet.value).toBe(expected)

    fireEvent.click(copyButton)
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(expected))
    expect(await screen.findByText('Copied .env lines to clipboard.')).toBeInTheDocument()

    fireEvent.click(copyButton)
    expect(
      await screen.findByText('Clipboard access was blocked. The lines are selected so you can copy them manually.'),
    ).toBeInTheDocument()
    expect(snippet.selectionStart).toBe(0)
    expect(snippet.selectionEnd).toBe(expected.length)
  })
})
