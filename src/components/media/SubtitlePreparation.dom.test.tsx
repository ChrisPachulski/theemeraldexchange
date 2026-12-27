// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { StrictMode, type ReactElement } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { buildSubtitleEnvConfig } from '../../lib/subtitlePreparation'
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
})

describe('SubtitlePreparation coverage and isolation', () => {
  it('fetches with credentials on open, shows loading, and renders aggregate counts only', async () => {
    let resolveFetch!: (value: Response) => void
    const fetchMock = vi.fn(
      () => new Promise<Response>((resolve) => { resolveFetch = resolve }),
    )
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<PlaybackSettings />)
    fireEvent.click(screen.getByText('Subtitle preparation'))

    expect(screen.getByRole('status')).toHaveTextContent('Checking library subtitle status...')
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringMatching(/\/api\/media\/subtitles\/coverage$/),
      expect.objectContaining({ credentials: 'include', signal: expect.any(AbortSignal) }),
    )

    resolveFetch(new Response(JSON.stringify(SAMPLE_COVERAGE), { status: 200 }))
    expect(await screen.findByText('Library files')).toBeInTheDocument()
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
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(new Response('down', { status: 503 }))
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ files: 0, image_only: 0, prepared: 0, with_full_track: 0, failed: 0 }), { status: 200 }),
      )
    vi.stubGlobal('fetch', fetchMock)

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))

    expect(await screen.findByRole('alert')).toHaveTextContent('Subtitle status is unavailable right now.')
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }))

    expect(await screen.findByText('No movies or episodes are indexed in the library yet.')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Retry' })).not.toBeInTheDocument()
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })

  it('aborts and drops stale data on account switch', async () => {
    let resolveFirst!: (value: Response) => void
    let firstSignal: AbortSignal | undefined
    const fetchMock = vi.fn((...args: [string | URL | Request, RequestInit?]) => {
      if (!firstSignal) {
        firstSignal = args[1]?.signal ?? undefined
        return new Promise<Response>((resolve) => { resolveFirst = resolve })
      }
      return Promise.resolve(
        new Response(JSON.stringify({ files: 5, image_only: 1, prepared: 2, with_full_track: 2, failed: 0 }), { status: 200 }),
      )
    })
    vi.stubGlobal('fetch', fetchMock)

    const { rerenderWithQuery } = renderWithQuery(<PlaybackSettings />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    expect(fetchMock).toHaveBeenCalledTimes(1)

    mocks.auth = {
      user: { sub: 'plex:2002', username: 'Admin Two', role: 'admin' },
      role: 'admin',
      effectiveRole: 'admin',
      isAdmin: true,
    }
    rerenderWithQuery(<PlaybackSettings />)

    expect(firstSignal?.aborted).toBe(true)
    resolveFirst(new Response(JSON.stringify(SAMPLE_COVERAGE), { status: 200 }))
    expect(screen.queryByText('42')).not.toBeInTheDocument()
    expect(fetchMock).toHaveBeenCalledTimes(1)

    fireEvent.click(screen.getByText('Subtitle preparation'))
    expect(await screen.findByText('5')).toBeInTheDocument()
    expect(screen.queryByText('42')).not.toBeInTheDocument()
  })
})

describe('SubtitlePreparation .env builder and clipboard', () => {
  it('validates cross-midnight windows and rejects equal or unsafe values', () => {
    expect(
      buildSubtitleEnvConfig({ startTime: '23:30', endTime: '06:00', ocrThreads: 2, cacheMaxMb: 8192 }),
    ).toEqual({
      ok: true,
      crossesMidnight: true,
      lines: 'MEDIA_SUBTITLE_WINDOW=23:30-06:00\nTRANSCODER_OCR_THREADS=2\nTRANSCODER_SUBCACHE_MAX_MB=8192',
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

  it('builds cross-midnight .env lines, guards equal times, and handles clipboard success and denial', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(SAMPLE_COVERAGE), { status: 200 })))
    const writeText = vi.fn().mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error('denied'))
    setClipboard({ writeText })

    renderWithQuery(<SubtitlePreparation accountScope="plex:1001" />)
    fireEvent.click(screen.getByText('Subtitle preparation'))
    await screen.findByText('Library files')

    const snippet = screen.getByLabelText('Suggested .env lines') as HTMLTextAreaElement
    const copyButton = screen.getByRole('button', { name: 'Copy .env lines' })
    expect(snippet).toHaveAttribute('readonly')
    expect(snippet.value).not.toContain('TRANSCODER_PLAY_OCR_MBPS')

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '02:00' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '02:00' } })
    expect(screen.getByRole('alert')).toHaveTextContent('Start and end times must be different.')
    expect(copyButton).toBeDisabled()
    expect(snippet.value).toBe('')

    fireEvent.change(screen.getByLabelText('Start time'), { target: { value: '23:30' } })
    fireEvent.change(screen.getByLabelText('End time'), { target: { value: '06:00' } })
    fireEvent.change(screen.getByLabelText('OCR workers'), { target: { value: '2' } })
    fireEvent.change(screen.getByLabelText('Subtitle cache limit'), { target: { value: '8192' } })

    const expected = 'MEDIA_SUBTITLE_WINDOW=23:30-06:00\nTRANSCODER_OCR_THREADS=2\nTRANSCODER_SUBCACHE_MAX_MB=8192'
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
