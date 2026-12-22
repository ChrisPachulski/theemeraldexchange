// Hold recorded HTTP exchanges against contract/openapi.json.
//
// One exchange is (method, path, status, optional JSON request and response
// bodies). `check` finds the operation by method + path template, requires
// the status to be declared, and validates JSON bodies against the declared
// schemas with Ajv (JSON Schema 2020-12). Used by the server runner, the
// client-conformance mode and the web client's capture.
import { readFileSync } from 'fs'
import { dirname, join, resolve } from 'path'
import { fileURLToPath } from 'url'
import { Ajv2020, type ValidateFunction } from 'ajv/dist/2020.js'

export const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..')

export type Exchange = {
  method: string
  /** Path, optionally with a query string. */
  path: string
  status: number
  requestBody?: unknown
  responseBody?: unknown
  contentType?: string
  /** Free-form origin of the record (spec name, flow step). */
  source?: string
}

export type Verdict =
  | 'pass'
  | 'no_such_route'
  | 'wrong_method'
  | 'undeclared_status'
  | 'request_schema'
  | 'response_schema'
  | 'response_not_json'

export type Result = {
  verdict: Verdict
  /** `METHOD /template` when a route matched. */
  operation?: string
  /** A body was validated against a schema (not just the status). */
  schemaChecked: boolean
  detail?: string
}

type OperationObject = {
  responses: Record<string, { content?: Record<string, { schema?: unknown; 'x-eex-schema-source'?: string }> }>
  requestBody?: { content?: Record<string, { schema?: unknown; 'x-eex-schema-source'?: string }> }
  'x-eex-auth': string
  'x-eex-via': string
  'x-eex-typing': string
  'x-eex-condition'?: string
  parameters?: { name: string; in: string; required: boolean }[]
}

type OpenApi = {
  paths: Record<string, Record<string, OperationObject>>
  components: { schemas: Record<string, unknown> }
}

const TYPED = new Set(['derived', 'derived-rows', 'declared'])

function matchTemplate(template: string, path: string): boolean {
  const t = template.split('/')
  const p = path.split('/')
  if (t.length !== p.length) return false
  return t.every((seg, i) => (seg.startsWith('{') ? p[i] !== '' : seg === p[i]))
}

function specificity(template: string): number {
  return template.split('/').filter((s) => s.startsWith('{')).length
}

