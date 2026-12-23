// The only way in to the demo: a small server on this computer that signs the
// browser in and passes everything on to the demo's gateway.
//
// It is not a login route of the product. It writes the same `eex.session`
// cookie the gateway writes (crates/auth/src/session.rs), which works only
// because it holds the random secret this run started its own gateway with. The
// secret is made here, never read from the environment or a file, so it cannot
// be pointed at another server.

import { createCipheriv, hkdfSync, randomBytes } from 'node:crypto'
import { createServer, request } from 'node:http'

/** The demo's one account, an admin only because the demo's gateway is told so. */
export const DEMO_SUB = 'local:01TRYANTENNADEMZ0000000000'

const b64 = (b) => Buffer.from(b).toString('base64url')
const DAY = 86_400

export const newSecret = () => randomBytes(32).toString('hex')

export function mintSession(secret, nowSecs) {
  const key = new Uint8Array(hkdfSync('sha256', secret, '', 'eex/session/v1', 32))
  const header = b64(JSON.stringify({ alg: 'dir', enc: 'A256GCM' }))
  const iv = randomBytes(12)
  const cipher = createCipheriv('aes-256-gcm', key, iv)
  cipher.setAAD(Buffer.from(header))
  const claims = { sub: DEMO_SUB, username: 'Demo', role: 'admin', auth_mode: 'local', iat: nowSecs, exp: nowSecs + DAY }
  const text = Buffer.concat([cipher.update(JSON.stringify(claims)), cipher.final()])
  return [header, '', b64(iv), b64(text), b64(cipher.getAuthTag())].join('.')
}

/** Only names of this computer: a web page cannot reach the demo by pointing
 *  its own domain name at 127.0.0.1. */
export const isLocalHost = (host) => /^(localhost|127\.0\.0\.1)(:\d+)?$/i.test(host ?? '')

/** @param {{ secret: string, gatewayPort: number }} o */
export function createDoor({ secret, gatewayPort }) {
  return createServer((req, res) => {
    if (!isLocalHost(req.headers.host)) {
      res.writeHead(421, { 'content-type': 'text/plain' })
      res.end('This demo answers only on localhost.\n')
      return
    }
    const opensPage = req.method === 'GET' && (req.headers.accept ?? '').includes('text/html')
    const up = request(
      { host: '127.0.0.1', port: gatewayPort, method: req.method, path: req.url, headers: req.headers },
      (from) => {
        const headers = { ...from.headers }
        if (opensPage && !req.url.startsWith('/api/')) {
          const cookie = `eex.session=${mintSession(secret, Math.floor(Date.now() / 1000))}; Max-Age=${DAY}; Path=/; HttpOnly; SameSite=Lax`
          headers['set-cookie'] = [...(from.headers['set-cookie'] ?? []), cookie]
        }
        res.writeHead(from.statusCode ?? 502, headers)
        from.pipe(res)
        from.on('error', () => res.destroy())
      },
    )
    up.on('error', () => {
      if (res.headersSent) return res.destroy()
      res.writeHead(502, { 'content-type': 'text/plain' })
      res.end('The demo is still starting, or has stopped.\n')
    })
    // A viewer who leaves must not keep a tuner: drop the gateway's side too.
    res.on('close', () => up.destroy())
    req.pipe(up)
  })
}
