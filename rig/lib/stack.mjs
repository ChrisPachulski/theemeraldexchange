// Boots the REAL server binaries (transcoder, media-core, gateway) the way a
// deployment wires them, against a throwaway data dir, and signs the rig in.
//
// Black-box: only binaries, their environment and HTTP. Everything here is
// written to tolerate older/newer commits: binary names and health routes are
// probed, a superset of env names is set, and any step that cannot be
// completed throws HarnessError (reported as `harness-error`, never `fail`).

import { spawn, spawnSync } from 'node:child_process'
import { createCipheriv, hkdfSync, randomBytes } from 'node:crypto'
import { closeSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, statSync } from 'node:fs'
import { createServer } from 'node:net'
import { join } from 'node:path'

export class HarnessError extends Error {}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

export async function freePort() {
  return new Promise((resolve, reject) => {
    const s = createServer()
    s.unref()
    s.on('error', reject)
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address()
      s.close(() => resolve(port))
    })
  })
}

/** Locate a built binary. Order: RIG_BIN_DIR, $CARGO_TARGET_DIR/{debug,release},
 *  <repo>/target/{debug,release}. */
export function findBinary(repoRoot, names) {
  const dirs = []
  if (process.env.RIG_BIN_DIR) dirs.push(process.env.RIG_BIN_DIR)
  for (const t of [process.env.CARGO_TARGET_DIR, join(repoRoot, 'target')]) {
    if (!t) continue
    dirs.push(join(t, 'debug'), join(t, 'release'))
  }
  for (const d of dirs) for (const n of names) if (existsSync(join(d, n))) return join(d, n)
  return null
}

function newestMtime(dir) {
  let newest = 0
  let entries = []
  try {
    entries = readdirSync(dir, { withFileTypes: true })
  } catch {
    return 0
  }
  for (const e of entries) {
    const p = join(dir, e.name)
    const m = e.isDirectory() ? newestMtime(p) : statSync(p).mtimeMs
    if (m > newest) newest = m
  }
  return newest
}

export const BINARIES = {
  transcoder: ['transcoder', 'eex-transcoder'],
  mediaCore: ['media-core', 'media_core', 'eex-media-core'],
  gateway: ['eex-gateway', 'gateway'],
}

// Drawn anew for every run; the servers they sign for die with it.
const [SESSION_SECRET, STREAM_SECRET, DEVICE_SECRET, PRINCIPAL_SECRET] = Array.from({ length: 4 }, () => randomBytes(32).toString('hex'))
const ADMIN_SUB = 'local:01JR1G00000000000000000000'

/** The `eex.session` cookie the gateway mints: a compact JWE, alg `dir`,
 *  enc A256GCM, key HKDF-SHA256(SESSION_SECRET, salt '', info
 *  'eex/session/v1'). Written out by hand so the rig needs no `jose`. */
export function mintSessionCookie() {
  const b64 = (b) => Buffer.from(b).toString('base64url')
  const key = Buffer.from(hkdfSync('sha256', SESSION_SECRET, '', 'eex/session/v1', 32))
  const header = b64(JSON.stringify({ alg: 'dir', enc: 'A256GCM' }))
  const now = Math.floor(Date.now() / 1000)
  const claims = { sub: ADMIN_SUB, username: 'rig-admin', role: 'admin', auth_mode: 'local', iat: now, exp: now + 6 * 3600 }
  const iv = randomBytes(12)
  const cipher = createCipheriv('aes-256-gcm', key, iv)
  cipher.setAAD(Buffer.from(header, 'ascii'))
  const ct = Buffer.concat([cipher.update(JSON.stringify(claims), 'utf8'), cipher.final()])
  return `${header}..${b64(iv)}.${b64(ct)}.${b64(cipher.getAuthTag())}`
}

/** Every service still running, so a crashing harness can take them down. */
const live = new Set()
let liveWorkDir = null
export function killAllServices() {
  for (const s of live) {
    try {
      s.child.kill('SIGKILL')
    } catch { /* gone */ }
  }
  if (liveWorkDir) killStrayFfmpegs(liveWorkDir)
}

/** SIGKILL every ffmpeg whose command line names this run's work dir. A killed
 *  transcoder leaves its ffmpeg running, up to the length of the title. */
