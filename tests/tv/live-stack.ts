// Live TV with nothing faked but the provider: the real gateway in front of
// the real iptv service, which dials a small Xtream-style panel on 127.0.0.1.
// The panel serves invented channels and streams ffmpeg test patterns as raw
// MPEG-TS. Every channel has its own solid colour on the left half of the
// picture (so a test can tell whose picture it is) and a moving pattern on the
// right (so it can tell a live picture from a frozen one).
import { spawn, spawnSync, type ChildProcess } from 'child_process'
import { mkdirSync, mkdtempSync, rmSync } from 'fs'
import { createServer, type Server, type ServerResponse } from 'http'
import { tmpdir } from 'os'
import { join } from 'path'
import { E2E_ADMIN_SUB, E2E_SESSION_SECRET } from '../e2e/helpers/session'

export type Channel = { id: number; name: string; colour: 'red' | 'blue' | 'lime'; /** Off the air, the two ways a provider says so. slate: a few seconds of
   *  picture and a clean end, on every dial. refused: 404. */
  offAir?: 'slate' | 'refused' }

export const NORTH: Channel = { id: 101, name: 'US Pattern North', colour: 'red' }
export const SOUTH: Channel = { id: 102, name: 'US Pattern South', colour: 'blue' }
export const DARK: Channel = { id: 103, name: 'US Pattern Dark', colour: 'lime', offAir: 'slate' }
export const REFUSED: Channel = { id: 104, name: 'US Pattern Refused', colour: 'lime', offAir: 'refused' }
/** In guide order: channel up goes down this list. */
export const CHANNELS = [NORTH, SOUTH, DARK, REFUSED]

export const hasFfmpeg = () => spawnSync('ffmpeg', ['-version'], { stdio: 'ignore' }).status === 0

/** `seconds`: a finite programme (catch-up), sent as fast as it encodes. */
function pattern(colour: string, seconds?: number): ChildProcess {
  return spawn(
    'ffmpeg',
    [
      '-hide_banner', '-loglevel', 'error', '-nostdin',
      // Real time, after a burst: what a provider does on connect.
      ...(seconds ? [] : ['-re', '-readrate_initial_burst', '10']),
      '-f', 'lavfi', '-i', `testsrc2=size=320x180:rate=25,drawbox=x=0:y=0:w=160:h=180:color=${colour}:t=fill`,
      ...(seconds ? [] : ['-re', '-readrate_initial_burst', '10']),
      '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000',
      ...(seconds ? ['-t', String(seconds)] : []),
      '-c:v', 'libx264', '-preset', 'ultrafast', '-tune', 'zerolatency', '-pix_fmt', 'yuv420p', '-g', '25', '-threads', '1',
      '-c:a', 'aac', '-b:a', '64k', '-ac', '2', '-f', 'mpegts', 'pipe:1',
    ],
    { stdio: ['ignore', 'pipe', 'ignore'] },
  )
}

export type Provider = {
  base: string
  /** Every live dial, in order; `closed` once the service hung up. */
  dials: Array<{ id: number; closed: boolean }>
  open: () => number[]
  /** A refused channel starts to answer. */
  putOnAir: (channel: Channel) => void
  /** End a channel's running streams cleanly, as a provider does. */
  end: (channel: Channel) => void
  /** The most sockets ever open at once: the plan allows two. */
  peak: () => number
  close: () => void
}

const stamp = (ms: number) => new Date(ms).toISOString().replace(/[-:T]/g, '').slice(0, 14) + ' +0000'

