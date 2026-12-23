// One isolated stack on 127.0.0.1: softtuner, the iptv service, and a small web
// server that serves the page and forwards the API with a minted bearer (the
// gateway's role). Everything it starts it stops, by pid.
import { execFileSync, spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { mintBearer } from './jwe.mjs'

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

const freePort = () =>
  new Promise((resolve, reject) => {
    const s = net.createServer()
    s.on('error', reject)
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address()
      s.close(() => resolve(port))
    })
  })

const LETTERS = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ'

/** Channels over the .ts files of `dir`: at least `min`, files reused in turn
 *  under other numbers, arranged so neighbours never share a file. */
export function lineup(dir, min = 6) {
  const files = fs.readdirSync(dir).filter((f) => f.endsWith('.ts')).sort((a, b) => a.localeCompare(b, 'en', { numeric: true }))
  if (!files.length) throw new Error(`no .ts files in ${dir}`)
  let count = Math.max(min, files.length)
  while (files.length > 1 && (count - 1) % files.length === 0) count += 1
  const taken = new Set()
  return Array.from({ length: count }, (_, i) => {
    const file = files[i % files.length]
    const round = Math.floor(i / files.length)
    const own = /(\d+)\.(\d+)/.exec(file)
    let number = own ? `${Number(own[1]) + 10 * round}.${own[2]}` : `${2 + i}.1`
    for (let k = 60 + i; taken.has(number); k += 1) number = `${k}.1`
    taken.add(number)
    const v = probe(path.join(dir, file))
    return {
      number,
      // A call sign per channel: names that only differ in quality words would
      // make the service treat two channels as duplicate feeds of one.
      name: `K${LETTERS[Math.floor(i / 26)]}${LETTERS[i % 26]}Z ${number}`,
      file,
      path: path.resolve(dir, file),
      ...v,
    }
  }).sort((a, b) => a.number.localeCompare(b.number, 'en', { numeric: true })).reduce(spread, [])
}

/** Keep number order when neighbours differ; otherwise fall back to the made order. */
function spread(acc, c, i, all) {
  acc.push(c)
  if (i < all.length - 1) return acc
  const clash = acc.some((x, k) => acc.length > 1 && x.file === acc[(k + 1) % acc.length].file)
  if (!clash) return acc
  const byFile = [...new Set(acc.map((x) => x.file))]
  if (byFile.length < 2) return acc
  const queues = byFile.map((f) => acc.filter((x) => x.file === f))
  const out = []
  while (out.length < acc.length) for (const q of queues) if (q.length) out.push(q.shift())
  return out
}

const probed = new Map()
export function probe(file) {
  if (!probed.has(file)) {
    const out = JSON.parse(execFileSync('ffprobe', ['-v', 'error', '-show_streams', '-of', 'json', file]))
    const v = out.streams.find((s) => s.codec_type === 'video')
    const a = out.streams.find((s) => s.codec_type === 'audio')
    probed.set(file, {
      video: { mpeg2video: 'MPEG2', h264: 'H264', hevc: 'HEVC' }[v.codec_name] ?? v.codec_name.toUpperCase(),
      audio: { ac3: 'AC3', aac: 'AAC', ac4: 'AC4' }[a?.codec_name] ?? 'AC3',
      width: v.width, height: v.height, field_order: v.field_order ?? 'unknown',
      frame_rate: v.r_frame_rate, channels: a?.channels ?? 0,
    })
  }
  return probed.get(file)
}

/** Only what a child needs; nothing of the caller's environment leaks in. */
const cleanEnv = (extra) => ({ PATH: process.env.PATH, HOME: process.env.HOME ?? '/', LANG: 'C.UTF-8', ...extra })

function run(cmd, args, { env, log, group }) {
  const out = fs.openSync(log, 'a')
  const p = spawn(cmd, args, { env, stdio: ['ignore', out, out], detached: group })
  fs.closeSync(out)
  p.exited = new Promise((r) => p.once('exit', (code, signal) => r({ code, signal })))
  return p
}

export class Stack {
  /** target: 'tuner' (HDHOMERUN_HOSTS) or 'xtream' (the same streams through
   *  softtuner's Xtream path, for a service with no tuner support). */
  constructor({ target, iptv, softtuner, channels, dir, tuners = 2, faults = [], page = null, whole = false, serviceEnv = {} }) {
    Object.assign(this, { target, iptv, softtuner, channels, dir, tuners, faults, page, whole, serviceEnv })
    fs.rmSync(dir, { recursive: true, force: true }) // a stale log or database would lie
    fs.mkdirSync(dir, { recursive: true })
    this.principalSecret = randomBytes(32).toString('hex')
    this.streamSecret = randomBytes(32).toString('hex')
    this.log = path.join(dir, 'truth.jsonl')
    this.tee = null
    this.cached = new Map()
    this.webs = []
  }

