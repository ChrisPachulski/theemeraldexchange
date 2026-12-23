// Live start and stalls as a viewer in Chromium gets them: the real IptvPlayer
// and hls.js, against the real engine kept up by the bench's `serve` mode
// (crates/iptv/src/livestart_bench/serve.rs). Loopback only.
//
//   cargo test -p iptv --lib --no-run     # prints ENGINE_TEST_BINARY
//   npx tsx scripts/live-start-web/measure.ts --bin ENGINE_TEST_BINARY --out FILE.json \
//     --source realtime:1 [--src SPA_CHECKOUT] [--cold 5] [--cold-watch 8] \
//     [--watch 1] [--watch-s 50] [--warm 3] [--warm-age 6] [--rtt MS] [--label NAME]
//
// --source: PROFILE:GOP (the built-in origin: realtime|burst3, 1|2|irregular)
// or capture:ID:DIR (a scripts/live-replay capture set).
//
// To compare with another commit, build its engine test binary (with this
// commit's serve.rs) and pass --bin and --src DIR of that checkout. Copy a
// binary away before building a second checkout into the same target dir: the
// file name is the same, and cargo may call the first one fresh.
//
// picture_ms: from the player being handed the grant to its first presented
// frame. stalls: `waiting` until `playing` after playback began, seeks excluded.
// EEX_CHROME_PATH names the browser; it needs H.264 and AAC.
import { spawn, type ChildProcess } from 'node:child_process'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { readFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, extname, join, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { parseArgs } from 'node:util'
import react from '@vitejs/plugin-react'
import { chromium } from 'playwright'
import { build } from 'vite'

const here = import.meta.dirname
const repo = resolve(here, '../..')
const { values: a } = parseArgs({
  options: {
    bin: { type: 'string' },
    out: { type: 'string' },
    source: { type: 'string', default: 'realtime:1' },
    src: { type: 'string', default: repo },
    label: { type: 'string', default: 'run' },
    cold: { type: 'string', default: '5' },
    'cold-watch': { type: 'string', default: '8' },
    watch: { type: 'string', default: '1' },
    'watch-s': { type: 'string', default: '50' },
    warm: { type: 'string', default: '3' },
    'warm-age': { type: 'string', default: '6' },
    rtt: { type: 'string', default: '0' },
  },
})
if (!a.bin || !a.out) throw new Error('--bin and --out are required')

const sleep = (ms: number) => new Promise((done) => setTimeout(done, ms))
const children: ChildProcess[] = []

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

async function page(dir: string): Promise<string> {
  await build({
    configFile: false,
    root: here,
    logLevel: 'error',
    plugins: [react()],
    resolve: { alias: { '@player': join(resolve(a.src), 'src/components/player/IptvPlayer.tsx') } },
    build: { outDir: dir, emptyOutDir: true },
  })
  const types: Record<string, string> = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css' }
  const server = createServer((req, res) => {
    const path = new URL(req.url!, 'http://x').pathname
    readFile(join(dir, path === '/' ? 'index.html' : path)).then(
      (body) => res.writeHead(200, { 'content-type': types[extname(path) || '.html'] }).end(body),
      () => res.writeHead(404).end(),
    )
  })
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done))
  server.unref()
  return `http://127.0.0.1:${(server.address() as { port: number }).port}/`
}

const dist = mkdtempSync(join(tmpdir(), 'live-start-web-'))
try {
  const [profile, gop, dir] = a.source.split(':')
  const external = profile === 'capture'
  const env: NodeJS.ProcessEnv = { LIVESTART_BENCH: '1' }
  if (external) {
    const origin = join(repo, 'scripts/live-replay/origin.py')
    env.LIVESTART_ORIGIN = await serve('LIVESTART_ORIGIN', 'python3', [origin, '--set', dir, '--only', gop, '--quiet'])
  } else {
    env.LIVESTART_PROFILES = profile
    env.LIVESTART_GOPS = gop
  }
  const url = await page(dist)
  const engine = await serve(
    'LIVESTART_SERVE',
    resolve(a.bin),
    ['livestart_bench::serve::serve', '--ignored', '--exact', '--nocapture'],
    env,
  )
  const browser = await chromium.launch({
    executablePath: process.env.EEX_CHROME_PATH || '/opt/pw-browsers/chromium',
    args: ['--autoplay-policy=no-user-gesture-required', '--mute-audio'],
  })
  const json = (path: string) => fetch(engine + path).then((r) => r.json())

  let next = 9001
  const span = external || gop === 'irregular' ? 4000 : Number(gop) * 1000
  /** One viewing: joins spread over a keyframe interval, `age` s after another viewer began. */
  const run = async (kind: string, i: number, of: number, watchS: number, age = 0) => {
    const id = external ? gop : String(next++)
    const phase = 4000 + Math.round(((i + 0.5) / of) * span)
    const tab = await browser.newPage()
    const problems: string[] = []
    tab.on('pageerror', (e) => problems.push(String(e)))
    tab.on('response', (r) => {
      if (r.status() >= 400 && r.url().startsWith(engine)) problems.push(`HTTP ${r.status()}`)
    })
    await tab.goto(url)
    await tab.waitForFunction(() => 'watchChannel' in window)
    if (Number(a.rtt) > 0) {
      const cdp = await tab.context().newCDPSession(tab)
      const slow = { offline: false, latency: Number(a.rtt), downloadThroughput: -1, uploadThroughput: -1 }
      await cdp.send('Network.emulateNetworkConditions', slow)
    }
    // The page is up first, so the channel's clock starts with the watch.
    const grant = await json(`/bench/grant?id=${id}&phase=${phase}`)
    const alive = age > 0 ? setInterval(() => void fetch(engine + grant.url).catch(() => undefined), 2000) : undefined
    if (age > 0) {
      await fetch(engine + grant.url)
      await sleep(age * 1000)
    }
    const seen = await tab.evaluate(
      ([u, w]) => (window as unknown as { watchChannel: (u: string, w: number) => Promise<Record<string, unknown>> }).watchChannel(u, w),
      [engine + grant.url, watchS * 1000] as [string, number],
    )
    clearInterval(alive)
    await tab.close()
    const launches = await json(`/bench/release?slot=${encodeURIComponent(grant.sessionId)}&rows=${grant.rows}`)
    const stalls = seen.stalls as { ms: number }[]
    console.log(
      `${a.label} ${a.source} ${kind} ${i + 1}/${of}: picture ${seen.picture_ms} ms, ` +
        `stalls ${stalls.length} (${stalls.reduce((s, x) => s + x.ms, 0)} ms)`,
    )
    return { kind, phase_ms: phase, watch_s: watchS, age_s: age, ...seen, problems, launches }
  }

  const runs = []
  const [cold, long, warm] = [Number(a.cold), Number(a.watch), Number(a.warm)]
  for (let i = 0; i < cold; i++) runs.push(await run('cold', i, cold, Number(a['cold-watch'])))
  for (let i = 0; i < long; i++) runs.push(await run('watch', i, long, Number(a['watch-s'])))
  for (let i = 0; i < warm; i++) runs.push(await run('warm', i, warm, 5, Number(a['warm-age'])))
  await browser.close()
  mkdirSync(dirname(resolve(a.out)), { recursive: true })
  writeFileSync(a.out, JSON.stringify({ label: a.label, source: a.source, rtt_ms: Number(a.rtt), runs }))
} finally {
  // Only this run's own engine and origin.
  for (const c of children) {
    c.removeAllListeners('exit')
    c.kill()
  }
  rmSync(dist, { recursive: true, force: true })
}
process.exit(0)