async function startProvider(): Promise<Provider> {
  const dials: Provider['dials'] = []
  const children = new Set<ChildProcess>()
  const onAir = new Set<number>()
  const feeds = new Map<ServerResponse, number>()
  let peak = 0
  const open = () => dials.filter((d) => !d.closed).map((d) => d.id)

  const stream = (res: ServerResponse, colour: string, seconds: number | undefined, onClose: () => void) => {
    const child = pattern(colour, seconds)
    children.add(child)
    res.writeHead(200, { 'content-type': 'video/mp2t' })
    child.stdout!.pipe(res)
    res.on('close', () => {
      onClose()
      children.delete(child)
      child.kill('SIGKILL')
    })
  }

  const server: Server = createServer((req, res) => {
    const url = new URL(req.url ?? '/', 'http://panel')
    const json = (body: unknown) => {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify(body))
    }
    if (url.pathname === '/player_api.php') {
      switch (url.searchParams.get('action')) {
        case null:
          return json({ user_info: { status: 'Active', auth: 1, max_connections: '2', active_cons: String(open().length) } })
        case 'get_live_categories':
          return json([{ category_id: '1', category_name: 'US| Test patterns', parent_id: 0 }])
        case 'get_live_streams':
          return json(CHANNELS.map((c, i) => ({
            stream_id: c.id, num: i + 1, name: c.name, stream_icon: '', epg_channel_id: `pattern.${c.id}`, category_id: '1',
            is_adult: '0', tv_archive: c === NORTH ? 1 : 0, tv_archive_duration: c === NORTH ? 7 : 0, added: '1700000000',
          })))
        default:
          return json([])
      }
    }
    if (url.pathname === '/xmltv.php') {
      // Quarter hours: the guide always has one that is over.
      const slot = 15 * 60_000
      const from = Math.floor(Date.now() / slot) * slot - 8 * slot
      res.writeHead(200, { 'content-type': 'application/xml' })
      return res.end(
        '<?xml version="1.0" encoding="UTF-8"?><tv>' +
          CHANNELS.map((c) => `<channel id="pattern.${c.id}"><display-name>${c.name}</display-name></channel>`).join('') +
          CHANNELS.map((c) =>
            Array.from({ length: 24 }, (_, i) =>
              `<programme start="${stamp(from + i * slot)}" stop="${stamp(from + (i + 1) * slot)}" channel="pattern.${c.id}"><title>${c.name} part ${i + 1}</title></programme>`,
            ).join(''),
          ).join('') +
          '</tv>',
      )
    }
    if (url.pathname === '/streaming/timeshift.php') return stream(res, 'lime', 40, () => undefined)
    const live = url.pathname.match(/^\/live\/viewer\/pass\/(\d+)\.ts$/)
    const channel = CHANNELS.find((c) => c.id === Number(live?.[1]))
    if (!channel) {
      res.writeHead(404)
      return res.end()
    }
    const dial = { id: channel.id, closed: false }
    dials.push(dial)
    if (channel.offAir === 'refused' && !onAir.has(channel.id)) {
      dial.closed = true
      res.writeHead(404)
      return res.end()
    }
    peak = Math.max(peak, open().length)
    feeds.set(res, channel.id)
    res.on('close', () => feeds.delete(res))
    stream(res, channel.colour, channel.offAir === 'slate' ? 2 : undefined, () => {
      dial.closed = true
    })
  })
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done))
  const address = server.address() as { port: number }
  return {
    base: `http://127.0.0.1:${address.port}`,
    dials,
    open,
    peak: () => peak,
    putOnAir: (channel) => void onAir.add(channel.id),
    end: (channel) => feeds.forEach((id, res) => id === channel.id && res.end()),
    close: () => {
      children.forEach((c) => c.kill('SIGKILL'))
      server.closeAllConnections()
      server.close()
    },
  }
}

export type LiveStack = { api: string; provider: Provider; stop: () => Promise<void> }

