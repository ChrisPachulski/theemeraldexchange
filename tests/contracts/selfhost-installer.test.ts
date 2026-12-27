// selfhost/install.sh against a stub `docker`: which bundle it installs, and
// the away-from-home step (Tailscale). The real thing, with real Tailscale
// clients, is tests/remote-lab/run.sh.

import { describe, it, expect, afterEach } from 'vitest'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { dirname, resolve, join } from 'node:path'
import {
  chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, statSync, symlinkSync,
  writeFileSync,
} from 'node:fs'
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
  *"compose up --help") [ -f "$STUB/no-compose" ] || echo "      --wait   Wait for services"; exit 0 ;;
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
  // The shell's pwd resolves macOS's /var -> /private/var symlink.
  const root = mkdtempSync(join(realpathSync(tmpdir()), 'selfhost-installer-'))
  dirs.push(root)
  const [server, bin, stub, media] = ['server', 'bin', 'stub', 'media'].map((n) => join(root, n))
  for (const d of [server, bin, stub, media]) mkdirSync(d)
  let system = process.env.PATH ?? ''
  writeFileSync(join(bin, 'docker'), STUB)
  chmodSync(join(bin, 'docker'), 0o755)
  return {
    server,
    media,
    // A command found before the stub docker's.
    tool: (name: string, text: string) => {
      if (name === 'docker') copyFileSync(join(bin, 'docker'), join(stub, 'docker'))
      if (name === 'docker') chmodSync(join(stub, 'docker'), 0o755)
      writeFileSync(join(bin, name), text)
      chmodSync(join(bin, name), 0o755)
    },
    // A PATH of links to every system tool but this one.
    hide: (name: string) => {
      const tools = join(root, 'tools')
      mkdirSync(tools)
      // By name, not existsSync: that says no to a link whose target is gone.
      const linked = new Set([name])
      for (const d of ['/bin', '/usr/bin']) {
        for (const f of readdirSync(d)) {
          if (linked.has(f)) continue
          linked.add(f)
          symlinkSync(join(d, f), join(tools, f))
        }
      }
      rmSync(join(bin, name), { force: true })
      system = tools
    },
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
    run: (env: Record<string, string> = {}, folder = media) => {
      const r = spawnSync('/bin/sh', ['-s', '--', folder], {
        cwd: server,
        input: readFileSync(join(repo, 'selfhost/install.sh')),
        env: { PATH: `${bin}:${system}`, MEDIA_DIR: media, BUNDLE: join(repo, 'selfhost'), HOME: root, STUB: stub, EMERALD_SOURCE: join(repo, 'selfhost'), ...env },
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
    for (const f of ['selfhost/docker-compose.yml', 'selfhost/docker-compose.one.yml']) {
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
  const updaterUp = /-f docker-compose\.updater\.yml -p emerald-updater up -d$/m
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
    expect(r.out).toMatch(/3 days.*idle/)
    expect(r.out).toMatch(/7 days.*quiet hours/)
    expect(r.out).toMatch(/interrupt.*recording/)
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
    expect(b.calls()).toMatch(/docker-compose\.updater\.yml -p emerald-updater down$/m)
    const calls = b.calls().length
    expect(b.run(src).out).toContain('Automatic updates are off')
    expect(b.calls().slice(calls)).not.toMatch(updaterUp)
    expect(b.env().match(/^EMERALD_UPDATES=/gm)).toHaveLength(1)
  })

  it('images of the household leave them off', () => {
    const own = box()
    expect(own.run({ ...signed(), EMERALD_IMAGE: 'mine:1' }).out).toContain('images of your own')
    expect(own.calls()).not.toMatch(updaterUp)
  })

  it.each([
    ['Darwin', 'DOCKER_HOST', 'tcp://nas:2375'],
    ['Darwin', 'FAKE_HOST', 'ssh://nas'],
    ['Linux', 'FAKE_HOST', 'tcp://nas:2375'],
  ])('never starts a socket updater on a remote daemon (%s %s %s)', (os, source, endpoint) => {
    const b = box()
    b.tool('uname', `#!/bin/sh\necho ${os}\n`)
    const r = b.run({ ...signed(), [source]: endpoint })
    expect(r.code).toBe(0)
    expect(r.out).toContain('another machine')
    expect(b.calls()).not.toContain('docker-compose.updater.yml')
    expect(b.env()).not.toContain('EMERALD_DIR=')
  })

  it.each([
    ['Darwin', 'unix:///home/test/.docker/run/docker.sock', ''],
    ['Linux', 'unix:///run/user/1000/docker.sock', '/run/user/1000/docker.sock'],
  ])('maps a local socket for the updater on %s', (os, endpoint, socket) => {
    const b = box()
    b.tool('uname', `#!/bin/sh\necho ${os}\n`)
    const r = b.run({ ...signed(), FAKE_HOST: endpoint })
    expect(r.code).toBe(0)
    expect(b.calls()).toMatch(updaterUp)
    expect(b.env().match(/^EMERALD_DOCKER_SOCK=(.*)$/m)?.[1] ?? '').toBe(socket)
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

  it.each(['one', 'services'])('creates a private .updater folder before starting the updater (%s)', (bundle) => {
    const b = box()
    b.tool('docker', `#!/bin/sh
case "$*" in
  *"docker-compose.updater.yml"*"up -d")
    if [ -L .updater ] || [ ! -d .updater ]; then
      echo "updater-dir-before-up=missing" >> "$STUB/calls"
      exit 1
    fi
    mode=$(ls -ld .updater | awk '{print $1}')
    echo "updater-dir-before-up=$mode" >> "$STUB/calls"
    ;;
esac
exec "$STUB/docker" "$@"
`)
    const r = b.run({ ...signed(), EMERALD_BUNDLE: bundle })
    expect(r.code).toBe(0)
    expect(r.out).toContain('Automatic updates are on')
    expect(b.calls()).toMatch(/^updater-dir-before-up=drwx------[@+.]?\n.*docker-compose\.updater\.yml -p emerald-updater up -d$/m)
    expect(lstatSync(join(b.server, '.updater')).isDirectory()).toBe(true)
    expect((statSync(join(b.server, '.updater')).mode & 0o777).toString(8)).toBe('700')
  })

  it('preserves a preexisting regular .updater folder, its contents, and its mode', () => {
    const b = box()
    mkdirSync(join(b.server, '.updater'))
    writeFileSync(join(b.server, '.updater/state.json'), '{"schema":1}\n')
    chmodSync(join(b.server, '.updater'), 0o750)
    const r = b.run(signed())
    expect(r.code).toBe(0)
    expect(r.out).toContain('Automatic updates are on')
    expect(b.calls()).toMatch(updaterUp)
    expect(readFileSync(join(b.server, '.updater/state.json'), 'utf8')).toBe('{"schema":1}\n')
    expect((statSync(join(b.server, '.updater')).mode & 0o777).toString(8)).toBe('750')
  })

  it.each(['symlink-dir', 'dangling-symlink', 'file'])('refuses unsafe .updater (%s) without starting the updater or touching it', (kind) => {
    const b = box()
    if (kind === 'symlink-dir') {
      const target = join(b.server, 'outside-state')
      mkdirSync(target)
      writeFileSync(join(target, 'keep.txt'), 'kept\n')
      symlinkSync(target, join(b.server, '.updater'))
    } else if (kind === 'dangling-symlink') {
      symlinkSync(join(b.server, 'does-not-exist'), join(b.server, '.updater'))
    } else {
      b.write('.updater', 'not-a-dir\n')
    }
    const r = b.run(signed())
    expect(r.code).toBe(0)
    expect(r.out).toContain('is running. Open:')
    expect(r.out).not.toContain('Automatic updates are on')
    expect(r.out).toContain('Automatic updates were not started because .updater')
    expect(b.calls()).not.toMatch(updaterUp)
    expect(b.calls()).not.toContain('updater selftest')
    if (kind === 'file') {
      expect(r.out).toContain('not a folder')
      expect(readFileSync(join(b.server, '.updater'), 'utf8')).toBe('not-a-dir\n')
    } else {
      expect(r.out).toContain('symbolic link')
      expect(lstatSync(join(b.server, '.updater')).isSymbolicLink()).toBe(true)
      if (kind === 'symlink-dir') expect(readFileSync(join(b.server, 'outside-state/keep.txt'), 'utf8')).toBe('kept\n')
    }
  })

  it('reports a distinct failure when .updater cannot be created and leaves the server running', () => {
    const b = box()
    b.tool('mkdir', `#!/bin/sh
for a; do
  if [ "$a" = .updater ]; then exit 1; fi
done
for m in /bin/mkdir /usr/bin/mkdir; do
  [ -x "$m" ] && exec "$m" "$@"
done
exit 1
`)
    const r = b.run(signed())
    expect(r.code).toBe(0)
    expect(r.out).toContain('is running. Open:')
    expect(r.out).not.toContain('Automatic updates are on')
    expect(r.out).toContain('the .updater folder could not be created')
    expect(b.has('.updater')).toBe(false)
    expect(b.calls()).not.toMatch(updaterUp)
  })

  it('leaves no .updater folder when updates are off, unavailable, remote, or setup fails', () => {
    const off = box()
    expect(off.run({ ...signed(), EMERALD_UPDATES: 'off' }).code).toBe(0)
    expect(off.has('.updater')).toBe(false)

    const unsigned = box()
    const src = signed().EMERALD_SOURCE
    rmSync(join(src, 'release-signing.pub'))
    expect(unsigned.run({ EMERALD_SOURCE: src }).code).toBe(0)
    expect(unsigned.has('.updater')).toBe(false)

    const remote = box()
    expect(remote.run({ ...signed(), DOCKER_HOST: 'tcp://nas:2375' }).code).toBe(0)
    expect(remote.has('.updater')).toBe(false)

    const noKey = box()
    noKey.flag('no-key')
    expect(noKey.run(signed()).code).toBe(0)
    expect(noKey.has('.updater')).toBe(false)

    const broken = box()
    broken.flag('broken-updater')
    expect(broken.run(signed()).code).toBe(0)
    expect(broken.has('.updater')).toBe(false)

    const upFails = box()
    upFails.tool('docker', `#!/bin/sh
case "$*" in
  *"docker-compose.updater.yml"*"up -d") exit 1 ;;
esac
exec "$STUB/docker" "$@"
`)
    const upRes = upFails.run(signed())
    expect(upRes.code).toBe(0)
    expect(upRes.out).not.toContain('Automatic updates are on')
    expect(upFails.has('.updater')).toBe(false)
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

  // The release tarball, unpacked, holds both compose files; without a record of
  // the installed one the updater refuses to work there.
  it('five containers from an unpacked release: .env says which file is installed', () => {
    const b = box()
    for (const f of ['docker-compose.yml', 'docker-compose.one.yml'])
      b.write(f, readFileSync(join(repo, 'selfhost', f), 'utf8'))
    expect(b.run({ EMERALD_BUNDLE: 'services' }).code).toBe(0)
    expect(b.env()).toMatch(/^COMPOSE_FILE=docker-compose\.yml$/m)
    expect(b.run().out).toContain('five-container')

    b.write('.env', b.env().replace('COMPOSE_FILE=docker-compose.yml', 'COMPOSE_FILE=docker-compose.yml:gpu.yml'))
    expect(b.run().code).toBe(0)
    expect(b.env()).toMatch(/^COMPOSE_FILE=docker-compose\.yml:gpu\.yml$/m)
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

  it('refuses to put five containers beside an installed one', () => {
    const b = box()
    b.run()
    const before = b.env()
    const calls = b.calls().length
    const r = b.run({ EMERALD_BUNDLE: 'services' })
    expect(r.code).toBe(1)
    expect(r.out).toContain('already holds')
    expect(b.env()).toBe(before)
    expect(b.calls().slice(calls)).not.toMatch(/ (up|pull)/)
    expect(b.run().code).toBe(0)
  })

  // The move itself, on real data: tests/upgrade-v090/run.sh.
  it('a move to one container that cannot find the old data leaves the folder a five-container one', () => {
    const b = box()
    b.run({ EMERALD_BUNDLE: 'services' })
    const r = b.run({ EMERALD_BUNDLE: 'one' })
    expect(r.code).toBe(1)
    expect(r.out).toContain('their data cannot be found')
    expect(b.env()).not.toContain('COMPOSE_FILE=')
    expect(b.run().out).toContain('five-container')
  })

  it('version 0.9: changes nothing and names the command that moves it', () => {
    const b = box()
    b.write('docker-compose.yml', 'test: ["CMD", "node", "-e", "fetch()"]\n')
    b.write('.env', 'SESSION_SECRET=old\n')
    const r = b.run()
    expect(r.code).toBe(1)
    expect(r.out).toContain('EMERALD_BUNDLE=one')
    expect(b.env()).toBe('SESSION_SECRET=old\n')
    expect(b.calls()).not.toMatch(/ (up|pull|stop|rm) /)
  })
})

// What the containers of tests/install-matrix cannot be: Windows, a download
// that breaks off, a compose that is not there.
describe('install.sh: other machines', () => {
  it.each([
    ['curl', 'one', 'docker-compose.one.yml', 'latest'],
    ['wget', 'services', 'docker-compose.yml', 'v1.2.3'],
    ['curl', 'services', 'env.example', 'latest'],
    ['curl', 'services', 'tailscale-serve.json', 'latest'],
  ])('explains a missing public bundle asset (%s, %s, %s, %s) before writing .env or starting anything', (tool, bundle, asset, version) => {
    const b = box()
    const target = version === 'latest' ? 'latest/download' : `download/${version}`
    const url = `https://github.com/ChrisPachulski/theemeraldexchange/releases/${target}/${asset}`
    b.tool(tool, `#!/bin/sh
for a; do
  case "$p" in -o|-O|-qO) out=$a ;; esac
  case "$a" in https:*) url=$a ;; esac
  p=$a
done
if [ "$url" = "${url}" ]; then
  echo 'incomplete' > "$out"
  if [ "${tool}" = curl ]; then printf 404; else echo '  HTTP/1.1 404 Not Found' >&2; fi
  exit 1
fi
cp "$BUNDLE/$(basename "$out" .part)" "$out"
`)
    if (tool === 'wget') b.hide('curl')
    const r = b.run({ EMERALD_SOURCE: '', EMERALD_VERSION: version, EMERALD_BUNDLE: bundle })
    expect(r.code).toBe(1)
    expect(r.out).toContain(url)
    expect(r.out).toMatch(/404.*release bundle/i)
    expect(r.out).toMatch(/build from source/i)
    expect(b.has('.env')).toBe(false)
    const file = asset === 'env.example' ? '.env.example' : asset
    expect(b.has(file) || b.has(`${file}.part`)).toBe(false)
    expect(b.calls()).not.toMatch(/ (up|pull)(?: |$)/m)
  })

  it('Git Bash: the claim code is read, and the folder is one Docker on Windows takes', () => {
    const b = box()
    // MSYS rewrites /data/... in arguments unless told not to; cygpath is its own tool.
    b.tool('docker', `#!/bin/sh
if [ -z "$MSYS_NO_PATHCONV" ]; then case "$*" in *" /data/"*) echo "cat: no such file" >&2; exit 1 ;; esac; fi
exec "$STUB/docker" "$@"
`)
    b.tool('cygpath', '#!/bin/sh\necho "C:/Users/Kim/My Films"\n')
    const r = b.run()
    expect(r.code).toBe(0)
    expect(r.out).toContain('ABCD-EFGH')
    expect(b.env()).toMatch(/^MEDIA_PATH='C:\/Users\/Kim\/My Films'$/m)
  })

  it('WSL: a Windows path is translated', () => {
    const b = box()
    b.tool('wslpath', '#!/bin/sh\n[ "$1" = -u ] && [ "$2" = \'D:\\Films\' ] && echo "$MEDIA_DIR"\n')
    const r = b.run({}, 'D:\\Films')
    expect(r.code).toBe(0)
    expect(b.env()).toContain(`\nMEDIA_PATH=${b.media}\n`)
  })

  it.each(['curl', 'wget'])('a download that breaks off leaves no half file behind (%s)', (tool) => {
    const b = box()
    for (const t of ['curl', 'wget']) {
      b.tool(t, `#!/bin/sh
for a; do case "$p" in -o|-O|-qO) out=$a ;; esac; p=$a; done
echo "services:" > "$out"; [ -f "$STUB/online" ] || exit 1
cp "$BUNDLE/$(basename "$out" .part)" "$out"
`)
    }
    if (tool === 'wget') b.hide('curl')
    const r = b.run({ EMERALD_SOURCE: '' })
    expect(r.code).toBe(1)
    expect(r.out).toContain('could not get docker-compose.one.yml')
    expect(b.has('docker-compose.one.yml') || b.has('docker-compose.one.yml.part')).toBe(false)
    b.flag('online')
    expect(b.run({ EMERALD_SOURCE: '' }).code).toBe(0)
  })

  it('without docker compose it uses one from a container, and says how to call it', () => {
    const b = box()
    b.flag('no-compose')
    const r = b.run()
    expect(r.code).toBe(0)
    expect(b.has('compose.sh')).toBe(true)
    expect(r.out).toContain('sh compose.sh -f docker-compose.one.yml exec emerald')
    expect(b.calls()).toContain('docker/compose-bin')
  })

  it('passes portable bounded retry flags to curl while keeping atomic .part writes', () => {
    const b = box()
    b.tool('curl', `#!/bin/sh
echo "curl $*" >> "$STUB/calls"
p=""
for a; do
  case "$p" in -o) out=$a ;; esac
  p=$a
done
cp "$BUNDLE/$(basename "$out" .part)" "$out" 2>/dev/null || exit 1
printf 200
`)
    const r = b.run({ EMERALD_SOURCE: '' })
    expect(r.code).toBe(0)
    const curlCall = b.calls().split('\n').find((l) => l.startsWith('curl ')) ?? ''
    expect(curlCall).toContain('-fsSL')
    expect(curlCall).toContain('--connect-timeout 15')
    expect(curlCall).toContain('--max-time 60')
    expect(curlCall).toContain('--retry 4')
    expect(curlCall).toContain('--retry-max-time 30')
    expect(curlCall).toContain('-o docker-compose.one.yml.part')
    expect(curlCall).not.toContain('--retry-all-errors')
  })

  it('a folder that is not there is refused, not created', () => {
    const b = box()
    const r = b.run({}, '/no/such/films')
    expect(r.code).toBe(1)
    expect(r.out).toContain('there is no folder /no/such/films')
    expect(b.calls()).not.toMatch(/ up /)
  })
})
