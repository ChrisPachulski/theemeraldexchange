// The bench engine and its origin as child processes, for measure.ts and record.ts.
import { spawn, type ChildProcess } from 'node:child_process'
import { join, resolve } from 'node:path'
import { createInterface } from 'node:readline'

const repo = resolve(import.meta.dirname, '../..')
const children: ChildProcess[] = []

export const sleep = (ms: number) => new Promise((done) => setTimeout(done, ms))

/** Start a child and return the URL it prints as `KEY=http://...`. */
function serve(key: string, cmd: string, args: string[], env: NodeJS.ProcessEnv = {}): Promise<string> {
  const child = spawn(cmd, args, {
    cwd: join(repo, 'crates/iptv'),
    env: { ...process.env, ...env },
    stdio: ['ignore', 'pipe', 'ignore'],
  })
  children.push(child)
  return new Promise((ok, fail) => {
    child.on('exit', (code) => fail(new Error(`${cmd} exited ${code}`)))
    createInterface({ input: child.stdout! }).on('line', (line) => {
      const at = line.indexOf(`${key}=`)
      if (at >= 0) ok(line.slice(at + key.length + 1).trim())
    })
  })
}

/** Stop only what this process started. */
export function stopAll() {
  for (const c of children) {
    c.removeAllListeners('exit')
    c.kill()
  }
}

/** SOURCE is PROFILE:GOP or capture:ID:DIR, as documented in measure.ts. */
export async function startEngine(bin: string, source: string, originArgs: string[] = []) {
  const [profile, gop, dir] = source.split(':')
  const external = profile === 'capture'
  const env: NodeJS.ProcessEnv = { LIVESTART_BENCH: '1' }
  if (external) {
    const origin = join(repo, 'scripts/live-replay/origin.py')
    const args = [origin, '--set', dir, '--only', gop, '--quiet', ...originArgs]
    env.LIVESTART_ORIGIN = await serve('LIVESTART_ORIGIN', 'python3', args)
  } else {
    env.LIVESTART_PROFILES = profile
    env.LIVESTART_GOPS = gop
  }
  const test = ['livestart_bench::serve::serve', '--ignored', '--exact', '--nocapture']
  const base = await serve('LIVESTART_SERVE', resolve(bin), test, env)
  let next = 9001
  const span = external || gop === 'irregular' ? 4000 : Number(gop) * 1000
  /** Join `i` of `of`: a fresh channel, joins spread over a keyframe interval. */
  const joins = (i: number, of: number) => ({
    id: external ? gop : String(next++),
    phase: 4000 + Math.round(((i + 0.5) / of) * span),
  })
  return { base, joins }
}
