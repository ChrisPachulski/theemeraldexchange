// The conformance checker against the committed contract: it must accept a
// conforming exchange and name what is wrong with a non-conforming one.
import { describe, expect, it } from 'vitest'
import { Contract, report } from '../../contract/tools/contractLib'

const contract = new Contract()

describe('contract conformance checker', () => {
  it('covers every client-reachable operation of the committed contract', () => {
    expect(contract.operations().length).toBeGreaterThan(200)
  })

  it('passes a conforming device-link exchange and checks its schema', () => {
    const r = contract.check({
      method: 'POST',
      path: '/api/auth/device/link/start',
      status: 200,
      requestBody: { device_id: 'a', device_name: 'b', device_platform: 'roku' },
      responseBody: { code: 'ABCDEFGH', verify_url: 'https://x/#/link/ABCDEFGH', expires_in: 600, interval: 2 },
    })
    expect(r).toMatchObject({ verdict: 'pass', schemaChecked: true, operation: 'POST /api/auth/device/link/start' })
  })

  it('names each kind of violation', () => {
    const verdict = (ex: Parameters<Contract['check']>[0]) => contract.check(ex).verdict
    expect(verdict({ method: 'GET', path: '/api/nope', status: 200 })).toBe('no_such_route')
    expect(verdict({ method: 'DELETE', path: '/api/health', status: 200 })).toBe('wrong_method')
    expect(verdict({ method: 'GET', path: '/api/health', status: 418 })).toBe('undeclared_status')
    expect(
      verdict({ method: 'GET', path: '/api/me', status: 200, responseBody: { user: { sub: 1 } } }),
    ).toBe('response_schema')
    expect(
      verdict({
        method: 'POST',
        path: '/api/auth/device/link/start',
        status: 200,
        requestBody: { device_id: 'a' },
        responseBody: { code: 'ABCDEFGH', verify_url: 'u', expires_in: 600, interval: 2 },
      }),
    ).toBe('request_schema')
    expect(verdict({ method: 'GET', path: '/api/me', status: 200 })).toBe('response_not_json')
  })

  it('resolves path parameters and prefers the literal route', () => {
    expect(contract.check({ method: 'GET', path: '/api/media/movies/12?x=1', status: 404, responseBody: { error: 'not found' } }).operation).toBe(
      'GET /api/media/movies/{id}',
    )
    expect(contract.check({ method: 'GET', path: '/api/media/watch/next-up', status: 200, responseBody: { items: [] } }).operation).toBe(
      'GET /api/media/watch/next-up',
    )
  })

  it('reports a pass rate', () => {
    const r = report(contract, [
      { method: 'GET', path: '/api/health', status: 200, responseBody: { ok: true } },
      { method: 'GET', path: '/api/health', status: 200, responseBody: { ok: 'yes' } },
    ])
    expect(r).toMatchObject({ exchanges: 2, passed: 1, pass_rate: 0.5, by_verdict: { pass: 1, response_schema: 1 } })
  })
})
