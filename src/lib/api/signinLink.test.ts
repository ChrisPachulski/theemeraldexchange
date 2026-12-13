// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { mintMemberSigninLink, mintOwnSigninLink, signinLinkAddress } from './signinLink'

afterEach(() => vi.unstubAllGlobals())

describe('signinLinkAddress', () => {
  it('drops the scheme and keeps the host, port and dashed code', () => {
    expect(signinLinkAddress('https://theemeraldexchange.com/tv/ABCDE-FGHJK', 'x')).toBe(
      'theemeraldexchange.com/tv/ABCDE-FGHJK',
    )
    expect(signinLinkAddress('http://eex.local:8080/tv/ABCDE-FGHJK', 'x')).toBe(
      'eex.local:8080/tv/ABCDE-FGHJK',
    )
    expect(signinLinkAddress('/tv/ABCDE-FGHJK', 'nas.local:3001')).toBe('nas.local:3001/tv/ABCDE-FGHJK')
  })
})

describe('mint calls', () => {
  it('POSTs the self and admin routes with credentials, the sub encoded', async () => {
    const body = { code: 'ABCDEFGHJK', url: '/tv/ABCDE-FGHJK', expires_at: 1, sub: 'apple:2' }
    const fetchMock = vi.fn(async () => Response.json(body, { status: 201 }))
    vi.stubGlobal('fetch', fetchMock)
    expect(await mintOwnSigninLink()).toEqual(body)
    expect(await mintMemberSigninLink('apple:2')).toEqual(body)
    const calls = fetchMock.mock.calls as unknown[][]
    expect(calls.map((c) => [String(c[0]), c[1]])).toEqual([
      [expect.stringMatching(/\/api\/auth\/device\/signin-link$/), { method: 'POST', credentials: 'include' }],
      [
        expect.stringMatching(/\/api\/admin\/members\/apple%3A2\/signin-link$/),
        { method: 'POST', credentials: 'include' },
      ],
    ])
  })

  it('explains the admin refusals in plain words', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => Response.json({ error: 'cannot_mint_for_admin' }, { status: 403 })),
    )
    await expect(mintMemberSigninLink('google:9')).rejects.toThrow(
      'Another administrator gets their own link from their own menu.',
    )
    vi.stubGlobal('fetch', vi.fn(async () => Response.json({ error: 'not_found' }, { status: 404 })))
    await expect(mintMemberSigninLink('apple:3')).rejects.toThrow(/no longer has access/)
  })
})
