// @vitest-environment jsdom
//
// Linking a TV: what it shows, what it asks the server, and how it recovers
// with nobody touching the remote.
import '@testing-library/jest-dom/vitest'
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { deviceToken } from './deviceAuth'
import { TvPairing } from './TvPairing'

const world = vi.hoisted(() => ({ configured: true, packaged: false, signedOut: false, retrySession: vi.fn(), setBase: vi.fn() }))
vi.mock('../lib/auth', () => ({ useAuth: () => ({ retrySession: world.retrySession }) }))
vi.mock('./packaged', () => ({ isPackagedClient: () => world.packaged, takeSignedOutNotice: () => world.signedOut }))
vi.mock('../lib/api/base', async (original) => ({
  ...(await original<typeof import('../lib/api/base')>()),
  apiUrl: (path: string) => `https://api.example.test${path}`,
  apiBaseConfigured: () => world.configured,
  setRuntimeApiBase: world.setBase,
}))

type Answer =
  | { status?: number; body?: unknown; headers?: Record<string, string> }
  | Error
  | ((signal: AbortSignal | undefined) => Promise<Response>)

type Deferred<T> = {
  promise: Promise<T>
  resolve: (value: T) => void
  reject: (reason?: unknown) => void
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

const jsonResponse = (body: unknown, status = 200, headers?: Record<string, string>) =>
  new Response(JSON.stringify(body), { status, headers })

let starts: Answer[]
let polls: Answer[]
let calls: Array<{ path: string; body: Record<string, string>; signal: AbortSignal | undefined }>
/** Servers that exist, and the ones the setup screen looked for. */
let answering: string[]
let looked: string[]
let healthHandler: ((origin: string, signal: AbortSignal | undefined) => Promise<Response>) | null
const reload = vi.fn()

const started = (code: string, extra = {}) => ({ body: { code, verify_url: 'https://watch.example.test/#/link/' + code, expires_in: 600, interval: 5, ...extra } })
const tick = (ms = 0) =>
  act(async () => {
    await vi.advanceTimersByTimeAsync(ms)
  })
const codes = () => calls.filter((c) => c.path.endsWith('/start')).length
const pollCalls = () => calls.filter((c) => c.path.endsWith('/poll')).length
const shownCode = () => document.querySelector('[data-code]')?.getAttribute('data-code')

beforeEach(() => {
  vi.useFakeTimers()
  localStorage.clear()
  Object.assign(world, { configured: true, packaged: false, signedOut: false })
  world.retrySession.mockReset()
  world.setBase.mockReset()
  reload.mockReset()
  starts = [started('WMKS7CYZ'), started('SECOND22')]
  polls = []
  calls = []
  answering = []
  looked = []
  healthHandler = null
  vi.stubGlobal('location', { href: window.location.href, reload })
  vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
    const path = new URL(url).pathname
    if (path === '/api/health') {
      const origin = new URL(url).origin
      looked.push(origin)
      if (healthHandler) return healthHandler(origin, init?.signal ?? undefined)
      if (!answering.includes(origin)) throw new TypeError('unreachable')
      return new Response('{}')
    }
    const signal = init?.signal ?? undefined
    calls.push({ path, body: JSON.parse(String(init?.body ?? '{}')) as Record<string, string>, signal })
    const answer = (path.endsWith('/start') ? starts.shift() : polls.shift()) ?? { body: { status: 'pending' } }
    if (typeof answer === 'function') return answer(signal)
    if (answer instanceof Error) throw answer
    return jsonResponse(answer.body ?? {}, answer.status ?? 200, answer.headers)
  })
})
afterEach(() => {
  cleanup()
  vi.useRealTimers()
  vi.unstubAllGlobals()
})

