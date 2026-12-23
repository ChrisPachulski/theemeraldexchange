// selfhost/install.sh against a stub `docker`: which bundle it installs, and
// the away-from-home step (Tailscale). The real thing, with real Tailscale
// clients, is tests/remote-lab/run.sh.

import { describe, it, expect, afterEach } from 'vitest'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { dirname, resolve, join } from 'node:path'
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'

const repo = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const KEY = 'tskey-auth-kStub0CNTRL-NotARealKeyNotARealKey'
const LINK = 'https://login.tailscale.com/a/0123456789ab'

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
})

// `tailscale status --json` as v1.94 prints it (indented, peers nested).
const status = (state: string, o: { link?: string; cert?: string } = {}) =>
  JSON.stringify(
    {
      Version: '1.94.1',
      TUN: false,
      BackendState: state,
      HaveNodeKey: true,
      AuthURL: o.link ?? '',
      TailscaleIPs: state === 'Running' ? ['100.64.0.2'] : null,
      Self: { ID: '1', HostName: 'emerald', DNSName: state === 'Running' ? 'emerald.tail1234.ts.net.' : '', Online: true },
      Health: [],
      CertDomains: o.cert ? [o.cert] : null,
      Peer: { k: { ID: '2', HostName: 'phone', DNSName: 'phone.tail1234.ts.net.' } },
    },
    null,
    2,
  )