  async start() {
    this.tunerPort = await freePort()
    const config = {
      http_port: this.tunerPort,
      stream_port: await freePort(),
      discovery_port: null,
      tuner_count: this.tuners,
      channels: this.channels.map((c) => ({
        guide_number: c.number, guide_name: c.name, file: c.path,
        video_codec: c.video, audio_codec: c.audio, hd: c.height >= 720,
        ...(c.frequency ? { frequency: c.frequency, program: c.program } : {}),
      })),
      log: this.log,
      faults: { seed: 1, faults: this.faults },
    }
    const file = path.join(this.dir, 'tuner.json')
    fs.writeFileSync(file, JSON.stringify(config))
    this.tuner = run(this.softtuner, ['--config', file], { env: cleanEnv(), log: path.join(this.dir, 'tuner.log') })
    await this.until('softtuner', () => fs.existsSync(this.log) && this.truth().some((e) => e.event === 'tuner_start'))
    this.tunerStart = this.truth().find((e) => e.event === 'tuner_start').unix_ms
    this.servicePort = await freePort()
    await this.startService()
    this.url = await this.startWeb()
    await this.until('the channel list', async () => {
      const r = await this.api('GET', '/api/iptv/live?limit=500')
      if (r.status !== 200) return false
      const items = r.body.items ?? r.body
      for (const c of this.channels) c.id = items.find((i) => i.name === c.name || i.name.endsWith(` ${c.name}`))?.stream_id
      return this.channels.every((c) => c.id !== undefined)
    }, 60000)
    if (this.whole) {
      // Every frequency is tried with an idle tuner first.
      const all = new Set(this.channels.map((c) => c.frequency)).size
      const log = path.join(this.dir, 'service.log')
      await this.until('the frequencies to be tried', () =>
        fs.readFileSync(log, 'utf8').split('tuned whole').length > all, 300_000)
    }
    return this
  }

  async startService() {
    const at = (p) => path.join(this.dir, p)
    this.service = run(this.iptv, [], {
      group: true, // so a kill takes its ffmpegs too, as a container's end does
      log: at('service.log'),
      env: cleanEnv({
        IPTV_HOST: '127.0.0.1',
        IPTV_PORT: String(this.servicePort),
        IPTV_DB_PATH: at('iptv.db'),
        IPTV_REMUX_TMP_DIR: at('remux'),
        DVR_ENABLED: '1',
        DVR_DIR: at('recordings'),
        DB_BACKUP_DIR: at('backups'),
        IPTV_EXTERNAL_EPG_URLS: ',', // no third-party guide: loopback only
        MEDIA_INTERNAL_PRINCIPAL_MODE: 'enforce',
        INTERNAL_PRINCIPAL_SECRET: this.principalSecret,
        STREAM_TOKEN_SECRET: this.streamSecret,
        HDHOMERUN_DISCOVER: '0',
        IPTV_TUNER_WHOLE: this.whole ? '1' : '0',
        ...(this.target === 'tuner'
          ? { HDHOMERUN_HOSTS: `127.0.0.1:${this.tunerPort}` }
          : {
              XTREAM_HOST: `http://127.0.0.1:${this.tunerPort}`,
              XTREAM_USERNAME: 'softtuner',
              XTREAM_PASSWORD: 'softtuner',
            }),
        ...this.serviceEnv,
      }),
    })
    await this.until('the iptv service', async () => (await this.raw('GET', '/healthz').catch(() => null))?.status === 200)
  }

  /** SIGKILL the service and everything it started. */
  async killService() {
    const p = this.service
    try {
      process.kill(-p.pid, 'SIGKILL')
    } catch {
      /* gone already */
    }
    await p.exited
  }

  /** The service's own ffmpeg processes. */
  ffmpegs() {
    return tree(this.service.pid).filter((p) => p.comm.startsWith('ffmpeg')).map((p) => p.pid)
  }

  bearer(sub = 'plex:42') {
    const kept = this.cached.get(sub)
    if (kept && Date.now() - kept.at < 30000) return kept.value
    const value = mintBearer(this.principalSecret, { sub })
    this.cached.set(sub, { at: Date.now(), value })
    return value
  }

  raw(method, url, { body, sink } = {}) {
    return new Promise((resolve, reject) => {
      const req = http.request(
        {
          host: '127.0.0.1', port: this.servicePort, method, path: url,
          headers: { authorization: this.bearer(), ...(body && { 'content-type': 'application/json' }) },
        },
        (res) => {
          if (sink && res.statusCode === 200) {
            const f = fs.createWriteStream(sink)
            res.pipe(f)
            f.on('finish', () => resolve({ status: 200 }))
            res.on('error', reject)
            return
          }
          const chunks = []
          res.on('data', (c) => chunks.push(c))
          res.on('end', () => resolve({ status: res.statusCode, text: Buffer.concat(chunks).toString() }))
          res.on('error', reject)
        },
      )
      req.on('error', reject)
      req.end(body)
    })
  }

  async api(method, url, body) {
    const r = await this.raw(method, url, { body: body && JSON.stringify(body) })
    try {
      r.body = JSON.parse(r.text)
    } catch {
      r.body = null
    }
    return r
  }

