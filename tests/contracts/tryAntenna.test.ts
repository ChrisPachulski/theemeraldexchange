// The antenna TV demo (scripts/try-antenna.sh) signs a browser in as admin. These
// hold what keeps that on the owner's own computer.
import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { createServer, request, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { hkdfSync } from 'node:crypto'
import { jwtDecrypt } from 'jose'
import { afterEach, describe, expect, it } from 'vitest'
// @ts-expect-error plain JS, run by node without a build
import { DEMO_SUB, createDoor, isLocalHost, newSecret } from '../../scripts/try-antenna/door.mjs'
// @ts-expect-error plain JS, run by node without a build
import { CHANNELS, xmltv } from '../../scripts/try-antenna/guide.mjs'

const servers: Server[] = []
afterEach(() => servers.splice(0).forEach((s) => s.close()))
async function listen(s: Server): Promise<number> {
  servers.push(s)
  await new Promise<void>((r) => s.listen(0, '127.0.0.1', r))
  return (s.address() as AddressInfo).port
}
const ask = (port: number, path: string, headers: Record<string, string>) =>
  new Promise<{ status: number; cookies: string[] }>((ok, fail) => {
    request({ host: '127.0.0.1', port, path, headers }, (r) => {
      r.resume()
      ok({ status: r.statusCode ?? 0, cookies: r.headers['set-cookie'] ?? [] })
    }).on('error', fail).end()
  })

describe('the demo door', () => {
  it('signs in a page opened on this computer, with its own secret only', async () => {
    let reached = 0
    const gatewayPort = await listen(createServer((_q, r) => { reached++; r.end('ok') }))
    const secret = newSecret()
    const port = await listen(createDoor({ secret, gatewayPort }))
    const html = { accept: 'text/html' }

    const page = await ask(port, '/', { host: `localhost:${port}`, ...html })
    expect(page.cookies).toHaveLength(1)
    expect(page.cookies[0]).toMatch(/HttpOnly; SameSite=Lax$/)
    const token = page.cookies[0].split(';')[0].slice('eex.session='.length)
    const key = new Uint8Array(hkdfSync('sha256', secret, '', 'eex/session/v1', 32))
    expect((await jwtDecrypt(token, key)).payload).toMatchObject({ sub: DEMO_SUB, role: 'admin' })
    const other = new Uint8Array(hkdfSync('sha256', newSecret(), '', 'eex/session/v1', 32))
    await expect(jwtDecrypt(token, other)).rejects.toThrow()

    // API calls and media never carry a sign-in back.
    expect((await ask(port, '/api/me', { host: 'localhost', ...html })).cookies).toEqual([])
    reached = 0
    for (const host of ['evil.example', '192.0.2.7:8780', 'localhost.evil.example']) {
      const r = await ask(port, '/', { host, ...html })
      expect([r.status, r.cookies]).toEqual([421, []])
    }
    expect(reached).toBe(0)
    expect(isLocalHost(undefined)).toBe(false)
  })
})

describe('the demo stays out of deployments', () => {
  it('no other tracked file starts it, and no secret comes from outside', () => {
    const users = execFileSync('git', ['grep', '-l', '-e', 'try-antenna'], { encoding: 'utf8' }).trim().split('\n')
    expect(users.filter((f) => !/^(scripts\/try-antenna|tests\/contracts\/tryAntenna|README\.md$|THIRD-PARTY-LICENSES\.md$)/.test(f))).toEqual([])
    expect(readFileSync('scripts/try-antenna/door.mjs', 'utf8')).not.toContain('process.env')
    expect(readFileSync('scripts/try-antenna.sh', 'utf8')).toContain('-p "127.0.0.1:$PORT:$PORT"')
  })
})

describe('the made-up guide', () => {
  it('leaves no hole on any channel for three days', () => {
    const now = Date.UTC(2026, 11, 23, 10, 7)
    const xml: string = xmltv(now)
    const ms = (s: string) => Date.parse(s.replace(/^(....)(..)(..)(..)(..)(..) .*/, '$1-$2-$3T$4:$5:$6Z'))
    for (const c of CHANNELS as { number: string }[]) {
      const id = `try-${c.number.replace('.', '-')}.demo`
      const slots = [...xml.matchAll(new RegExp(`start="([^"]+)" stop="([^"]+)" channel="${id}"`, 'g'))].map((m) => [ms(m[1]), ms(m[2])])
      expect(slots[0][0]).toBeLessThanOrEqual(now)
      expect(slots.at(-1)![1]).toBeGreaterThanOrEqual(now + 72 * 3_600_000)
      for (let i = 1; i < slots.length; i++) expect(slots[i][0]).toBe(slots[i - 1][1])
    }
  })
})
