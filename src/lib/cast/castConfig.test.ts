// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { castAppId } from './castConfig'

const tv = vi.hoisted(() => ({ on: false }))
vi.mock('../../tv/mode', () => ({ isTvMode: () => tv.on }))

afterEach(() => {
  vi.unstubAllEnvs()
  delete window.__EXCHANGE_CONFIG__
  tv.on = false
})

describe('castAppId', () => {
  it('is null by default and for anything that is not an application id', () => {
    expect(castAppId()).toBeNull()
    for (const bad of ['', ' ', 'changeme', '1234', 'ABCD12345']) {
      vi.stubEnv('VITE_CAST_APP_ID', bad)
      expect(castAppId()).toBeNull()
    }
  })

  it('reads the build-time id, and a runtime one before it', () => {
    vi.stubEnv('VITE_CAST_APP_ID', ' abcd1234 ')
    expect(castAppId()).toBe('ABCD1234')
    window.__EXCHANGE_CONFIG__ = { castAppId: '0000FFFF' }
    expect(castAppId()).toBe('0000FFFF')
  })

  it('is off in TV mode whatever is configured', () => {
    vi.stubEnv('VITE_CAST_APP_ID', 'ABCD1234')
    tv.on = true
    expect(castAppId()).toBeNull()
  })
})
