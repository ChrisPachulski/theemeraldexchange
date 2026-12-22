// Shell-out test for scripts/nas-docker-watchdog.sh, the cron watchdog that
// alerts when the NAS Docker daemon is down and starts the containers a daemon
// restart leaves stopped (the 2026-12-05 outage: dockerd died, containers ran
// on as orphans without Docker's DNS, and nobody was told for six hours).
//
// Like nas-cloudflared-watchdog.test.ts it drives the script from vitest: the
// built-in --self-test and --decide modes, plus full passes against a fake
// docker and a fake Unraid notify script that record every call.

import { describe, it, expect, beforeAll, afterAll } from 'vitest'
import { execFileSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { dirname, resolve, join } from 'node:path'
import { existsSync, mkdtempSync, writeFileSync, chmodSync, rmSync, readFileSync, utimesSync } from 'node:fs'
import { tmpdir } from 'node:os'

const here = dirname(fileURLToPath(import.meta.url))
const SCRIPT = resolve(here, '../../scripts/nas-docker-watchdog.sh')

/** Run the watchdog with args; return {status, stdout} without throwing. */
function run(
  args: string[],
  env: Record<string, string> = {},
): { status: number; stdout: string } {
  try {
    const stdout = execFileSync('bash', [SCRIPT, ...args], {
      encoding: 'utf8',
      env: { ...process.env, ...env },
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    return { status: 0, stdout }
  } catch (err) {
    const e = err as { status?: number; stdout?: Buffer | string }
    return {
      status: typeof e.status === 'number' ? e.status : 1,
      stdout: (e.stdout ?? '').toString(),
    }
  }
}

// A fake docker driven by files beside it: `daemon-down` makes `info` fail,
// `stopped` lists the not-running containers, `policy-<name>` and
// `netmode-<name>` answer `inspect`, and `start` removes a name from `stopped`.
// The netns rebind rule's inspect (its template reads State.Running) is
// answered from `info-<name-or-id>` and fails when there is none; `start` and
// `restart` stamp running=true and a new StartedAt into `info-<name>`, and
// `restart` fails while `restart-fails` exists.
const FAKE_DOCKER = [
  '#!/usr/bin/env bash',
  'dir="$(dirname "$0")"',
  'echo "$*" >> "$dir/calls.log"',
  'stamp() {',
  '  [[ -f "$dir/info-$1" ]] || return 0',
  `  awk -v t="$(date -u +%Y-%m-%dT%H:%M:%S).123456789Z" 'NR == 1 {$2 = "true"; $3 = t} {print}' "$dir/info-$1" > "$dir/info.new"`,
  '  mv "$dir/info.new" "$dir/info-$1"',
  '}',
  'case "$1" in',
  '  info) [[ -f "$dir/daemon-down" ]] && exit 1; exit 0 ;;',
  '  exec)',
  '    cat >/dev/null',
  '    if [[ -f "$dir/probe-error" ]]; then cat "$dir/probe-error"; exit 1; fi',
  '    if [[ -f "$dir/probe-frame" ]]; then echo "ok: frame"; exit 0; fi',
  '    echo "ok: dependencies"',
  '    exit 0 ;;',
  '  ps) cat "$dir/stopped" 2>/dev/null; exit 0 ;;',
  '  inspect)',
  '    if [[ "$3" == *State.Running* ]]; then [[ -f "$dir/info-$4" ]] || exit 1; cat "$dir/info-$4"; exit 0; fi',
  '    if [[ "$3" == *RestartPolicy* ]]; then cat "$dir/policy-$4" 2>/dev/null || echo no',
  '    else cat "$dir/netmode-$4" 2>/dev/null || echo bridge; fi',
  '    exit 0 ;;',
  '  start)',
  '    grep -vx "$2" "$dir/stopped" > "$dir/stopped.new" || true',
  '    mv "$dir/stopped.new" "$dir/stopped"',
  '    stamp "$2"',
  '    exit 0 ;;',
  '  restart)',
  '    [[ -f "$dir/restart-fails" ]] && exit 1',
  '    stamp "$2"',
  '    exit 0 ;;',
  'esac',
  'exit 0',
  '',
].join('\n')

const FAKE_NOTIFY = [
  '#!/usr/bin/env bash',
  'printf "%s\\n" "$*" >> "$(dirname "$0")/notify.log"',
  '',
].join('\n')

interface Rig {
  dir: string
  env: Record<string, string>
  set(name: string, content: string): void
  clear(name: string): void
  read(name: string): string
}

const tmpDirs: string[] = []

function rig(extraEnv: Record<string, string> = {}): Rig {
  const dir = mkdtempSync(join(tmpdir(), 'dockerwd-'))
  tmpDirs.push(dir)
  for (const [name, body] of [['docker', FAKE_DOCKER], ['notify', FAKE_NOTIFY]] as const) {
    writeFileSync(join(dir, name), body)
    chmodSync(join(dir, name), 0o755)
  }
  return {
    dir,
    env: {
      DOCKER_BIN: join(dir, 'docker'),
      PLAYBACK_PROBE_MARKER: join(dir, 'probe-enabled'),
      NOTIFY_BIN: join(dir, 'notify'),
      STATE_DIR: dir,
      AUTOSTART_FILE: join(dir, 'autostart'),
      REQUIRE_MOUNT: '0',
      DAEMON_AGE_SECS: '999999',
      BACKUP_PIDFILE: join(dir, 'backup-running'),
      ...extraEnv,
    },
    set: (name, content) => writeFileSync(join(dir, name), content),
    clear: (name) => rmSync(join(dir, name), { force: true }),
    read: (name) => (existsSync(join(dir, name)) ? readFileSync(join(dir, name), 'utf8') : ''),
  }
}

afterAll(() => {
  for (const d of tmpDirs) rmSync(d, { recursive: true, force: true })
})

describe('nas-docker-watchdog.sh', () => {
  beforeAll(() => {
    expect(existsSync(SCRIPT), 'watchdog script missing at ' + SCRIPT).toBe(true)
  })

  it('--self-test passes every decision check', () => {
    const { status, stdout } = run(['--self-test'])
    expect(stdout).toMatch(/ALL \d+ CHECKS PASSED/)
    expect(stdout).not.toMatch(/FAIL/)
    expect(status).toBe(0)
  })

  describe('--decide', () => {
    const cases: Array<[string, string[], string]> = [
      ['healthy, never alerted', ['1', '0', '0', '1000', '2', '3600'], 'OK'],
      ['healthy after an alert', ['1', '4', '900', '1000', '2', '3600'], 'RECOVERED'],
      ['first failure waits', ['0', '0', '0', '1000', '2', '3600'], 'WAIT'],
      ['confirmed failure alerts', ['0', '1', '0', '1000', '2', '3600'], 'ALERT'],
      ['already alerted stays quiet', ['0', '2', '900', '1000', '2', '3600'], 'QUIET'],
      ['reminds after the gap', ['0', '9', '900', '4500', '2', '3600'], 'REMIND'],
    ]
    for (const [name, args, expected] of cases) {
      it(name, () => {
        const { status, stdout } = run(['--decide', ...args])
        expect(status).toBe(0)
        expect(stdout.trim()).toBe(expected)
      })
    }
  })

  it('alerts once when the daemon stays down, then reports the recovery, and never restarts the daemon', () => {
    const r = rig()
    r.set('daemon-down', '')

    run([], r.env)
    expect(r.read('notify.log'), 'one failed check must not alert').toBe('')

    run([], r.env)
    const afterSecond = r.read('notify.log')
    expect(afterSecond.trim().split('\n')).toHaveLength(1)
    expect(afterSecond).toMatch(/Docker daemon is DOWN/)
    expect(afterSecond).toMatch(/-i alert/)

    run([], r.env)
    expect(r.read('notify.log'), 'a third failed check inside the reminder gap must stay quiet').toBe(afterSecond)

    r.clear('daemon-down')
    const { stdout } = run([], r.env)
    const lines = r.read('notify.log').trim().split('\n')
    expect(lines).toHaveLength(2)
    expect(lines[1]).toMatch(/back up/)
    expect(lines[1]).toMatch(/-i normal/)
    expect(stdout).toMatch(/OK: daemon up/)
    expect(r.read('calls.log')).not.toMatch(/^(start|restart|stop)/m)
  })

  it('alerts on a persistent playback outage with a healthy daemon, then reports recovery', () => {
    const r = rig()
    r.set('probe-error', 'failed: media-core')
    run([], r.env)
    expect(r.read('notify.log')).toBe('')
    run([], r.env)
    const alerted = r.read('notify.log')
    expect(alerted).toContain('-i alert')
    expect(alerted).toMatch(/playback.*media-core/i)
    run([], r.env)
    expect(r.read('notify.log')).toBe(alerted)
    r.clear('probe-error')
    run([], r.env)
    const calls = r.read('calls.log')
    expect(calls).toMatch(/exec -i exchange-backend python3 -I -/)
    expect(calls).not.toMatch(/^(start|restart|stop)/m)
    const recovered = r.read('notify.log').trim().split('\n')[1]
    expect(recovered).toContain('-i normal')
    expect(recovered).toMatch(/playback.*recovered/i)
  })

  it('never forwards raw probe output to notices and never launches playback on a dry run', () => {
    const r = rig()
    r.set('probe-error', 'sensitive-fixture')
    run(['--dry-run'], r.env)
    expect(r.read('calls.log')).not.toMatch(/^exec /m)
    run([], r.env)
    const second = run([], r.env)
    expect(r.read('notify.log')).toMatch(/playback/i)
    expect(second.stdout + r.read('notify.log')).not.toContain('sensitive-fixture')
  })

  it('requires frame proof when the operator enabled the test clip', () => {
    const r = rig({ PLAYBACK_THRESHOLD: '1' })
    r.set('probe-enabled', '')
    run([], r.env)
    expect(r.read('calls.log')).toMatch(/python3 -I - --frame/)
    expect(r.read('notify.log')).toContain('-i alert')
    r.set('probe-frame', '')
    run([], r.env)
    expect(r.read('notify.log')).toContain('-i normal')
  })

  it('reminds again once the reminder gap has passed', () => {
    const r = rig({ REMIND_SECS: '0' })
    r.set('daemon-down', '')
    run([], r.env)
    run([], r.env)
    run([], r.env)
    expect(r.read('notify.log').trim().split('\n')).toHaveLength(2)
  })

  it('retries the alert on the next pass when the notification could not be sent', () => {
    const r = rig()
    r.set('daemon-down', '')
    const broken = { ...r.env, NOTIFY_BIN: join(r.dir, 'missing-notify') }
    run([], broken)
    const second = run([], broken)
    expect(second.stdout).toMatch(/ERROR: .*missing/)
    run([], r.env)
    expect(r.read('notify.log')).toMatch(/Docker daemon is DOWN/)
  })

  it('starts stopped containers after a daemon restart, parents before the containers on their network', () => {
    const r = rig({ DAEMON_AGE_SECS: '60' })
    r.set('stopped', 'prowlarr\ngluetun\nsonarr\none-shot-job\n')
    r.set('policy-prowlarr', 'unless-stopped')
    r.set('netmode-prowlarr', 'container:0123abcd')
    r.set('policy-gluetun', 'unless-stopped')
    r.set('policy-sonarr', 'no')
    r.set('autostart', '\nsonarr\n')
    r.set('policy-one-shot-job', 'no')

    const { status, stdout } = run([], r.env)
    expect(status).toBe(0)
    const starts = r
      .read('calls.log')
      .split('\n')
      .filter((l) => l.startsWith('start '))
      .map((l) => l.slice('start '.length))
    expect(starts).toEqual(['gluetun', 'sonarr', 'prowlarr'])
    expect(r.read('notify.log')).toMatch(/started 3 container\(s\)/)
    expect(r.read('notify.log')).toMatch(/-i warning/)
    expect(stdout).toMatch(/OK: daemon up/)
  })

  it('only alerts, and starts nothing, when containers are stopped under a long-running daemon', () => {
    const r = rig()
    r.set('stopped', 'exchange-iptv\none-shot-job\n')
    r.set('policy-exchange-iptv', 'unless-stopped')
    r.set('policy-one-shot-job', 'no')

    run([], r.env)
    run([], r.env)
    expect(r.read('notify.log'), 'two failed checks are under the container threshold').toBe('')
    run([], r.env)
    const log = r.read('notify.log')
    expect(log).toMatch(/1 container\(s\) that should be running are stopped/)
    expect(log).toMatch(/Stopped: exchange-iptv/)
    expect(log).not.toMatch(/one-shot-job/)
    expect(r.read('calls.log')).not.toMatch(/^start /m)

    r.set('stopped', 'one-shot-job\n')
    run([], r.env)
    expect(r.read('notify.log')).toMatch(/All expected containers are running again/)
  })

  it('stays quiet and starts nothing while the appdata backup runs, and alerts once it is over', () => {
    const r = rig({ DAEMON_AGE_SECS: '60', CONTAINER_THRESHOLD: '1', PLAYBACK_THRESHOLD: '1' })
    r.set('stopped', 'exchange-iptv\n')
    r.set('policy-exchange-iptv', 'unless-stopped')
    r.set('probe-error', 'failed: transcoder')
    r.set('backup-running', String(process.pid))
    expect(run([], r.env).stdout).toMatch(/SKIP: Appdata Backup is running/)
    expect(r.read('notify.log')).toBe('')
    expect(r.read('calls.log')).not.toMatch(/^start /m)

    const hung = new Date(Date.now() - 4 * 3600 * 1000)
    utimesSync(join(r.dir, 'backup-running'), hung, hung)
    run([], r.env)
    expect(r.read('notify.log'), 'a hung backup must not hide an outage').toMatch(/playback check failed/)
    expect(r.read('calls.log')).toMatch(/^start exchange-iptv/m)
  })

  it('--dry-run logs what it would start and notifies nothing', () => {
    const r = rig({ DAEMON_AGE_SECS: '60' })
    r.set('stopped', 'gluetun\n')
    r.set('policy-gluetun', 'always')
    const { status, stdout } = run(['--dry-run'], r.env)
    expect(status).toBe(0)
    expect(stdout).toMatch(/\[dry-run\] would start gluetun/)
    expect(r.read('calls.log')).not.toMatch(/^start /m)
    expect(r.read('notify.log')).toBe('')
    expect(existsSync(join(r.dir, 'eex-docker-watchdog-containers'))).toBe(false)
  })

  describe('netns rebind rule', () => {
    /** Docker-style StartedAt, offset seconds from now. */
    const iso = (offsetSecs: number) =>
      new Date(Date.now() + offsetSecs * 1000).toISOString().slice(0, 19) + '.123456789Z'
    const probeEnd = (offsetSecs: number) =>
      new Date(Date.now() + offsetSecs * 1000).toISOString().slice(0, 19)

    /** The parent, inspected by the id in the child's NetworkMode. */
    function parent(r: Rig, health: string, startedAt: string, probes: string[] = [], ref = 'abc123') {
      r.set('info-' + ref, [`/gluetun true ${startedAt} ${health} default`, ...probes].join('\n') + '\n')
    }
    function child(r: Rig, name: string, startedAt: string, running = true, mode = 'container:abc123') {
      r.set('info-' + name, `/${name} ${running} ${startedAt} none ${mode}\n`)
    }
    const restarts = (r: Rig) =>
      r
        .read('calls.log')
        .split('\n')
        .filter((l) => l.startsWith('restart '))

    it('restarts a child that started while its parent was unhealthy, exactly once, after the parent turns healthy', () => {
      const r = rig()
      parent(r, 'unhealthy', iso(-200))
      child(r, 'qbittorrent', iso(-190))

      const first = run([], r.env)
      expect(first.status).toBe(0)
      expect(first.stdout).toMatch(/WAIT: netns: qbittorrent must rebind to gluetun's network/)
      expect(restarts(r)).toEqual([])

      parent(r, 'healthy', iso(-200))
      const second = run([], r.env)
      expect(second.stdout).toMatch(/ACTION: netns: restarted qbittorrent/)
      expect(restarts(r)).toEqual(['restart qbittorrent'])

      run([], r.env)
      run([], r.env)
      expect(restarts(r), 'the restarted child must not be restarted again').toEqual(['restart qbittorrent'])
      expect(r.read('calls.log')).not.toMatch(/^(restart|stop|start) (gluetun|abc123)/m)
      expect(r.read('notify.log')).toBe('')
    })

    it('does not restart the child while the parent is still unhealthy', () => {
      const r = rig()
      parent(r, 'unhealthy', iso(-200))
      child(r, 'qbittorrent', iso(-190))
      for (let i = 0; i < 3; i++) run([], r.env)
      parent(r, 'starting', iso(-200))
      run([], r.env)
      expect(restarts(r)).toEqual([])
    })

    it('does not restart the child while the parent is missing or stopped', () => {
      const r = rig()
      child(r, 'qbittorrent', iso(-190))
      const { stdout } = run([], r.env)
      expect(stdout).toMatch(/missing container \(abc123\)/)
      r.set('info-abc123', `/gluetun false ${iso(-200)} unhealthy default\n`)
      run([], r.env)
      expect(restarts(r)).toEqual([])
    })

    it('restarts a child that predates its parent\'s current start', () => {
      const r = rig()
      parent(r, 'healthy', iso(-100))
      child(r, 'qbittorrent', iso(-5000))
      run([], r.env)
      expect(restarts(r)).toEqual(['restart qbittorrent'])
    })

    it('never restarts a child that started after the watchdog saw the parent healthy', () => {
      const r = rig()
      parent(r, 'healthy', iso(-60))
      child(r, 'qbittorrent', iso(-3000), false)
      run([], r.env) // qbittorrent stopped: the watchdog only notes gluetun healthy
      child(r, 'qbittorrent', iso(5))
      const { stdout } = run([], r.env)
      expect(stdout).toMatch(/OK: netns: qbittorrent started .* after the watchdog saw gluetun healthy/)
      run([], r.env)
      expect(restarts(r)).toEqual([])
    })

    it('never restarts a child that started after a passing parent health probe', () => {
      const r = rig()
      parent(r, 'healthy', iso(-100), [`${probeEnd(-80)} 0`, `${probeEnd(-10)} 0`])
      child(r, 'qbittorrent', iso(-60))
      run([], r.env)
      run([], r.env)
      expect(restarts(r)).toEqual([])
    })

    it('never restarts a long-running child it has no history for', () => {
      const r = rig()
      parent(r, 'healthy', iso(-90000))
      child(r, 'qbittorrent', iso(-30000))
      run([], r.env)
      expect(restarts(r)).toEqual([])
    })

    it('never restarts a container that is not on the allow-list', () => {
      const r = rig()
      parent(r, 'unhealthy', iso(-200))
      child(r, 'prowlarr', iso(-190))
      run([], r.env)
      parent(r, 'healthy', iso(-200))
      run([], r.env)
      run([], r.env)
      expect(restarts(r)).toEqual([])

      const listed = { ...r.env, NETNS_REBIND_CHILDREN: 'qbittorrent prowlarr' }
      run([], listed)
      expect(restarts(r), 'the allow-list is overridable by env').toEqual(['restart prowlarr'])
    })

    it('logs and alerts once when the restart fails, and does not retry for that start', () => {
      const r = rig()
      parent(r, 'unhealthy', iso(-200))
      child(r, 'qbittorrent', iso(-190))
      run([], r.env)
      parent(r, 'healthy', iso(-200))
      r.set('restart-fails', '')
      const second = run([], r.env)
      expect(second.status).toBe(0)
      expect(second.stdout).toMatch(/ERROR: netns: could not restart qbittorrent/)
      const notified = r.read('notify.log')
      expect(notified).toMatch(/could not restart qbittorrent/)
      expect(notified).toMatch(/-i alert/)

      const third = run([], r.env)
      run([], r.env)
      expect(third.stdout).toMatch(/STILL: netns: restarting qbittorrent .* failed on an earlier pass/)
      expect(restarts(r)).toEqual(['restart qbittorrent'])
      expect(r.read('notify.log')).toBe(notified)
    })

    it('covers a child the auto-start path itself started while the parent was still starting', () => {
      const r = rig({ DAEMON_AGE_SECS: '60' })
      r.set('stopped', 'qbittorrent\ngluetun\n')
      r.set('policy-qbittorrent', 'unless-stopped')
      r.set('netmode-qbittorrent', 'container:gluetun')
      r.set('policy-gluetun', 'unless-stopped')
      parent(r, 'starting', iso(-5000), [], 'gluetun')
      r.set('info-gluetun', `/gluetun false ${iso(-5000)} starting default\n`)
      child(r, 'qbittorrent', iso(-5000), false, 'container:gluetun')

      const first = run([], r.env)
      expect(first.stdout).toMatch(/ACTION: started gluetun/)
      expect(first.stdout).toMatch(/ACTION: started qbittorrent/)
      expect(first.stdout).toMatch(/WAIT: netns: qbittorrent must rebind/)
      expect(restarts(r)).toEqual([])

      const started = r.read('info-gluetun').split(' ')[2]
      r.set('info-gluetun', `/gluetun true ${started} healthy default\n`)
      run([], r.env)
      run([], r.env)
      expect(restarts(r)).toEqual(['restart qbittorrent'])
    })

    it('--dry-run logs the restart it would make and changes nothing', () => {
      const r = rig()
      parent(r, 'healthy', iso(-100))
      child(r, 'qbittorrent', iso(-5000))
      const { stdout } = run(['--dry-run'], r.env)
      expect(stdout).toMatch(/\[dry-run\] would restart qbittorrent/)
      expect(restarts(r)).toEqual([])
      expect(existsSync(join(r.dir, 'eex-docker-watchdog-netns-qbittorrent'))).toBe(false)
    })
  })

  it('rejects unknown arguments with a usage exit code', () => {
    const { status } = run(['--bogus'])
    expect(status).toBe(64)
  })
})