describe('linking', () => {
  it('shows where to go and the code, then signs in by itself once approved', async () => {
    render(<TvPairing />)
    expect(screen.getByRole('status')).toHaveTextContent('Getting a link code')
    await tick()
    expect(screen.getByText('watch.example.test/#/link')).toBeInTheDocument()
    expect(screen.getByLabelText('Link code W M K S 7 C Y Z')).toHaveTextContent('WMKS 7CYZ')
    expect(calls[0].body).toMatchObject({ device_name: 'TV browser', device_platform: 'web' })

    polls = [{ body: { status: 'pending' } }, new TypeError('offline'), { status: 500 }, { body: { status: 'authorized', token: 'T1' } }]
    await tick(5_000)
    // The code is bound to this TV: the poll proves it is the same one.
    expect(calls[1]).toMatchObject({ path: '/api/auth/device/link/poll', body: { code: 'WMKS7CYZ', device_id: calls[0].body.device_id } })
    await tick(10_000)
    expect(deviceToken()).toBeNull()
    await tick(5_000)
    expect(deviceToken()).toBe('T1')
    expect(world.retrySession).toHaveBeenCalledTimes(1)
    expect(reload).not.toHaveBeenCalled()
    expect(screen.getByRole('status')).toHaveTextContent('Linked. Opening your library')
    await tick(60_000)
    expect(calls).toHaveLength(5)
  })

  it('a packaged app starts over once linked', async () => {
    world.packaged = true
    polls = [{ body: { status: 'authorized', token: 'T1' } }]
    render(<TvPairing />)
    await tick(5_000)
    expect(reload).toHaveBeenCalledTimes(1)
    expect(world.retrySession).not.toHaveBeenCalled()
  })

  it('replaces a denied code and an expired one without being asked', async () => {
    polls = [{ body: { status: 'denied', reason: 'expired' } }]
    starts = [started('WMKS7CYZ'), started('SECOND22', { expires_in: 8 }), started('ABC')]
    render(<TvPairing />)
    await tick(5_000)
    expect(shownCode()).toBe('SECOND22')
    await tick(10_000)
    expect(shownCode()).toBe('ABC')
    expect(document.querySelector('[data-code]')).toHaveTextContent('ABC')
  })

  it.each([
    [{ status: 429 }, 'Too many attempts. Trying again shortly.'],
    [{ status: 502 }, 'The server answered 502.'],
  ])('says what went wrong for %j and tries again by itself', async (answer, message) => {
    starts = [answer, started('WMKS7CYZ')]
    render(<TvPairing />)
    await tick()
    expect(screen.getByRole('alert')).toHaveTextContent(message)
    await tick(14_000)
    expect(codes()).toBe(1)
    await tick(1_000)
    expect(shownCode()).toBe('WMKS7CYZ')
  })

  it('Try again does not wait, and does not leave the timer running a second request', async () => {
    starts = [new TypeError('Failed to fetch'), started('WMKS7CYZ')]
    render(<TvPairing />)
    await tick()
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
    await tick()
    expect(shownCode()).toBe('WMKS7CYZ')
    await tick(16_000)
    expect(codes()).toBe(2)
  })

  it('tells a viewer whose TV was signed out why the code is back', async () => {
    world.signedOut = true
    render(<TvPairing />)
    await tick()
    expect(screen.getByRole('alert')).toHaveTextContent('This TV was signed out')
  })

  it('stops asking once the screen is gone', async () => {
    const { unmount } = render(<TvPairing />)
    await tick(5_000)
    const before = calls.length
    unmount()
    await tick(60_000)
    expect(calls).toHaveLength(before)
  })

  it('clears the old code immediately on Get a new code, aborts in-flight poll, and ignores late approval', async () => {
    const hungPoll = deferred<Response>()
    const nextStart = deferred<Response>()
    let pollSignal: AbortSignal | undefined

    starts = [
      started('WMKS7CYZ'),
      () => nextStart.promise,
    ]
    polls = [
      (signal) => {
        pollSignal = signal
        return hungPoll.promise
      },
    ]

    render(<TvPairing />)
    await tick()
    expect(shownCode()).toBe('WMKS7CYZ')

    // First poll is now in flight.
    await tick(5_000)
    expect(pollCalls()).toBe(1)
    expect(pollSignal?.aborted).toBe(false)

    // Visitor requests a new code while the replacement request is slow.
    fireEvent.click(screen.getByRole('button', { name: 'Get a new code' }))
    expect(shownCode()).toBeUndefined()
    expect(screen.getByRole('status')).toHaveTextContent('Getting a new link code')
    expect(screen.getByRole('main')).toHaveAttribute('aria-busy', 'true')
    expect(pollSignal?.aborted).toBe(true)

    // Even if the cancelled poll still resolves with a token, it must be ignored.
    hungPoll.resolve(jsonResponse({ status: 'authorized', token: 'STALE_TOKEN' }))
    await tick()
    expect(deviceToken()).toBeNull()
    expect(world.retrySession).not.toHaveBeenCalled()
    expect(shownCode()).toBeUndefined()

    // Once the replacement code arrives, it renders and restores button focus.
    nextStart.resolve(jsonResponse(started('SECOND22').body))
    await tick()
    expect(shownCode()).toBe('SECOND22')
    expect(screen.getByRole('main')).not.toHaveAttribute('aria-busy')
    expect(screen.getByRole('button', { name: 'Get a new code' })).toHaveFocus()
  })

  it('clears stale error immediately on Try again and restores focus if retry also fails', async () => {
    const retryStart = deferred<Response>()
    starts = [new TypeError('Failed to fetch'), () => retryStart.promise]

    render(<TvPairing />)
    await tick()
    expect(screen.getByRole('alert')).toHaveTextContent('Couldn’t reach the server.')
    const retryBtn = screen.getByRole('button', { name: 'Try again' })
    expect(retryBtn).toHaveFocus()

    fireEvent.click(retryBtn)
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(screen.getByRole('status')).toHaveTextContent('Getting a link code')
    expect(screen.getByRole('main')).toHaveAttribute('aria-busy', 'true')

    retryStart.resolve(jsonResponse({}, 503))
    await tick()
    expect(screen.getByRole('alert')).toHaveTextContent('The server answered 503.')
    expect(screen.getByRole('button', { name: 'Try again' })).toHaveFocus()
  })

  it('times out a hung start request, aborts it, ignores late resolution, and retries automatically', async () => {
    const hungStart = deferred<Response>()
    let startSignal: AbortSignal | undefined
    starts = [
      (signal) => {
        startSignal = signal
        return hungStart.promise
      },
      started('RECOVER1'),
    ]

    render(<TvPairing />)
    await tick(9_999)
    expect(screen.getByRole('status')).toHaveTextContent('Getting a link code')
    expect(startSignal?.aborted).toBe(false)

    await tick(1)
    expect(startSignal?.aborted).toBe(true)
    expect(screen.getByRole('alert')).toHaveTextContent('The server took too long to answer.')
    expect(screen.getByRole('button', { name: 'Try again' })).toHaveFocus()

    // A late reply from the timed-out first request must never overwrite error/retry state.
    hungStart.resolve(jsonResponse(started('STALE999').body))
    await tick()
    expect(shownCode()).toBeUndefined()

    await tick(15_000)
    expect(shownCode()).toBe('RECOVER1')
  })

  it('times out a hung poll, keeps the code visible, shows calm status, and recovers when reachable', async () => {
    const hungPoll = deferred<Response>()
    let pollSignal: AbortSignal | undefined
    polls = [
      (signal) => {
        pollSignal = signal
        return hungPoll.promise
      },
      { body: { status: 'pending' } },
      { body: { status: 'authorized', token: 'T_OK' } },
    ]

    render(<TvPairing />)
    await tick()
    expect(shownCode()).toBe('WMKS7CYZ')

    // Poll starts at 5s and hangs for 10s before timing out at 15s.
    await tick(5_000)
    expect(pollCalls()).toBe(1)
    await tick(10_000)
    expect(pollSignal?.aborted).toBe(true)
    expect(shownCode()).toBe('WMKS7CYZ')
    expect(screen.getByRole('status')).toHaveTextContent('The server is slow to answer. Still checking for approval.')

    // Next poll succeeds with pending -> calm default status returns.
    await tick(5_000)
    expect(pollCalls()).toBe(2)
    expect(screen.getByRole('status')).toHaveTextContent('Waiting for approval. This screen updates by itself.')

    // Following poll authorizes the TV.
    await tick(5_000)
    expect(deviceToken()).toBe('T_OK')
    expect(world.retrySession).toHaveBeenCalledTimes(1)
  })

  it('backs off on repeated errors, respects Retry-After, and retries immediately on online', async () => {
    starts = [
      { status: 429, headers: { 'Retry-After': '20' } },
      new TypeError('offline'),
      started('BACKON22'),
    ]

    render(<TvPairing />)
    await tick()
    expect(screen.getByRole('alert')).toHaveTextContent('Too many attempts. Trying again shortly.')
    await tick(19_000)
    act(() => {
      window.dispatchEvent(new Event('online'))
    })
    await tick()
    expect(codes()).toBe(1)
    await tick(1_000)
    expect(codes()).toBe(2)
    expect(screen.getByRole('alert')).toHaveTextContent('Couldn’t reach the server.')

    // Backoff after a second failure is 30s, but the network coming back triggers an immediate retry.
    await tick(5_000)
    expect(codes()).toBe(2)
    act(() => {
      window.dispatchEvent(new Event('online'))
    })
    await tick()
    expect(codes()).toBe(3)
    expect(shownCode()).toBe('BACKON22')

    // The cancelled backoff timer must not fire another start request later.
    await tick(60_000)
    expect(codes()).toBe(3)
  })

  it('handles malformed start payloads and empty-token approvals safely', async () => {
    starts = [{ body: {} }, started('VALID123')]
    polls = [{ body: { status: 'authorized', token: '' } }, { body: { status: 'authorized', token: 'REAL_TOKEN' } }]

    render(<TvPairing />)
    await tick()
    expect(screen.getByRole('alert')).toHaveTextContent('The server sent an incomplete link code.')

    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
    await tick()
    expect(shownCode()).toBe('VALID123')

    await tick(5_000)
    expect(deviceToken()).toBeNull()
    expect(world.retrySession).not.toHaveBeenCalled()

    await tick(5_000)
    expect(deviceToken()).toBe('REAL_TOKEN')
    expect(world.retrySession).toHaveBeenCalledTimes(1)
  })

  it('aborts in-flight poll on unmount and ignores late authorization', async () => {
    const hungPoll = deferred<Response>()
    let pollSignal: AbortSignal | undefined
    polls = [
      (signal) => {
        pollSignal = signal
        return hungPoll.promise
      },
    ]

    const { unmount } = render(<TvPairing />)
    await tick(5_000)
    expect(pollSignal?.aborted).toBe(false)

    unmount()
    expect(pollSignal?.aborted).toBe(true)

    hungPoll.resolve(jsonResponse({ status: 'authorized', token: 'AFTER_UNMOUNT' }))
    await tick(20_000)
    expect(deviceToken()).toBeNull()
    expect(world.retrySession).not.toHaveBeenCalled()
    expect(reload).not.toHaveBeenCalled()
  })
})

