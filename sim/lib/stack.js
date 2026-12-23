'use strict'
// Black-box process management for the real server binaries. Nothing here
// imports server code: binaries are discovered on disk, configured through
// env, and observed through HTTP, /proc and their log files.
const fs = require('fs')
const path = require('path')
const net = require('net')
const crypto = require('crypto')
const { spawn, spawnSync } = require('child_process')
const { detectEra, nodeServerProblem, nodeEngineNote } = require('./era')

class HarnessError extends Error {}

const BIN_NAMES = {
  gateway: ['eex-gateway', 'gateway'],
  iptv: ['iptv', 'eex-iptv'],
  transcoder: ['transcoder', 'eex-transcoder'],
  mediacore: ['media-core', 'eex-media-core', 'media_core'],
}

function findBins(repo) {
  const roots = []
  if (process.env.SIM_BIN_DIR) roots.push(process.env.SIM_BIN_DIR)
  for (const t of [process.env.CARGO_TARGET_DIR, path.join(repo, 'target')]) {
    if (t) roots.push(path.join(t, 'release'), path.join(t, 'debug'))
  }
  const out = {}
  for (const [svc, names] of Object.entries(BIN_NAMES)) {
    for (const r of roots) {
      const hit = names.map((n) => path.join(r, n)).find((p) => { try { return fs.statSync(p).isFile() } catch { return false } })
      if (hit) { out[svc] = hit; break }
    }
  }
  return out
}

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer()
    s.on('error', reject)
    s.listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => resolve(p)) })
  })
}

const SECRETS = {
  SESSION_SECRET: 'sim-session-secret-sim-session-secret-sim-000001',
  STREAM_TOKEN_SECRET: 'sim-stream-token-secret-placeholder-xxxxxxxx-0002',
  DEVICE_TOKEN_SECRET: 'sim-device-token-secret-placeholder-yyyyyyyy-0003',
  INTERNAL_PRINCIPAL_SECRET: 'sim-internal-principal-secret-placeholder-zz-0004',
}
// Throwaway owner-bootstrap subs (admin via ADMIN_SUBS; no members row needed).
const SUBS = ['local:01JSM000000000000000000001', 'local:01JSM000000000000000000002', 'local:01JSM000000000000000000003',
  'local:01JSM000000000000000000004'] // the 4th is the v2 executor's probe member: it only ever asks, it never watches

function b64u(b) { return Buffer.from(b).toString('base64url') }
/** JWE compact, alg dir / enc A256GCM: the session cookie format (see tests/e2e/helpers/session.ts). */
function mintSession(sub) {
  const key = Buffer.from(crypto.hkdfSync('sha256', SECRETS.SESSION_SECRET, '', 'eex/session/v1', 32))
  const hdr = b64u(JSON.stringify({ alg: 'dir', enc: 'A256GCM' }))
  const now = Math.floor(Date.now() / 1000)
  const claims = { sub, username: 'sim-' + sub.slice(-1), role: 'admin', auth_mode: 'local', iat: now, exp: now + 3600 }
  const iv = crypto.randomBytes(12)
  const c = crypto.createCipheriv('aes-256-gcm', key, iv)
  c.setAAD(Buffer.from(hdr, 'ascii'))
  const ct = Buffer.concat([c.update(JSON.stringify(claims)), c.final()])
  return `${hdr}..${b64u(iv)}.${b64u(ct)}.${b64u(c.getAuthTag())}`
}

