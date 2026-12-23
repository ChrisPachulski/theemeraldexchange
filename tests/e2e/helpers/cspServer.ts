import { createReadStream, existsSync, readFileSync, statSync } from 'node:fs'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

// Serves a built SPA the way Netlify does, but with the full policy ENFORCED
// as a real response header, whatever netlify.toml currently does with it.
// The browser reports each violation back (workers included) through a
// report-uri added here.
//
// Run directly, it serves ./dist for the whole mocked tier:
//   npm run build:spa && PW_CSP=1 npm run test:e2e

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..')
const REPORTS = '/__csp-report'
export const PROD_API = 'https://api.theemeraldexchange.com'

const TYPES: Record<string, string> = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript',
  '.css': 'text/css',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.svg': 'image/svg+xml',
  '.mp4': 'video/mp4',
  '.webm': 'video/webm',
}

export type Violation = { directive: string; blocked: string; document: string; source: string }

export function fullPolicy(): string {
  return readFileSync(path.join(ROOT, 'crates/gateway/src/csp.txt'), 'utf8')
}

/** `apiOrigin` stands in for the production API, which no test may contact. */
export async function serveWithPolicy(dist: string, port = 0, apiOrigin = PROD_API) {
  const violations: Violation[] = []
  const policy = `${fullPolicy().replaceAll(PROD_API, apiOrigin)}; report-uri ${REPORTS}`
  const server = createServer((req, res) => {
    const pathname = decodeURIComponent(new URL(req.url ?? '/', 'http://x').pathname)
    if (pathname === REPORTS) {
      let body = ''
      req.on('data', (c) => (body += c))
      req.on('end', () => {
        const r = JSON.parse(body)['csp-report'] ?? {}
        const v = {
          directive: r['effective-directive'] ?? r['violated-directive'],
          blocked: r['blocked-uri'],
          document: r['document-uri'],
          source: `${r['source-file'] ?? ''}:${r['line-number'] ?? ''}`,
        }
        violations.push(v)
        console.error('CSP violation', JSON.stringify(v))
        res.writeHead(204).end()
      })
      return
    }
    res.setHeader('Content-Security-Policy', policy)
    if (pathname.startsWith('/api/')) return void res.writeHead(502).end()
    const asked = path.join(dist, path.normalize(pathname))
    const file =
      asked.startsWith(dist) && existsSync(asked) && statSync(asked).isFile() ? asked : path.join(dist, 'index.html')
    res.setHeader('Content-Type', TYPES[path.extname(file)] ?? 'application/octet-stream')
    createReadStream(file).pipe(res)
  })
  await new Promise<void>((resolve) => server.listen(port, 'localhost', resolve))
  return {
    url: `http://localhost:${(server.address() as AddressInfo).port}`,
    violations,
    close: () => new Promise((resolve) => server.close(resolve)),
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { url } = await serveWithPolicy(path.join(ROOT, 'dist'), Number(process.env.PORT ?? 5173))
  console.log(`serving dist with the full policy enforced on ${url}`)
}