export function killStrayFfmpegs(workDir) {
  const ps = spawnSync('ps', ['-axww', '-o', 'pid=,args='], { encoding: 'utf8', maxBuffer: 1 << 26 })
  for (const line of (ps.stdout || '').split('\n')) {
    const m = /^\s*(\d+)\s+(\S+)/.exec(line)
    if (!m || !/(^|\/)ffmpeg$/.test(m[2]) || !line.includes(`${workDir}/`)) continue
    try {
      process.kill(Number(m[1]), 'SIGKILL')
    } catch { /* gone */ }
  }
}

class Service {
  constructor(name, bin, env, logPath) {
    this.name = name
    this.bin = bin
    this.logPath = logPath
    this.exited = null
    // The child writes its log itself (no Node stream in between that could
    // take the harness down on a full disk).
    const fd = openSync(logPath, 'a')
    this.child = spawn(bin, [], { env, stdio: ['ignore', fd, fd] })
    closeSync(fd)
    live.add(this)
    this.child.on('exit', (code, signal) => {
      this.exited = { code, signal }
      live.delete(this)
    })
    this.child.on('error', (e) => {
      this.exited = { code: -1, signal: String(e) }
    })
  }
  get pid() {
    return this.child.pid
  }
  logTail(lines = 25) {
    try {
      return stripAnsi(readFileSync(this.logPath, 'utf8')).split('\n').slice(-lines).join('\n')
    } catch {
      return ''
    }
  }
  /** Log size in bytes (a cursor for per-case excerpts). */
  logSize() {
    try {
      return readFileSync(this.logPath).length
    } catch {
      return 0
    }
  }
  logSince(offset, maxLines = 40) {
    try {
      const text = stripAnsi(readFileSync(this.logPath).subarray(offset).toString('utf8'))
      const lines = text.split('\n').filter(Boolean)
      return lines.length > maxLines ? [...lines.slice(0, maxLines / 2), `… ${lines.length - maxLines} lines …`, ...lines.slice(-maxLines / 2)] : lines
    } catch {
      return []
    }
  }
  async stop() {
    if (this.exited) return
    this.child.kill('SIGTERM')
    for (let i = 0; i < 40 && !this.exited; i++) await sleep(100)
    if (!this.exited) this.child.kill('SIGKILL')
  }
}