async function startStack({ repo, runDir, provider, fx, need, spaDir, feedCheck, diskFull, era = detectEra(repo), v2 = null }) {
  const bins = findBins(repo)
  const P = era.proc // logical service -> the process that plays it at this commit
  const isNode = (proc) => era.node && proc === 'gateway'
  need = era.procsFor(need)
  for (const svc of need) {
    if (isNode(svc)) { const why = nodeServerProblem(repo); if (why) throw new HarnessError(why) } else if (!bins[svc]) throw new HarnessError(`binary for ${svc} not found (set CARGO_TARGET_DIR or SIM_BIN_DIR)`)
  }
  const runId = 'sim' + crypto.randomBytes(6).toString('hex')
  const logs = path.join(runDir, 'logs'); const state = path.join(runDir, 'state')
  const ffctl = path.join(runDir, 'ffctl'); const ffbin = path.join(runDir, 'ffbin')
  for (const d of [logs, state, ffctl, ffbin, path.join(state, 'remux'), path.join(state, 'scratch'), path.join(state, 'recordings')]) fs.mkdirSync(d, { recursive: true })
  const realFfmpeg = spawnSync('sh', ['-c', 'command -v ffmpeg'], { encoding: 'utf8' }).stdout.trim()
  const realFfprobe = spawnSync('sh', ['-c', 'command -v ffprobe'], { encoding: 'utf8' }).stdout.trim()
  if (!realFfmpeg || !realFfprobe) throw new HarnessError('real ffmpeg/ffprobe not on PATH')
  fs.copyFileSync(path.join(__dirname, 'ffwrap.sh'), path.join(ffbin, 'ffmpeg')); fs.chmodSync(path.join(ffbin, 'ffmpeg'), 0o755)
  fs.symlinkSync(realFfprobe, path.join(ffbin, 'ffprobe'))
  fs.writeFileSync(path.join(ffctl, 'mode'), 'ok\n')

  // Full-disk fault surface: a small tmpfs for the directory the scenario fills.
  const mounts = []
  let diskNote = null
  if (diskFull) {
    const dir = path.join(state, diskFull.dir)
    const r = spawnSync('mount', ['-t', 'tmpfs', '-o', `size=${diskFull.sizeKb}k`, 'tmpfs', dir], { encoding: 'utf8' })
    if (r.status === 0) mounts.push(dir)
    else diskNote = 'tmpfs mount refused: ' + (r.stderr || '').trim()
  }

  const ports = {}
  for (const s of ['gateway', 'iptv', 'transcoder', 'mediacore']) ports[s] = await freePort()
  const url = (s) => `http://127.0.0.1:${ports[s]}`
  let front = null
  if (era.node && era.frontProxy && spaDir) front = await require('./spafront').startFront({ dist: path.join(spaDir, 'dist'), api: url('gateway') })
  const data = (n) => path.join(state, n)
  const common = {
    PATH: `${ffbin}:${process.env.PATH}`, HOME: state, NODE_ENV: 'test', SIM_RUN: runId,
    SIM_FF_CTL: ffctl, SIM_REAL_FFMPEG: realFfmpeg, RUST_BACKTRACE: '1',
    STREAM_TOKEN_SECRET: SECRETS.STREAM_TOKEN_SECRET, INTERNAL_PRINCIPAL_SECRET: SECRETS.INTERNAL_PRINCIPAL_SECRET,
    MEDIA_INTERNAL_PRINCIPAL_MODE: 'enforce', RECOMMENDER_INTERNAL_PRINCIPAL_MODE: 'enforce',
    DB_BACKUP_DIR: data('backups'),
  }
  const envs = {
    iptv: {
      ...common, IPTV_HOST: '127.0.0.1', IPTV_PORT: String(ports.iptv),
      XTREAM_HOST: provider.base, XTREAM_USERNAME: 'simuser', XTREAM_PASSWORD: 'simpass',
      IPTV_DB_PATH: data('iptv.db'), IPTV_EXTERNAL_EPG_URLS: ',', IPTV_REMUX_TMP_DIR: data('remux'),
      IPTV_FFMPEG_BIN: path.join(ffbin, 'ffmpeg'), DVR_ENABLED: '1', DVR_DIR: data('recordings'),
      IPTV_FEED_CHECK: feedCheck ? '1' : '0', IPTV_FEED_SWEEP_HOURS_UTC: '25', ARR_MUTATE_RATE_CAPACITY: '1000', ARR_MUTATE_RATE_REFILL: '1000',
      RUST_LOG: 'iptv=info,tower_http=warn',
    },
    transcoder: {
      ...common, TRANSCODER_HOST: '127.0.0.1', TRANSCODER_PORT: String(ports.transcoder),
      TRANSCODER_TMP_DIR: data('scratch'), TRANSCODER_FFMPEG_BIN: path.join(ffbin, 'ffmpeg'),
      TRANSCODER_MEDIA_ROOT: fx.library, TRANSCODER_FORCE_CPU: '1', TRANSCODER_TRICKPLAY: '0', TRANSCODER_KEYFRAME_WARM: '0',
    },
    mediacore: {
      ...common, MEDIA_CORE_HOST: '127.0.0.1', MEDIA_CORE_PORT: String(ports.mediacore),
      MEDIA_DB_PATH: data('media.db'), MEDIA_LIBRARY_PATHS: fx.movies, MEDIA_TRANSCODER_URL: url('transcoder'),
      MEDIA_SUBTITLES_DIR: data('subs'), SERVER_ID: 'sim-server',
    },
    gateway: {
      ...common, PORT: String(ports.gateway), ...SECRETS, ADMIN_SUBS: SUBS.join(','),
      SERVE_SPA: spaDir ? '1' : '0', MIN_FREE_GB: '100',
      SERVER_DB_PATH: data('server.db'), MEDIA_DB_PATH: data('media.db'), RECOMMENDER_DB_PATH: data('exchange.db'),
      REJECTIONS_PATH: data('rejections.json'), USER_FEEDBACK_PATH: data('user-feedback.json'),
      USER_WATCHLIST_PATH: data('user-watchlist.json'), USER_POLICIES_PATH: data('user-policies.json'),
      USAGE_LOG_PATH: data('usage.jsonl'), GRAB_LOG_PATH: data('grabs.jsonl'),
      SONARR_URL: 'http://127.0.0.1:9/sonarr', SONARR_API_KEY: 'sim-sonarr', RADARR_URL: 'http://127.0.0.1:9/radarr',
      RADARR_API_KEY: 'sim-radarr', SAB_URL: 'http://127.0.0.1:9/sab', SAB_API_KEY: 'sim-sab',
      USE_MEDIA_CORE: '1', MEDIA_CORE_URL: url('mediacore'), MEDIA_TRANSCODER_URL: url('transcoder'),
      IPTV_SERVICE_URL: url('iptv'), DVR_ENABLED: '1', ALLOWED_ORIGINS: url('gateway'),
      RECOMMENDER_URL: 'http://127.0.0.1:9',
    },
  }
  // generator 2: the provider account allows `maxConns` connections and the server is told the same; an optional fast refresh schedule
  const v2env = v2 ? { IPTV_MAX_UPSTREAM_CONNECTIONS: String(v2.maxConns || 2), IPTV_MAX_CONCURRENT_STREAMS: '8', ...(v2.syncCron ? { IPTV_SYNC_CRON: v2.syncCron } : {}) } : {}
  Object.assign(envs.iptv, v2env)
  if (era.node) Object.assign(envs.gateway, nodeServerEnv({ era, envs, repo, spaDir, front }), era.hybrid ? {} : v2env)
  const HEALTH = { gateway: ['/api/health', '/health', '/healthz'], iptv: ['/healthz', '/health', '/api/health'],
    transcoder: ['/health', '/healthz'], mediacore: ['/health', '/healthz', '/api/media/health'] }
  const procs = {}
  const healthPath = {}

  function launch(svc) {
    const fd = fs.openSync(path.join(logs, svc + '.log'), 'a')
    fs.writeSync(fd, `\n=== sim: launch ${svc} ===\n`)
    const cwd = svc === 'gateway' && spaDir ? spaDir : state
    // The TS server runs in ONE node process (tsx as an in-process loader, not the tsx CLI, which would fork a child the faults could not reach).
    const [cmd, argv] = isNode(svc)
      ? [process.execPath, [...(era.bootClockMs ? ['--require', path.join(__dirname, 'bootclock.cjs')] : []), '--import', 'file://' + path.join(repo, 'node_modules', 'tsx', 'dist', 'loader.mjs'), path.join(repo, 'server', 'index.ts')]]
      : [bins[svc], []]
    const child = spawn(cmd, argv, { env: { ...envs[svc], SIM_SVC: svc }, cwd, stdio: ['ignore', fd, fd] })
    fs.closeSync(fd)
    const rec = { child, pid: child.pid, exited: false, code: null, signal: null }
    child.on('exit', (code, signal) => { rec.exited = true; rec.code = code; rec.signal = signal })
    child.on('error', () => { rec.exited = true })
    procs[svc] = rec
    if (era.node) for (const l of ['gateway', 'iptv', 'transcoder', 'mediacore']) if (l !== svc && P(l) === svc) procs[l] = rec
    return rec
  }
  async function probe(svc, timeoutMs = 3000) {
    svc = P(svc)
    const paths = healthPath[svc] ? [healthPath[svc]] : HEALTH[svc]
    for (const p of paths) {
      try {
        const r = await fetch(url(svc) + p, { signal: AbortSignal.timeout(timeoutMs) })
        await r.arrayBuffer()
        if (r.status === 200) { healthPath[svc] = p; return true }
      } catch {}
    }
    return false
  }
  async function waitHealthy(svc, ms = 30000) {
    svc = P(svc)
    const end = Date.now() + ms
    while (Date.now() < end) {
      if (procs[svc].exited) return false
      if (await probe(svc, 1500)) return true
      await sleep(150)
    }
    return false
  }
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

  /** Every live process carrying this run's marker: [{pid, ppid, comm, svc, cmd}] */
  function marked() {
    const out = []
    for (const d of fs.readdirSync('/proc')) {
      if (!/^\d+$/.test(d)) continue
      try {
        const env = fs.readFileSync(`/proc/${d}/environ`, 'latin1')
        if (!env.includes(`SIM_RUN=${runId}`)) continue
        const stat = fs.readFileSync(`/proc/${d}/stat`, 'latin1')
        const rp = stat.lastIndexOf(')')
        const rest = stat.slice(rp + 2).split(' ')
        if (rest[0] === 'Z') continue
        const svc = (/SIM_SVC=(\w+)/.exec(env) || [])[1]
        out.push({ pid: Number(d), ppid: Number(rest[1]), comm: stat.slice(stat.indexOf('(') + 1, rp), svc,
          cmd: fs.readFileSync(`/proc/${d}/cmdline`, 'latin1').replace(/\0/g, ' ').slice(0, 300) })
      } catch {}
    }
    return out
  }
  /** ffmpeg (or a wrapper standing in for it) started by a service of this run. */
  function ffmpegs() {
    const svcPids = new Set(Object.values(procs).filter((p) => !p.exited).map((p) => p.pid))
    return marked().filter((p) => !svcPids.has(p.pid) && (p.comm.startsWith('ffmpeg') || /ffbin\/ffmpeg|sleep 3600/.test(p.cmd)))
  }

  const reap = () => {
    for (const p of Object.values(procs)) { if (!p.exited) { try { process.kill(p.pid, 'SIGCONT') } catch {} try { process.kill(p.pid, 'SIGKILL') } catch {} } }
    for (const p of marked()) { try { process.kill(p.pid, 'SIGKILL') } catch {} }
    for (const m of mounts) spawnSync('umount', ['-l', m])
  }
  process.on('exit', reap)
  for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(sig, () => { reap(); process.exit(130) })
  const restarting = {}
  const stack = {
    runId, ports, url, logs, state, ffctl, procs, bins, need, diskNote, mounts,
    launch, probe, waitHealthy, marked, ffmpegs, sleep, era, proc: P,
    gw: url('gateway'), web: front ? front.url : url('gateway'), // web: the origin a browser loads the SPA from
    async up() {
      for (const svc of need.filter((s) => s !== 'gateway')) launch(svc)
      for (const svc of need.filter((s) => s !== 'gateway')) {
        if (!(await waitHealthy(svc))) throw new HarnessError(`${svc} did not become healthy at boot: ` + tail(path.join(logs, svc + '.log')))
      }
      if (need.includes('gateway')) {
        launch('gateway')
        if (!(await waitHealthy('gateway', era.node ? 60000 : 30000))) throw new HarnessError((era.node ? `the Node server (${era.name} era) did not become healthy at boot${nodeEngineNote(repo)}: ` : 'gateway did not become healthy at boot: ') + tail(path.join(logs, 'gateway.log')))
      }
    },
    kill9(svc) { const p = procs[svc]; if (p && !p.exited) { try { process.kill(p.pid, 'SIGKILL') } catch {} } },
    term(svc) { const p = procs[svc]; if (p && !p.exited) { try { process.kill(p.pid, 'SIGTERM') } catch {} } },
    sigstop(svc) { const p = procs[svc]; if (p && !p.exited) { try { process.kill(p.pid, 'SIGSTOP') } catch {} } },
    sigcont(svc) { const p = procs[svc]; if (p && !p.exited) { try { process.kill(p.pid, 'SIGCONT') } catch {} } },
    async waitExit(svc, ms = 10000) { const end = Date.now() + ms; while (!procs[svc].exited && Date.now() < end) await sleep(50); return procs[svc].exited },
    async restart(svc) {
      if (!era.node) { await stack.waitExit(svc, 12000); launch(svc); return waitHealthy(svc, 30000) }
      // Two logical services can be one process here: serialize, and never start a second copy of a process that is already back.
      svc = P(svc)
      const prev = restarting[svc] || Promise.resolve()
      const mine = prev.then(async () => {
        const end = Date.now() + 30000
        for (;;) {
          if (procs[svc].exited) launch(svc)
          if (await waitHealthy(svc, Math.max(1000, end - Date.now()))) return true
          if (!procs[svc].exited || Date.now() >= end) return false // up but not answering, or out of time
        }
      })
      restarting[svc] = mine.catch(() => {})
      return mine
    },
    ffMode(mode) { fs.writeFileSync(path.join(ffctl, 'mode'), mode + '\n') },
    cookie(i) { return 'eex.session=' + mintSession(SUBS[i % SUBS.length]) },
    dirBytes(rel) { return du(path.join(state, rel)) },
    logText(svc) { try { return fs.readFileSync(path.join(logs, P(svc) + '.log'), 'utf8') } catch { return '' } },
    async down() {
      if (front) { try { front.close() } catch {} }
      for (const p of Object.values(procs)) { if (!p.exited) { try { process.kill(p.pid, 'SIGCONT') } catch {} try { process.kill(p.pid, 'SIGKILL') } catch {} } }
      await sleep(100)
      for (const p of marked()) { try { process.kill(p.pid, 'SIGKILL') } catch {} }
      for (const m of mounts) spawnSync('umount', ['-l', m])
    },
  }
  return stack
}

