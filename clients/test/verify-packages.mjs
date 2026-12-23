#!/usr/bin/env node
// Machine checks for the packaged TV clients, in headless Chromium.
//
//   node clients/test/verify-packages.mjs [--wgt f.wgt] [--ipk f.ipk]
//        [--android-assets dir] [--cast dir] [--json]
//
// With no arguments it checks whatever scripts/build-clients.sh left in
// clients/build/ plus the Cast receiver in clients/chromecast/receiver/.
//
// What this proves: the archives have the layout the platform installers
// read, the packaged index.html loads, remote-control key events with each
// platform's key codes reach page listeners (trusted events, sent through
// the DevTools protocol), and the platform shim's Back / exit / first-run
// behaviour works against stubbed platform objects. What it cannot prove:
// anything about a real TV's engine, decoder or remote. Chromium here is
// years newer than any TV browser.
//
// Exit code: 0 when no check failed (warnings allowed), 1 otherwise.

import { execFileSync } from 'node:child_process'
import { createServer } from 'node:http'
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, extname, join, normalize, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { launchChromium } from '../shared/browser.mjs'
import { stage } from '../shared/stage.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../..')
const SERVER = 'https://emerald.example'

const args = process.argv.slice(2)
const opt = (name) => {
  const i = args.indexOf(`--${name}`)
  return i >= 0 ? args[i + 1] : undefined
}
const asJson = args.includes('--json')

const results = []
function record(platform, name, status, detail = '') {
  results.push({ platform, name, status, detail })
  if (!asJson) console.log(`${status.padEnd(4)} ${platform.padEnd(10)} ${name}${detail ? `  (${detail})` : ''}`)
}
async function check(platform, name, fn) {
  try {
    const detail = await fn()
    record(platform, name, 'PASS', typeof detail === 'string' ? detail : '')
    return true
  } catch (e) {
    record(platform, name, e.warn ? 'WARN' : 'FAIL', String(e.message).split('\n')[0])
    return false
  }
}
function assert(cond, message) {
  if (!cond) throw new Error(message)
}
function warn(message) {
  const e = new Error(message)
  e.warn = true
  return e
}

const temps = []
function tempDir(tag) {
  const d = mkdtempSync(join(tmpdir(), `emerald-${tag}-`))
  temps.push(d)
  return d
}

// --- helpers ----------------------------------------------------------------

/** Records every keydown that reaches the document, before any page script. */
const RECORDER = `
  window.__keys = [];
  document.addEventListener('keydown', function (e) {
    window.__keys.push({ keyCode: e.keyCode, trusted: e.isTrusted, prevented: e.defaultPrevented });
  }, true);
`
const STUBS = {
  tizen: `
    window.__exits = 0; window.__registered = [];
    window.tizen = {
      tvinputdevice: {
        registerKey: function (k) { window.__registered.push(k); },
        registerKeyBatch: function (ks) { window.__registered = window.__registered.concat(ks); }
      },
      application: { getCurrentApplication: function () { return { exit: function () { window.__exits++; } }; } }
    };`,
  webos: `
    window.__exits = 0;
    window.PalmSystem = { platformBack: function () { window.__exits++; } };`,
  androidtv: `
    window.__exits = 0; window.__nativeUrl = ${JSON.stringify(SERVER)};
    window.EmeraldNative = {
      getServerUrl: function () { return window.__nativeUrl; },
      setServerUrl: function (u) { window.__nativeUrl = u; },
      openSetup: function () {},
      exit: function () { window.__exits++; }
    };`,
}

async function pressKey(page, keyCode) {
  const cdp = await page.context().newCDPSession(page)
  await cdp.send('Input.dispatchKeyEvent', { type: 'rawKeyDown', windowsVirtualKeyCode: keyCode, nativeVirtualKeyCode: keyCode })
  await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', windowsVirtualKeyCode: keyCode, nativeVirtualKeyCode: keyCode })
  await cdp.detach()
}

