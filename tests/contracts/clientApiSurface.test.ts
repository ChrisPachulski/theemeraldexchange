// @vitest-environment jsdom
//
// The web client's API surface, measured from the client's own code: every
// function the src/lib/api modules export is called against a recording
// fetch, and the remaining `fetch(apiUrl('/api/...'))` call sites in
// components/hooks are read from source. The (method, path) list is
// committed as contract/baseline/client-calls.json and every entry must
// resolve to an operation of contract/openapi.json: a client call to a
// route the server does not register, or with a method it does not serve,
// fails this test.
//
// Regenerate: UPDATE_CONTRACT=1 npx vitest run tests/contracts/clientApiSurface.test.ts
import { existsSync, readFileSync, readdirSync, statSync, writeFileSync, mkdirSync } from 'fs'
import { dirname, join, relative, resolve } from 'path'
import { fileURLToPath } from 'url'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { Contract } from '../../contract/tools/contractLib'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const OUT = join(ROOT, 'contract/baseline/client-calls.json')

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

describe('web client API surface', () => {
  it('matches contract/baseline/client-calls.json', async () => {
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
        if (typeof v === 'function') fns[k] = v
        else if (v && typeof v === 'object') await drive(`${name}.${k}`, v as Record<string, unknown>, calls)
      }
      await drive(name, fns, calls)
    }
    calls.push(...staticCalls())

    // One entry per (call site, method, path depth): the argument sets above
    // only vary the dummy values inside path parameters.
    const seen = new Map<string, Call>()
    for (const c of calls) {
      const k = c.source.startsWith('src/')
        ? `${c.method} ${c.path}`
        : `${c.source} ${c.method} ${c.path.split('/').length}`
      if (!seen.has(k)) seen.set(k, c)
    }
    const list = [...seen.values()].sort((a, b) =>
      `${a.path} ${a.method}`.localeCompare(`${b.path} ${b.method}`),
    )
    const content =
      JSON.stringify(
        {
          generated_by: 'UPDATE_CONTRACT=1 npx vitest run tests/contracts/clientApiSurface.test.ts',
          note: 'Path parameters hold dummy values (1, movie, ...). src/lib/api is driven for real against a recording fetch; other call sites are read from source.',
          calls: list,
        },
        null,
        2,
      ) + '\n'
    if (process.env.UPDATE_CONTRACT === '1') {
      mkdirSync(dirname(OUT), { recursive: true })
      writeFileSync(OUT, content)
    }
    expect(existsSync(OUT), 'contract/baseline/client-calls.json is missing').toBe(true)
    expect(content).toBe(readFileSync(OUT, 'utf8'))

    // Every call resolves to an operation of the generated contract. The
    // status is unknown here, so only the route and the method are judged.
    const contract = new Contract()
    const unresolved = list.flatMap((c) => {
      const verdict = contract.check({
        method: c.method === 'URL' ? 'GET' : c.method,
        path: c.path,
        status: 0,
      }).verdict
      const bad = verdict === 'no_such_route' || (verdict === 'wrong_method' && c.method !== 'URL')
      return bad ? [`${c.method} ${c.path} (${verdict}) from ${c.source}`] : []
    })
    expect(unresolved, 'web client calls with no contract operation').toEqual([])
  }, 60_000)
})