  /** A web origin of its own for one member; returns its address. */
  async startWeb(sub = 'plex:42') {
    const agent = new http.Agent({ keepAlive: true, maxSockets: 32 })
    const web = http.createServer((req, res) => {
      if (req.url.startsWith('/api/')) return this.forward(req, res, agent, sub)
      const name = req.url === '/' ? 'index.html' : path.basename(req.url.split('?')[0])
      const file = this.page && path.join(this.page, name)
      if (!file || !fs.existsSync(file)) return res.writeHead(404).end()
      const type = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css' }[path.extname(name)]
      res.writeHead(200, { 'content-type': type ?? 'application/octet-stream' })
      return fs.createReadStream(file).pipe(res)
    })
    await new Promise((r) => web.listen(0, '127.0.0.1', r))
    this.webs.push(web)
    return `http://127.0.0.1:${web.address().port}/`
  }

  forward(req, res, agent, sub) {
    const { cookie: _c, connection: _k, ...headers } = req.headers
    const up = http.request(
      { host: '127.0.0.1', port: this.servicePort, method: req.method, path: req.url, agent, headers: { ...headers, authorization: this.bearer(sub) } },
      (r) => {
        res.writeHead(r.statusCode, r.headers)
        r.pipe(res)
        // The picture check also wants the media itself, as it was sent.
        if (this.tee && r.statusCode === 200 && /^video\//.test(r.headers['content-type'] ?? '')) {
          const part = []
          this.tee.push(part)
          r.on('data', (c) => part.push(c))
        }
      },
    )
    up.on('error', () => (res.headersSent ? res.destroy() : res.writeHead(502).end()))
    res.on('close', () => up.destroy())
    req.pipe(up)
  }

  truth() {
    return fs.readFileSync(this.log, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l))
  }

  async until(what, ok, ms = 30000) {
    const end = Date.now() + ms
    while (Date.now() < end) {
      if (await ok()) return
      await sleep(100)
    }
    throw new Error(`${what} did not come up in ${ms / 1000} s; see ${this.dir}`)
  }

  async stop() {
    for (const web of this.webs) {
      web.closeAllConnections()
      web.close()
    }
    if (this.service) await this.killService()
    if (this.tuner) {
      this.tuner.kill('SIGTERM')
      await Promise.race([this.tuner.exited, sleep(3000).then(() => this.tuner.kill('SIGKILL'))])
    }
  }
}

function processes() {
  const out = []
  for (const d of fs.readdirSync('/proc')) {
    if (!/^\d+$/.test(d)) continue
    try {
      const s = fs.readFileSync(`/proc/${d}/stat`, 'utf8')
      const close = s.lastIndexOf(')')
      const f = s.slice(close + 2).split(' ')
      out.push({
        pid: Number(d), comm: s.slice(s.indexOf('(') + 1, close), ppid: Number(f[1]),
        // utime + stime, and those of children it has reaped.
        ticks: Number(f[11]) + Number(f[12]) + Number(f[13]) + Number(f[14]),
      })
    } catch {
      /* exited */
    }
  }
  return out
}

function tree(root) {
  const all = processes()
  const kids = Map.groupBy(all, (p) => p.ppid)
  const out = []
  const walk = (pid) => {
    for (const p of kids.get(pid) ?? []) {
      out.push(p)
      walk(p.pid)
    }
  }
  walk(root)
  return out
}

/** CPU used by everything outside this harness, in cores, between two calls. */
export function cpuMeter() {
  const read = () => {
    const f = fs.readFileSync('/proc/stat', 'utf8').split('\n')[0].trim().split(/\s+/).slice(1).map(Number)
    const busy = f[0] + f[1] + f[2] + f[5] + f[6] + f[7]
    const own = tree(process.pid).reduce((a, p) => a + p.ticks, 0) + (process.cpuUsage().user + process.cpuUsage().system) / 1e4
    return { t: performance.now(), busy, own }
  }
  let last = read()
  return () => {
    const now = read()
    const cores = (d) => Math.round((d / 100 / ((now.t - last.t) / 1000)) * 100) / 100
    const own = Math.max(0, now.own - last.own)
    const v = { own_cpu_cores: cores(own), other_cpu_cores: Math.max(0, cores(now.busy - last.busy - own)), load1: Math.round(os.loadavg()[0] * 100) / 100 }
    last = now
    return v
  }
}

export function machine() {
  return {
    cores: os.cpus().length, cpu: os.cpus()[0]?.model, mem_gb: Math.round(os.totalmem() / 2 ** 30),
    kernel: os.release(), node: process.version, load: os.loadavg().map((v) => Math.round(v * 100) / 100),
    ffmpeg: execFileSync('ffmpeg', ['-version']).toString().split('\n')[0],
    busiest: processes().sort((a, b) => b.ticks - a.ticks).slice(0, 8).map((p) => p.comm),
  }
}
