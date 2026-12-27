// The playback rig (rig/) and the fault simulator (sim/) boot the real servers
// and play for minutes to hours, so CI never runs them. This is the cheap
// check instead: every file parses, both tools can list their work, and what
// keeps them harmless on the machine that runs them still holds.

import { spawn, spawnSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { afterAll, describe, expect, it } from 'vitest'

const root = join(dirname(fileURLToPath(import.meta.url)), '../..')
const tmp = mkdtempSync(join(tmpdir(), 'rig-sim-'))
afterAll(() => rmSync(tmp, { recursive: true, force: true }))

const node = (args: string[], env: Record<string, string> = {}) =>
  spawnSync(process.execPath, args, { cwd: root, encoding: 'utf8', env: { ...process.env, ...env } })

function scripts(dir: string): string[] {
  return readdirSync(join(root, dir), { withFileTypes: true }).flatMap((e) => {
    if (['out', '.cache', 'node_modules'].includes(e.name)) return []
    const path = join(dir, e.name)
    if (e.isDirectory()) return scripts(path)
    return /\.(js|cjs|mjs)$/.test(e.name) ? [path] : []
  })
}

describe('playback rig and fault simulator', () => {
  it('every script parses', () => {
    const files = [...scripts('rig'), ...scripts('sim')]
    expect(files.length).toBeGreaterThan(20)
    const broken = files.map((f) => node(['--check', f])).filter((r) => r.status !== 0)
    expect(broken.map((r) => r.stderr)).toEqual([])
  }, 60_000)

  it('the rig lists its cases, each id once', () => {
    const r = node(['rig/run.mjs', '--list'])
    expect(r.status).toBe(0)
    const ids = r.stdout.trim().split('\n').map((l) => l.split('\t')[0])
    expect(ids.length).toBeGreaterThan(150)
    expect(new Set(ids).size).toBe(ids.length)
  }, 30_000)

  it('a simulator seed always gives the same plan', () => {
    for (const seed of ['42', '1017']) {
      const plan = () => node(['sim/sim.js', '--seed', seed, '--print-plan']).stdout
      const first = plan()
      expect(JSON.parse(first).steps.length).toBeGreaterThan(0)
      expect(plan()).toBe(first)
    }
  }, 30_000)

  it('the simulator refuses to start where it could not kill its own ffmpegs', () => {
    const r = node(
      ['-e', "Object.defineProperty(process, 'platform', { value: 'darwin' }); process.argv = ['node', 'sim.js', '--seed', '1']; require('./sim/sim.js')"],
      { SIM_OUT: join(tmp, 'sim-out'), PATH: '/nonexistent' },
    )
    expect(r.status).toBe(2)
    expect(r.stderr).toContain('Linux only')
  }, 30_000)

  it('the simulated player talks to its own origin, whatever the checkout deploys to', async () => {
    const repo = join(tmp, 'repo')
    const bin = join(repo, 'node_modules/vite/bin')
    mkdirSync(bin, { recursive: true })
    writeFileSync(
      join(bin, 'vite.js'),
      `const fs = require('fs'); const out = process.argv[process.argv.indexOf('--outDir') + 1]
fs.mkdirSync(out, { recursive: true }); fs.writeFileSync(out + '/index.html', JSON.stringify(process.env.VITE_API_BASE_URL ?? null))`,
    )
    const { ensureSpa } = createRequire(import.meta.url)(join(root, 'sim/lib/browser.js'))
    const { spaDir, reason } = await ensureSpa({ repo, outDir: tmp })
    expect(reason).toBeUndefined()
    // Empty, not absent: absent lets vite read the checkout's env files.
    expect(readFileSync(join(spaDir, 'dist/index.html'), 'utf8')).toBe('""')
  }, 30_000)

  it('a warm seek needs a matching, populated keyframe cache', async () => {
    const { keyframeCount } = await import(pathToFileURL(join(root, 'rig/lib/keyframes.mjs')).href)
    const cache = join(tmp, 'kfcache')
    const file = join(tmp, 'file.ts')
    writeFileSync(file, 'fixture')
    expect(keyframeCount(tmp, file)).toBeNull()
    mkdirSync(cache)
    const stamp = statSync(file, { bigint: true }).mtimeNs
    const stored = {
      path: file, size: 7, keyframes: [0, 2, 4], mtime_secs: Number(stamp / 1_000_000_000n),
      mtime_nanos: Number(stamp % 1_000_000_000n),
    }
    const put = (override: object) => writeFileSync(join(cache, 'probe.json'), JSON.stringify({ ...stored, ...override }))
    writeFileSync(join(cache, 'incomplete.json'), '{')
    put({ path: file + '.other' })
    expect(keyframeCount(tmp, file)).toBeNull()
    put({ size: 1 })
    expect(keyframeCount(tmp, file)).toBeNull()
    put({ mtime_secs: 0 })
    expect(keyframeCount(tmp, file)).toBeNull()
    put({ keyframes: [] })
    expect(keyframeCount(tmp, file)).toBe(0)
    put({})
    expect(keyframeCount(tmp, file)).toBe(3)
  })

  it('the rig kills the ffmpegs of its own work dir and no others', async () => {
    const { killStrayFfmpegs } = await import(pathToFileURL(join(root, 'rig/lib/stack.mjs')).href)
    const start = (dir: string) =>
      spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)', join(dir, 'clip.mkv')], { argv0: 'ffmpeg', stdio: 'ignore' })
    const mine = start(join(tmp, 'run-1'))
    const other = start(join(tmp, 'run-10'))
    try {
      const gone = new Promise((ok) => mine.once('exit', (_code, signal) => ok(signal)))
      await Promise.all([mine, other].map((c) => new Promise((ok) => c.once('spawn', ok))))
      killStrayFfmpegs(join(tmp, 'run-1'))
      expect(await gone).toBe('SIGKILL')
      expect(other.exitCode ?? other.signalCode).toBeNull()
    } finally {
      mine.kill('SIGKILL')
      other.kill('SIGKILL')
    }
  }, 30_000)

  it('keeps the full playback matrix and fault simulator out of images and CI', () => {
    const ignored = readFileSync(join(root, '.dockerignore'), 'utf8').split('\n')
    expect(ignored).toEqual(expect.arrayContaining(['/rig', '/sim']))
    const workflows = join(root, '.github/workflows')
    for (const f of readdirSync(workflows)) {
      expect(readFileSync(join(workflows, f), 'utf8'), f).not.toMatch(/\b(rig|sim)\/run\.|sim\/sim\.js/)
    }
  })
})
