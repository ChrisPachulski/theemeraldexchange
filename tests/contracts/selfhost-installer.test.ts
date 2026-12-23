// selfhost/install.sh against a stub `docker`: which bundle it installs.

import { describe, it, expect, afterEach } from 'vitest'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { dirname, resolve, join } from 'node:path'
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'

const repo = resolve(dirname(fileURLToPath(import.meta.url)), '../..')

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
})

const STUB = `#!/bin/sh
echo "profiles=\${COMPOSE_PROFILES-unset} $*" >> "$STUB/calls"
env >> "$STUB/env"
case "$*" in
  *" version") exit 0 ;;
  *"cat "*claim-code) cat; echo ABCD-EFGH; exit 0 ;;
  *"up -d tailscale") [ ! -f "$STUB/up-fails" ] || { echo "pull access denied" >&2; exit 1; } ;;
  *"tailscale status --json")
    [ ! -f "$STUB/hang" ] || exec sleep 60
    cat >/dev/null
    n=$(cat "$STUB/n" 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > "$STUB/n"
    while [ "$n" -gt 0 ] && [ ! -f "$STUB/status.$n" ]; do n=$((n - 1)); done
    [ "$n" -gt 0 ] || exit 1
    cat "$STUB/status.$n" ;;
esac
exit 0
`

function box() {
  const root = mkdtempSync(join(tmpdir(), 'selfhost-installer-'))
  dirs.push(root)
  const [server, bin, stub, media] = ['server', 'bin', 'stub', 'media'].map((n) => join(root, n))
  for (const d of [server, bin, stub, media]) mkdirSync(d)
  writeFileSync(join(bin, 'docker'), STUB)
  chmodSync(join(bin, 'docker'), 0o755)
  return {
    server,
    // The nth answer to `tailscale status`; the last one repeats.
    statuses: (...s: string[]) => s.forEach((v, i) => writeFileSync(join(stub, `status.${i + 1}`), v + '\n')),
    flag: (name: string) => writeFileSync(join(stub, name), ''),
    calls: () => readFileSync(join(stub, 'calls'), 'utf8'),
    childEnv: () => readFileSync(join(stub, 'env'), 'utf8'),
    env: () => readFileSync(join(server, '.env'), 'utf8'),
    has: (f: string) => existsSync(join(server, f)),
    write: (f: string, text: string) => writeFileSync(join(server, f), text),
    envMode: () => (statSync(join(server, '.env')).mode & 0o777).toString(8),
    // Piped, as from curl: a child that read stdin would eat the script.
    run: (env: Record<string, string> = {}) => {
      const r = spawnSync('sh', ['-s', '--', media], {
        cwd: server,
        input: readFileSync(join(repo, 'selfhost/install.sh')),
        env: { PATH: `${bin}:${process.env.PATH}`, HOME: root, STUB: stub, EMERALD_SOURCE: join(repo, 'selfhost'), ...env },
        encoding: 'utf8',
        timeout: 25_000,
      })
      return { code: r.status, out: r.stdout + r.stderr }
    },
  }
}

describe('install.sh: which bundle', () => {
  it('installs one container by default', () => {
    const b = box()
    expect(b.run().code).toBe(0)
    expect(b.has('docker-compose.one.yml')).toBe(true)
    expect(b.has('docker-compose.yml')).toBe(false)
    expect(b.env()).toMatch(/^COMPOSE_FILE=docker-compose\.one\.yml$/m)
  })

  it('EMERALD_BUNDLE=services still installs the five containers', () => {
    const b = box()
    expect(b.run({ EMERALD_BUNDLE: 'services' }).code).toBe(0)
    expect(b.has('docker-compose.yml')).toBe(true)
    expect(b.has('docker-compose.one.yml')).toBe(false)
    expect(b.env()).toMatch(/^SESSION_SECRET=.{32,}$/m)
  })

  it('a five-container install keeps its bundle on a re-run, and is told so', () => {
    const b = box()
    b.run({ EMERALD_BUNDLE: 'services' })
    const before = b.env()
    const r = b.run()
    expect(r.code).toBe(0)
    expect(r.out).toContain('five-container')
    expect(b.has('docker-compose.one.yml')).toBe(false)
    expect(b.env()).toBe(before)
  })

  it('still knows a five-container install whose compose file was moved aside', () => {
    const b = box()
    b.write('.env', 'SESSION_SECRET=set-by-an-earlier-install\n')
    const r = b.run()
    expect(r.code).toBe(0)
    expect(b.has('docker-compose.yml')).toBe(true)
    expect(b.has('docker-compose.one.yml')).toBe(false)
  })

  it.each([
    ['services', 'one'],
    ['one', 'services'],
  ])('refuses to put a second server beside an installed one (%s, asked for %s)', (installed, asked) => {
    const b = box()
    b.run({ EMERALD_BUNDLE: installed })
    const before = b.env()
    const calls = b.calls().length
    const r = b.run({ EMERALD_BUNDLE: asked })
    expect(r.code).toBe(1)
    expect(r.out).toContain('already holds')
    expect(b.env()).toBe(before)
    expect(b.calls().slice(calls)).not.toMatch(/ (up|pull)/)
    expect(b.run({ EMERALD_BUNDLE: installed }).code).toBe(0)
  })
})
