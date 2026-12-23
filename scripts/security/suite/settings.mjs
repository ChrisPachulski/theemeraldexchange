// The settings a commit refuses to start in production with: a weak or shared
// secret, no list of trusted origins, a sign-in open to any Plex household.
// Each is tried by starting the gateway (promises.mjs, phase `boots`).
//   settings.mjs <tree> <out.json> node|rust [node options...]
import child from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { SECRETS } from './common.mjs'
import { walk } from './inventory.mjs'

const [tree, outFile, kind, ...options] = process.argv.slice(2)
const promises = new URL('promises.mjs', import.meta.url).pathname
const source = walk(path.join(tree, kind === 'node' ? 'server' : 'crates'), kind === 'node' ? ['.ts'] : ['.rs']).filter((f) => !/\.test\.ts$/.test(f)).map((f) => fs.readFileSync(f, 'utf8')).join('\n')
const starts = (over) => new Promise((resolve) => {
  const p = child.spawn('node', ['--no-warnings', ...options, promises, tree, `${outFile}.boot`, kind, 'boots'], { env: { ...process.env, SUITE_OVER: JSON.stringify(over) }, stdio: 'ignore' })
  const timer = setTimeout(() => p.kill('SIGKILL'), 40000)
  p.on('exit', (code) => { clearTimeout(timer); resolve(code === 0) })
})

const S = ['SESSION_SECRET', 'STREAM_TOKEN_SECRET', 'DEVICE_TOKEN_SECRET', 'INTERNAL_PRINCIPAL_SECRET']
const CASES = [
  ...[...S, 'RECOMMENDER_EVENT_SECRET'].map((k) => [k, { [k]: 'short' }, 'a secret anyone could guess']),
  ['SESSION_SECRET', { SESSION_SECRET: 'changeme' }, 'the placeholder for a secret'],
  ...S.slice(1).map((k) => [k, { [k]: SECRETS.SESSION_SECRET }, "the session secret doing this one's work too, so one credential can be made into another"]),
  ...['SESSION_SECRET', 'STREAM_TOKEN_SECRET', 'INTERNAL_PRINCIPAL_SECRET'].map((k) => [k, { [k]: '' }, 'no secret at all']),
  ['ALLOWED_ORIGINS', { ALLOWED_ORIGINS: '' }, 'no list of the sites that may act for a member'],
  ['PLEX_SERVER_ID', { PLEX_SERVER_ID: '' }, 'Plex sign-in not tied to the household'],
  ['ADMIN_SUBS', { ADMIN_SUBS: '5550000' }, 'an owner named without saying who vouches for them'],
]
const findings = []
const not_asked = []
const asked = []
if (!(await starts({}))) not_asked.push({ promise: 'it refuses to start with settings that undo its protections', why: 'it does not start here at all' })
else {
  const queue = CASES.filter(([k]) => source.includes(k))
  await Promise.all([0, 1, 2].map(async () => { for (let c; (c = queue.shift());) {
    if (await starts(c[1])) findings.push({ part: 'permissions', kind: 'promise', promise: 'settings', where: `configuration ${c[0]}`, what: `starts in production with ${c[2]}`, callers: [], spellings: [], proof: 'behaviour' })
  } }))
  asked.push('it refuses to start with settings that undo its protections')
}
fs.writeFileSync(outFile, JSON.stringify({ findings: findings.sort((a, b) => a.where.localeCompare(b.where)), asked, not_asked }, null, 1))
