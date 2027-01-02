// The self-healing topology (docker-compose.self-healing.yml) is opt-in.
// First half: an ordinary deploy must not notice it. scripts/deploy-nas.sh runs
// here against stub ssh/rsync/scp that only record what they were asked to do.
// Second half: once on, the merged compose config must keep the rules that let
// the deployment recover without a watchdog. A service added to
// docker-compose.yml without an overlay entry fails here.

import { execFileSync, spawnSync } from 'node:child_process'
import { chmodSync, cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'

const ROOT = resolve(__dirname, '../..')
const OVERLAY = 'docker-compose.self-healing.yml'
const ON = `COMPOSE_FILE=docker-compose.yml:${OVERLAY}\n`
const WATCHDOG = 'eex-cloudflared-watchdog.cron'
const tmp = mkdtempSync(join(tmpdir(), 'self-heal-'))
afterAll(() => rmSync(tmp, { recursive: true, force: true }))

const read = (path: string) => readFileSync(join(ROOT, path), 'utf8')

/** One deploy against stubs: exit code and every remote command, in order. */
function deploy(name: string, env: string, nas: { overlayOn?: boolean; unhealthy?: boolean; guarded?: boolean } = {}) {
  const dir = join(tmp, name)
  const bin = join(dir, 'bin')
  const repo = join(dir, 'repo')
  mkdirSync(bin, { recursive: true })
  mkdirSync(repo)
  for (const f of ['Dockerfile', 'docker-compose.yml', OVERLAY, '.dockerignore', 'Cargo.toml', 'Cargo.lock', 'LICENSE']) cpSync(join(ROOT, f), join(repo, f))
  cpSync(join(ROOT, 'scripts/deploy-nas.sh'), join(repo, 'scripts/deploy-nas.sh'))
  cpSync(join(ROOT, 'scripts/ci-gate.sh'), join(repo, 'scripts/ci-gate.sh'))
  const git = (...args: string[]) => execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', '-c', 'core.hooksPath=/dev/null', ...args], { cwd: repo })
  git('init', '-q')
  git('add', '.')
  git('commit', '-qm', 'x')
  const log = join(dir, 'log')
  const stub = (tool: string, body: string) => {
    writeFileSync(join(bin, tool), `#!/bin/sh\nprintf '%s\\n' "${tool} $*" >> '${log}'\n${body}\n`)
    chmodSync(join(bin, tool), 0o755)
  }
  if (nas.guarded) {
    const guard = join(repo, 'scripts/nas-safe-build.sh')
    writeFileSync(guard, `#!/bin/sh
printf 'guarded %s %s\\n' "$1" "$EEX_RELEASE" >> '${log}'
if [ "$1" = iptv ]; then exit 42; fi
`)
    chmodSync(guard, 0o755)
  }
  stub('rsync', '')
  stub('scp', '')
  stub('sleep', '')
  stub(
    'ssh',
    `case "$*" in
  *'bash -seu'*)
    script=$(cat)
    printf '%s\\n' "$script" >> '${log}'
    case "$script" in *'echo overlay'*) echo ${nas.overlayOn ? 'overlay' : 'plain'} ;; esac ;;
  *'theemeraldexchange-backend:rollback-'*) git rev-parse --short HEAD ;;
  *'/api/version'*) printf '{"release": "%s"}\\n' "$(git rev-parse --short HEAD)" ;;
  *'containers="exchange-backend'*) exit ${nas.unhealthy ? 3 : 0} ;;
esac`,
  )
  writeFileSync(join(dir, 'ytresolve'), 'x')
  const keys = ['TUNNEL_TOKEN', 'SESSION_SECRET', 'STREAM_TOKEN_SECRET', 'DEVICE_TOKEN_SECRET', 'INTERNAL_PRINCIPAL_SECRET', 'RECOMMENDER_EVENT_SECRET', 'ALLOWED_ORIGINS', 'SONARR_API_KEY', 'RADARR_API_KEY', 'SAB_API_KEY']
  writeFileSync(join(dir, 'env'), keys.map((k) => `${k}=${'x'.repeat(40)}\n`).join('') + env)
  const r = spawnSync('bash', ['scripts/deploy-nas.sh', '--skip-ci-gate', ...(nas.guarded ? ['--build-on-nas'] : [])], {
    cwd: repo,
    encoding: 'utf8',
    env: { PATH: `${bin}:${process.env.PATH}`, HOME: dir, TMPDIR: dir, NAS_HOST: 'nas.invalid', LOCAL_ENV: join(dir, 'env'), EEX_YTRESOLVE_BIN_SRC: join(dir, 'ytresolve') },
  })
  return { code: r.status, out: r.stdout + r.stderr, log: readFileSync(log, 'utf8') }
}

describe('an ordinary deploy', () => {
  const r = deploy('plain', '')

  it('finishes, ships docker-compose.yml alone and keeps the watchdog', () => {
    expect(r.out).toContain('Deployed commit')
    expect(r.code).toBe(0)
    expect(r.log.split('\n').filter((l) => /^(rsync|scp) /.test(l) && l.includes(OVERLAY))).toEqual([])
    expect(r.log).toContain("files='docker-compose.yml .env ")
    expect(r.log).toMatch(new RegExp(`printf .*> /boot/config/plugins/dynamix/${WATCHDOG}`))
    expect(r.log).not.toContain(`rm -f /boot/config/plugins/dynamix/${WATCHDOG}`)
  })

  it('keeps the live TV log before it replaces the container that holds it', () => {
    const kept = r.log.indexOf('docker logs exchange-iptv')
    expect(kept).toBeGreaterThan(-1)
    expect(r.log.indexOf('docker compose up -d --no-build')).toBeGreaterThan(kept)
  })

  it('routes the NAS fallback through the guard and recovers when a guarded build fails', () => {
    const r = deploy('guarded', '', { guarded: true })
    expect(r.code).toBe(42)
    expect(r.out).toContain('re-verified HEALTHY')
    expect(r.log).not.toContain('docker pull')
    const services = [...r.log.matchAll(/^guarded (\S+) [a-f0-9]{7,40}$/gm)].map((m) => m[1])
    expect(services).toEqual(['backend', 'recommender', 'media-core', 'iptv'])
  }, 60_000)

  it('has a compose file that still is the topology the tunnel is set up for', () => {
    const compose = read('docker-compose.yml')
    expect(compose).toMatch(/^ {2}cloudflared:[\s\S]*?^ {4}network_mode: "service:backend"$/m)
    expect(compose).not.toMatch(/TUNNEL_SOCKET_PATH|tunnel-sock|ipv4_address/)
  })
}, 60_000)

describe('a deploy with the overlay turned on', () => {
  it('ships it, snapshots it and retires the watchdog once the stack is healthy', () => {
    const r = deploy('on', ON)
    expect(r.code).toBe(0)
    expect(r.log).toMatch(new RegExp(`^rsync .*/${OVERLAY} `, 'm'))
    expect(r.log).toContain(`files='docker-compose.yml ${OVERLAY} .env `)
    expect(r.log.indexOf(`rm -f /boot/config/plugins/dynamix/${WATCHDOG}`)).toBeGreaterThan(r.log.indexOf('containers="exchange-backend'))
  }, 60_000)

  it('leaves the watchdog in place when it rolls back', () => {
    const r = deploy('sick', ON, { unhealthy: true })
    expect(r.code).toBe(3) // preserve the health gate's original failure status
    expect(r.out).toContain('ROLLBACK FAILED')
    expect(r.log).not.toContain(`rm -f /boot/config/plugins/dynamix/${WATCHDOG}`)
  }, 60_000)

  it('is not undone by a machine whose env file lacks the line', () => {
    const r = deploy('other-machine', '', { overlayOn: true })
    expect(r.code).toBe(1)
    expect(r.out).toContain('runs the self-healing topology')
    expect(r.log).not.toMatch(/^rsync /m)
  }, 60_000)
})

const [composeExe, ...composeArgs] = spawnSync('docker', ['compose', 'version']).status === 0
  ? ['docker', 'compose']
  : ['docker-compose']
const haveCompose = spawnSync(composeExe, [...composeArgs, 'version']).status === 0

// CI has compose; without it on a developer's machine there is nothing to merge with.
describe.runIf(haveCompose || process.env.CI)('the merged topology heals unaided', () => {
  type Service = {
    restart?: string
    network_mode?: string
    networks?: Record<string, { ipv4_address?: string } | null>
    extra_hosts?: string[]
    volumes?: { source?: string; target: string; read_only?: boolean }[]
    environment?: Record<string, string>
  }
  const config = (...files: string[]) =>
    JSON.parse(
      execFileSync(composeExe, [...composeArgs, '--env-file', '/dev/null', ...files.flatMap((f) => ['-f', f]), '--profile', '*', 'config', '--format', 'json'], {
        cwd: ROOT,
        encoding: 'utf8',
        env: { PATH: process.env.PATH, HOME: process.env.HOME },
        stdio: ['ignore', 'pipe', 'pipe'],
      }),
    ).services as Record<string, Service>
  let base: Record<string, Service> = {}
  let all: Record<string, Service> = {}
  let names: string[] = []
  beforeAll(() => {
    base = config('docker-compose.yml')
    all = config('docker-compose.yml', OVERLAY)
    names = Object.keys(all)
  })
  const address = (n: string) => all[n].networks?.default?.ipv4_address

  it('adds no service and loses none', () => {
    expect(names.length).toBeGreaterThanOrEqual(11)
    expect(names.sort()).toEqual(Object.keys(base).sort())
  })

  it('every service restarts always and none shares a network namespace', () => {
    expect(names.filter((n) => all[n].restart !== 'always')).toEqual([])
    expect(names.filter((n) => all[n].network_mode)).toEqual([])
  })

  it('every service but the tunnel has its own address and one list naming them all', () => {
    const inside = names.filter((n) => n !== 'cloudflared')
    const addresses = inside.map(address)
    expect(addresses.filter((a) => !a)).toEqual([])
    expect(new Set(addresses).size).toBe(inside.length)
    const hosts = all.backend.extra_hosts ?? []
    for (const n of inside) expect(all[n].extra_hosts, n).toEqual(hosts)
    for (const n of ['backend', 'recommender', 'media-core', 'iptv', 'transcoder', 'glitchtip', 'glitchtip-db', 'glitchtip-redis']) {
      expect(hosts.map((h) => h.replace(':', '='))).toContain(`${n}=${address(n)}`)
    }
  })

  it('whatever looks up outside names does so through the host', () => {
    for (const n of ['backend', 'recommender', 'media-core', 'iptv', 'transcoder', 'cloudflared']) {
      expect(all[n].volumes?.find((v) => v.target === '/etc/resolv.conf')?.read_only, n).toBe(true)
    }
  })

  it('only the gateway and the tunnel reach the socket, the tunnel read-only and with no other neighbour', () => {
    const mounts = names.filter((n) => all[n].volumes?.some((v) => v.target === '/run/eex-tunnel'))
    expect(mounts.sort()).toEqual(['backend', 'cloudflared'])
    expect(all.backend.environment?.TUNNEL_SOCKET_PATH).toBe('/run/eex-tunnel/gateway.sock')
    expect(all.cloudflared.volumes?.find((v) => v.target === '/run/eex-tunnel')?.read_only).toBe(true)
    expect(names.filter((n) => 'tunnel-egress' in (all[n].networks ?? {}))).toEqual(['cloudflared'])
    expect(Object.keys(all.cloudflared.networks ?? {})).toEqual(['tunnel-egress'])
    expect(read('Dockerfile')).toMatch(/chown -R emerald:emerald \/app \/run\/eex-tunnel/)
  })

  it('Tailscale serves the backend by name', () => {
    const config = all.tailscale.volumes?.filter((v) => v.target === '/config/serve.json') ?? []
    expect(config.length).toBe(1)
    expect(readFileSync(config[0].source ?? '', 'utf8')).toContain('"http://backend:3001"')
  })

  it('keeps every mount the services had', () => {
    for (const n of names) {
      const targets = all[n].volumes?.map((v) => v.target) ?? []
      expect(targets, n).toEqual(expect.arrayContaining((base[n].volumes ?? []).map((v) => v.target)))
    }
  })
})