export function stripAnsi(s) {
  return s.replace(/\u001b\[[0-9;]*m/g, '')
}

async function waitHealthy(svc, base, paths, timeoutMs) {
  const deadline = Date.now() + timeoutMs
  let last = ''
  while (Date.now() < deadline) {
    if (svc.exited) {
      throw new HarnessError(`${svc.name} exited during boot (${JSON.stringify(svc.exited)}):\n${svc.logTail()}`)
    }
    for (const p of paths) {
      try {
        const r = await fetch(base + p, { signal: AbortSignal.timeout(2000) })
        if (r.status < 500) return p
        last = `${p} -> ${r.status}`
      } catch (e) {
        last = `${p} -> ${e.cause?.code ?? e.message}`
      }
    }
    await sleep(200)
  }
  throw new HarnessError(`${svc.name} did not answer on ${base} within ${timeoutMs} ms (${last}):\n${svc.logTail()}`)
}

/**
 * Boot transcoder -> media-core -> gateway.
 * @param {{repoRoot:string, workDir:string, libraryRoot:string, rigOrigin:string, stubBase:string, log:(s:string)=>void}} o
 */
export async function bootStack(o) {
  const bins = {}
  for (const [k, names] of Object.entries(BINARIES)) {
    bins[k] = findBinary(o.repoRoot, names)
    // A commit that predates the Rust gateway has no crates/gateway: use the
    // rig's shim there, and never a gateway binary that a NEWER commit left
    // behind in a shared target dir. RIG_GATEWAY=shim forces the shim.
    if (k === 'gateway' && (process.env.RIG_GATEWAY === 'shim' || !existsSync(join(o.repoRoot, 'crates', 'gateway')))) {
      bins[k] = null
      continue
    }
    if (!bins[k]) {
      throw new HarnessError(
        `no ${k} binary (${names.join(' | ')}) under RIG_BIN_DIR, $CARGO_TARGET_DIR or <repo>/target. ` +
          'Build first: cargo build -p transcoder -p media-core -p gateway --bins',
      )
    }
  }
  // The transcoder runs the REAL ffmpeg; `o.wrapper` (lib/plan.mjs) is an
  // exec shim in front of it that only records the argv.
  const realFfmpeg = process.env.RIG_SERVER_FFMPEG || '/usr/bin/ffmpeg'
  const ffmpegBin = o.wrapper?.ffmpeg || realFfmpeg
  // A binary older than its crate's sources was probably built from another
  // checkout sharing the target dir. Say so loudly; do not guess further.
  const stale = []
  for (const [k, crate] of [['transcoder', 'transcoder'], ['mediaCore', 'media-core'], ['gateway', 'gateway']]) {
    if (!bins[k]) continue
    const src = newestMtime(join(o.repoRoot, 'crates', crate, 'src'))
    const bin = statSync(bins[k]).mtimeMs
    if (src && bin < src) stale.push(`${bins[k]} is older than crates/${crate}/src — it was probably not built from this checkout (run rig/run.sh without RIG_SKIP_BUILD)`)
  }
  for (const w of stale) o.log(`  WARNING: ${w}`)
  const tesseract = process.env.RIG_TESSERACT || ['/usr/bin/tesseract', '/usr/local/bin/tesseract'].find((p) => existsSync(p)) || null
  const [tPort, mPort, gPort] = [await freePort(), await freePort(), await freePort()]
  const data = join(o.workDir, 'data')
  const scratch = join(o.workDir, 'scratch')
  const logs = join(o.workDir, 'logs')
  for (const d of [data, scratch, logs]) mkdirSync(d, { recursive: true })
  const PATH = process.env.PATH ?? '/usr/bin:/bin'
  const tUrl = `http://127.0.0.1:${tPort}`
  const mUrl = `http://127.0.0.1:${mPort}`
  const gUrl = `http://127.0.0.1:${gPort}`
  // The services verify each other with the shared internal-principal secret;
  // `log` mode exercises minting/forwarding without making an older commit
  // that lacks a hop fail closed. RIG_PRINCIPAL_MODE=enforce matches compose.
  const gatewayMode = bins.gateway ? 'rust-gateway' : 'rig-shim'
  const principalMode = process.env.RIG_PRINCIPAL_MODE || (bins.gateway ? 'log' : 'off')
  const common = {
    PATH,
    HOME: data,
    NODE_ENV: 'test',
    INTERNAL_PRINCIPAL_SECRET: PRINCIPAL_SECRET,
    MEDIA_INTERNAL_PRINCIPAL_MODE: principalMode,
    RECOMMENDER_INTERNAL_PRINCIPAL_MODE: principalMode,
    SERVER_ID: 'rig-server',
  }
  const services = []
  liveWorkDir = o.workDir
  const stop = async () => {
    for (const s of services.reverse()) await s.stop()
    killStrayFfmpegs(o.workDir)
  }
  try {
    const transcoder = new Service('transcoder', bins.transcoder, {
      ...common,
      PATH: o.wrapper ? `${o.wrapper.binDir}:${PATH}` : PATH,
      RUST_LOG: process.env.RIG_RUST_LOG || 'transcoder=debug,tower_http=info',
      TRANSCODER_HOST: '127.0.0.1',
      TRANSCODER_PORT: String(tPort),
      PORT: String(tPort),
      TRANSCODER_FFMPEG_BIN: ffmpegBin,
      TRANSCODER_FFPROBE_BIN: o.wrapper?.ffprobe || realFfmpeg.replace(/ffmpeg$/, 'ffprobe'),
      TRANSCODER_TMP_DIR: scratch,
      TRANSCODER_MEDIA_ROOT: o.libraryRoot,
      // No GPU here; say so instead of relying on the boot probe.
      TRANSCODER_FORCE_CPU: '1',
      // Image-subtitle OCR, where the commit has it and the host has the tool.
      ...(tesseract ? { TRANSCODER_TESSERACT_BIN: tesseract } : {}),
      // The boot-time keyframe warmer walks the library in the background and
      // changes how a copy-remux is planned once it reaches a file, so whether
      // a case ran "cold" or "warm" would depend on timing. Off by default:
      // a first play is always cold, and `prime: true` cases cover warm.
      TRANSCODER_KEYFRAME_WARM: process.env.RIG_KEYFRAME_WARM === '1' ? '1' : '0',
      MAX_CONCURRENT_TRANSCODES: '4',
      MAX_CONCURRENT_CPU_TRANSCODES: '4',
    }, join(logs, 'transcoder.log'))
    services.push(transcoder)
    await waitHealthy(transcoder, tUrl, ['/health', '/api/transcode/health', '/version'], 60_000)

    const mediaCore = new Service('media-core', bins.mediaCore, {
      ...common,
      RUST_LOG: process.env.RIG_RUST_LOG || 'media_core=info,tower_http=info',
      MEDIA_CORE_HOST: '127.0.0.1',
      MEDIA_CORE_PORT: String(mPort),
      PORT: String(mPort),
      MEDIA_DB_PATH: join(data, 'media.db'),
      MEDIA_LIBRARY_PATHS: o.libraryRoot,
      MEDIA_TRANSCODER_URL: tUrl,
      MEDIA_SCAN_INTERVAL_SECS: '0',
      MEDIA_BOOT_SCAN: '1',
      MEDIA_DUPLICATE_GATE: '0',
      MEDIA_LANGUAGE_GATE: '0',
    }, join(logs, 'media-core.log'))
    services.push(mediaCore)
    await waitHealthy(mediaCore, mUrl, ['/health', '/api/media/health', '/version'], 60_000)

    let gateway = null
    if (bins.gateway) {
      const file = (n) => join(data, n)
      gateway = new Service('gateway', bins.gateway, {
        ...common,
        RUST_LOG: process.env.RIG_RUST_LOG || 'eex_gateway=info,gateway=info,auth=info',
        PORT: String(gPort),
        SESSION_SECRET,
        STREAM_TOKEN_SECRET: STREAM_SECRET,
        DEVICE_TOKEN_SECRET: DEVICE_SECRET,
        ADMIN_SUBS: ADMIN_SUB,
        ALLOWED_ORIGINS: o.rigOrigin,
        SERVE_SPA: '0',
        MIN_FREE_GB: '1',
        IPTV_DISABLED: '1',
        SERVER_DB_PATH: file('server.db'),
        MEDIA_DB_PATH: file('media.db'),
        RECOMMENDER_DB_PATH: file('exchange.db'),
        REJECTIONS_PATH: file('rejections.json'),
        USER_FEEDBACK_PATH: file('user-feedback.json'),
        USER_WATCHLIST_PATH: file('user-watchlist.json'),
        USER_POLICIES_PATH: file('user-policies.json'),
        USAGE_LOG_PATH: file('usage.jsonl'),
        GRAB_LOG_PATH: file('grabs.jsonl'),
        DB_BACKUP_DIR: file('backups'),
        // Not under test: point the *arr/SAB clients at the rig's inert stub.
        SONARR_URL: `${o.stubBase}/sonarr`,
        SONARR_API_KEY: 'rig-sonarr-key',
        RADARR_URL: `${o.stubBase}/radarr`,
        RADARR_API_KEY: 'rig-radarr-key',
        SAB_URL: `${o.stubBase}/sab`,
        SAB_API_KEY: 'rig-sab-key',
        USE_MEDIA_CORE: '1',
        MEDIA_CORE_URL: mUrl,
        MEDIA_TRANSCODER_URL: tUrl,
        TRANSCODER_URL: tUrl,
      }, join(logs, 'gateway.log'))
      services.push(gateway)
      await waitHealthy(gateway, gUrl, ['/api/health', '/health'], 60_000)

    } else {
      o.log('  no Rust gateway on this commit: the rig shims the playback route against media-core + transcoder (see rig/README.md)')
      o.useShim({ mediaCore: mUrl, transcoder: tUrl })
    }
    const cookie = `eex.session=${mintSessionCookie()}`
    const api = async (path, init = {}) => {
      const headers = { cookie, origin: o.rigOrigin, ...(init.body ? { 'content-type': 'application/json' } : {}), ...(init.headers || {}) }
      return fetch((gateway ? gUrl : o.rigOrigin) + path, { ...init, headers, signal: AbortSignal.timeout(init.timeoutMs ?? 20_000) })
    }
    // Prove the sign-in works before any case can blame playback for a 401.
    const probe = await api('/api/media/movies?limit=1').catch((e) => ({ status: 0, text: async () => String(e) }))
    if (probe.status === 401 || probe.status === 403) {
      throw new HarnessError(
        `gateway rejected the rig session cookie (${probe.status}: ${(await probe.text()).slice(0, 200)}). ` +
          'The session format (crates/auth/src/session.rs) differs on this commit; see rig/README.md "Portability".',
      )
    }
    if (probe.status === 404) {
      throw new HarnessError(`no /api/media route on this commit (USE_MEDIA_CORE not honoured?):\n${(gateway || mediaCore).logTail(10)}`)
    }
    if (probe.status !== 200) {
      throw new HarnessError(`/api/media/movies answered ${probe.status}: ${(await probe.text()).slice(0, 300)}\n${(gateway || mediaCore).logTail(10)}`)
    }
    // The keyframe warmer is a service endpoint. Only the fixture stack
    // knows this per-run secret. Keep the request on its loopback service.
    const warm = async (path) => {
      const headers = { 'content-type': 'application/json' }
      if (principalMode === 'enforce') {
        const { mintBearer } = await import('../../scripts/antenna-bench/lib/jwe.mjs')
        headers.authorization = mintBearer(PRINCIPAL_SECRET, { sub: ADMIN_SUB, role: 'user' })
      }
      for (const route of ['/api/transcode/warm', '/warm']) {
        const res = await fetch(tUrl + route, {
          method: 'POST', headers, redirect: 'error', body: JSON.stringify({ path }), signal: AbortSignal.timeout(5000),
        })
        if (res.status !== 404 || route === '/warm') return { status: res.status, route }
      }
    }
    return {
      bins, ffmpegBin, warm, urls: { transcoder: tUrl, mediaCore: mUrl, gateway: gUrl },
      stale, tesseract, transcoder, mediaCore, gateway, gatewayMode, cookie, api, stop, scratch, logs, principalMode,
    }
  } catch (e) {
    await stop()
    throw e
  }
}

/** Ask for a library scan and wait until `expected` movie files are indexed
 *  (or the count stops growing). Returns the movie rows. */
export async function scanLibrary(stack, expected, log) {
  const post = await stack.api('/api/media/scan', { method: 'POST', body: '{}' }).catch(() => null)
  if (post && post.status >= 400 && post.status !== 409) log(`  scan trigger answered ${post.status} (relying on the boot scan)`)
  const deadline = Date.now() + Number(process.env.RIG_SCAN_TIMEOUT_MS || 240_000)
  let rows = []
  let lastCount = -1
  let stableSince = Date.now()
  while (Date.now() < deadline) {
    rows = await listMovies(stack)
    if (rows.length >= expected) break
    if (rows.length !== lastCount) {
      lastCount = rows.length
      stableSince = Date.now()
    }
    let running = null
    try {
      const st = await (await stack.api('/api/media/scan/status')).json()
      running = st.status === 'running' || st.running === true || st.state === 'running'
    } catch {
      running = null
    }
    // Finished (or nothing new for 25 s): whatever is indexed is the answer.
    if (running === false && Date.now() - stableSince > 4_000) break
    if (Date.now() - stableSince > 25_000) break
    await sleep(700)
  }
  return rows
}

export async function listMovies(stack) {
  const rows = []
  for (let page = 0; page < 50; page++) {
    const r = await stack.api(`/api/media/movies?limit=200&offset=${rows.length}`)
    if (r.status !== 200) throw new HarnessError(`GET /api/media/movies -> ${r.status}`)
    const j = await r.json()
    const items = Array.isArray(j) ? j : j.items ?? j.movies ?? j.results ?? []
    if (items.length === 0) break
    const before = rows.length
    for (const it of items) if (!rows.some((x) => x.id === it.id)) rows.push(it)
    if (rows.length === before) break
    const total = j.total ?? j.count
    if (typeof total === 'number' && rows.length >= total) break
  }
  return rows
}

/** ffmpeg children of the transcoder whose command line names `needle`
 *  (the case's library path). /proc is the only place the plan is visible
 *  from outside the process. */
export function ffmpegCommandsFor(needle) {
  const found = []
  let pids = []
  try {
    pids = readdirSync('/proc').filter((d) => /^\d+$/.test(d))
  } catch {
    return found
  }
  for (const pid of pids) {
    try {
      const raw = readFileSync(`/proc/${pid}/cmdline`)
      if (raw.length === 0) continue
      const argv = raw.toString('utf8').split('\0').filter((_, i, a) => i < a.length - 1 || a[i] !== '')
      const exe = (argv[0] || '').split('/').pop()
      if (!/^ffmpeg/.test(exe)) continue
      if (!argv.some((a) => a.includes(needle))) continue
      found.push({ pid: Number(pid), argv })
    } catch {
      /* raced with exit */
    }
  }
  return found
}
