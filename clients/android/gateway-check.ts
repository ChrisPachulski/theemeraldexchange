// Run :core's GatewayTest against the REAL gateway binary (see that file).
//
//   EEX_GATEWAY_BIN=target/debug/eex-gateway npx tsx clients/android/gateway-check.ts
//
// Boots the gateway on a free port with throwaway databases and placeholder
// secrets, its media-core, transcoder and IPTV upstreams pointed at a port the
// test itself serves, then runs the test and the contract check on what the
// client sent. Nothing leaves 127.0.0.1.
import { spawn, spawnSync } from 'child_process'
import { hkdfSync } from 'crypto'
import { existsSync, mkdtempSync, rmSync } from 'fs'
import { createServer } from 'net'
import { tmpdir } from 'os'
import { dirname, join, resolve } from 'path'
import { fileURLToPath } from 'url'
import { DatabaseSync } from 'node:sqlite'
import { EncryptJWT } from 'jose'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../..')
const bin = resolve(process.env.EEX_GATEWAY_BIN ?? join(root, 'target/debug/eex-gateway'))
if (!existsSync(bin)) {
  console.error(`gateway-check: no gateway at ${bin}; cargo build -p gateway --bin eex-gateway, or set EEX_GATEWAY_BIN`)
  process.exit(2)
}

const freePort = () =>
  new Promise<number>((ok, no) => {
    const s = createServer().once('error', no)
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address() as { port: number }
      s.close(() => ok(port))
    })
  })

const SECRET = 'test-secret-test-secret-test-secret-test-secret'
const ADMIN = { sub: 'local:01JE2E000000000000000ADMNN', username: 'Contract Admin', role: 'admin' }
const [port, upstream] = [await freePort(), await freePort()]
const dir = mkdtempSync(join(tmpdir(), 'eex-android-'))
const up = `http://127.0.0.1:${upstream}`
const base = `http://127.0.0.1:${port}`
const gateway = spawn(bin, [], {
  stdio: ['ignore', 'ignore', 'inherit'],
  env: {
    PATH: process.env.PATH, NODE_ENV: 'test', RUST_LOG: 'error', PORT: String(port), SERVE_SPA: '0', MIN_FREE_GB: '100',
    SESSION_SECRET: SECRET,
    STREAM_TOKEN_SECRET: 'stream-token-secret-test-placeholder-xxxxxxxxx',
    DEVICE_TOKEN_SECRET: 'device-token-secret-test-placeholder-yyyyyyyyy',
    INTERNAL_PRINCIPAL_SECRET: 'internal-principal-secret-test-placeholder-zzz',
    ...Object.fromEntries(
      Object.entries({
        SERVER_DB_PATH: 'server.db', MEDIA_DB_PATH: 'media.db', RECOMMENDER_DB_PATH: 'exchange.db', REJECTIONS_PATH: 'r.json',
        USER_FEEDBACK_PATH: 'f.json', USER_WATCHLIST_PATH: 'w.json', USER_POLICIES_PATH: 'p.json', USAGE_LOG_PATH: 'u.jsonl',
        GRAB_LOG_PATH: 'g.jsonl', DB_BACKUP_DIR: 'backups',
      }).map(([k, v]) => [k, join(dir, v)]),
    ),
    SONARR_URL: up, SONARR_API_KEY: 'x', RADARR_URL: up, RADARR_API_KEY: 'x', SAB_URL: up, SAB_API_KEY: 'x',
    USE_MEDIA_CORE: '1', MEDIA_CORE_URL: up, MEDIA_TRANSCODER_URL: up, IPTV_SERVICE_URL: up, DVR_ENABLED: '1',
  },
})

let code: number
try {
  const until = Date.now() + 30_000
  while (!(await fetch(`${base}/api/health`).then((r) => r.ok, () => false))) {
    if (Date.now() > until) throw new Error('the gateway did not come up in 30 s')
    await new Promise((r) => setTimeout(r, 100))
  }
  // There is no test-only route to make a member: the row goes into the
  // throwaway database the gateway just created.
  const db = new DatabaseSync(join(dir, 'server.db'))
  db.prepare(
    'INSERT INTO members (sub, display_name, role, auth_mode, invited_by, joined_at, revoked_at) VALUES (?, ?, ?, ?, NULL, ?, NULL)',
  ).run(ADMIN.sub, ADMIN.username, ADMIN.role, 'local', new Date().toISOString())
  db.close()
  const jwe = await new EncryptJWT({ ...ADMIN, auth_mode: 'local' })
    .setProtectedHeader({ alg: 'dir', enc: 'A256GCM' }).setIssuedAt().setExpirationTime('1h')
    .encrypt(new Uint8Array(hkdfSync('sha256', SECRET, '', 'eex/session/v1', 32)))

  // Async, so this process stays able to notice the gateway dying.
  const [gradle, ...args] = (process.env.EMERALD_GRADLE ?? join(here, 'gradlew')).split(/\s+/).filter(Boolean)
  code = await new Promise<number>((done) =>
    spawn(gradle, [...args, '-q', ':core:test', '--tests', '*GatewayTest*'], {
      cwd: here, stdio: 'inherit',
      env: { ...process.env, EMERALD_GATEWAY_URL: base, EMERALD_GATEWAY_UPSTREAM: String(upstream), EMERALD_GATEWAY_COOKIE: `eex.session=${jwe}` },
    }).on('close', (c) => done(c ?? 1)),
  )
  if (code === 0) {
    const r = spawnSync(
      process.execPath,
      [...process.execArgv, join(root, 'contract/tools/conformance.ts'), 'client', join(here, 'core/build/conformance/android-phone-gateway.jsonl'), 'android-phone-gateway'],
      { stdio: 'inherit' },
    )
    code = r.status ?? 1
  }
} finally {
  gateway.kill('SIGTERM')
  rmSync(dir, { recursive: true, force: true })
}
process.exit(code)