const keysSeen = (page) => page.evaluate(() => window.__keys.map((k) => k.keyCode))

function serveDir(dir) {
  const types = { '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css', '.png': 'image/png', '.json': 'application/json', '.svg': 'image/svg+xml' }
  const server = createServer((req, res) => {
    const path = normalize(decodeURIComponent(new URL(req.url, 'http://x').pathname)).replace(/^(\.\.[/\\])+/, '')
    let file = join(dir, path)
    if (existsSync(file) && statSync(file).isDirectory()) file = join(file, 'index.html')
    if (!file.startsWith(dir) || !existsSync(file)) {
      res.writeHead(404).end()
      return
    }
    res.writeHead(200, { 'content-type': types[extname(file)] ?? 'application/octet-stream' })
    res.end(readFileSync(file))
  })
  return new Promise((r) => server.listen(0, '127.0.0.1', () => r({ server, origin: `http://127.0.0.1:${server.address().port}` })))
}

/** The shared remote-control checks for an unpacked Tizen / webOS app dir. */
async function remoteChecks(browser, platform, appDir, backKey) {
  const indexUrl = pathToFileURL(join(appDir, 'index.html')).toString()
  const context = await browser.newContext()
  await context.addInitScript(RECORDER + STUBS[platform])
  // The first-run form verifies the server with /api/health; answer for it.
  await context.route(`${SERVER}/**`, (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', headers: { 'access-control-allow-origin': '*' }, body: '{"ok":true}' }),
  )
  const page = await context.newPage()
  const pageErrors = []
  page.on('pageerror', (e) => pageErrors.push(e.message))

  await check(platform, 'first run opens the server form', async () => {
    await page.goto(indexUrl)
    await page.waitForURL(/emerald-setup\.html$/, { timeout: 5000 })
  })
  await check(platform, 'server form works with D-pad + OK only', async () => {
    assert(await page.evaluate(() => document.activeElement.id === 'url'), 'address field is not focused on entry')
    await page.keyboard.type('emerald.example') // the TV keyboard's output
    await pressKey(page, 40) // Down
    assert(await page.evaluate(() => document.activeElement.id === 'connect'), 'Down did not move focus to Connect')
    await pressKey(page, 38) // Up
    assert(await page.evaluate(() => document.activeElement.id === 'url'), 'Up did not return to the field')
    await pressKey(page, 40)
    await Promise.all([page.waitForURL(/index\.html$/, { timeout: 8000 }), pressKey(page, 13)])
    const cfg = await page.evaluate(() => window.__EMERALD_CONFIG__)
    assert(cfg.apiBaseUrl === SERVER, `apiBaseUrl is ${cfg.apiBaseUrl}`)
    assert(cfg.platform === platform && cfg.tvMode === true, 'platform/tvMode not set')
    return `apiBaseUrl=${cfg.apiBaseUrl}`
  })
  await check(platform, 'index.html loads from the package without script errors', async () => {
    await page.goto(indexUrl)
    await page.waitForLoadState('load')
    assert((await page.evaluate(() => window.EmeraldTV && window.EmeraldTV.platform)) === platform, 'shim did not initialise')
    assert(pageErrors.length === 0, `page errors: ${pageErrors.join(' | ')}`)
  })
  await check(platform, 'web app rendered', async () => {
    const rendered = await page
      .waitForFunction(() => {
        const r = document.getElementById('root')
        return r ? r.childElementCount > 0 : document.body.innerText.trim().length > 0
      }, null, { timeout: 5000 })
      .then(() => true, () => false)
    if (!rendered) {
      const modules = await page.evaluate(() => document.querySelectorAll('script[type=module]').length)
      throw warn(modules > 0
        ? 'nothing rendered: index.html uses <script type="module">, which browsers refuse to load from file://. The TV bundle must use classic scripts (legacy build)'
        : 'nothing rendered within 5 s')
    }
  })
  if (platform === 'tizen') {
    await check(platform, 'media keys registered through tizen.tvinputdevice', async () => {
      const reg = await page.evaluate(() => window.__registered)
      for (const k of ['MediaPlayPause', 'MediaPlay', 'MediaPause', 'MediaStop', 'MediaRewind', 'MediaFastForward']) {
        assert(reg.includes(k), `${k} not registered`)
      }
      return reg.join(',')
    })
  }
  await check(platform, `Enter (13) and Back (${backKey}) reach page listeners as trusted keydown`, async () => {
    await page.evaluate(() => {
      window.__keys = []
      // A page that owns Back: claims it, like the TV-mode router will.
      window.__claim = (e) => { if (e.keyCode === window.EmeraldTV.keys.BACK) e.preventDefault() }
      document.addEventListener('keydown', window.__claim)
    })
    for (const k of [13, 37, 38, 39, 40, backKey]) await pressKey(page, k)
    const seen = await page.evaluate(() => window.__keys)
    assert(JSON.stringify(seen.map((k) => k.keyCode)) === JSON.stringify([13, 37, 38, 39, 40, backKey]), `saw ${JSON.stringify(seen)}`)
    assert(seen.every((k) => k.trusted), 'events were not trusted')
    assert((await page.evaluate(() => window.EmeraldTV.keys.BACK)) === backKey, 'EmeraldTV.keys.BACK mismatch')
    await page.waitForTimeout(500)
    assert((await page.evaluate(() => window.__exits)) === 0, 'shim exited although the page claimed Back')
  })
  await check(platform, 'unclaimed Back walks history, then exits at the root', async () => {
    await page.evaluate(() => {
      document.removeEventListener('keydown', window.__claim)
      window.__pops = 0
      window.addEventListener('popstate', () => window.__pops++)
      history.pushState({ depth: 1 }, '', '#detail')
    })
    await pressKey(page, backKey)
    await page.waitForFunction(() => window.__pops === 1, null, { timeout: 3000 })
    await page.waitForTimeout(500)
    assert((await page.evaluate(() => window.__exits)) === 0, 'exited while there was history to go back to')
    // Fresh page = root of the app: nothing behind it.
    const fresh = await context.newPage()
    await fresh.goto(indexUrl)
    // A tab starts on about:blank; an installed app starts on its own page.
    const cdp = await context.newCDPSession(fresh)
    await cdp.send('Page.resetNavigationHistory')
    await cdp.detach()
    assert((await fresh.evaluate(() => history.length)) === 1, 'could not reset tab history for the root check')
    await pressKey(fresh, backKey)
    await fresh.waitForFunction(() => window.__exits === 1, null, { timeout: 3000 })
    await fresh.close()
  })
  await context.close()
}

// --- Tizen ------------------------------------------------------------------

async function verifyTizen(browser, wgt) {
  const dir = tempDir('wgt')
  const ok = await check('tizen', '.wgt is a zip with config.xml, icon and index.html at its root', () => {
    execFileSync('unzip', ['-q', '-o', wgt, '-d', dir])
    for (const f of ['config.xml', 'icon.png', 'index.html', 'emerald-platform.js', 'emerald-config.js']) {
      assert(existsSync(join(dir, f)), `${f} missing`)
    }
    const xml = readFileSync(join(dir, 'config.xml'), 'utf8')
    assert(!/@[A-Z_]+@/.test(xml), 'config.xml still has an unreplaced @PLACEHOLDER@')
    assert(!existsSync(join(dir, 'author-signature.xml')), 'unexpectedly signed')
    return `${statSync(wgt).size} bytes, unsigned`
  })
  if (ok) await remoteChecks(browser, 'tizen', dir, 10009)
}

// --- webOS ------------------------------------------------------------------

async function verifyWebos(browser, ipk) {
  const dir = tempDir('ipk')
  let appDir = null
  const ok = await check('webos', '.ipk is an ar archive: debian-binary, control.tar.gz, data.tar.gz', () => {
    const members = execFileSync('ar', ['t', ipk], { encoding: 'utf8' }).trim().split('\n')
    assert(JSON.stringify(members) === JSON.stringify(['debian-binary', 'control.tar.gz', 'data.tar.gz']), `members: ${members}`)
    execFileSync('ar', ['x', ipk], { cwd: dir })
    assert(readFileSync(join(dir, 'debian-binary'), 'utf8') === '2.0\n', 'debian-binary is not 2.0')
    execFileSync('tar', ['-xzf', 'control.tar.gz'], { cwd: dir })
    execFileSync('tar', ['-xzf', 'data.tar.gz'], { cwd: dir })
    const control = readFileSync(join(dir, 'control'), 'utf8')
    const id = /^Package: (.+)$/m.exec(control)?.[1]
    const version = /^Version: (.+)$/m.exec(control)?.[1]
    assert(id && version, 'control has no Package/Version')
    assert(/^Architecture: all$/m.test(control), 'Architecture is not all')
    appDir = join(dir, 'usr/palm/applications', id)
    const info = JSON.parse(readFileSync(join(appDir, 'appinfo.json'), 'utf8'))
    assert(info.id === id && info.version === version, 'appinfo.json id/version differ from control')
    const pkg = JSON.parse(readFileSync(join(dir, 'usr/palm/packages', id, 'packageinfo.json'), 'utf8'))
    assert(pkg.id === id && pkg.app === id && pkg.version === version, 'packageinfo.json mismatch')
    for (const f of [info.main, info.icon, info.largeIcon, 'emerald-platform.js']) {
      assert(existsSync(join(appDir, f)), `${f} missing from the app directory`)
    }
    assert(info.disableBackHistoryAPI === true, 'disableBackHistoryAPI is not true: Back (461) would never reach the page')
    return `${id} ${version}, ${statSync(ipk).size} bytes`
  })
  if (ok) await remoteChecks(browser, 'webos', appDir, 461)
}

// --- Android TV assets ------------------------------------------------------

async function verifyAndroidAssets(browser, assetsDir) {
  const { server, origin } = await serveDir(dirname(assetsDir))
  const base = `${origin}/${assetsDir.split(/[/\\]/).pop()}/index.html`
  const context = await browser.newContext()
  await context.addInitScript(RECORDER + STUBS.androidtv)
  const page = await context.newPage()
  const errors = []
  page.on('pageerror', (e) => errors.push(e.message))
  await check('androidtv', 'staged assets load from an http(s) origin, server URL comes from the host', async () => {
    await page.goto(base)
    const cfg = await page.evaluate(() => window.__EMERALD_CONFIG__)
    assert(cfg.platform === 'androidtv' && cfg.apiBaseUrl === SERVER, JSON.stringify(cfg))
    assert(!/emerald-setup/.test(page.url()), 'redirected to the web setup form (Android asks natively)')
    assert(errors.length === 0, errors.join(' | '))
  })
  await check('androidtv', 'web app rendered', async () => {
    const rendered = await page
      .waitForFunction(() => {
        const r = document.getElementById('root')
        return r ? r.childElementCount > 0 : document.body.innerText.trim().length > 0
      }, null, { timeout: 5000 })
      .then(() => true, () => false)
    if (!rendered) throw warn('nothing rendered within 5 s')
  })
  await check('androidtv', 'D-pad keys (37-40, 13) reach the page', async () => {
    await page.evaluate(() => { window.__keys = [] })
    for (const k of [37, 38, 39, 40, 13]) await pressKey(page, k)
    assert(JSON.stringify(await keysSeen(page)) === '[37,38,39,40,13]', JSON.stringify(await keysSeen(page)))
  })
  await check('androidtv', 'EmeraldTV.dispatchBack(): false when unclaimed, true when the page claims Back', async () => {
    assert((await page.evaluate(() => window.EmeraldTV.dispatchBack())) === false, 'unclaimed Back reported as handled')
    assert((await keysSeen(page)).includes(4), 'page did not see the synthesized Back keydown (keyCode 4)')
    const claimed = await page.evaluate(() => {
      document.addEventListener('keydown', (e) => { if (e.keyCode === 4 || e.key === 'GoBack') e.preventDefault() })
      return window.EmeraldTV.dispatchBack()
    })
    assert(claimed === true, 'claimed Back reported as unhandled')
    assert((await page.evaluate(() => window.__exits)) === 0, 'shim must leave exit to the activity')
  })
  await context.close()
  server.close()
}

// --- Cast receiver ----------------------------------------------------------

/** A stand-in for Google's receiver SDK, served in place of the gstatic URL:
 *  enough surface for receiver.js to start and for a LOAD to be intercepted. */
const CAST_STUB = `
(function () {
  var state = { interceptors: {}, started: null, listeners: {}, sent: [] };
  var playerManager = {
    setMessageInterceptor: function (t, f) { state.interceptors[t] = f; },
    addEventListener: function (t, f) { state.listeners[t] = f; },
    getAudioTracksManager: function () { throw new Error('none'); },
    getTextTracksManager: function () { throw new Error('none'); },
    getCurrentTimeSec: function () { return 0; }, getDurationSec: function () { return 0; }, stop: function () {}
  };
  var context = {
    getPlayerManager: function () { return playerManager; },
    canDisplayType: function () { return false; },
    getDeviceCapabilities: function () { return {}; },
    sendCustomMessage: function (ns, id, m) { state.sent.push(m); },
    addCustomMessageListener: function () {}, addEventListener: function () {},
    start: function (o) { state.started = o; }
  };
  function Track(id, type) { this.trackId = id; this.type = type; }
  function ErrorData(type) { this.type = type; }
  window.__castStub = state;
  window.cast = { framework: {
    CastReceiverContext: { getInstance: function () { return context; } },
    CastReceiverOptions: function () {}, PlaybackConfig: function () {},
    events: { EventType: { PLAYER_LOAD_COMPLETE: 'a', MEDIA_FINISHED: 'b', REQUEST_STOP: 'c' } },
    system: { EventType: { SHUTDOWN: 's' }, MessageType: { JSON: 'JSON' } },
    messages: {
      MessageType: { LOAD: 'LOAD' }, StreamType: { BUFFERED: 'BUFFERED', LIVE: 'LIVE' },
      HlsSegmentFormat: { FMP4: 'fmp4', TS: 'ts' }, HlsVideoSegmentFormat: { FMP4: 'fmp4', MPEG2_TS: 'mpeg2_ts' },
      TrackType: { TEXT: 'TEXT' }, TextTrackType: { SUBTITLES: 'SUBTITLES' },
      ErrorType: { LOAD_FAILED: 'LOAD_FAILED' }, ErrorReason: { INVALID_REQUEST: 'INVALID_REQUEST' },
      EndedReason: { INTERRUPTED: 'INTERRUPTED' }, Command: { ALL_BASIC_MEDIA: 12303, EDIT_TRACKS: 4096 },
      Track: Track, ErrorData: ErrorData
    }
  } };
})();`

async function verifyCast(browser, receiverDir) {
  const { server, origin } = await serveDir(receiverDir)
  const context = await browser.newContext()
  const page = await context.newPage()
  const errors = []
  page.on('pageerror', (e) => errors.push(e.message))
  let sdkRequested = false
  await context.route('https://www.gstatic.com/cast/sdk/libs/caf_receiver/v3/cast_receiver_framework.js', (route) => {
    sdkRequested = true
    return route.fulfill({ status: 200, contentType: 'text/javascript', body: CAST_STUB })
  })
  await context.route(`${SERVER}/**`, (route) => {
    const url = route.request().url()
    const body = url.includes('.m3u8') ? '#EXTM3U\n#EXT-X-MAP:URI="init.mp4"\n#EXTINF:6,\nseg0.m4s\n' : '{}'
    return route.fulfill({ status: 200, headers: { 'access-control-allow-origin': '*' }, contentType: 'text/plain', body })
  })
  await check('chromecast', 'receiver page loads, requests the official SDK URL and starts the context', async () => {
    await page.goto(`${origin}/index.html`)
    await page.waitForFunction(() => window.__castStub && window.__castStub.started, null, { timeout: 5000 })
    assert(sdkRequested, 'the Web Receiver SDK script was not requested')
    assert(await page.evaluate(() => document.querySelector('cast-media-player') !== null), 'no <cast-media-player> element')
    assert(await page.evaluate(() => typeof window.__castStub.interceptors.LOAD === 'function'), 'no LOAD interceptor')
    assert(await page.evaluate(() => typeof window.__castStub.started.playbackConfig.segmentRequestHandler === 'function'), 'no segment handler')
    assert(errors.length === 0, errors.join(' | '))
  })
  await check('chromecast', 'a LOAD with a grant is rewritten to the tokenized HLS URL in the page', async () => {
    const out = await page.evaluate(async (server) => {
      const load = { media: { customData: { serverUrl: server, grant: { delivery: 'hls', url: '/api/transcode/session/s1/index.m3u8?t=TOK', durationSecs: 100 } } } }
      const r = await window.__castStub.interceptors.LOAD(load)
      return { url: r.media.contentUrl, type: r.media.contentType, fmt: r.media.hlsVideoSegmentFormat }
    }, SERVER)
    assert(out.url === `${SERVER}/api/transcode/session/s1/index.m3u8?t=TOK`, JSON.stringify(out))
    assert(out.type === 'application/x-mpegurl' && out.fmt === 'fmp4', JSON.stringify(out))
    await page.evaluate(() => window.__emeraldCastReceiver.endCurrent())
  })
  await context.close()
  server.close()
}

// --- main -------------------------------------------------------------------

const buildDir = join(root, 'clients/build')
const firstMatch = (dir, re) => (existsSync(dir) ? readdirSync(dir).filter((f) => re.test(f)).map((f) => join(dir, f))[0] : undefined)
const explicit = ['wgt', 'ipk', 'android-assets', 'cast'].some((n) => opt(n))
const wgt = opt('wgt') ?? (explicit ? undefined : firstMatch(buildDir, /\.wgt$/))
const ipk = opt('ipk') ?? (explicit ? undefined : firstMatch(buildDir, /\.ipk$/))
const cast = opt('cast') ?? (explicit ? undefined : join(root, 'clients/chromecast/receiver'))
let androidAssets = opt('android-assets')
if (!androidAssets && !explicit) {
  // The APK's web payload is just the staged assets: stage the same input the
  // other packages were built from, when it is still there.
  const staged = join(buildDir, 'stage/tizen')
  if (existsSync(join(staged, 'index.html'))) {
    androidAssets = join(tempDir('android'), 'web')
    stage({ platform: 'androidtv', assetsDir: staged, outDir: androidAssets, version: '0.0.0' })
  }
}

const browser = await launchChromium()
try {
  if (wgt) await verifyTizen(browser, resolve(wgt))
  else record('tizen', 'package', 'SKIP', 'no .wgt given or found in clients/build')
  if (ipk) await verifyWebos(browser, resolve(ipk))
  else record('webos', 'package', 'SKIP', 'no .ipk given or found in clients/build')
  if (androidAssets) await verifyAndroidAssets(browser, resolve(androidAssets))
  else record('androidtv', 'assets', 'SKIP', 'no staged assets')
  if (cast) await verifyCast(browser, resolve(cast))
} finally {
  await browser.close()
  for (const d of temps) rmSync(d, { recursive: true, force: true })
}

const failed = results.filter((r) => r.status === 'FAIL').length
const warned = results.filter((r) => r.status === 'WARN').length
if (asJson) console.log(JSON.stringify(results, null, 2))
else console.log(`\n${results.filter((r) => r.status === 'PASS').length} passed, ${warned} warning(s), ${failed} failed`)
process.exit(failed ? 1 : 0)
