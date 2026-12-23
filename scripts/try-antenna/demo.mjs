// Runs the antenna TV demo: the software tuner, the real iptv service, the real
// gateway with the real web app, and the door that signs you in. Started by
// scripts/try-antenna.sh; see scripts/try-antenna.md.
//
//   node demo.mjs --data DIR --bin DIR --web DIR --streams DIR [--port N]
//
// Node built-ins only, so the container needs no npm install to run it.

import { spawn } from 'node:child_process'
import { createWriteStream, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { join, resolve } from 'node:path'
import { parseArgs } from 'node:util'
import { DEMO_SUB, createDoor, mintSession, newSecret } from './door.mjs'
import { CHANNELS, ENCRYPTED, xmltv } from './guide.mjs'

const { values: opt } = parseArgs({
  options: {
    data: { type: 'string' },
    bin: { type: 'string' },
    web: { type: 'string' },
    streams: { type: 'string' },
    port: { type: 'string', default: '8780' },
    // Set by the Dockerfile alone: inside a container "all addresses" is the
    // container, and try-antenna.sh publishes the port on 127.0.0.1.
    container: { type: 'boolean', default: false },
  },
})
for (const k of ['data', 'bin', 'web', 'streams']) {
  if (!opt[k]) {
    console.error(`demo.mjs: --${k} is required (use scripts/try-antenna.sh)`)
    process.exit(2)
  }
}
const data = resolve(opt.data)
const port = Number(opt.port)
const say = (line) => console.log(`[try-antenna] ${line}`)
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

const listen = (server, onPort, host = '127.0.0.1') =>
  new Promise((ok, fail) => {
    server.once('error', fail)
    server.listen(onPort, host, () => ok(server.address().port))
  })

async function freePort() {
  const s = createServer()
  const p = await listen(s, 0)
  await new Promise((r) => s.close(r))
  return p
}

const children = []
let stopping = false

function start(name, args, env, cwd = data) {
  const log = join(data, 'logs', `${name}.log`)
  const child = spawn(join(resolve(opt.bin), name), args, {
    cwd,
    // Nothing is inherited but PATH: a developer's shell may hold real keys.
    env: { PATH: process.env.PATH, HOME: data, TMPDIR: join(data, 'tmp'), ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
    // Out of the terminal's reach: Ctrl-C comes to this process alone, which
    // stops them in order (the recorder before the tuner).
    detached: true,
  })
  const out = createWriteStream(log, { flags: 'w' })
  child.stdout.pipe(out, { end: false })
  child.stderr.pipe(out, { end: false })
  const gone = new Promise((r) => child.once('close', r))
  children.push({ name, child, gone })
  child.once('error', (e) => crash(`${name} could not start: ${e.message}`, log))
  child.once('exit', (code, signal) => crash(`${name} stopped by itself (${signal ?? code})`, log))
}

function crash(why, log) {
  if (stopping) return
  say(why)
  try {
    console.error(readFileSync(log, 'utf8').split('\n').slice(-15).join('\n'))
  } catch {
    // No log to show.
  }
  void stop(1)
}

let door
let guide
const lock = join(data, 'running.pid')

async function stop(code) {
  if (stopping) {
    // A second Ctrl-C: stop waiting.
    for (const { child } of children) child.kill('SIGKILL')
    return
  }
  stopping = true
  say('stopping...')
  door?.close()
  door?.closeAllConnections()
  // iptv first: it closes its recordings and its tuner connections in order.
  for (const name of ['iptv', 'eex-gateway', 'softtuner']) {
    const c = children.find((x) => x.name === name)
    if (!c) continue
    c.child.kill('SIGTERM')
    const timer = setTimeout(() => c.child.kill('SIGKILL'), 15_000)
    await c.gone
    clearTimeout(timer)
  }
  guide?.close()
  rmSync(lock, { force: true })
  say('stopped. Recordings are kept; `scripts/try-antenna.sh --clean` removes everything.')
  process.exit(code)
}

function takeLock() {
  if (existsSync(lock)) {
    const pid = Number(readFileSync(lock, 'utf8'))
    try {
      if (pid !== process.pid) {
        process.kill(pid, 0)
        // A new container numbers its processes from 1 again.
        if (!opt.container) {
          console.error(`[try-antenna] already running (process ${pid}). Stop that one first.`)
          process.exit(1)
        }
      }
    } catch {
      // Left behind by a demo that was killed.
    }
  }
  writeFileSync(lock, String(process.pid))
}

/** Resolves once `ok()` does not throw and is truthy; null after `ms`. */
async function until(ms, ok) {
  const end = Date.now() + ms
  while (Date.now() < end && !stopping) {
    const v = await ok().catch(() => null)
    if (v) return v
    await sleep(500)
  }
  return null
}

async function main() {
  for (const d of ['logs', 'tmp', 'recordings', 'backups']) mkdirSync(join(data, d), { recursive: true })
  takeLock()
  process.on('SIGINT', () => void stop(0))
  process.on('SIGTERM', () => void stop(0))
  process.on('SIGHUP', () => void stop(0))

  const [secret, streamSecret, deviceSecret, principalSecret] = [newSecret(), newSecret(), newSecret(), newSecret()]
  const [tunerPort, streamPort, iptvPort, gatewayPort] = [
    await freePort(), await freePort(), await freePort(), await freePort(),
  ]

  // Taken first: a port in use should say so before a minute of starting.
  door = createDoor({ secret, gatewayPort })
  try {
    await listen(door, port, opt.container ? '0.0.0.0' : '127.0.0.1')
  } catch (e) {
    console.error(`[try-antenna] port ${port} is not free (${e.code}). Pick another: scripts/try-antenna.sh --port ${port + 1}`)
    rmSync(lock, { force: true })
    process.exit(1)
  }

  guide = createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'application/xml' })
    res.end(xmltv(Date.now()))
  })
  const guidePort = await listen(guide, 0)

  const tunerConfig = join(data, 'tuner.json')
  writeFileSync(
    tunerConfig,
    JSON.stringify({
      bind: '127.0.0.1',
      http_port: tunerPort,
      stream_port: streamPort,
      discovery_port: null,
      tuner_count: 2,
      friendly_name: 'Software tuner (made up)',
      model_number: 'DEMO-2US',
      channels: [
        ...CHANNELS.map((c) => ({
          guide_number: c.number,
          guide_name: c.name,
          file: join(resolve(opt.streams), c.file),
          video_codec: c.video,
          audio_codec: 'AC3',
          hd: c.hd,
        })),
        { guide_number: ENCRYPTED.number, guide_name: ENCRYPTED.name, drm: true },
      ],
    }),
  )
  start('softtuner', ['--config', tunerConfig], { RUST_LOG: 'info' })
  // Indexing the broadcasts takes a moment; iptv looks for the tuner at boot.
  const up = await until(60_000, () => fetch(`http://127.0.0.1:${tunerPort}/discover.json`).then((r) => r.ok))
  if (!up) return crash('the software tuner did not start', join(data, 'logs', 'softtuner.log'))

  start('iptv', [], {
    IPTV_HOST: '127.0.0.1',
    IPTV_PORT: String(iptvPort),
    IPTV_DB_PATH: join(data, 'iptv.db'),
    IPTV_REMUX_TMP_DIR: join(data, 'tmp', 'remux'),
    SQLITE_TMPDIR: join(data, 'tmp'),
    // This tuner only: no search of the network the computer is on.
    HDHOMERUN_HOSTS: `127.0.0.1:${tunerPort}`,
    HDHOMERUN_DISCOVER: '0',
    IPTV_EXTERNAL_EPG_URLS: `http://127.0.0.1:${guidePort}/guide.xml`,
    IPTV_FEED_CHECK: '0',
    DVR_ENABLED: '1',
    DVR_DIR: join(data, 'recordings'),
    DB_BACKUP_DIR: join(data, 'backups'),
    STREAM_TOKEN_SECRET: streamSecret,
    INTERNAL_PRINCIPAL_SECRET: principalSecret,
    MEDIA_INTERNAL_PRINCIPAL_MODE: 'enforce',
  })
  start(
    'eex-gateway',
    [],
    {
      GATEWAY_HOST: '127.0.0.1',
      PORT: String(gatewayPort),
      SESSION_SECRET: secret,
      STREAM_TOKEN_SECRET: streamSecret,
      DEVICE_TOKEN_SECRET: deviceSecret,
      INTERNAL_PRINCIPAL_SECRET: principalSecret,
      ADMIN_SUBS: DEMO_SUB,
      SERVE_SPA: '1',
      IPTV_SERVICE_URL: `http://127.0.0.1:${iptvPort}`,
      DVR_ENABLED: '1',
      EEX_RELEASE: 'try-antenna',
      SERVER_DB_PATH: join(data, 'server.db'),
      MEDIA_DB_PATH: join(data, 'media.db'),
      RECOMMENDER_DB_PATH: join(data, 'exchange.db'),
      REJECTIONS_PATH: join(data, 'rejections.json'),
      USER_FEEDBACK_PATH: join(data, 'user-feedback.json'),
      USER_WATCHLIST_PATH: join(data, 'user-watchlist.json'),
      USER_POLICIES_PATH: join(data, 'user-policies.json'),
      USAGE_LOG_PATH: join(data, 'usage.jsonl'),
      GRAB_LOG_PATH: join(data, 'grabs.jsonl'),
      DB_BACKUP_DIR: join(data, 'backups'),
      // Nothing of the household is dialed: these are off, and lead nowhere.
      SONARR_URL: 'http://127.0.0.1:9',
      RADARR_URL: 'http://127.0.0.1:9',
      SAB_URL: 'http://127.0.0.1:9',
      PLEX_SERVER_URL: 'http://127.0.0.1:9',
    },
    // The gateway serves ./dist.
    resolve(opt.web),
  )

  const ask = async (path) => {
    const cookie = `eex.session=${mintSession(secret, Math.floor(Date.now() / 1000))}`
    const r = await fetch(`http://127.0.0.1:${gatewayPort}${path}`, { headers: { cookie } })
    if (!r.ok) throw new Error(`${path}: ${r.status}`)
    return r.json()
  }
  say('starting; the guide takes about a minute to come in')
  const listed = await until(90_000, async () => (await ask('/api/iptv/live?limit=100')).items.length === CHANNELS.length)
  if (stopping) return
  if (!listed) return crash('the channels did not come in', join(data, 'logs', 'iptv.log'))
  const guided = await until(120_000, async () => {
    const now = Date.now()
    const window = `from=${new Date(now).toISOString()}&to=${new Date(now + 3_600_000).toISOString()}`
    const rows = await ask(`/api/iptv/epg/grid?hasEpg=1&${window}`)
    return rows.length === CHANNELS.length && rows.every((r) => r.programmes.length > 0)
  })
  if (stopping) return
  if (!guided) say('the guide has not come in yet; the channels play without it')
  say('')
  say(`ready: open http://localhost:${port}/#/live`)
  say('Ctrl-C stops everything.')
  say('')
}

main().catch((e) => {
  console.error('[try-antenna]', e)
  void stop(1)
})