const STUB = `#!/bin/sh
echo "profiles=\${COMPOSE_PROFILES-unset} $*" >> "$STUB/calls"
env >> "$STUB/env"
case "$*" in
  *" version") exit 0 ;;
  "context inspect"*) echo "\${FAKE_HOST:-unix:///var/run/docker.sock}"; exit 0 ;;
  *"printenv EEX_RELEASE") echo v1.2.0; exit 0 ;;
  *"updater selftest") [ ! -f "$STUB/no-key" ] || exit 4; [ ! -f "$STUB/broken-updater" ] || exit 1; exit 0 ;;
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

describe('install.sh: away from home', () => {
  it('an auth key turns it on, prints the address, and stays out of the output', () => {
    const b = box()
    b.statuses(status('NoState'), status('Running', { cert: 'emerald.tail1234.ts.net' }))
    const r = b.run({ TS_AUTHKEY: KEY })
    expect(r.code).toBe(0)
    expect(r.out).toContain('https://emerald.tail1234.ts.net\n')
    expect(r.out).toContain('ABCD-EFGH')
    expect(r.out).not.toContain(KEY)
    // Nor on any command line or in any child's environment: only in .env.
    expect(b.calls()).not.toContain(KEY)
    expect(b.childEnv()).not.toContain(KEY)
    expect(b.env()).toContain(`\nTS_AUTHKEY=${KEY}\n`)
    expect(b.envMode()).toBe('600')
    // A later plain `docker compose up -d` keeps it.
    expect(b.env()).toMatch(/^COMPOSE_PROFILES=remote$/m)
  })

  it('without a key it prints the sign-in link and does not wait when nobody is there', () => {
    const b = box()
    b.statuses(status('NeedsLogin'), status('NeedsLogin', { link: LINK }))
    const r = b.run({ EMERALD_REMOTE: '1' })
    expect(r.code).toBe(0)
    expect(r.out).toContain(`\n    ${LINK}\n`)
    expect(r.out).not.toContain('did not accept')
  })

  it('waits for the sign-in when asked to, then prints the address', () => {
    const b = box()
    const waiting = status('NeedsLogin', { link: LINK })
    b.statuses(waiting, waiting, status('Running', { cert: 'emerald.tail1234.ts.net' }))
    const r = b.run({ EMERALD_REMOTE: '1', EMERALD_REMOTE_WAIT: '10' })
    expect(r.code).toBe(0)
    expect(r.out.split(LINK)).toHaveLength(2)
    expect(r.out).toContain('https://emerald.tail1234.ts.net\n')
  })

  it('a refused key is named as such and falls back to the link', () => {
    const b = box()
    b.statuses(status('NeedsLogin', { link: LINK }))
    const r = b.run({ TS_AUTHKEY: KEY })
    expect(r.code).toBe(0)
    expect(r.out).toContain('did not accept the auth key')
    expect(r.out).toContain(LINK)
    expect(r.out).not.toContain(KEY)
  })

  it('HTTPS switched off in the tailnet: says which setting, and where', () => {
    const b = box()
    b.statuses(status('Running'))
    const r = b.run({ TS_AUTHKEY: KEY })
    expect(r.code).toBe(0)
    expect(r.out).toContain('https://login.tailscale.com/admin/dns')
    expect(r.out).toContain('Enable HTTPS')
    expect(r.out).toContain('https://emerald.tail1234.ts.net\n')
    expect(r.out).not.toContain('Away from home, open')
  })

  it('never ready: gives up in time and the install still succeeds', () => {
    const b = box()
    const t0 = Date.now()
    const r = b.run({ EMERALD_REMOTE: '1', EMERALD_REMOTE_WAIT: '2' })
    expect(r.code).toBe(0)
    expect(Date.now() - t0).toBeLessThan(10_000)
    expect(r.out).toContain('is running. Open:')
    expect(r.out).toContain('not ready yet')
  })

  it('a status command that hangs is cut off', () => {
    const b = box()
    b.flag('hang')
    const r = b.run({ EMERALD_REMOTE: '1', EMERALD_REMOTE_WAIT: '1' })
    expect(r.code).toBe(0)
    expect(r.out).toContain('not ready yet')
  }, 30_000)

  it('Tailscale failing to start does not fail the install, nor is it part of the server start', () => {
    const b = box()
    b.flag('up-fails')
    const r = b.run({ EMERALD_REMOTE: '1' })
    expect(r.code).toBe(0)
    expect(r.out).toContain('the server itself is running')
    expect(b.calls()).toMatch(/^profiles= compose -f docker-compose\.one\.yml pull$/m)
    expect(b.calls()).toMatch(/^profiles= compose -f docker-compose\.one\.yml up -d --wait$/m)
  })

  it('is added to an existing install by a re-run, and kept by the next one', () => {
    const b = box()
    b.statuses(status('Running', { cert: 'emerald.tail1234.ts.net' }))
    const first = b.run()
    expect(first.code).toBe(0)
    expect(first.out).toContain('EMERALD_REMOTE=1')
    expect(b.calls()).not.toContain('up -d tailscale')
    expect(b.run({ EMERALD_REMOTE: '1' }).out).toContain('https://emerald.tail1234.ts.net\n')
    expect(b.run().out).toContain('https://emerald.tail1234.ts.net\n')
    expect(b.env().match(/^COMPOSE_PROFILES=/gm)).toHaveLength(1)
  })

  it('a key that could break out of .env is refused, not written', () => {
    const b = box()
    b.statuses(status('NeedsLogin', { link: LINK }))
    const r = b.run({ TS_AUTHKEY: 'tskey-$(id)\nADMIN_SUBS=x' })
    expect(r.code).toBe(0)
    expect(r.out).toContain('does not look like')
    expect(r.out).not.toContain('$(id)')
    expect(b.env()).not.toMatch(/^ADMIN_SUBS=x/m)
    expect(r.out).toContain(LINK)
  })

  it('both bundles sign in once, publish no port, and the one-container one shares no namespace', () => {
    for (const f of ['docker-compose.yml', 'selfhost/docker-compose.yml', 'selfhost/docker-compose.one.yml']) {
      const text = readFileSync(join(repo, f), 'utf8')
      const start = text.indexOf('\n  tailscale:\n') + 1
      const svc = text.slice(start).split(/\n(?=(?: {2})?[A-Za-z#])/)[0]
      expect(svc, f).toContain('TS_AUTH_ONCE: "true"')
      expect(svc, f).not.toMatch(/^ {4}ports:/m)
    }
    const one = readFileSync(join(repo, 'selfhost/docker-compose.one.yml'), 'utf8')
    expect(one).not.toContain('network_mode')
    expect(one).toContain('"Proxy": "http://emerald:3001"')
  })
})

describe('install.sh: automatic updates', () => {
  const updaterUp = /-p emerald-updater -f docker-compose\.updater\.yml up -d$/m
  // The template folder has no release key yet; a release that can be trusted does.
  const signed = () => {
    const src = mkdtempSync(join(tmpdir(), 'selfhost-signed-'))
    dirs.push(src)
    for (const f of ['docker-compose.one.yml', 'docker-compose.yml', 'docker-compose.updater.yml', '.env.example', 'tailscale-serve.json'])
      writeFileSync(join(src, f), readFileSync(join(repo, 'selfhost', f)))
    writeFileSync(join(src, 'release-signing.pub'), 'a key\n')
    return { EMERALD_SOURCE: src }
  }

  it('a new install of a signed release gets them, and says how to switch them off', () => {
    const b = box()
    const r = b.run(signed())
    expect(r.code).toBe(0)
    expect(r.out).toContain('Automatic updates are on')
    expect(r.out).toContain('EMERALD_UPDATES=off')
    expect(r.out).toContain('v1.2.0 is running')
    expect(b.calls()).toMatch(updaterUp)
    expect(b.env()).toMatch(/^EMERALD_UPDATES=on$/m)
    expect(b.env()).toMatch(new RegExp(`^EMERALD_DIR=${b.server}$`, 'm'))
    expect(b.env()).toMatch(/^EMERALD_UTC_OFFSET=[+-]\d{4}$/m)
    expect(b.envMode()).toBe('600')
    // The server (another user) must be able to read what the updater reports.
    expect((statSync(join(b.server, 'updates')).mode & 0o777).toString(8)).toBe('755')
  })

  it('without a release key they are plainly off and nothing is started or pulled for them', () => {
    const b = box()
    const src = signed().EMERALD_SOURCE
    rmSync(join(src, 'release-signing.pub'))
    const r = b.run({ EMERALD_SOURCE: src })
    expect(r.code).toBe(0)
    expect(r.out).toContain('Automatic updates are off: this release is not signed yet.')
    expect(b.calls()).not.toContain('docker-compose.updater.yml')
    expect(b.has('docker-compose.updater.yml')).toBe(false)
  })

  it('an updater image without a key is not started either', () => {
    const b = box()
    b.flag('no-key')
    const r = b.run(signed())
    expect(r.code).toBe(0)
    expect(r.out).toContain('not signed yet')
    expect(b.calls()).not.toMatch(updaterUp)
  })

  it('an existing install is offered them, unchanged, and gets them when it asks', () => {
    const b = box()
    b.write('.env', `COMPOSE_FILE=docker-compose.one.yml\nMEDIA_PATH=/m\n`)
    b.write('docker-compose.one.yml', '# as installed long ago\n')
    const src = signed()
    const offered = b.run(src)
    expect(offered.code).toBe(0)
    expect(offered.out).toContain('EMERALD_UPDATES=on')
    expect(b.calls()).not.toContain('docker-compose.updater.yml')
    expect(b.env()).not.toContain('EMERALD_UPDATES')
    const asked = b.run({ ...src, EMERALD_UPDATES: 'on' })
    expect(asked.out).toContain('Automatic updates are on')
    expect(b.calls()).toMatch(updaterUp)
    expect(readFileSync(join(b.server, 'docker-compose.one.yml'), 'utf8')).toBe('# as installed long ago\n')
  })

  it('off is remembered, and stops an updater that runs', () => {
    const b = box()
    const src = signed()
    b.run(src)
    const r = b.run({ ...src, EMERALD_UPDATES: 'off' })
    expect(r.code).toBe(0)
    expect(b.calls()).toMatch(/docker-compose\.updater\.yml down$/m)
    const calls = b.calls().length
    expect(b.run(src).out).toContain('Automatic updates are off')
    expect(b.calls().slice(calls)).not.toMatch(updaterUp)
    expect(b.env().match(/^EMERALD_UPDATES=/gm)).toHaveLength(1)
  })

  it('images of the household and a Docker elsewhere leave them off', () => {
    const own = box()
    expect(own.run({ ...signed(), EMERALD_IMAGE: 'mine:1' }).out).toContain('images of your own')
    expect(own.calls()).not.toMatch(updaterUp)
    const far = box()
    expect(far.run({ ...signed(), DOCKER_HOST: 'tcp://nas:2375' }).out).toContain('another machine')
    expect(far.calls()).not.toMatch(updaterUp)
  })

  it('trouble with the updater does not fail the install', () => {
    const b = box()
    b.flag('broken-updater')
    const r = b.run(signed())
    expect(r.code).toBe(0)
    expect(r.out).toContain('could not be set up just now; the server itself is fine')
    expect(r.out).toContain('is running. Open:')
    expect(b.calls()).not.toMatch(updaterUp)
  })

  it('shows how the last update ended', () => {
    const b = box()
    const src = signed()
    b.run(src)
    b.write('updates/status.json', JSON.stringify({ automatic: 'on', last: { at: 1, reason: 'x', result: 'sent_back', version: '1.3.0' } }, null, 2))
    expect(b.run(src).out).toContain('Last update: 1.3.0 did not work and was sent back.')
  })

  it('the container with the Docker socket cannot be reached and stands alone', () => {
    const text = readFileSync(join(repo, 'selfhost/docker-compose.updater.yml'), 'utf8')
    expect(text).toMatch(/^ {4}network_mode: none$/m)
    expect(text).not.toMatch(/^ {4}ports:/m)
    for (const f of ['docker-compose.yml', 'docker-compose.one.yml'])
      expect(readFileSync(join(repo, 'selfhost', f), 'utf8'), f).not.toContain('docker.sock')
  })
})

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