/** Boot provider, iptv service and gateway; resolves once the guide is in. */
export async function startLiveStack(opts: { gatewayBin: string; iptvBin: string; port: number; site: string }): Promise<LiveStack> {
  const { port } = opts
  const dir = mkdtempSync(join(tmpdir(), 'eex-live-'))
  mkdirSync(join(dir, 'remux'))
  const provider = await startProvider()
  const secrets = {
    NODE_ENV: 'test',
    STREAM_TOKEN_SECRET: 'stream-token-secret-test-placeholder-xxxxxxxxx',
    INTERNAL_PRINCIPAL_SECRET: 'internal-principal-secret-test-placeholder-zzz',
    ALLOWED_ORIGINS: opts.site,
    PATH: process.env.PATH ?? '/usr/bin:/bin',
  }
  const stdio = process.env.DEBUG_LIVE ? 'inherit' : 'ignore'
  // Nothing else of this shell's environment gets in: no real provider, key or DSN.
  const iptv = spawn(opts.iptvBin, [], {
    cwd: dir,
    stdio,
    env: {
      ...secrets,
      IPTV_HOST: '127.0.0.1',
      IPTV_PORT: String(port + 1),
      IPTV_DB_PATH: join(dir, 'iptv.db'),
      IPTV_REMUX_TMP_DIR: join(dir, 'remux'),
      XTREAM_HOST: provider.base,
      XTREAM_USERNAME: 'viewer',
      XTREAM_PASSWORD: 'pass',
      // "," parses to no external guide feeds; empty would mean the default one.
      IPTV_EXTERNAL_EPG_URLS: ',',
      IPTV_FEED_CHECK: '0',
      DB_BACKUP_DIR: join(dir, 'backups'),
      MEDIA_INTERNAL_PRINCIPAL_MODE: 'enforce',
    },
  })
  const nowhere = 'http://127.0.0.1:9'
  const gateway = spawn(opts.gatewayBin, [], {
    cwd: dir,
    stdio,
    env: {
      ...secrets,
      PORT: String(port),
      SESSION_SECRET: E2E_SESSION_SECRET,
      DEVICE_TOKEN_SECRET: 'device-token-secret-test-placeholder-yyyyyyyyy',
      ADMIN_SUBS: E2E_ADMIN_SUB,
      SERVE_SPA: '0',
      IPTV_SERVICE_URL: `http://127.0.0.1:${port + 1}`,
      USE_MEDIA_CORE: '0',
      SONARR_URL: nowhere, SONARR_API_KEY: 'x', RADARR_URL: nowhere, RADARR_API_KEY: 'x', SAB_URL: nowhere, SAB_API_KEY: 'x',
      SERVER_DB_PATH: join(dir, 'server.db'), MEDIA_DB_PATH: join(dir, 'media.db'), RECOMMENDER_DB_PATH: join(dir, 'exchange.db'),
      REJECTIONS_PATH: join(dir, 'a.json'), USER_FEEDBACK_PATH: join(dir, 'b.json'), USER_WATCHLIST_PATH: join(dir, 'c.json'),
      USER_POLICIES_PATH: join(dir, 'd.json'), USAGE_LOG_PATH: join(dir, 'e.jsonl'), GRAB_LOG_PATH: join(dir, 'f.jsonl'),
      DB_BACKUP_DIR: join(dir, 'backups'),
    },
  })
  const stop = async () => {
    const gone = [iptv, gateway].map((p) => (p.exitCode !== null || p.signalCode ? Promise.resolve() : new Promise<void>((done) => p.once('exit', () => done()))))
    iptv.kill('SIGTERM')
    gateway.kill('SIGTERM')
    provider.close()
    await Promise.race([Promise.all(gone), new Promise((done) => setTimeout(done, 8_000))])
    iptv.kill('SIGKILL')
    gateway.kill('SIGKILL')
    rmSync(dir, { recursive: true, force: true })
  }
  const api = `http://127.0.0.1:${port}`
  for (let i = 0; i < 120; i++) {
    const up = await Promise.all([`${api}/api/health`, `http://127.0.0.1:${port + 1}/health`].map((u) => fetch(u).then((r) => r.status < 500, () => false)))
    if (up.every(Boolean)) return { api, provider, stop }
    await new Promise((done) => setTimeout(done, 250))
  }
  await stop()
  throw new Error('the live stack did not start (run with DEBUG_LIVE=1)')
}
