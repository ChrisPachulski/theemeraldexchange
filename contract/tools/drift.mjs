// docs/API.md versus the generated contract: rows the docs lack, rows that
// name no operation, and auth-class disagreements (the contract's class is
// derived by probing the real gates).
//
//   node contract/tools/drift.mjs           writes contract/drift.json
//   node contract/tools/drift.mjs --check   fails if contract/drift.json is stale
import { readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { ROOT, docAuthClass, key, parseApiDoc, readJson } from './lib.mjs'

const openapi = readJson('contract/openapi.json')
const ops = new Map()
for (const [path, item] of Object.entries(openapi.paths)) {
  for (const [method, op] of Object.entries(item)) ops.set(key(method, path), { method: method.toUpperCase(), path, op })
}
const rows = parseApiDoc(readFileSync(join(ROOT, 'docs/API.md'), 'utf8'))
const concrete = rows.filter((r) => r.method !== 'ANY' && !r.path.includes('*'))
const documented = new Map(concrete.map((r) => [key(r.method, r.path), r]))

// The docs' access column is prose; these pairs say the same thing.
const agrees = (doc, contract, gates) =>
  doc === contract ||
  doc === 'unknown' ||
  (doc === 'stream-token' && contract === 'stream-token-or-session') ||
  (doc === 'stream-token-or-session' && contract === 'stream-token') ||
  // "session + section(...) + admin check in-handler" rows are admin in effect.
  (doc === 'session' && contract === 'admin' && gates === 'in-handler')

const mismatches = []
for (const row of concrete) {
  const hit = ops.get(key(row.method, row.path))
  if (!hit) continue
  const doc = docAuthClass(row.auth)
  const contract = hit.op['x-eex-auth']
  const inHandler = /admin check in-handler|^same$/i.test(row.auth) ? 'in-handler' : ''
  if (!agrees(doc, contract, inHandler)) {
    mismatches.push({
      op: `${hit.method} ${hit.path}`,
      docs_say: row.auth,
      docs_class: doc,
      contract_class: contract,
      contract_gates: hit.op['x-eex-gates'] ?? [],
    })
  }
}
// Gates: the docs name a section or rating cap the probes did not see, or
// the probes saw one the docs do not name.
const gateMismatches = []
for (const row of concrete) {
  const hit = ops.get(key(row.method, row.path))
  if (!hit) continue
  const gates = hit.op['x-eex-gates'] ?? []
  const klass = hit.op['x-eex-auth']
  for (const [gate, pattern] of [
    ['section', /section/i],
    ['rating-cap', /rating cap/i],
  ]) {
    const inDocs = pattern.test(row.auth)
    const probed = gates.includes(gate)
    // An admin passes every gate, and a token route's gates ran at grant time.
    if (inDocs !== probed && klass === 'session') {
      gateMismatches.push({
        op: `${hit.method} ${hit.path}`,
        gate,
        docs_say: row.auth,
        docs_name_it: inDocs,
        gates_enforce_it: probed,
      })
    }
  }
}
const undocumented = [...ops.entries()].filter(([k]) => !documented.has(k)).map(([, v]) => `${v.method} ${v.path}`)
const notServed = concrete.filter((r) => !ops.has(key(r.method, r.path))).map((r) => `${r.method} ${r.rawPath}`)

const out = {
  generated_by: 'node contract/tools/drift.mjs',
  documented_rows: rows.length,
  contract_operations: ops.size,
  served_but_undocumented: undocumented.length,
  documented_but_not_served: notServed,
  auth_class_mismatches: mismatches.length,
  auth_class_mismatch_list: mismatches,
  gate_mismatches: gateMismatches.length,
  gate_mismatch_list: gateMismatches,
  served_but_undocumented_list: undocumented.sort(),
}
const content = JSON.stringify(out, null, 2) + '\n'
const file = join(ROOT, 'contract/drift.json')
if (process.argv.includes('--check')) {
  let committed = ''
  try {
    committed = readFileSync(file, 'utf8')
  } catch {
    // missing counts as stale
  }
  if (committed !== content) {
    console.error('contract/drift.json is stale. Regenerate with scripts/contract.sh update')
    process.exit(1)
  }
} else {
  writeFileSync(file, content)
}
console.log(
  JSON.stringify(
    {
      documented_rows: out.documented_rows,
      contract_operations: out.contract_operations,
      served_but_undocumented: out.served_but_undocumented,
      documented_but_not_served: out.documented_but_not_served.length,
      auth_class_mismatches: out.auth_class_mismatches,
      gate_mismatches: out.gate_mismatches,
    },
    null,
    2,
  ),
)
