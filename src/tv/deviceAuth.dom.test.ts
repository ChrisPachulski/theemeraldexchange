// @vitest-environment jsdom
//
// A paired TV's credential: which requests carry the device token, what else
// goes with them, and when the token is let go.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const TOKEN = 'eex.deviceToken'
let network: ReturnType<typeof vi.fn<typeof fetch>>
let auth: typeof import('./deviceAuth')

const reply = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })
/** The request as it left the wrapper. */
const sent = (n = 0) => {
  const [input, init] = network.mock.calls[n]
  return { input, init, headers: new Headers(init?.headers) }
}

beforeEach(async () => {
  localStorage.clear()
  network = vi.fn<typeof fetch>(async () => reply({}))
  vi.stubGlobal('fetch', network)
  // The wrapper installs once per page: each test is a fresh page.
  vi.resetModules()
  auth = await import('./deviceAuth')
})
afterEach(() => vi.unstubAllGlobals())

describe('the device id', () => {
  it('is random, and the same for the life of the TV', () => {
    const id = auth.deviceId()
    expect(id).toMatch(/^[0-9a-f]{32}$/)
    expect(auth.deviceId()).toBe(id)
    localStorage.clear()
    expect(auth.deviceId()).not.toBe(id)
  })
})

describe('requests of a paired TV', () => {
  it('carry the token to the API and no cookie beside it', async () => {
    auth.installBearerFetch()
    auth.storeDeviceToken('T1')
    await fetch('/api/media/movies', { credentials: 'include', headers: { 'X-Other': 'kept' } })
    expect(sent().headers.get('authorization')).toBe('Bearer T1')
    expect(sent().headers.get('x-other')).toBe('kept')
    expect(sent().init?.credentials).toBe('omit')
  })

  it('never carry the token anywhere else', async () => {
    auth.installBearerFetch()
    auth.storeDeviceToken('T1')
    const elsewhere = ['https://images.example.test/api/poster.jpg', '/brand/logo.png', '/apifoo', 'http://[bad']
    for (const url of elsewhere) await fetch(url)
    elsewhere.forEach((_, i) => expect(sent(i).headers.has('authorization')).toBe(false))
  })

  it('work the same for a URL and a Request, and leave an explicit Authorization alone', async () => {
    auth.installBearerFetch()
    auth.storeDeviceToken('T1')
    await fetch(new URL('/api/me', window.location.href))
    await fetch(new Request(new URL('/api/me', window.location.href), { headers: { Authorization: 'Bearer own' } }))
    expect(sent(0).headers.get('authorization')).toBe('Bearer T1')
    expect(sent(1).headers.get('authorization')).toBe('Bearer own')
  })

  it('without a token go out exactly as they were written', async () => {
    auth.installBearerFetch()
    const init = { credentials: 'include' as const }
    await fetch('/api/me', init)
    expect(network).toHaveBeenCalledWith('/api/me', init)
  })

  it('are wrapped once however often it is installed, and plainFetch goes round it', async () => {
    auth.installBearerFetch()
    const wrapped = window.fetch
    auth.installBearerFetch()
    expect(window.fetch).toBe(wrapped)
    auth.storeDeviceToken('T1')
    await auth.plainFetch('/api/me')
    expect(sent().headers.has('authorization')).toBe(false)
  })
})

describe('a revoked TV', () => {
  it('forgets its token when the session read is refused, and only then', async () => {
    auth.installBearerFetch()
    auth.storeDeviceToken('T1')
    network.mockResolvedValue(reply({}, 401))
    await fetch('/api/media/movies')
    expect(auth.deviceToken()).toBe('T1')
    network.mockResolvedValue(reply({}, 503))
    await fetch('/api/me')
    expect(auth.deviceToken()).toBe('T1')
    network.mockResolvedValue(reply({}, 401))
    await fetch('/api/me')
    expect(localStorage.getItem(TOKEN)).toBeNull()
  })
})

describe('signing a TV out', () => {
  it('revokes this device, not the member’s others, then forgets the token', async () => {
    auth.storeDeviceToken('T1')
    network.mockImplementation(async (_url, init) =>
      init?.method === 'DELETE' ? reply({}) : reply({ devices: [{ jti: 'phone' }, { jti: 'this/tv', is_current: true }] }),
    )
    expect(await auth.revokeThisDevice()).toBe(true)
    const [url, init] = network.mock.calls[1]
    expect(init?.method).toBe('DELETE')
    expect(new URL(String(url)).pathname).toBe('/api/devices/self/this%2Ftv')
    expect(auth.deviceToken()).toBeNull()
  })

  it.each([
    ['the list is refused', async () => reply({}, 500)],
    ['this TV is not in the list', async () => reply({ devices: [{ jti: 'phone' }] })],
    ['the server is away', async () => Promise.reject(new TypeError('offline'))],
  ])('still signs out here when %s', async (_why, answer) => {
    auth.storeDeviceToken('T1')
    network.mockImplementation(answer)
    expect(await auth.revokeThisDevice()).toBe(false)
    expect(network).toHaveBeenCalledTimes(1)
    expect(auth.deviceToken()).toBeNull()
  })

  it('reports a refused revocation, and asks nothing when it was never paired', async () => {
    auth.storeDeviceToken('T1')
    network.mockImplementation(async (_url, init) => (init?.method ? reply({}, 403) : reply({ devices: [{ jti: 'tv', is_current: true }] })))
    expect(await auth.revokeThisDevice()).toBe(false)
    expect(auth.deviceToken()).toBeNull()
    network.mockClear()
    expect(await auth.revokeThisDevice()).toBe(false)
    expect(network).not.toHaveBeenCalled()
  })
})
