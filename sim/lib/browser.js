'use strict'
// The real web player (the repo's own SPA build, served by the real gateway)
// in headless Chromium. This is the layer where a month-long live outage hid
// while every server test passed, so the invariants here are about the
// <video> element, not about HTTP.
const fs = require('fs')
const path = require('path')
const { spawnSync } = require('child_process')
const { HarnessError } = require('./stack')

const NAMES = { 101: 'SIM One', 102: 'SIM Two', 103: 'SIM Three' }
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

/** Build the SPA once per source revision into <out>/spa-<rev>/dist. */
async function ensureSpa({ repo, outDir }) {
  let pw
  try { pw = require('playwright') } catch (e) { return { spaDir: null, reason: 'playwright not installed' } }
  let rev = 'norev'
  const g = spawnSync('git', ['-C', repo, 'rev-parse', '--short', 'HEAD'], { encoding: 'utf8' })
  if (g.status === 0) rev = g.stdout.trim()
  const spaDir = path.join(outDir, `spa-${rev}`)
  if (fs.existsSync(path.join(spaDir, 'dist', 'index.html'))) return { spaDir }
  if (fs.existsSync(path.join(spaDir, '.failed'))) return { spaDir: null, reason: fs.readFileSync(path.join(spaDir, '.failed'), 'utf8') }
  const lock = spaDir + '.lock'
  try { fs.mkdirSync(lock, { recursive: false }) } catch {
    for (let i = 0; i < 900; i++) { if (fs.existsSync(path.join(spaDir, 'dist', 'index.html')) || fs.existsSync(path.join(spaDir, '.failed'))) break; await sleep(500) }
    return fs.existsSync(path.join(spaDir, 'dist', 'index.html')) ? { spaDir } : { spaDir: null, reason: 'SPA build by another job failed' }
  }
  try {
    fs.mkdirSync(spaDir, { recursive: true })
    if (!fs.existsSync(path.join(repo, 'node_modules', 'vite'))) {
      const reason = 'no node_modules/vite in the repo (run `npm ci` there, or set SIM_SPA_DIR to a directory holding dist/)'
      fs.writeFileSync(path.join(spaDir, '.failed'), reason); return { spaDir: null, reason }
    }
    const r = spawnSync(process.execPath, [path.join(repo, 'node_modules', 'vite', 'bin', 'vite.js'), 'build', '--outDir', path.join(spaDir, 'dist'), '--emptyOutDir'],
      { cwd: repo, encoding: 'utf8', env: { ...process.env, NODE_ENV: 'production' }, timeout: 600000 })
    if (r.status !== 0) { const reason = 'vite build failed: ' + (r.stderr || r.stdout || '').slice(-400); fs.writeFileSync(path.join(spaDir, '.failed'), reason); return { spaDir: null, reason } }
    return { spaDir }
  } finally { try { fs.rmdirSync(lock) } catch {} }
}

/** A Chromium binary from the playwright browser store, newest revision first; SIM_CHROMIUM overrides. */
function installedChromium() {
  if (process.env.SIM_CHROMIUM) return process.env.SIM_CHROMIUM
  const roots = [process.env.PLAYWRIGHT_BROWSERS_PATH, path.join(process.env.HOME || '', '.cache', 'ms-playwright')].filter(Boolean)
  const rels = [['chromium_headless_shell-', ['chrome-headless-shell-linux64/chrome-headless-shell', 'chrome-headless-shell-linux/chrome-headless-shell', 'chrome-linux/headless_shell']],
    ['chromium-', ['chrome-linux64/chrome', 'chrome-linux/chrome']]]
  for (const root of roots) {
    let ents
    try { ents = fs.readdirSync(root) } catch { continue }
    for (const [prefix, files] of rels) {
      const dirs = ents.filter((d) => d.startsWith(prefix)).sort((a, b) => Number(b.slice(prefix.length)) - Number(a.slice(prefix.length)))
      for (const d of dirs) for (const f of files) { const p = path.join(root, d, f); if (fs.existsSync(p)) return p }
    }
  }
  return null
}

