// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest'

vi.mock('./mode', async (original) => ({ ...(await original<typeof import('./mode')>()), isTvMode: () => tv }))
vi.mock('../lib/api/base', () => ({ apiUrl: (p: string) => new URL(p, apiBase).toString(), packageConfig: () => ({ tvMode: inPackage }) }))

let tv = true
let inPackage = true
let apiBase = 'https://server.example'

import { storeDeviceToken } from './deviceAuth'
import { forgetRefusedToken, isPackagedClient, mediaAuthorization, packagedSignedOut, takeSignedOutNotice, tokenWasRefused } from './packaged'

beforeEach(() => {
  tv = true
  inPackage = true
  apiBase = 'https://server.example'
  window.localStorage.clear()
})

describe('packaged TV client', () => {
  it('is not the hosted site in a TV browser, whose API is on another origin: its session cookie counts', () => {
    inPackage = false
    expect(isPackagedClient()).toBe(false)
    expect(packagedSignedOut()).toBe(false)
    storeDeviceToken('tok')
    expect(mediaAuthorization('https://server.example/api/transcode/s/index.m3u8')).toBeNull()
  })

  it('is a package on an origin other than the server; never same-origin TV mode', () => {
    expect(isPackagedClient()).toBe(true)
    tv = false
    expect(isPackagedClient()).toBe(false)
    tv = true
    apiBase = window.location.origin
    expect(isPackagedClient()).toBe(false)
  })

  it('is signed out exactly when it holds no token', () => {
    expect(packagedSignedOut()).toBe(true)
    storeDeviceToken('tok')
    expect(packagedSignedOut()).toBe(false)
    apiBase = window.location.origin
    storeDeviceToken(null)
    expect(packagedSignedOut()).toBe(false) // same origin: the ordinary session read decides
  })

  it('authorises media requests to the configured server only', () => {
    storeDeviceToken('tok')
    expect(mediaAuthorization('https://server.example/api/transcode/s/index.m3u8')).toBe('Bearer tok')
    expect(mediaAuthorization('/api/media/subs/1.vtt')).toBeNull() // resolves against the page, not the server
    expect(mediaAuthorization('https://cdn.elsewhere.example/api/transcode/s/seg.ts')).toBeNull()
    expect(mediaAuthorization('https://server.example.evil.test/api/x')).toBeNull()
    expect(mediaAuthorization('https://server.example/assets/app.js')).toBeNull()
    expect(mediaAuthorization('not a url at all://')).toBeNull()
    storeDeviceToken(null)
    expect(mediaAuthorization('https://server.example/api/transcode/s/index.m3u8')).toBeNull()
    storeDeviceToken('tok')
    apiBase = window.location.origin
    expect(mediaAuthorization(`${window.location.origin}/api/transcode/s/index.m3u8`)).toBeNull()
  })

  it('tells a refused token (any readable reply) from an unreachable server (no reply)', async () => {
    const fetchMock = vi.fn<typeof fetch>()
    vi.stubGlobal('fetch', fetchMock)
    fetchMock.mockResolvedValueOnce(new Response('{"status":"denied","reason":"unknown_code"}'))
    expect(await tokenWasRefused()).toBe(true)
    const [url, init] = fetchMock.mock.calls[0]
    expect(String(url)).toBe('https://server.example/api/auth/device/link/poll')
    expect(init?.credentials).toBe('omit')
    expect(JSON.stringify(init?.headers)).not.toMatch(/authorization/i)
    fetchMock.mockResolvedValueOnce(new Response('{}', { status: 429 }))
    expect(await tokenWasRefused()).toBe(true)
    fetchMock.mockRejectedValueOnce(new TypeError('Failed to fetch'))
    expect(await tokenWasRefused()).toBe(false)
  })

  it('drops a refused token and says so once', () => {
    storeDeviceToken('tok')
    forgetRefusedToken()
    expect(window.localStorage.getItem('eex.deviceToken')).toBeNull()
    expect(takeSignedOutNotice()).toBe(true)
    expect(takeSignedOutNotice()).toBe(false)
  })
})
