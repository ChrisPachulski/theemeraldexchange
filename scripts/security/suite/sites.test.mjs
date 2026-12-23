// Each static outbound rule, both ways: the hole is reported, and gone once
// repaired, in every way it is likely to be repaired. The repairs are judged
// by what the call is given, so none of these names means anything.
//   node --test scripts/security/suite/sites.test.mjs
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { compose, nodeSites, pythonSites, rustSites } from './sites.mjs'

function judge(files) {
  const tree = fs.mkdtempSync(path.join(os.tmpdir(), 'suite-sites-'))
  try {
    for (const [f, text] of Object.entries(files)) {
      fs.mkdirSync(path.dirname(path.join(tree, f)), { recursive: true })
      fs.writeFileSync(path.join(tree, f), text)
    }
    const parts = [nodeSites(tree, []), rustSites(tree, []), pythonSites(tree)].filter(Boolean)
    return { open: [...parts.flatMap((p) => p.findings), ...compose(tree)].map((f) => f.where), sites: parts.flatMap((p) => p.sites) }
  } finally { fs.rmSync(tree, { recursive: true, force: true }) }
}
const rule = (name, broken, repaired) => {
  for (const [how, files] of Object.entries(broken)) test(`${name}: ${how} is reported`, () => { const r = judge(files); assert.ok(r.open.length > 0, JSON.stringify(r.sites)) })
  for (const [how, files] of Object.entries(repaired)) test(`${name}: ${how} is clean`, () => { const r = judge(files); assert.deepEqual(r.open, []); assert.deepEqual(r.sites.filter((s) => s.verdict === 'unjudged'), []) })
}
const ts = (text) => ({ 'server/a.ts': text })
const U = "const API = 'https://api.example.com/v1'\n"

