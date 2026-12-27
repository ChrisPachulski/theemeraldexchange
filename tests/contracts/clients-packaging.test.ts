// Contract tests for the TV client packaging under clients/: the manifests
// obey the platform rules that can be checked without the platform (sources
// cited in each clients/<platform>/README.md), and the packaging scripts
// produce archives with the layout the installers read. Loading the packaged
// pages in a browser is clients/test/verify-packages.mjs.

import { describe, it, expect, beforeAll, afterAll, vi } from 'vitest'
import { execFileSync, spawnSync } from 'node:child_process'
import { symlinkSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync, existsSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { JSDOM } from 'jsdom'
// @ts-expect-error plain ES module without types
import { injectShim, relativizeRootPaths, stage } from '../../clients/shared/stage.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../..')
const clients = join(root, 'clients')
const repoVersion = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')).version as string

// These run the packaging scripts, which a busy machine makes slow.
vi.setConfig({ testTimeout: 60_000 })

let tmp = ''
let assets = ''

beforeAll(() => {
  tmp = mkdtempSync(join(tmpdir(), 'emerald-clients-test-'))
  assets = join(tmp, 'web')
  mkdirSync(join(assets, 'assets'), { recursive: true })
  writeFileSync(
    join(assets, 'index.html'),
    '<!doctype html><html><head><meta charset="utf-8"><title>t</title></head><body><div id="root">x</div><script src="/assets/app.js"></script></body></html>',
  )
  writeFileSync(join(assets, 'assets/app.js'), 'window.__app = 1')
})

afterAll(() => {
  rmSync(tmp, { recursive: true, force: true })
})

function xml(text: string): Document {
  return new JSDOM(text, { contentType: 'text/xml' }).window.document
}

function pngSize(file: string): [number, number] {
  const b = readFileSync(file)
  expect(b.subarray(1, 4).toString('latin1')).toBe('PNG')
  return [b.readUInt32BE(16), b.readUInt32BE(20)]
}

function run(script: string, args: string[], env: Record<string, string> = {}) {
  // Stage and build under the temp dir, never in the developer's clients/build.
  return spawnSync(script, args, { encoding: 'utf8', env: { ...process.env, EMERALD_CLIENTS_BUILD_DIR: join(tmp, 'build'), ...env } })
}

// --- staging ----------------------------------------------------------------

describe('clients/shared/stage.mjs', () => {
  it('runs the stage command from a symlinked checkout', () => {
    const alias = join(tmp, 'alias')
    symlinkSync(join(clients, 'shared'), alias, 'dir')
    const output = join(tmp, 'symlinked')
    execFileSync(process.execPath, [join(alias, 'stage.mjs'), 'tizen', assets, output])
    expect(existsSync(join(output, 'emerald-platform.js'))).toBe(true)
  })

  it('puts the config and the shim ahead of every other script', () => {
    const html = injectShim('<html><head><script src="a.js"></script></head><body></body></html>')
    expect(html.indexOf('emerald-config.js')).toBeLessThan(html.indexOf('emerald-platform.js'))
    expect(html.indexOf('emerald-platform.js')).toBeLessThan(html.indexOf('a.js'))
    expect(injectShim(html)).toBe(html) // idempotent
  })

  it('rewrites root-absolute asset paths, and only those', () => {
    const { html, count } = relativizeRootPaths(
      '<link href="/a.css"><script src="/assets/x.js"></script><a href="//cdn.example/x">c</a><img src="https://emerald.example/i.png"><script src="rel.js"></script>',
    )
    expect(count).toBe(2)
    expect(html).toContain('href="./a.css"')
    expect(html).toContain('src="./assets/x.js"')
    expect(html).toContain('href="//cdn.example/x"')
    expect(html).toContain('src="rel.js"')
  })

  it('stages per platform: the web form for Tizen/webOS, none for Android (it asks natively)', () => {
    const out = join(tmp, 'staged')
    stage({ platform: 'webos', assetsDir: assets, outDir: out, serverUrl: 'https://emerald.example', version: '1.2.3' })
    expect(existsSync(join(out, 'emerald-setup.html'))).toBe(true)
    expect(readFileSync(join(out, 'emerald-config.js'), 'utf8')).toBe(
      'window.__EMERALD_BUILD__ = {"platform":"webos","version":"1.2.3","defaultServerUrl":"https://emerald.example","setupPage":true};\n',
    )
    stage({ platform: 'androidtv', assetsDir: assets, outDir: out, version: '1.2.3' })
    expect(existsSync(join(out, 'emerald-setup.html'))).toBe(false)
    expect(() => stage({ platform: 'roku', assetsDir: assets, outDir: out })).toThrow(/unknown platform/)
    expect(() => stage({ platform: 'tizen', assetsDir: join(tmp, 'nope'), outDir: out })).toThrow(/index\.html/)
  })
})

