// What the server serves, from the policy the security matrix holds against the
// real routers (crates/gateway/tests/security_matrix): a route that is dropped,
// renamed or added without a row there fails `cargo test`.
import { readFileSync } from 'fs'
import { dirname, resolve } from 'path'
import { fileURLToPath } from 'url'

type Row = { surface: string; method: string; path: string; access: string }

export const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const { rows } = JSON.parse(readFileSync(resolve(ROOT, 'crates/gateway/tests/security_matrix/policy.json'), 'utf8')) as { rows: Row[] }
// The proxies' catch-alls would match anything; the services behind them have
// rows of their own. `internal` ones are not reachable by a client.
export const SERVED = rows.filter((r) => r.access !== 'internal' && !r.path.includes('{*') && r.method !== 'ANY' && r.method !== '*')

const matches = (template: string, path: string) => {
  const t = template.split('/')
  const p = path.split('/')
  return t.length === p.length && t.every((seg, i) => (seg.startsWith('{') ? p[i] !== '' : seg === p[i]))
}

/** Is there a route for this call? `path` may itself be a template. */
export const isServed = (method: string | null, path: string) =>
  SERVED.some((r) => (method === null || r.method === method) && matches(r.path, path))
