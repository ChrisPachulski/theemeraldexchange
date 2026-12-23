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

type Answer = { status?: number; body?: unknown } | Error
let starts: Answer[]
let polls: Answer[]
let calls: Array<{ path: string; body: Record<string, string> }>
/** Servers that exist, and the ones the setup screen looked for. */
let answering: string[]
let looked: string[]
const reload = vi.fn()

const started = (code: string, extra = {}) => ({ body: { code, verify_url: 'https://watch.example.test/#/link/' + code, expires_in: 600, interval: 5, ...extra } })
const tick = (ms = 0) =>
  act(async () => {
    await vi.advanceTimersByTimeAsync(ms)
  })
const codes = () => calls.filter((c) => c.path.endsWith('/start')).length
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
  vi.stubGlobal('location', { href: window.location.href, reload })
  vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
    const path = new URL(url).pathname
    if (path === '/api/health') {
      looked.push(new URL(url).origin)
      if (!answering.includes(new URL(url).origin)) throw new TypeError('unreachable')
      return new Response('{}')
    }
    calls.push({ path, body: JSON.parse(String(init.body)) as Record<string, string> })
    const answer = (path.endsWith('/start') ? starts.shift() : polls.shift()) ?? { body: { status: 'pending' } }
    if (answer instanceof Error) throw answer
    return new Response(JSON.stringify(answer.body ?? {}), { status: answer.status ?? 200 })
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
    expect(calls[1]).toEqual({ path: '/api/auth/device/link/poll', body: { code: 'WMKS7CYZ', device_id: calls[0].body.device_id } })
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
})