rule('fetch', {
  'a plain call': ts(`${U}export async function get(id: string) {\n  return fetch(\`\${API}/\${id}\`)\n}\n`),
  'an init without the option': ts(`${U}export async function get() {\n  return fetch(API, { headers: { a: 'b' }, signal: AbortSignal.timeout(5) })\n}\n`),
  'told to follow': ts(`${U}export async function get() {\n  return fetch(API, { redirect: 'follow' })\n}\n`),
  'told only sometimes': ts(`${U}export async function get(strict: boolean) {\n  return fetch(API, { redirect: strict ? 'manual' : 'follow' })\n}\n`),
  'the option on another call': ts(`${U}const other = { redirect: 'error' }\nexport async function get() {\n  return fetch(API, { method: 'GET' })\n}\n`),
  'a later spread undoing it': ts(`${U}const loose = { redirect: 'follow' as const }\nexport async function get() {\n  return fetch(API, { redirect: 'error', ...loose })\n}\n`),
}, {
  'manual': ts(`${U}export async function get() {\n  return fetch(API, { headers: {}, redirect: 'manual' })\n}\n`),
  'error in a named init': ts(`${U}export async function get() {\n  const init: RequestInit = { headers: {}, redirect: 'error' }\n  return fetch(API, init)\n}\n`),
  'set on the init afterwards': ts(`${U}export async function get() {\n  const init: RequestInit = { headers: {} }\n  init.redirect = 'error'\n  return fetch(API, init)\n}\n`),
  'spread from shared options': ts(`${U}const HARD = { redirect: 'error' as const, cache: 'no-store' as const }\nexport async function get() {\n  return fetch(API, { ...HARD, headers: {} })\n}\n`),
  'a constant for the value': ts(`${U}const STAY = 'manual' as const\nexport async function get() {\n  return fetch(API, { redirect: STAY })\n}\n`),
  'options made by a function': ts(`${U}function opts(h: string) {\n  return { headers: { h }, redirect: 'manual' as const }\n}\nexport async function get() {\n  return fetch(API, opts('x'))\n}\n`),
  'options from another file': { 'server/a.ts': `import { HARD } from './b.js'\n${U}export async function get() {\n  return fetch(API, { ...HARD })\n}\n`, 'server/b.ts': "export const HARD = { redirect: 'error' as const }\n" },
})
const W = (inner, outer = '{ headers: {} }') => ts(`${U}export async function load(url: string, init: RequestInit, ms: number): Promise<Response> {\n  return await fetch(url, ${inner})\n}\nexport async function get() {\n  return load(API, ${outer}, 5)\n}\n`)
rule('a function that fetches for others', {
  'nobody says': W('{ ...init, signal: AbortSignal.timeout(ms) }'),
  'handing the init on whole': W('init'),
  'a caller undoing its default': W("{ redirect: 'manual', ...init }", "{ redirect: 'follow' }"),
}, {
  'the function says': W("{ ...init, redirect: 'error', signal: AbortSignal.timeout(ms) }"),
  'the function says by default': W("{ redirect: 'error', ...init }"),
  'the caller says': W('{ ...init, signal: AbortSignal.timeout(ms) }', "{ headers: {}, redirect: 'manual' }"),
  'the function takes a default of its own': W("{ ...init, redirect: init.redirect ?? 'manual' }"),
})
const SDK = (given, more = '') => ts(`${more}import Anthropic from '@anthropic-ai/sdk'\nexport async function ask(key: string) {\n  const client = new Anthropic(${given})\n  return client\n}\n`)
rule('the Anthropic client', {
  'as it comes': SDK('{ apiKey: key }'),
  'a fetch of its own that follows': SDK('{ apiKey: key, fetch: (url, init) => fetch(url, init) }'),
  'options that follow': SDK("{ apiKey: key, fetchOptions: { redirect: 'follow' } }"),
}, {
  'fetchOptions': SDK("{ apiKey: key, fetchOptions: { redirect: 'error' } }"),
  'a fetch written in place': SDK("{ apiKey: key, fetch: (url, init) => fetch(url, { ...init, redirect: 'manual' }) }"),
  'a fetch defined apart': SDK('{ apiKey: key, fetch: still }', "const still: typeof fetch = async (url, init) => fetch(url, { ...init, redirect: 'error' })\n"),
  'a fetch declared as a function': SDK('{ apiKey: key, fetch: still }', "async function still(url: string, init?: RequestInit) {\n  return fetch(url, { ...init, redirect: 'error' })\n}\n"),
  'options kept in a constant': SDK('OPTS', "const OPTS = { apiKey: 'x', fetchOptions: { redirect: 'error' as const } }\n"),
})
const FF = (args, opts = '{ stdio: ["pipe", "pipe", "pipe"] }', more = '') => ts(`${more}export function play(upstreamUrl: string, body: Readable) {\n  const p = spawn('ffmpeg', ${args}, ${opts})\n  return p\n}\n`)
rule('ffmpeg', {
  'given the URL': FF("['-rw_timeout', '5', '-i', upstreamUrl, '-f', 'hls', 'x.m3u8']"),
  'given the URL by a list made earlier': FF('args', '{}', "const args = ['-user_agent', 'x', '-i', upstreamUrl, 'x.m3u8']\n"),
  'beside a proxy meant for something else': FF("['-rw_timeout', '5', '-i', upstreamUrl, 'x.m3u8']", '{}', 'export function other() {\n  const env = { http_proxy: "http://127.0.0.1:1" }\n  return env\n}\n'),
}, {
  'a proxy in its environment': FF("['-rw_timeout', '5', '-i', upstreamUrl, 'x.m3u8']", '{ env: { ...process.env, http_proxy: proxyUrl } }'),
  'a proxy in an environment made elsewhere': FF("['-rw_timeout', '5', '-i', upstreamUrl, 'x.m3u8']", '{ env: jailed() }', 'function jailed() {\n  return { ...process.env, http_proxy: `http://127.0.0.1:${port}` }\n}\n'),
  'a proxy among its options': FF("['-http_proxy', proxyUrl, '-i', upstreamUrl, 'x.m3u8']"),
  'fed the bytes instead': FF("['-i', 'pipe:0', '-f', 'hls', 'x.m3u8']"),
  'no network protocol': FF("['-protocol_whitelist', 'file,crypto', '-i', upstreamUrl, 'x.m3u8']"),
  'a local file': FF("['-i', input, 'x.mp4']"),
})

