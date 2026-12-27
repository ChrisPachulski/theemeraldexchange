// @vitest-environment jsdom
//
// Every request a client makes is one the server serves. The web client's are
// measured from its own code: each function the src/lib/api modules export is
// called against a recording fetch, and the remaining fetch(apiUrl('/api/...'))
// call sites are read from source. The Roku channel's come from its committed
// request list, because CI does not have its toolchain.
import { readFileSync, readdirSync, statSync } from 'fs'
import { join, relative } from 'path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ROOT, SERVED, isServed } from './servedRoutes'

type Call = { method: string; path: string; source: string }

/** Dummy arguments by position; `seed` varies the union members a function
 *  switches on so both branches of e.g. movie/episode are reached. */
const ARG_SETS: unknown[][] = [
  [1, 1, 1, 1, 1],
  ['movie', 1, 1, 1, 1],
  ['episode', 1, 1, 1, 1],
  ['live', 1, 1, 1, 1],
  ['vod', 1, 1, 1, 1],
  ['series', 1, 1, 1, 1],
  [{ id: 1, kind: 'movie', tmdbId: 1, tvdbId: 1, title: 't', code: 'c', media_kind: 'movie', media_id: 1 }, 1, 1, 1],
  [1, { kind: 'movie', id: 1 }, 1, 1],
]

async function drive(name: string, api: Record<string, unknown>, calls: Call[]): Promise<void> {
  for (const [fn, value] of Object.entries(api)) {
    if (typeof value !== 'function') continue
    for (const args of ARG_SETS) {
      const before = calls.length
      try {
        await Promise.race([
          Promise.resolve((value as (...a: unknown[]) => unknown)(...args)),
          new Promise((r) => setTimeout(r, 200)),
        ])
      } catch {
        // A function that rejects our dummy arguments or the empty reply has
        // still issued (or not issued) its request; that is all we record.
      }
      for (const c of calls.slice(before)) c.source = `${name}.${fn}`
    }
  }
}

function walkSource(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    const p = join(dir, entry)
    if (statSync(p).isDirectory()) walkSource(p, out)
    else if (/\.(ts|tsx)$/.test(entry) && !/\.test\.tsx?$/.test(entry)) out.push(p)
  }
  return out
}

/** `fetch(apiUrl('/api/x'...), { method: 'M'` and `post('/api/x'` call sites
 *  outside src/lib/api (which is driven for real above). */
function staticCalls(): Call[] {
  const calls: Call[] = []
  for (const file of walkSource(join(ROOT, 'src'))) {
    const rel = relative(ROOT, file)
    if (rel.startsWith('src/lib/api/')) continue
    const src = readFileSync(file, 'utf8')
    const consts = new Map<string, string>()
    for (const m of src.matchAll(/const (\w+) = '(\/api\/[^']*)'/g)) consts.set(m[1], m[2])
    const sites = [
      ...src.matchAll(/(?:apiUrl|post|adminJson(?:<[^>]*>)?)\(\s*(?:'([^']+)'|`([^`]+)`|(\w+))/g),
    ]
    for (const m of sites) {
      let path = m[1] ?? m[2] ?? consts.get(m[3] ?? '')
      // A bare '/api/' is a prefix to compare against, not a call.
      if (!path || !path.startsWith('/api/') || path === '/api/') continue
      path = path.replace(/\$\{[^}]*\}/g, '1').split('?')[0]
      const tail = src.slice(m.index ?? 0, (m.index ?? 0) + 400)
      const stop = tail.search(/\n\s*\n|\bawait fetch\b.*\n[\s\S]*\bfetch\(/)
      const window = stop > 0 ? tail.slice(0, stop) : tail
      // A URL handed to something other than fetch (an <a href>, the Sentry
      // tunnel option) has no method of ours to check.
      const before = src.slice(Math.max(0, (m.index ?? 0) - 60), m.index ?? 0)
      const fetched = /^(post|adminJson)/.test(m[0]) || /fetch\(\s*$/.test(before)
      const method = !fetched
        ? 'URL'
        : /^post\(/.test(m[0])
          ? 'POST'
          : (window.match(/method:\s*'([A-Z]+)'/)?.[1] ?? 'GET')
      calls.push({ method, path, source: rel })
    }
  }
  return calls
}

afterEach(() => vi.restoreAllMocks())

it('documents each public API method and path once in docs/API.md', () => {
  // The policy can name both the gateway and its service for a single request.
  // Ignore parameter names, but preserve literal segments and HTTP methods.
  const route = (method: string, path: string) =>
    method + ' ' + path.replace(/\/(?::\w+|\{\w+\})(?=\/|$)/g, '/:param')
  const expected = new Set(SERVED.filter((r) => r.path.startsWith('/api/')).map((r) => route(r.method, r.path)))
  const reference = readFileSync(join(ROOT, 'docs/API.md'), 'utf8')
  const rows = reference.matchAll(/^\|\s*([A-Z]+)\s*\|\s*`(\/api\/[^`\s]+)`/gm)
  const documented = Array.from(rows, ([, method, path]) => route(method, path))

  expect(documented.sort()).toEqual([...expected].sort())
})

describe('web client API surface', () => {
  it('calls only routes the server serves', async () => {
    const calls: Call[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url)
        if (url.pathname.startsWith('/api/')) {
          calls.push({ method: (init?.method ?? 'GET').toUpperCase(), path: url.pathname, source: '' })
        }
        return new Response('{}', { status: 200, headers: { 'content-type': 'application/json' } })
      }),
    )
    const modules = import.meta.glob('../../src/lib/api/!(*.test).ts')
    for (const [file, load] of Object.entries(modules)) {
      const mod = (await load()) as Record<string, unknown>
      const name = file.replace(/^.*\//, '').replace(/\.ts$/, '')
      const fns: Record<string, unknown> = {}
      for (const [k, v] of Object.entries(mod)) {
        // iptv.ts's get(path) and del(path) are what its own callers go through.
        if (typeof v === 'function' && k !== 'get' && k !== 'del') fns[k] = v
        else if (v && typeof v === 'object') await drive(`${name}.${k}`, v as Record<string, unknown>, calls)
      }
      await drive(name, fns, calls)
    }
    calls.push(...staticCalls())

    expect(calls.length).toBeGreaterThan(100)
    // A URL that is not fetched here (a link, a tunnel option) has no method.
    const unserved = calls.filter((c) => !isServed(c.method === 'URL' ? null : c.method, c.path))
    expect([...new Set(unserved.map((c) => `${c.method} ${c.path} from ${c.source}`))]).toEqual([])
  }, 60_000)
})

describe('Roku channel requests', () => {
  const { requests } = JSON.parse(readFileSync(join(ROOT, 'clients/roku/requests.json'), 'utf8')) as {
    requests: { id: string; method: string; path: string }[]
  }
  it('are all served', () => {
    expect(requests.length).toBeGreaterThan(30)
    expect(requests.filter((r) => !isServed(r.method, r.path)).map((r) => r.id)).toEqual([])
  })
  it('a route the server does not have is noticed', () => {
    expect(isServed('GET', '/api/nope')).toBe(false)
    expect(isServed('DELETE', '/api/health')).toBe(false)
  })
})