async function open({ stack, ctx, note }) {
  const { chromium } = require('playwright')
  const launch = { headless: true, args: ['--autoplay-policy=no-user-gesture-required', '--mute-audio'] }
  let browser
  try { browser = await chromium.launch(launch) } catch (e) {
    // An old checkout's playwright asks for the Chromium revision of its day; use whichever build is installed.
    const exe = installedChromium()
    if (!exe) throw new HarnessError('playwright could not launch Chromium and no installed build was found (set SIM_CHROMIUM to a chrome/headless-shell binary): ' + String(e && e.message).split('\n')[0])
    note(`playwright's own Chromium revision is not installed; using ${exe}`)
    try { browser = await chromium.launch({ ...launch, executablePath: exe }) } catch (e2) { throw new HarnessError(`Chromium at ${exe} did not launch under this commit's playwright: ` + String(e2 && e2.message).split('\n')[0]) }
  }
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 } })
  const cookie = stack.cookie(0).split('=').slice(1).join('=')
  await context.addCookies([{ name: 'eex.session', value: cookie, url: stack.web, httpOnly: true, sameSite: 'Lax' }])
  const page = await context.newPage()
  const pageErrors = []; const reqs = { manifest: 0, seg: 0 }
  page.on('pageerror', (e) => pageErrors.push(e.message))
  page.on('request', (r) => { const u = r.url(); if (u.includes('/remux/index.m3u8')) reqs.manifest++; else if (u.includes('/remux/seg')) reqs.seg++ })
  const state = () => page.evaluate(() => {
    // the player's element is the MSE one; the SPA also has decorative background videos
    const v = [...document.querySelectorAll('video')].find((e) => (e.currentSrc || e.src || '').startsWith('blob:'))
    return v ? { t: v.currentTime, rs: v.readyState, paused: v.paused, err: v.error ? v.error.code : null, w: v.videoWidth } : null
  }).catch(() => null)
  /** true when currentTime moved forward by >= 1 s and a frame is decoded, within `secs`. */
  async function advancing(secs) {
    const end = Date.now() + secs * 1000; let first = null
    while (Date.now() < end) {
      const s = await state()
      if (s && s.w > 0) { if (first === null) first = s.t; else if (s.t - first >= 1) return true; else if (s.t < first) first = s.t }
      await sleep(500)
    }
    return false
  }
  let ch = null
  const api = {
    async step(step, c) {
      if (step.op === 'br_open') {
        ch = step.ch
        await page.goto(stack.web + '/#/live', { waitUntil: 'domcontentloaded', timeout: 30000 })
        const tile = page.getByTitle(`Watch ${NAMES[ch]} live`).first()
        // The guide opens on a per-user category selection; a fresh user has none, so walk to the plain channel list.
        const shown = async (ms) => tile.waitFor({ state: 'visible', timeout: ms }).then(() => true, () => false)
        if (!(await shown(6000))) {
          for (const name of [/^channels$/i, /^SIM$/]) {
            const b = page.getByRole('button', { name }).first()
            if (await b.isVisible().catch(() => false)) { await b.click().catch(() => {}); if (await shown(5000)) break }
            const t = page.getByText(name).first()
            if (await t.isVisible().catch(() => false)) { await t.click().catch(() => {}); if (await shown(5000)) break }
          }
        }
        let target = tile
        if (!(await shown(3000))) {
          target = page.getByLabel(`Watch ${NAMES[ch]} live`).first()
          let found = await target.waitFor({ state: 'visible', timeout: 10000 }).then(() => true, () => false)
          if (!found) {
            // Older SPA: the channel card itself is the play control (no "Watch <name> live" label yet).
            target = page.locator('.iptv-channel-card__name', { hasText: NAMES[ch] }).first()
            found = await target.waitFor({ state: 'visible', timeout: 3000 }).then(() => true, () => false)
          }
          if (!found) {
            const text = await page.evaluate(() => document.body.innerText.slice(0, 400)).catch(() => '')
            throw new HarnessError(`the SPA never showed channel ${NAMES[ch]} (UI drifted, or sign-in failed): ${text.replace(/\s+/g, ' ')}`)
          }
        }
        await target.click()
        if (c.faultsActive) { await advancing(10); c.T && 0; return }
        const ok = await advancing(c.B.START)
        note(`browser first frame: ${ok} state=${JSON.stringify(await state())} reqs=${JSON.stringify(reqs)} pageErrors=${JSON.stringify(pageErrors)}`)
        api.firstOk = ok
        return
      }
      if (step.op === 'br_watch') { await sleep(step.secs * 1000); return }
      throw new HarnessError('unknown browser step ' + step.op)
    },
    async tail(c, verdict) {
      if (api.firstOk !== undefined) verdict('player-plays', api.firstOk, `the real web player did not advance <video>.currentTime within ${c.B.START}s of clicking a healthy channel; manifest requests=${reqs.manifest} segment requests=${reqs.seg} pageErrors=${JSON.stringify(pageErrors.slice(0, 3))}`)
      const ok = await advancing(c.B.HEAL)
      note(`browser after heal: advancing=${ok} state=${JSON.stringify(await state())} reqs=${JSON.stringify(reqs)}`)
      verdict('player-recovers', ok, `after all faults cleared the open player did not resume advancing within ${c.B.HEAL}s without a reload; state=${JSON.stringify(await state())} manifest requests=${reqs.manifest}`)
      verdict('player-no-page-error', pageErrors.length === 0, JSON.stringify(pageErrors.slice(0, 3)))
      // server-side view of the same channels, with a fresh HTTP viewer
      const b = await c.liveStart(c.viewers[1], 103, c.B.START)
      verdict('healthy-channel-unaffected', b.playable, `never-faulted channel 103 did not play; last=${b.last}`)
      await c.liveStop(c.viewers[1])
    },
    /** Leave the Live tab inside the SPA so the player unmounts and releases its session, as a user would. */
    async leave() { try { await page.goto(stack.web + '/#/movies', { timeout: 10000 }); await sleep(1500) } catch {} },
    async close() { try { await page.close() } catch {} try { await browser.close() } catch {} },
  }
  return api
}

module.exports = { ensureSpa, open }