const rs = (text) => ({ 'crates/media-core/src/tmdb.rs': `use reqwest;\nconst BASE: &str = "https://api.example.com/3";\n${text}` })
const RS = (build, more = '') => rs(`${more}\npub fn make() -> Tmdb {\n    let http = reqwest::Client::builder()\n        .timeout(Duration::from_secs(5))${build}\n        .build()\n        .expect("client");\n    Tmdb { http }\n}\nimpl Tmdb {\n    pub async fn search(&self) -> Result<Response> {\n        self.http.get(format!("{BASE}/search")).send().await\n    }\n}\n`)
rule('a reqwest client', {
  'as it comes': RS(''),
  'a shorter limit': RS('\n        .redirect(reqwest::redirect::Policy::limited(3))'),
  'a policy that follows whatever it is given': RS('\n        .redirect(reqwest::redirect::Policy::custom(|attempt| attempt.follow()))'),
}, {
  'none': RS('\n        .redirect(reqwest::redirect::Policy::none())'),
  'none, imported': RS('\n        .redirect(Policy::none())'),
  'a limit of nothing': RS('\n        .redirect(redirect::Policy::limited(0))'),
  'a policy that looks at each hop': RS('\n        .redirect(reqwest::redirect::Policy::custom(|attempt| {\n            if attempt.url().host_str() == Some("api.example.com") { attempt.follow() } else { attempt.stop() }\n        }))'),
  'a policy made by a function': RS('\n        .redirect(stay())', 'fn stay() -> Policy {\n    Policy::custom(|a| {\n        if a.url().scheme() != "https" { return a.error("no"); }\n        a.stop()\n    })\n}\n'),
})

const py = (text) => ({ 'recommender/app/x.py': text })
rule('the Python clients', {
  'httpx told to follow': py('import httpx\nc = httpx.AsyncClient(follow_redirects=True)\n'),
  'httpx told to follow on one call': py('import httpx\nc = httpx.Client()\nr = c.get(url, follow_redirects=True)\n'),
  'requests as it comes': py('import requests\nr = requests.get(url, timeout=5)\n'),
  'a session as it comes': py('import requests\ns = requests.Session()\nr = s.get(url)\n'),
}, {
  'httpx as it comes': py('import httpx\nc = httpx.AsyncClient(timeout=5)\nr = c.get(url)\n'),
  'httpx told not to by a constant': py('import httpx\nFOLLOW = False\nc = httpx.AsyncClient(follow_redirects=FOLLOW)\n'),
  'httpx told not to on each call': py('import httpx\nc = httpx.Client(follow_redirects=True)\nr = c.get(url, follow_redirects=False)\n'),
  'requests told not to': py('import requests\nr = requests.get(url, allow_redirects=False)\n'),
  'a session told not to on each call': py('import requests\ns = requests.Session()\nr = s.get(url, allow_redirects=False)\n'),
  'a session with no hops': py('import requests\ns = requests.Session()\ns.max_redirects = 0\nr = s.get(url)\n'),
})

const dc = (lines) => ({ 'docker-compose.yml': `services:\n  media-core:\n${lines}` })
rule('compose', {
  'a mode that only warns': dc('    environment:\n      MEDIA_INTERNAL_PRINCIPAL_MODE: ${MEDIA_INTERNAL_PRINCIPAL_MODE:-warn}\n'),
  'a mode left empty': dc('    environment:\n      - INTERNAL_PRINCIPAL_MODE=${INTERNAL_PRINCIPAL_MODE:-}\n'),
  'a port for everyone': dc('    ports:\n      - "8002:8002"\n'),
  'a port on any address by default': dc('    ports:\n      - "${BIND:-0.0.0.0}:8002:8002"\n'),
}, {
  'enforcing by default': dc('    environment:\n      MEDIA_INTERNAL_PRINCIPAL_MODE: ${MEDIA_INTERNAL_PRINCIPAL_MODE:-enforce}\n'),
  'enforcing, as a list': dc('    environment:\n      - INTERNAL_PRINCIPAL_MODE=enforce\n'),
  'no default': dc('    environment:\n      INTERNAL_PRINCIPAL_MODE: ${INTERNAL_PRINCIPAL_MODE:?say which}\n'),
  'a port for this machine': dc('    ports:\n      - "127.0.0.1:8002:8002"\n'),
  'a port on this machine by default': dc('    ports:\n      - "${BIND:-127.0.0.1}:${PORT:-8002}:8002"\n'),
  'no port': dc('    expose:\n      - "8002"\n'),
})
