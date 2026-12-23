'use strict'
// Stack adapter: which processes make up "the server" at the commit under
// test, how each one is started, and which simulator workloads that commit
// can run at all. Detection reads the checkout only (file existence and a few
// route strings), never git history, so a copied sim/ works on any commit.
//
//   rust        crates/gateway + crates/iptv, no server/index.ts
//               -> eex-gateway, iptv, transcoder, media-core (four binaries)
//   node+iptv   server/index.ts next to crates/iptv, the TS live stack gone
//               -> Node server as gateway, Rust iptv, transcoder, media-core
//   node        server/index.ts holding the live remux (and the DVR, once it existed)
//               -> ONE Node process is gateway + live TV + DVR; transcoder and
//                  media-core are Rust binaries when their crates exist
//
// The simulator's logical services stay gateway / iptv / transcoder /
// mediacore in every era, so plans and traces do not depend on the era. `proc`
// maps a logical service to the process that plays it.
const fs = require('fs')
const path = require('path')

const has = (repo, ...p) => { try { return fs.statSync(path.join(repo, ...p)).isFile() } catch { return false } }
const hasDir = (repo, ...p) => { try { return fs.statSync(path.join(repo, ...p)).isDirectory() } catch { return false } }
const read = (repo, ...p) => { try { return fs.readFileSync(path.join(repo, ...p), 'utf8') } catch { return '' } }
/** Every .ts source under server/routes (the TS server split its route files over time). */
function routeSources(repo) {
  let out = ''
  const walk = (d) => {
    let ents
    try { ents = fs.readdirSync(d, { withFileTypes: true }) } catch { return }
    for (const e of ents) {
      const p = path.join(d, e.name)
      if (e.isDirectory()) walk(p)
      else if (/\.ts$/.test(e.name) && !/\.test\.ts$/.test(e.name)) out += fs.readFileSync(p, 'utf8') + '\n'
    }
  }
  walk(path.join(repo, 'server', 'routes'))
  return out
}

const LIVE_KINDS = ['live_watch', 'live_disk', 'zap', 'concurrent', 'dvr', 'browser_live']

function detectEra(repo) {
  const crate = (n) => has(repo, 'crates', n, 'Cargo.toml')
  const nodeEntry = has(repo, 'server', 'index.ts')
  const rust = { gateway: crate('gateway'), iptv: crate('iptv'), transcoder: crate('transcoder'), mediacore: crate('media-core') }

  if (!nodeEntry) {
    // Current stack. Nothing below this line may change what a run on it does.
    return {
      name: 'rust', node: false, proc: (s) => s, procsFor: (need) => need,
      lacks: {}, frontProxy: false, describe: 'eex-gateway + iptv + transcoder + media-core (Rust)',
    }
  }

  const tsLive = has(repo, 'server', 'services', 'iptvRemux.ts')
  const hybrid = !tsLive && rust.iptv
  const routes = routeSources(repo)
  const envTs = read(repo, 'server', 'env.ts')
  const lacks = {}
  const liveReason = !tsLive && !hybrid
    ? 'this commit has no live HLS remux: neither server/services/iptvRemux.ts nor crates/iptv exists'
    : !/stream\/live\/:streamId\/remux\/index\.m3u8/.test(routes) && !hybrid
      ? 'this commit\'s server has no /api/iptv/stream/live/:id/remux/index.m3u8 route'
      : null
  if (liveReason) for (const k of LIVE_KINDS) lacks[k] = liveReason
  if (!lacks.dvr) {
    const dvr = has(repo, 'server', 'routes', 'dvr.ts') && (hybrid || has(repo, 'server', 'services', 'dvrRecorder.ts'))
    if (!dvr) lacks.dvr = 'this commit has no DVR: server/routes/dvr.ts and server/services/dvrRecorder.ts do not exist yet'
  }
  if (!rust.transcoder || !rust.mediacore) lacks.vod = 'this commit has no crates/transcoder or crates/media-core'
  else if (!/\/playback\/:kind\/:id/.test(routes) || !has(repo, 'server', 'routes', 'transcode.ts')) {
    lacks.vod = 'this commit\'s server cannot hand a title to the transcoder: no POST /api/media/playback/:kind/:id and no /api/transcode proxy (server/routes/transcode.ts)'
  }
  if (!lacks.browser_live && !/Watch \$\{[^}]+\} live|iptv-channel-card__name/.test(read(repo, 'src', 'components', 'tabs', 'EpgGuide.tsx') + read(repo, 'src', 'components', 'tabs', 'LiveTab.tsx'))) {
    lacks.browser_live = 'this commit\'s SPA has no live channel tile the simulator knows (no "Watch <channel> live" control and no channel card in src/components/tabs)'
  }

  // A commit may refuse to boot after a calendar date (a "remove this by" guard on Date.now()); see lib/bootclock.cjs.
  let bootClockMs = null
  const guard = /Date\.now\(\)\s*>=?\s*new Date\(\s*'(\d{4}-\d\d-\d\d)[^']*'\s*\)/.exec(read(repo, 'server', 'index.ts'))
  if (guard && Date.now() >= Date.parse(guard[1])) bootClockMs = Date.parse(guard[1]) - 86400000

  const alias = hybrid ? {} : { iptv: 'gateway' }
  const proc = (s) => alias[s] || s
  return {
    name: hybrid ? 'node+iptv' : 'node', node: true, hybrid, proc,
    procsFor: (need) => [...new Set(need.map(proc))],
    lacks,
    // Before SERVE_SPA the server did not serve the SPA; the simulator then fronts both (static dist + /api proxy), as vite dev did.
    frontProxy: !/SERVE_SPA/.test(envTs),
    forceHls: /force_hls/.test(routes),
    bootClockMs, bootDeadline: guard ? guard[1] : null,
    describe: hybrid ? 'Node server (gateway) + iptv + transcoder + media-core (Rust)'
      : `Node server (gateway + live TV${lacks.dvr ? '' : ' + DVR'})` + (rust.transcoder ? ' + transcoder' : '') + (rust.mediacore ? ' + media-core' : '') + (rust.transcoder || rust.mediacore ? ' (Rust)' : ''),
  }
}

/** What the Node server needs before it can boot from `repo`; returns a reason string or null. */
function nodeServerProblem(repo) {
  if (!has(repo, 'node_modules', 'tsx', 'dist', 'loader.mjs') || !hasDir(repo, 'node_modules', 'hono')) {
    return `node_modules is missing in ${repo} (the server of this commit is TypeScript run through tsx): run \`cd ${repo} && npm ci\``
  }
  if (has(repo, 'crates', 'emerald-contracts-napi', 'package.json')) {
    const dir = path.join(repo, 'crates', 'emerald-contracts-napi')
    let built = false
    try { built = fs.readdirSync(dir).some((f) => f.endsWith('.node')) } catch {}
    if (!built) return `the server's native addon is not built in ${dir} (no *.node): run \`cd ${repo} && npm run build:napi\``
  }
  return null
}

/** `engines.node` of the checkout against the running node; a note for boot-failure messages. */
function nodeEngineNote(repo) {
  try {
    const want = /(\d+)/.exec(JSON.parse(read(repo, 'package.json')).engines.node)
    const have = Number(process.versions.node.split('.')[0])
    if (want && have < Number(want[1])) return ` (note: this commit asks for node >=${want[1]}, running ${process.versions.node})`
  } catch {}
  return ''
}

module.exports = { detectEra, nodeServerProblem, nodeEngineNote }
