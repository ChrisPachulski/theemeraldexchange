// The internal-principal bearer the gateway forwards with every request
// (crates/emerald-contracts/src/{jwe,hkdf,internal_principal}.rs): a compact
// JWE, alg "dir", enc "A256GCM", key = HKDF-SHA256(secret, no salt, info), 60 s.
import { createCipheriv, createDecipheriv, hkdfSync, randomBytes, randomUUID } from 'node:crypto'

const b64 = (b) => Buffer.from(b).toString('base64url')
const keyOf = (secret) => Buffer.from(hkdfSync('sha256', secret, '', 'eex/internal-principal/v1', 32))

export function mintBearer(secret, { sub = 'plex:42', role = 'admin', now = Date.now() } = {}) {
  const iat = Math.floor(now / 1000)
  const claims = {
    iss: 'eex', sub, role, auth_mode: 'plex', server_id: 'bench', device_id: null,
    req_id: randomUUID(), iat, exp: iat + 60,
  }
  const header = b64(JSON.stringify({ alg: 'dir', enc: 'A256GCM', kid: 'internal-v1' }))
  const iv = randomBytes(12)
  const c = createCipheriv('aes-256-gcm', keyOf(secret), iv)
  c.setAAD(Buffer.from(header, 'ascii'))
  const ct = Buffer.concat([c.update(JSON.stringify(claims)), c.final()])
  return `Bearer ${header}..${b64(iv)}.${b64(ct)}.${b64(c.getAuthTag())}`
}

/** Tests only. */
export function openBearer(secret, bearer) {
  const [header, , iv, ct, tag] = bearer.slice('Bearer '.length).split('.')
  const d = createDecipheriv('aes-256-gcm', keyOf(secret), Buffer.from(iv, 'base64url'))
  d.setAAD(Buffer.from(header, 'ascii'))
  d.setAuthTag(Buffer.from(tag, 'base64url'))
  return JSON.parse(Buffer.concat([d.update(Buffer.from(ct, 'base64url')), d.final()]).toString())
}