function rewriteRefs(schema: unknown): unknown {
  if (Array.isArray(schema)) return schema.map(rewriteRefs)
  if (schema && typeof schema === 'object') {
    const out: Record<string, unknown> = {}
    for (const [k, v] of Object.entries(schema)) {
      out[k] = k === '$ref' && typeof v === 'string' ? v.replace(/^#\//, 'contract#/') : rewriteRefs(v)
    }
    return out
  }
  return schema
}

export class Contract {
  readonly doc: OpenApi
  private readonly ajv: Ajv2020
  private readonly templates: string[]
  private readonly cache = new Map<unknown, ValidateFunction>()

  constructor(doc?: OpenApi) {
    this.doc = doc ?? (JSON.parse(readFileSync(join(ROOT, 'contract/openapi.json'), 'utf8')) as OpenApi)
    // schemars annotates integers with `format: int64` etc.; Ajv has no such
    // formats and they add nothing to `type: integer`.
    this.ajv = new Ajv2020({ strict: false, allErrors: true, logger: false })
    this.ajv.addSchema({ $id: 'contract', components: rewriteRefs(this.doc.components) })
    this.templates = Object.keys(this.doc.paths).sort((a, b) => specificity(a) - specificity(b))
  }

  /** Every client-reachable operation. */
  operations(): { method: string; template: string; op: OperationObject }[] {
    return Object.entries(this.doc.paths).flatMap(([template, item]) =>
      Object.entries(item).map(([method, op]) => ({ method: method.toUpperCase(), template, op })),
    )
  }

  private validator(schema: unknown): ValidateFunction {
    let v = this.cache.get(schema)
    if (!v) {
      v = this.ajv.compile(rewriteRefs(schema) as object)
      this.cache.set(schema, v)
    }
    return v
  }

  private validate(schema: unknown, value: unknown): string | undefined {
    const v = this.validator(schema)
    if (v(value)) return undefined
    return (v.errors ?? [])
      .slice(0, 3)
      .map((e) => `${e.instancePath || '$'} ${e.message}`)
      .join('; ')
  }

  check(ex: Exchange): Result {
    const path = ex.path.split('?')[0]
    const method = ex.method.toLowerCase()
    const matching = this.templates.filter((t) => matchTemplate(t, path))
    if (matching.length === 0) return { verdict: 'no_such_route', schemaChecked: false }
    const withMethod = matching.filter((t) => this.doc.paths[t][method])
    if (withMethod.length === 0) {
      return {
        verdict: 'wrong_method',
        schemaChecked: false,
        detail: `${matching[0]} serves ${Object.keys(this.doc.paths[matching[0]]).join(', ').toUpperCase()}`,
      }
    }
    // A route registered only under some configuration (`x-eex-condition`)
    // can shadow a broader one that serves the same path otherwise: accept
    // the exchange if any matching operation does.
    let first: Result | undefined
    for (const template of withMethod) {
      const r = this.checkOperation(ex, template, method)
      if (r.verdict === 'pass') return r
      first ??= r
      if (!this.doc.paths[template][method]['x-eex-condition']) break
    }
    return first as Result
  }

  private checkOperation(ex: Exchange, template: string, method: string): Result {
    const op = this.doc.paths[template][method]
    const operation = `${ex.method.toUpperCase()} ${template}`
    const declared = op.responses[String(ex.status)]
    if (!declared) {
      return {
        verdict: 'undeclared_status',
        operation,
        schemaChecked: false,
        detail: `status ${ex.status}; declared ${Object.keys(op.responses).join(', ')}`,
      }
    }
    let schemaChecked = false
    const request = Object.values(op.requestBody?.content ?? {})[0]
    if (
      request?.schema &&
      TYPED.has(request['x-eex-schema-source'] ?? '') &&
      ex.requestBody !== undefined &&
      ex.status < 400
    ) {
      schemaChecked = true
      const problem = this.validate(request.schema, ex.requestBody)
      if (problem) return { verdict: 'request_schema', operation, schemaChecked, detail: problem }
    }
    const response = Object.entries(declared.content ?? {}).find(([type]) => type.includes('json'))?.[1]
    if (response?.schema && TYPED.has(response['x-eex-schema-source'] ?? '')) {
      if (ex.responseBody === undefined) {
        return { verdict: 'response_not_json', operation, schemaChecked, detail: ex.contentType ?? '' }
      }
      schemaChecked = true
      const problem = this.validate(response.schema, ex.responseBody)
      if (problem) return { verdict: 'response_schema', operation, schemaChecked, detail: problem }
    }
    return { verdict: 'pass', operation, schemaChecked }
  }
}

export type Report = {
  exchanges: number
  passed: number
  pass_rate: number
  schema_checked: number
  by_verdict: Record<string, number>
  operations_seen: number
  failures: { exchange: string; verdict: Verdict; operation?: string; detail?: string; source?: string }[]
}

export function report(contract: Contract, exchanges: Exchange[]): Report {
  const by: Record<string, number> = {}
  const seen = new Set<string>()
  const failures: Report['failures'] = []
  let passed = 0
  let schemaChecked = 0
  for (const ex of exchanges) {
    const r = contract.check(ex)
    by[r.verdict] = (by[r.verdict] ?? 0) + 1
    if (r.operation) seen.add(r.operation)
    if (r.schemaChecked) schemaChecked++
    if (r.verdict === 'pass') passed++
    else {
      failures.push({
        exchange: `${ex.method.toUpperCase()} ${ex.path.split('?')[0]} -> ${ex.status}`,
        verdict: r.verdict,
        operation: r.operation,
        detail: r.detail,
        source: ex.source,
      })
    }
  }
  return {
    exchanges: exchanges.length,
    passed,
    pass_rate: exchanges.length ? Math.round((passed / exchanges.length) * 10000) / 10000 : 1,
    schema_checked: schemaChecked,
    by_verdict: Object.fromEntries(Object.entries(by).sort()),
    operations_seen: seen.size,
    failures,
  }
}

function parseJson(text: string | undefined): unknown {
  if (!text) return undefined
  try {
    return JSON.parse(text)
  } catch {
    return undefined
  }
}

/** Read a client's recorded requests: JSONL of Exchange objects (`path` or
 *  `url`; bodies as JSON values or strings) or a HAR file. Only /api/ calls
 *  are kept. */
export function readRecording(file: string): Exchange[] {
  const raw = readFileSync(file, 'utf8')
  const out: Exchange[] = []
  const push = (ex: Exchange) => {
    if (ex.path.startsWith('/api/')) out.push(ex)
  }
  const pathOf = (u: string) => {
    try {
      const url = new URL(u, 'http://x')
      return url.pathname + url.search
    } catch {
      return u
    }
  }
  if (raw.trimStart().startsWith('{') && raw.includes('"log"') && raw.includes('"entries"')) {
    const har = JSON.parse(raw) as {
      log: { entries: { request: { method: string; url: string; postData?: { text?: string } }; response: { status: number; content?: { text?: string; mimeType?: string; encoding?: string } } }[] }
    }
    for (const e of har.log.entries) {
      const text =
        e.response.content?.encoding === 'base64' && e.response.content.text
          ? Buffer.from(e.response.content.text, 'base64').toString('utf8')
          : e.response.content?.text
      push({
        method: e.request.method,
        path: pathOf(e.request.url),
        status: e.response.status,
        requestBody: parseJson(e.request.postData?.text),
        responseBody: parseJson(text),
        contentType: e.response.content?.mimeType,
      })
    }
    return out
  }
  for (const line of raw.split('\n')) {
    if (!line.trim()) continue
    const r = JSON.parse(line) as Record<string, unknown>
    const body = (v: unknown) => (typeof v === 'string' ? parseJson(v) : v === null ? undefined : v)
    push({
      method: String(r.method),
      path: pathOf(String(r.path ?? r.url)),
      status: Number(r.status),
      requestBody: body(r.requestBody ?? r.body),
      responseBody: body(r.responseBody ?? r.response),
      contentType: r.contentType as string | undefined,
      source: r.source as string | undefined,
    })
  }
  return out
}
