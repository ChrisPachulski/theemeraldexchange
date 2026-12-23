import { readFileSync } from 'fs'
import { describe, expect, it } from 'vitest'

// CI does not run the Roku channel's own tests (they need its toolchain), so
// its committed request list is held against the generated contract here: a
// route the server drops or renames fails before a Roku finds out.

type Request = { id: string; method: string; path: string }
const read = (file: string) => JSON.parse(readFileSync(file, 'utf8'))
const shape = (path: string) => path.replace(/\{[^}]+\}/g, '{}')

describe('Roku channel requests', () => {
  const served = new Set(
    Object.entries(read('contract/openapi.json').paths as Record<string, object>).flatMap(([path, ops]) =>
      Object.keys(ops).map((method) => `${method.toUpperCase()} ${shape(path)}`),
    ),
  )
  const { requests } = read('clients/roku/requests.json') as { requests: Request[] }

  it('are all in the contract', () => {
    expect(requests.length).toBeGreaterThan(30)
    expect(requests.filter((r) => !served.has(`${r.method} ${shape(r.path)}`)).map((r) => r.id)).toEqual([])
  })
})