// --- the shim ---------------------------------------------------------------

describe('clients/shared/emerald-platform.js', () => {
  const source = readFileSync(join(clients, 'shared/emerald-platform.js'), 'utf8')

  function boot(build: Record<string, unknown>, before = '') {
    const dom = new JSDOM('<!doctype html><html><head></head><body></body></html>', {
      url: 'https://app.example/index.html',
      runScripts: 'outside-only',
    })
    dom.window.eval(`window.__EMERALD_BUILD__ = ${JSON.stringify(build)}; ${before}`)
    dom.window.eval(source)
    return dom.window as unknown as {
      EmeraldTV: {
        platform: string
        keys: Record<string, number>
        registeredKeys: string[]
        normalizeServerUrl(u: unknown): string | null
        getServerUrl(): string | null
        setServerUrl(u: string): string | null
      }
      __EMERALD_CONFIG__: { apiBaseUrl: string | null; tvMode: boolean; platform: string }
      localStorage: Storage
    }
  }

  it('is ES5: no arrow functions, let/const, template strings or classes', () => {
    const code = source.replace(/\/\*[\s\S]*?\*\//g, '').replace(/\/\/.*$/gm, '')
    expect(code).not.toMatch(/=>|\b(let|const|class)\s|`/)
  })

  it('maps each platform\u2019s Back key and keeps arrows/Enter as the DOM values', () => {
    expect(boot({ platform: 'tizen' }).EmeraldTV.keys).toMatchObject({ BACK: 10009, ENTER: 13, LEFT: 37, UP: 38, RIGHT: 39, DOWN: 40, PLAY_PAUSE: 10252 })
    expect(boot({ platform: 'webos' }).EmeraldTV.keys).toMatchObject({ BACK: 461, ENTER: 13, PLAY: 415, PAUSE: 19 })
    expect(boot({ platform: 'androidtv' }).EmeraldTV.keys).toMatchObject({ BACK: 4, ENTER: 13, PLAY_PAUSE: 179 })
  })

  it('registers the Tizen media keys one by one where registerKeyBatch is missing (2015 sets)', () => {
    const w = boot(
      { platform: 'tizen' },
      'window.__reg = []; window.tizen = { tvinputdevice: { registerKey: function (k) { if (k === "MediaTrackNext") throw new Error("no such key"); window.__reg.push(k) } } }',
    )
    expect(w.EmeraldTV.registeredKeys).toContain('MediaPlayPause')
    expect(w.EmeraldTV.registeredKeys).not.toContain('MediaTrackNext')
    expect(w.EmeraldTV.registeredKeys).toHaveLength(7)
  })

  it('normalizes the server address and refuses what is not one', () => {
    const n = boot({ platform: 'tizen' }).EmeraldTV.normalizeServerUrl
    expect(n('emerald.example')).toBe('https://emerald.example')
    expect(n(' HTTPS://Emerald.Example/base/ ')).toBe('https://emerald.example/base')
    expect(n('http://nas.example:8080')).toBe('http://nas.example:8080')
    for (const bad of ['', '   ', 'javascript:alert(1)', 'https://user:pw@emerald.example', 'https://emerald.example/?a=1', 'ftp://x.example', null, 42]) {
      expect(n(bad)).toBeNull()
    }
  })

  it('resolves the server as: stored choice, else the build default, else none', () => {
    const none = boot({ platform: 'webos' })
    expect(none.__EMERALD_CONFIG__).toEqual({ platform: 'webos', tvMode: true, apiBaseUrl: null })
    const baked = boot({ platform: 'webos', defaultServerUrl: 'https://emerald.example' })
    expect(baked.__EMERALD_CONFIG__.apiBaseUrl).toBe('https://emerald.example')
    expect(baked.EmeraldTV.setServerUrl('other.example')).toBe('https://other.example')
    expect(baked.localStorage.getItem('emerald.serverUrl')).toBe('https://other.example')
    expect(baked.EmeraldTV.getServerUrl()).toBe('https://other.example')
    expect(baked.__EMERALD_CONFIG__.apiBaseUrl).toBe('https://other.example')
  })
})

// --- Samsung Tizen ------------------------------------------------------------

describe('clients/tizen', () => {
  const script = join(clients, 'tizen/package.sh')
  let wgt = ''
  let config: Document

  beforeAll(() => {
    wgt = join(tmp, 'out/emerald.wgt')
    const r = run(script, [assets, wgt])
    expect(r.status, r.stderr).toBe(0)
    expect(r.stdout.trim()).toBe(wgt)
    config = xml(execFileSync('unzip', ['-p', wgt, 'config.xml'], { encoding: 'utf8' }))
  })

  it('is a zip with config.xml, the icon and the start page at the root, unsigned', () => {
    const names = execFileSync('unzip', ['-Z1', wgt], { encoding: 'utf8' }).trim().split('\n')
    for (const f of ['config.xml', 'icon.png', 'index.html', 'emerald-platform.js', 'emerald-config.js', 'emerald-setup.html', 'assets/app.js']) {
      expect(names).toContain(f)
    }
    expect(names).not.toContain('author-signature.xml')
  })

  it('declares a W3C widget in the Tizen namespace with the repo version', () => {
    const widget = config.documentElement
    expect(widget.localName).toBe('widget')
    expect(widget.namespaceURI).toBe('http://www.w3.org/ns/widgets')
    expect(widget.lookupNamespaceURI('tizen')).toBe('http://tizen.org/ns/widgets')
    expect(widget.getAttribute('version')).toBe(repoVersion)
    // Tizen: x.y.z with x,y <= 255 and z <= 65535.
    const [x, y, z] = repoVersion.split('.').map(Number)
    expect(x <= 255 && y <= 255 && z <= 65535).toBe(true)
  })

  it('has an application id of <10-char package>.<name> and the documented platform floor', () => {
    const app = config.getElementsByTagName('tizen:application')[0]
    const pkg = app.getAttribute('package')!
    expect(pkg).toMatch(/^[A-Za-z0-9]{10}$/)
    expect(app.getAttribute('id')).toMatch(new RegExp(`^${pkg}\\.[A-Za-z0-9]{1,52}$`))
    // 2.3 = installable on every Samsung TV since 2015; see clients/tizen/README.md.
    expect(app.getAttribute('required_version')).toBe('2.3')
  })

  it('asks for internet and tv.inputdevice, as a TV-profile app', () => {
    const privileges = Array.from(config.getElementsByTagName('tizen:privilege')).map((p) => p.getAttribute('name'))
    expect(privileges).toContain('http://tizen.org/privilege/internet')
    expect(privileges).toContain('http://tizen.org/privilege/tv.inputdevice')
    expect(config.getElementsByTagName('tizen:profile')[0].getAttribute('name')).toBe('tv')
    expect(config.getElementsByTagName('access')[0].getAttribute('origin')).toBe('*')
  })

  it('points content and icon at files that are in the archive; the icon is 512x512', () => {
    expect(config.getElementsByTagName('content')[0].getAttribute('src')).toBe('index.html')
    expect(config.getElementsByTagName('icon')[0].getAttribute('src')).toBe('icon.png')
    expect(pngSize(join(clients, 'tizen/icon.png'))).toEqual([512, 512])
  })

  it('takes the platform floor and package id from the environment, and refuses a malformed id', () => {
    const out = join(tmp, 'out/emerald-6.wgt')
    expect(run(script, [assets, out], { TIZEN_REQUIRED_VERSION: '6.0', TIZEN_PACKAGE_ID: 'AbCdEfGh12' }).status).toBe(0)
    const app = xml(execFileSync('unzip', ['-p', out, 'config.xml'], { encoding: 'utf8' })).getElementsByTagName('tizen:application')[0]
    expect(app.getAttribute('required_version')).toBe('6.0')
    expect(app.getAttribute('id')).toBe('AbCdEfGh12.EmeraldExchange')
    expect(run(script, [assets, out], { TIZEN_PACKAGE_ID: 'short' }).status).toBe(2)
    expect(run(script, [assets, out], { TIZEN_PACKAGE_ID: 'has-dash-1' }).status).toBe(2)
  })
})

// --- LG webOS -----------------------------------------------------------------

describe('clients/webos', () => {
  const script = join(clients, 'webos/package.sh')
  const info = JSON.parse(readFileSync(join(clients, 'webos/appinfo.json'), 'utf8'))

  it('appinfo.json carries the properties LG requires, in the required form', () => {
    for (const key of ['id', 'title', 'type', 'main', 'icon', 'version']) expect(info[key], key).toBeTruthy()
    expect(info.id).toMatch(/^[a-z0-9][a-z0-9.-]+$/)
    expect(info.id).not.toMatch(/^com\.(palm|webos|lge|palmdts)\./)
    expect(info.version).toMatch(/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/)
    expect(info.type).toBe('web')
    expect(info.main).toBe('index.html')
    expect(info.requiredACG).toEqual([])
    expect(info.resolution).toBe('1920x1080')
  })

  it('takes over the Back key: without disableBackHistoryAPI, 461 never reaches the page', () => {
    expect(info.disableBackHistoryAPI).toBe(true)
  })

  it('ships icons at LG\u2019s sizes: 80x80 and 130x130', () => {
    expect(pngSize(join(clients, 'webos', info.icon))).toEqual([80, 80])
    expect(pngSize(join(clients, 'webos', info.largeIcon))).toEqual([130, 130])
  })

  it('builds an .ipk without LG tooling: ar(debian-binary, control.tar.gz, data.tar.gz)', () => {
    const out = join(tmp, 'ipk')
    const r = run(script, [assets, out], { WEBOS_PACKAGER: 'direct', WEBOS_APP_ID: 'com.example.emerald.test' })
    expect(r.status, r.stderr).toBe(0)
    expect(r.stderr).toContain('built directly with ar + tar')
    const ipk = r.stdout.trim().split('\n').at(-1)!
    expect(ipk).toBe(join(out, `com.example.emerald.test_${repoVersion}_all.ipk`))
    expect(execFileSync('ar', ['t', ipk], { encoding: 'utf8' }).trim().split('\n')).toEqual(['debian-binary', 'control.tar.gz', 'data.tar.gz'])
    const x = join(tmp, 'ipk-x')
    mkdirSync(x)
    execFileSync('ar', ['x', ipk], { cwd: x })
    execFileSync('tar', ['-xzf', 'control.tar.gz'], { cwd: x })
    execFileSync('tar', ['-xzf', 'data.tar.gz'], { cwd: x })
    expect(readFileSync(join(x, 'debian-binary'), 'utf8')).toBe('2.0\n')
    const control = readFileSync(join(x, 'control'), 'utf8')
    expect(control).toContain('Package: com.example.emerald.test\n')
    expect(control).toContain(`Version: ${repoVersion}\n`)
    expect(control).toContain('Architecture: all\n')
    const app = join(x, 'usr/palm/applications/com.example.emerald.test')
    const packed = JSON.parse(readFileSync(join(app, 'appinfo.json'), 'utf8'))
    expect(packed).toMatchObject({ id: 'com.example.emerald.test', version: repoVersion, disableBackHistoryAPI: true })
    for (const f of ['index.html', 'icon.png', 'largeIcon.png', 'emerald-platform.js', 'assets/app.js']) {
      expect(existsSync(join(app, f)), f).toBe(true)
    }
    expect(JSON.parse(readFileSync(join(x, 'usr/palm/packages/com.example.emerald.test/packageinfo.json'), 'utf8'))).toEqual({
      id: 'com.example.emerald.test',
      version: repoVersion,
      app: 'com.example.emerald.test',
    })
  })

  it('refuses an archiver that writes only an index with a success exit', () => {
    const fake = join(tmp, 'fake-archiver')
    mkdirSync(fake)
    writeFileSync(join(fake, 'ar'), '#!/bin/sh\ncase "$1" in *t*) echo __.SYMDEF;; *) : > "$2";; esac\n', { mode: 0o755 })
    const r = run(script, [assets, join(tmp, 'invalid-ipk')], {
      PATH: fake + ':' + process.env.PATH, WEBOS_PACKAGER: 'direct',
    })
    expect(r.status).not.toBe(0)
    expect(r.stderr).toContain('archive')
  })

  it('refuses an invalid or LG-reserved app id', () => {
    expect(run(script, [assets, join(tmp, 'ipk')], { WEBOS_APP_ID: 'Com.Example.Upper' }).status).toBe(2)
    expect(run(script, [assets, join(tmp, 'ipk')], { WEBOS_APP_ID: 'com.lge.emerald' }).status).toBe(2)
  })
})

// --- Android TV / Fire TV -----------------------------------------------------

describe('clients/androidtv', () => {
  const ANDROID = 'http://schemas.android.com/apk/res/android'
  const manifest = xml(readFileSync(join(clients, 'androidtv/app/src/main/AndroidManifest.xml'), 'utf8'))
  const attr = (el: Element, name: string) => el.getAttributeNS(ANDROID, name)
  const main = Array.from(manifest.getElementsByTagName('activity')).find((a) => attr(a, 'name') === '.MainActivity')!

  it('is launchable from the TV home screen: LEANBACK_LAUNCHER on an exported activity, with a banner', () => {
    const categories = Array.from(main.getElementsByTagName('category')).map((c) => attr(c, 'name'))
    expect(categories).toContain('android.intent.category.LEANBACK_LAUNCHER')
    expect(categories).toContain('android.intent.category.LAUNCHER')
    expect(attr(main, 'exported')).toBe('true')
    const app = manifest.getElementsByTagName('application')[0]
    expect(attr(app, 'banner')).toBe('@drawable/banner')
    // Android TV banner: 320x180 px at xhdpi.
    expect(pngSize(join(clients, 'androidtv/app/src/main/res/drawable-xhdpi/banner.png'))).toEqual([320, 180])
  })

  it('does not require a touchscreen or leanback, so one APK serves Android TV and Fire TV', () => {
    const features = Object.fromEntries(
      Array.from(manifest.getElementsByTagName('uses-feature')).map((f) => [attr(f, 'name'), attr(f, 'required')]),
    )
    expect(features['android.hardware.touchscreen']).toBe('false')
    expect(features['android.software.leanback']).toBe('false')
  })

  it('is hardware accelerated, https-only, and asks for nothing but the network', () => {
    const app = manifest.getElementsByTagName('application')[0]
    expect(attr(app, 'hardwareAccelerated')).toBe('true')
    expect(attr(app, 'usesCleartextTraffic')).toBe('false')
    expect(Array.from(manifest.getElementsByTagName('uses-permission')).map((p) => attr(p, 'name'))).toEqual(['android.permission.INTERNET'])
  })

  it('the WebView host keeps the settings the player depends on', () => {
    const java = readFileSync(join(clients, 'androidtv/app/src/main/java/exchange/emerald/tv/MainActivity.java'), 'utf8')
    expect(java).toContain('setMediaPlaybackRequiresUserGesture(false)')
    expect(java).toContain('assets.shouldInterceptRequest(request.getUrl())')
    expect(java).toContain('setAllowFileAccess(false)')
    expect(java).toContain('window.EmeraldTV.dispatchBack()')
    const assetsJava = readFileSync(join(clients, 'androidtv/app/src/main/java/exchange/emerald/tv/WebAssets.java'), 'utf8')
    expect(assetsJava).toContain('WebViewAssetLoader.DEFAULT_DOMAIN') // appassets.androidplatform.net
  })

  it('validates server addresses (JDK only, no Android SDK)', () => {
    const r = run(join(clients, 'androidtv/check-java.sh'), [])
    expect(r.status, r.stderr).toBe(0)
    expect(r.stdout).toContain('checks passed')
  }, 60_000)
})

// --- the one build script -----------------------------------------------------

describe('scripts/build-clients.sh', () => {
  const script = join(root, 'scripts/build-clients.sh')

  it('prints one PASS/SKIP/FAIL line per platform with artifact path and size', () => {
    // No Android SDK in this environment variable set: both Android apps must SKIP, not FAIL.
    const r = run(script, [assets], { ANDROID_HOME: '', ANDROID_SDK_ROOT: '', WEBOS_PACKAGER: 'direct' })
    expect(r.status, r.stdout + r.stderr).toBe(0)
    const lines = r.stdout.trim().split('\n')
    expect(lines).toHaveLength(5)
    expect(lines[0]).toMatch(/^PASS {2}tizen +\S+emerald-tizen-unsigned\.wgt {2}\d+ bytes/)
    expect(lines[1]).toMatch(/^PASS {2}webos +\S+_all\.ipk {2}\d+ bytes {2}\[built directly with ar \+ tar/)
    expect(lines[2]).toMatch(/^SKIP {2}androidtv +no Android SDK.*Not compiled\.$/)
    expect(lines[3]).toMatch(/^SKIP {2}android +no Android SDK.*Not compiled\.$/)
    expect(lines[4]).toMatch(/^PASS {2}chromecast +\S+emerald-chromecast-receiver\.tar\.gz {2}\d+ bytes/)
    const tar = lines[4].split(/\s+/)[2]
    const names = execFileSync('tar', ['-tzf', tar], { encoding: 'utf8' })
    for (const f of ['index.html', 'receiver.js', 'receiver-core.js']) expect(names).toContain(f)
  }, 60_000)

  it('exits 2 when the web assets directory has no index.html', () => {
    const r = run(script, [join(tmp, 'missing')])
    expect(r.status).toBe(2)
    expect(r.stderr).toContain('no index.html')
  })
})

// --- Chromecast receiver page -------------------------------------------------

describe('clients/chromecast/receiver/index.html', () => {
  const html = readFileSync(join(clients, 'chromecast/receiver/index.html'), 'utf8')

  it('loads Google\u2019s Web Receiver SDK from the required URL and hosts <cast-media-player>', () => {
    expect(html).toContain('src="https://www.gstatic.com/cast/sdk/libs/caf_receiver/v3/cast_receiver_framework.js"')
    expect(html).toContain('<cast-media-player></cast-media-player>')
    expect(html.indexOf('cast_receiver_framework.js')).toBeLessThan(html.indexOf('receiver.js'))
  })
})
