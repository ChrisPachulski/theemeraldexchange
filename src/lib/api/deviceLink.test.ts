// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { claimDeviceLink, inspectDeviceLink } from './deviceLink'

const answer = (status: number, body: unknown) =>
  vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(body), { status })))

describe('device link', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('reads a missing inspect route as an older server, not a bad code', async () => {
    answer(404, { error: 'not_found' })
    expect(await inspectDeviceLink('ABCD2345')).toBeNull()
    answer(404, { error: 'unknown_code' })
    await expect(inspectDeviceLink('ABCD2345')).rejects.toThrow(/isn’t recognised/)
  })

  it('gives the reason a claim failed', async () => {
    answer(410, { error: 'expired' })
    await expect(claimDeviceLink('ABCD2345', true, false)).rejects.toThrow(/expired/)
    answer(404, { error: 'not_found' })
    await expect(claimDeviceLink('ABCD2345', true, false)).rejects.toThrow(/404/)
  })
})
