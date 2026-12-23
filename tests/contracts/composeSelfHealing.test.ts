// The three rules that let the deployment heal without a watchdog script
// (docs/operations/self-healing.md; tests/outage-replay replays the outages).
// A service added without them brings one of those outages back:
//   1. a fixed address and the shared extra_hosts list, so siblings resolve
//      through /etc/hosts when dockerd, and its DNS with it, is dead
//      (2026-12-05: six hours of 504);
//   2. no network_mode that joins another container's namespace
//      (2026-06-28: the tunnel left in a dead namespace; 2026-12-05/06: a
//      child started before its parent was ready);
//   3. restart: always, so a daemon restart brings everything back.

import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

const ROOT = resolve(__dirname, '../..')

function services(composePath: string): Map<string, string> {
  const lines = readFileSync(resolve(ROOT, composePath), 'utf8').split('\n')
  const from = lines.indexOf('services:')
  const out = new Map<string, string>()
  let name = ''
  for (const line of lines.slice(from + 1)) {
    if (/^[A-Za-z]/.test(line)) break
    const head = /^ {2}([A-Za-z0-9_-]+):\s*$/.exec(line)
    if (head) {
      name = head[1]
      out.set(name, '')
    } else if (name && !/^\s*#/.test(line)) {
      out.set(name, `${out.get(name)}${line}\n`)
    }
  }
  return out
}

function hostsList(composePath: string): Map<string, string> {
  const text = readFileSync(resolve(ROOT, composePath), 'utf8')
  const block = /^x-service-hosts: &service-hosts\n((?: {2}- .*\n)+)/m.exec(text)?.[1] ?? ''
  return new Map(
    [...block.matchAll(/- "([a-z-]+):\$\{[A-Z_]+:-[0-9.]+\}\.(\d+)"/g)].map((m) => [m[1], m[2]]),
  )
}

// cloudflared is the one service off the project network: it talks to the
// gateway through a socket and to nothing else.
const OFF_NETWORK = new Set(['cloudflared'])

describe.each(['docker-compose.yml', 'selfhost/docker-compose.yml'])('%s heals unaided', (composePath) => {
  const all = services(composePath)
  const hosts = hostsList(composePath)

  it('has services and a hosts list to check', () => {
    expect(all.size).toBeGreaterThanOrEqual(5)
    expect(hosts.size).toBeGreaterThanOrEqual(5)
  })

  it('no service joins another container’s network namespace', () => {
    expect([...all].filter(([, body]) => /^\s*network_mode:/m.test(body)).map(([n]) => n)).toEqual([])
  })

  it('every service restarts always', () => {
    expect([...all].filter(([, body]) => !/^ {4}restart: always$/m.test(body)).map(([n]) => n)).toEqual([])
  })

  it('every service on the project network has a fixed address and the hosts list', () => {
    const missing = [...all]
      .filter(([name]) => !OFF_NETWORK.has(name))
      .filter(([, body]) => !/ipv4_address: "\$\{[A-Z_]+:-[0-9.]+\}\.\d+"/.test(body) || !/^ {4}extra_hosts: \*service-hosts$/m.test(body))
      .map(([n]) => n)
    expect(missing).toEqual([])
  })

  it('the hosts list names each service at the address the service has', () => {
    const addressOf = (name: string) => /ipv4_address: "\$\{[A-Z_]+:-[0-9.]+\}\.(\d+)"/.exec(all.get(name) ?? '')?.[1]
    const wrong = [...hosts].filter(([name, last]) => all.has(name) && addressOf(name) !== last)
    expect(wrong).toEqual([])
    const addresses = [...all.keys()].map(addressOf).filter(Boolean)
    expect(new Set(addresses).size).toBe(addresses.length)
  })

  it('every sibling URL the services are given resolves from the hosts list', () => {
    const text = readFileSync(resolve(ROOT, composePath), 'utf8')
    const named = [...text.matchAll(/^\s+[A-Z_]+: "(?:\$\{[A-Z_]+:-)?[a-z]+:\/\/(?:[^@"/]*@)?([a-z][a-z0-9-]*):\d+/gm)].map((m) => m[1])
    expect(named.length).toBeGreaterThan(3)
    expect(named.filter((host) => !hosts.has(host))).toEqual([])
  })
})

describe('outside names do not go through Docker’s DNS either', () => {
  const all = services('docker-compose.yml')
  // Everything that looks up a name outside the stack: the gateway (TMDB,
  // Plex, *arr), iptv (the provider), media-core and the recommender (TMDB),
  // the transcoder (remote inputs) and cloudflared (Cloudflare's edge).
  it.each(['backend', 'recommender', 'media-core', 'iptv', 'transcoder', 'cloudflared'])('%s mounts the host resolver list', (name) => {
    expect(all.get(name)).toContain('- "${EEX_RESOLV_CONF:-/etc/resolv.conf}:/etc/resolv.conf:ro"')
  })
})

describe('the tunnel reaches the gateway through its socket only', () => {
  const all = services('docker-compose.yml')
  const backend = all.get('backend') ?? ''
  const tunnel = all.get('cloudflared') ?? ''

  it('the gateway binds the socket in the shared volume', () => {
    expect(backend).toContain('TUNNEL_SOCKET_PATH: "/run/eex-tunnel/gateway.sock"')
    expect(backend).toMatch(/^ {6}- tunnel-sock:\/run\/eex-tunnel$/m)
    expect(readFileSync(resolve(ROOT, 'Dockerfile'), 'utf8')).toMatch(/chown -R emerald:emerald \/app \/run\/eex-tunnel/)
  })

  it('cloudflared mounts it read-only and is on no network a sibling is on', () => {
    expect(tunnel).toMatch(/^ {6}- tunnel-sock:\/run\/eex-tunnel:ro$/m)
    expect(tunnel).toMatch(/^ {4}networks:\n {6}- tunnel-egress\n/m)
    expect(tunnel).not.toMatch(/extra_hosts|ipv4_address/)
  })

  it('nothing else mounts the socket', () => {
    const mounting = [...all].filter(([, body]) => body.includes('tunnel-sock:')).map(([n]) => n)
    expect(mounting.sort()).toEqual(['backend', 'cloudflared'])
  })
})