describe('a TV that has no server yet', () => {
  const enter = async (address: string) => {
    fireEvent.change(screen.getByRole('textbox', { name: 'Server address' }), { target: { value: address } })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))
    await tick()
  }
  beforeEach(() => {
    world.configured = false
    world.setBase.mockReturnValue(true)
  })

  it('asks for the address and explains one that is not an address', async () => {
    render(<TvPairing />)
    await enter('ftp://home.example.test')
    expect(screen.getByRole('alert')).toHaveTextContent('not a server address')
    expect(reload).not.toHaveBeenCalled()
    expect(world.setBase).not.toHaveBeenCalled()
  })

  it('takes a full address as written, and starts over with it', async () => {
    render(<TvPairing />)
    await enter('https://home.example.test')
    expect(world.setBase).toHaveBeenCalledWith('https://home.example.test')
    expect(looked).toEqual([])
    expect(reload).toHaveBeenCalledTimes(1)
  })

  it('finds a server typed without its scheme, and says when nothing answers', async () => {
    render(<TvPairing />)
    await enter('home.example.test')
    expect(looked).toEqual(['https://home.example.test'])
    expect(screen.getByRole('alert')).toHaveTextContent('Nothing answered at home.example.test')
    expect(reload).not.toHaveBeenCalled()
    answering = ['https://home.example.test']
    await enter('home.example.test')
    expect(world.setBase).toHaveBeenCalledWith('https://home.example.test')
    expect(reload).toHaveBeenCalledTimes(1)
  })

  it('times out a hung https probe on a private host and falls back to http', async () => {
    const hungHttps = deferred<Response>()
    let httpsSignal: AbortSignal | undefined
    healthHandler = (origin, signal) => {
      if (origin === 'https://192.168.1.50') {
        httpsSignal = signal
        return hungHttps.promise
      }
      return Promise.resolve(new Response('{}'))
    }

    render(<TvPairing />)
    fireEvent.change(screen.getByRole('textbox', { name: 'Server address' }), { target: { value: '192.168.1.50' } })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))

    expect(screen.getByRole('button', { name: 'Connecting…' })).toBeDisabled()
    await tick(6_000)

    expect(httpsSignal?.aborted).toBe(true)
    expect(looked).toEqual(['https://192.168.1.50', 'http://192.168.1.50'])
    expect(world.setBase).toHaveBeenCalledWith('http://192.168.1.50')
    expect(reload).toHaveBeenCalledTimes(1)
  })

  it('aborts an in-flight probe on unmount or when the address is edited', async () => {
    const hung = deferred<Response>()
    let probeSignal: AbortSignal | undefined
    healthHandler = (_origin, signal) => {
      probeSignal = signal
      return hung.promise
    }

    const { unmount } = render(<TvPairing />)
    fireEvent.change(screen.getByRole('textbox', { name: 'Server address' }), { target: { value: '192.168.1.50' } })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))
    expect(probeSignal?.aborted).toBe(false)

    // Editing cancels the slow probe immediately so a late reply cannot save or reload.
    fireEvent.change(screen.getByRole('textbox', { name: 'Server address' }), { target: { value: '192.168.1.51' } })
    expect(probeSignal?.aborted).toBe(true)
    expect(screen.getByRole('button', { name: 'Connect' })).toBeEnabled()
    hung.resolve(new Response('{}'))
    await tick()
    expect(world.setBase).not.toHaveBeenCalled()
    expect(reload).not.toHaveBeenCalled()

    // Starting another probe and unmounting aborts it and skips fallback candidates.
    const secondHung = deferred<Response>()
    let secondSignal: AbortSignal | undefined
    healthHandler = (_origin, signal) => {
      secondSignal = signal
      return secondHung.promise
    }
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))
    expect(secondSignal?.aborted).toBe(false)
    unmount()
    expect(secondSignal?.aborted).toBe(true)
    secondHung.resolve(new Response('{}'))
    await tick(10_000)
    expect(looked).toEqual(['https://192.168.1.50', 'https://192.168.1.51'])
    expect(world.setBase).not.toHaveBeenCalled()
    expect(reload).not.toHaveBeenCalled()
  })
})