/** Env of the TypeScript server: it is the gateway and, before crates/iptv, also live TV and the DVR. */
function nodeServerEnv({ era, envs, repo, spaDir, front }) {
  const { PORT, IPTV_HOST, IPTV_PORT, RUST_LOG, ...iptv } = era.hybrid ? {} : envs.iptv
  const gwUrl = `http://127.0.0.1:${envs.gateway.PORT}`
  return {
    ...iptv,
    // identity providers off, nothing external reachable
    PLEX_CLIENT_ID: '00000000-0000-4000-a000-000000000000', PLEX_SERVER_URL: 'http://127.0.0.1:9/plex', ADMINS: 'sim-admin',
    TMDB_API_KEY: '', TMDB_READ_ACCESS_TOKEN: '', OMDB_API_KEY: '', USE_LOCAL_RECOMMENDER: '', RECOMMENDER_EVENT_SECRET: '',
    EEX_TELEMETRY_DSN: '', EEX_TELEMETRY_DSN_INTERNAL: '', TELEMETRY_ENABLED: '',
    IPTV_SYNC_CRON: '0 0 1 1 *', DB_BACKUP_CRON: '0 0 1 1 *', TOKEN_SWEEP_CRON: '0 0 1 1 *',
    SERVE_SPA: spaDir && !era.frontProxy ? '1' : '0',
    ALLOWED_ORIGINS: front ? `${gwUrl},${front.url}` : gwUrl,
    TSX_TSCONFIG_PATH: fs.existsSync(path.join(repo, 'server', 'tsconfig.json')) ? path.join(repo, 'server', 'tsconfig.json') : path.join(repo, 'tsconfig.json'),
    NODE_NO_WARNINGS: '1',
    ...(era.bootClockMs ? { SIM_BOOT_CLOCK_MS: String(era.bootClockMs) } : {}),
  }
}

function du(dir) {
  let total = 0
  let ents
  try { ents = fs.readdirSync(dir, { withFileTypes: true }) } catch { return 0 }
  for (const e of ents) {
    const p = path.join(dir, e.name)
    try { total += e.isDirectory() ? du(p) : fs.statSync(p).size } catch {}
  }
  return total
}
function tail(file, n = 600) { try { const t = fs.readFileSync(file, 'utf8'); return t.slice(-n) } catch { return '(no log)' } }

module.exports = { startStack, HarnessError, findBins, SUBS, du, tail }
