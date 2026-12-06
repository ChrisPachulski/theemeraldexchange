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
import { existsSync, mkdtempSync, writeFileSync, chmodSync, rmSync, readFileSync } from 'node:fs'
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
const FAKE_DOCKER = [
  '#!/usr/bin/env bash',
  'dir="$(dirname "$0")"',
  'echo "$*" >> "$dir/calls.log"',
  'case "$1" in',
  '  info) [[ -f "$dir/daemon-down" ]] && exit 1; exit 0 ;;',
  '  ps) cat "$dir/stopped" 2>/dev/null; exit 0 ;;',
  '  inspect)',
  '    if [[ "$3" == *RestartPolicy* ]]; then cat "$dir/policy-$4" 2>/dev/null || echo no',
  '    else cat "$dir/netmode-$4" 2>/dev/null || echo bridge; fi',
  '    exit 0 ;;',
  '  start)',
  '    grep -vx "$2" "$dir/stopped" > "$dir/stopped.new" || true',
  '    mv "$dir/stopped.new" "$dir/stopped"',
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
      NOTIFY_BIN: join(dir, 'notify'),
      STATE_DIR: dir,
      AUTOSTART_FILE: join(dir, 'autostart'),
      REQUIRE_MOUNT: '0',
      DAEMON_AGE_SECS: '999999',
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

  it('rejects unknown arguments with a usage exit code', () => {
    const { status } = run(['--bogus'])
    expect(status).toBe(64)
  })
})
