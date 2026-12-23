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
      // An empty API base means "this origin". Without it vite takes the checkout's own env files, and a
      // checkout set up to deploy would aim the simulated player at the household's real server.
      { cwd: repo, encoding: 'utf8', env: { ...process.env, NODE_ENV: 'production', VITE_API_BASE_URL: '' }, timeout: 600000 })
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


/**
 * Start a live channel in whatever Live UI this commit has. The channel is found by its VISIBLE NAME with several
 * strategies, tried in turn; a strategy counts only when the page then asks the server for that channel's grant
 * (or a player element appears), so a click that hit a look-alike element is not mistaken for success.
 */
async function clickChannel(page, ch, note) {
  const name = NAMES[ch]
  const granted = () => page.waitForRequest((r) => new RegExp(`/stream/live/${ch}/(grant|remux)`).test(r.url()), { timeout: 5000 }).then(() => true, () => false)
  const tried = []
  const attempt = async (label, loc, hidden = false, max = 4) => {
    let n = 0
    try { n = Math.min(max, await loc.count()) } catch { return false }
    for (let i = 0; i < n; i++) {
      const el = loc.nth(i)
      let vis = await el.isVisible().catch(() => false)
      if (!vis) { await el.scrollIntoViewIfNeeded({ timeout: 1500 }).catch(() => {}); vis = await el.isVisible().catch(() => false) }
      if (vis === hidden) continue // first pass: what a user can see; second pass: elements Playwright calls hidden (zero-size overlay buttons, unstyled pages)
      const g = granted()
      const clicked = hidden ? await el.evaluate((e) => { e.click(); return true }).catch(() => false)
        : await el.click({ timeout: 2500 }).then(() => true, () => false) || await el.click({ timeout: 2000, force: true }).then(() => true, () => false) || await el.evaluate((e) => { e.click(); return true }).catch(() => false)
      tried.push(`${label}[${i}]:${clicked ? (hidden ? 'js-clicked' : 'clicked') : 'unclickable'}`)
      if (clicked && await g) return `${label}[${i}]${hidden ? ' (DOM click on a hidden element)' : ''}`
      await g
    }
    return false
  }
  const esc = name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const strategies = () => [
    ['title "Watch <name> live"', page.getByTitle(`Watch ${name} live`)],
    ['label "Watch <name> live"', page.getByLabel(`Watch ${name} live`)],
    ['title/label naming the channel + watch/play', page.locator(`[title*="${name}" i], [aria-label*="${name}" i]`).filter({ has: page.locator('xpath=self::*[contains(translate(concat(@title," ",@aria-label),"WATCHPLAY","watchplay"),"watch") or contains(translate(concat(@title," ",@aria-label),"WATCHPLAY","watchplay"),"play")]') })],
    ['button/link whose text is the name', page.locator('button, a, [role="button"], [role="link"], [role="option"], [role="row"], [tabindex]').filter({ hasText: new RegExp(`(^|\\W)${esc}(\\W|$)`) })],
    ['legacy channel card', page.locator('.iptv-channel-card__name', { hasText: name })],
    ['the text itself', page.getByText(name, { exact: true })],
    ['nearest clickable ancestor of the text', page.getByText(name, { exact: true }).locator('xpath=ancestor::*[self::button or self::a or @role="button" or @onclick or @tabindex][1]')],
    ['play control inside the card/row holding the name', page.locator('[class*="card"], [class*="row"], [class*="chan"], li, tr, article').filter({ hasText: new RegExp(`(^|\\W)${esc}(\\W|$)`) }).locator('button, [role="button"], a').filter({ hasNot: page.locator('[aria-pressed]') })],
  ]
  const sweep = async () => {
    for (const hidden of [false, true]) for (const [label, loc] of strategies()) { const hit = await attempt(label, loc, hidden); if (hit) return hit }
    return false
  }
  const onPage = () => page.getByText(name).first().waitFor({ state: 'attached', timeout: 6000 }).then(() => true, () => false)
  // A loaded machine can take a long time to paint the list: keep trying for a minute, reloading once half-way.
  const deadline = Date.now() + 60000
  for (let round = 0; Date.now() < deadline; round++) {
    if (round === 2) { tried.push('reloaded'); await page.reload({ waitUntil: 'domcontentloaded', timeout: 20000 }).catch(() => {}) }
    // 1. as the page comes up
    if (await onPage()) { const hit = await sweep(); if (hit) return hit }
    if (round === 0) note('channel tile: not startable in the view the Live tab opens on (' + (tried.join(', ') || 'no element matched') + '); page text: ' + (await page.evaluate(() => document.body.innerText.slice(0, 300)).catch(() => '')).replace(/\s+/g, ' '))
    // 2. the guide opens on a per-user category selection, a view toggle, or a search box: walk each, then sweep again
    const openers = [
      ['view "Channels"', () => page.getByRole('button', { name: /^(channels|all channels|list)$/i }).first()],
      ['category "SIM"', () => page.getByRole('button', { name: /^SIM$/ }).first()],
      ['text "SIM"', () => page.getByText(/^SIM$/).first()],
      ['tab "Guide"', () => page.getByRole('button', { name: /^(guide|tv guide)$/i }).first()],
      ['view "All"', () => page.getByRole('button', { name: /^all$/i }).first()],
    ]
    for (const [label, get] of openers) {
      const b = get()
      if (!(await b.isVisible().catch(() => false))) continue
      await b.click({ timeout: 2500 }).catch(() => {})
      tried.push('opened ' + label)
      if (await onPage()) { const hit = await sweep(); if (hit) return `${hit} (after ${label})` }
    }
    const box = page.locator('input[type="search"], input[placeholder*="earch" i]').first()
    if (await box.isVisible().catch(() => false)) {
      await box.fill(name).catch(() => {}); await page.keyboard.press('Enter').catch(() => {}); tried.push('searched the name')
      if (await onPage()) { const hit = await sweep(); if (hit) return `${hit} (after search)` }
    }
    await sleep(1500)
  }
  const text = await page.evaluate(() => document.body.innerText.slice(0, 500)).catch(() => '')
  const dom = await page.evaluate((nm) => [...document.querySelectorAll('*')].filter((e) => e.children.length === 0 && (e.textContent || '').includes(nm)).slice(0, 3).map((e) => { let p = e; const chain = []; for (let i = 0; i < 4 && p; i++, p = p.parentElement) chain.push(p.tagName.toLowerCase() + (p.className && typeof p.className === 'string' ? '.' + p.className.split(' ')[0] : '')); return chain.join(' < ') }), name).catch(() => [])
  throw new HarnessError(`no way found to start channel ${name} in this commit's Live UI. Tried: ${tried.join(', ') || 'nothing matched'}. Elements holding the name: ${JSON.stringify(dom)}. Page text: ${text.replace(/\s+/g, ' ')}`)
}

async function launchPage({ stack, note }) {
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
  return { browser, context, page }
}

async function open({ stack, ctx, note }) {
  const { browser, page } = await launchPage({ stack, note })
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
        note('channel tile: ' + await clickChannel(page, ch, note))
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


/**
 * v2 browser viewer: the same real player, sampled twice a second for the whole session. The handle has the
 * interface of lib/viewer.js (faultStarted / faultCleared / S.pendingClear / detach -> metrics).
 */
async function open2({ stack, ctx, note, soft, faultView, VB }) {
  const { browser, page } = await launchPage({ stack, note })
  const pageErrors = []
  page.on('pageerror', (e) => pageErrors.push(e.message))
  const sampleFn = () => {
    const v = [...document.querySelectorAll('video')].find((e) => (e.currentSrc || e.src || '').startsWith('blob:'))
    if (!v) return null
    const q = v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality() : {}
    const b = v.buffered
    return { t: v.currentTime, rs: v.readyState, paused: v.paused, err: v.error ? v.error.code : null, w: v.videoWidth, h: v.videoHeight, ranges: b.length,
      bEnd: b.length ? b.end(b.length - 1) : 0, dropped: q.droppedVideoFrames || 0, total: q.totalVideoFrames || 0, aBytes: v.webkitAudioDecodedByteCount || 0, vBytes: v.webkitVideoDecodedByteCount || 0 }
  }
  const S = { pendingClear: null, recoveredAt: null, firstFrameAt: null, attachedAt: Date.now(), last: null, lastAt: null, base: null, stallMs: 0, strictStallMs: 0, strictMs: 0, strictAdv: 0, runStrict: 0, longest: 0, longestStrict: 0,
    stalls: [], recov: [], runStart: null, flags: {}, dims: new Set(), maxDropped: 0, total: 0, aSeen: null, aStillMs: 0, samples: 0, noVideoMs: 0, advSinceClear: 0, stop: false, maxRanges: 0, minAhead: null }
  const api = { S, ch: null, pageErrors, recoverBound: ctx.B.HEAL, overdueMs: (ctx.B.HEAL + VB.SUSTAIN + 3) * 1000 }
  api.provisional = () => S.pendingClear === null || (S.runStart !== null && S.firstFrameAt !== null && Date.now() - Math.max(S.runStart, S.pendingClear.at) >= 1500)
  const flag = (inv, detail) => { if (!S.flags[inv]) { S.flags[inv] = detail; soft(inv, `browser on channel ${api.ch}: ${detail}`) } }
  const strictNow = () => {
    if (S.firstFrameAt === null || api.ch === null) return false
    const f = faultView(api.ch); const now = Date.now()
    if (f.active || S.pendingClear !== null) return false
    if (f.lastClear && now < f.lastClear + VB.SETTLE * 1000) return false
    return now > S.firstFrameAt + 3000
  }
  let stall = null
  async function tick() {
    const s = await page.evaluate(sampleFn).catch(() => null)
    const now = Date.now(); S.samples++
    if (S.lastAt !== null && s && S.last) {
      const dt = (now - S.lastAt) / 1000
      const raw = s.t - S.last.t
      const adv = raw < 0 ? 0 : Math.min(raw, dt + 0.25) // a jump to the live edge is not extra playing time
      const strict = S.strictPrev && strictNow()
      if (s.w > 0 && S.firstFrameAt === null) { if (S.base === null) S.base = s.t; if (s.t - S.base >= 0.3) { S.firstFrameAt = now; note(`browser: picture moving ${now - S.attachedAt} ms after the click (${s.w}x${s.h}, readyState ${s.rs})`) } }
      if (S.firstFrameAt !== null) {
        const starved = Math.max(0, dt - adv)
        if (s.w) S.dims.add(`${s.w}x${s.h}`)
        S.maxDropped = Math.max(S.maxDropped, s.dropped); S.total = Math.max(S.total, s.total); S.maxRanges = Math.max(S.maxRanges, s.ranges)
        if (strict) { S.strictMs += dt * 1000; S.strictAdv += raw < 0 ? 0 : Math.min(raw, dt * 3); const ahead = s.bEnd - s.t; S.minAhead = S.minAhead === null ? ahead : Math.min(S.minAhead, ahead) }
        if (starved > 0.2) {
          if (!stall) stall = { at: now - starved * 1000, strictMs: 0 }
          S.stallMs += starved * 1000
          if (strict) { S.strictStallMs += starved * 1000; stall.strictMs += starved * 1000 }
          if (strict && stall.strictMs > VB.STALL_ONE * 1000) flag('player-stalls', `currentTime stood still for ${(stall.strictMs / 1000).toFixed(1)} s with no fault on its channel (bound ${VB.STALL_ONE} s); readyState ${s.rs}, paused ${s.paused}, error ${s.err}, buffered to ${s.bEnd.toFixed(1)} at ${s.t.toFixed(1)}`)
        } else if (stall) { S.stalls.push({ atMs: stall.at - S.attachedAt, ms: now - stall.at, strictMs: Math.round(stall.strictMs) }); S.longest = Math.max(S.longest, now - stall.at); S.longestStrict = Math.max(S.longestStrict, stall.strictMs); stall = null }
        if (strict) {
          if (s.w === 0) { S.noVideoMs += dt * 1000; if (S.noVideoMs > 4000) flag('player-audio-video-present', `the player element has no picture (videoWidth 0) for ${(S.noVideoMs / 1000).toFixed(1)} s while playing`) } else S.noVideoMs = 0
          if (adv > 0.2) { if (S.aSeen !== null && s.aBytes <= S.aSeen) { S.aStillMs += dt * 1000; if (S.aStillMs > 6000) flag('player-audio-video-present', `picture advances but no audio has been decoded for ${(S.aStillMs / 1000).toFixed(1)} s (audio bytes decoded: ${s.aBytes}); the source has audio`) } else S.aStillMs = 0 }
          S.aSeen = s.aBytes
        } else { S.aSeen = s.aBytes; S.aStillMs = 0 }
        if (starved > 0.2 || s.w === 0) S.runStart = null; else if (S.runStart === null) S.runStart = now
        if (S.pendingClear !== null) {
          const pc = S.pendingClear
          const from = S.runStart === null ? null : Math.max(S.runStart, pc.at)
          if (from !== null && now - from >= VB.SUSTAIN * 1000) {
            const ms = from - pc.at
            S.recov.push({ fault: pc.type, recoveredAfterMs: ms, regrants: null }); note(`browser: playing again ${ms} ms after ${pc.type} cleared, held for ${VB.SUSTAIN} s`)
            if (ms > api.recoverBound * 1000) flag('player-recovers', `the open player resumed only ${(ms / 1000).toFixed(1)} s after ${pc.type} cleared (bound ${api.recoverBound} s)`)
            S.recoveredAt = now; S.pendingClear = null
          }
        }
      }
    }
    if (S.pendingClear !== null && Date.now() - S.pendingClear.at > api.overdueMs - 1000 && !S.pendingClear.flagged) {
      S.pendingClear.flagged = true
      flag('player-recovers', `${api.recoverBound} s after ${S.pendingClear.type} cleared the open player has not resumed (no ${VB.SUSTAIN} s of unbroken playing) without a reload; state ${JSON.stringify(s)}`)
    }
    S.strictPrev = strictNow(); S.last = s; S.lastAt = now
  }
  const loop = (async () => { while (!S.stop) { const t = Date.now(); await tick(); const left = 500 - (Date.now() - t); if (left > 0) await sleep(left) } })()
  let opened = false
  Object.assign(api, {
    /** click a channel (first time: open the Live tab) and wait for a moving picture. */
    async tune(ch, secs) {
      const t0 = Date.now()
      if (!opened) { await page.goto(stack.web + '/#/live', { waitUntil: 'domcontentloaded', timeout: 30000 }); opened = true } else {
        // a second channel: the player covers the list. Close it the way a user would, and make sure it is gone.
        const playerUp = () => page.evaluate(() => [...document.querySelectorAll('video')].some((e) => (e.currentSrc || e.src || '').startsWith('blob:'))).catch(() => false)
        const gone = async (ms) => { const end = Date.now() + ms; while (Date.now() < end) { if (!(await playerUp())) return true; await sleep(150) } return false }
        if (await playerUp()) {
          await page.keyboard.press('Escape').catch(() => {})
          if (!(await gone(2000))) {
            for (const re of [/^close( player)?$/i, /close|back|exit|stop/i]) { const b = page.getByRole('button', { name: re }).first(); if (await b.isVisible().catch(() => false)) { await b.click({ timeout: 2000 }).catch(() => {}); if (await gone(2000)) break } }
          }
          if (await playerUp()) { await page.goto(stack.web + '/#/movies', { timeout: 10000 }).catch(() => {}); await sleep(500); await page.goto(stack.web + '/#/live', { timeout: 10000 }).catch(() => {}); await gone(3000) }
        }
      }
      const how = await clickChannel(page, ch, note)
      note(`browser: channel ${ch} started via ${how}`)
      api.ch = ch; S.attachedAt = Date.now(); S.firstFrameAt = null; S.base = null; S.pendingClear = null; S.recoveredAt = null; stall = null; S.last = null; S.lastAt = null
      const end = Date.now() + secs * 1000
      while (Date.now() < end && S.firstFrameAt === null) await sleep(200)
      return { ok: S.firstFrameAt !== null, ms: Date.now() - t0, detail: `state ${JSON.stringify(S.last)} pageErrors ${JSON.stringify(pageErrors.slice(0, 2))}` }
    },
    faultStarted() { if (S.pendingClear && !S.pendingClear.flagged) S.pendingClear = null },
    faultCleared(type) { S.pendingClear = { at: Date.now(), type }; S.advSinceClear = 0; S.recoveredAt = null },
    async detach() {
      S.stop = true; await loop
      const rate = S.strictMs > 12000 ? +(S.strictAdv / (S.strictMs / 1000)).toFixed(3) : null
      if (rate !== null && (rate < VB.RATE_LO || rate > VB.RATE_HI)) flag('player-rate', `currentTime advanced ${S.strictAdv.toFixed(1)} s in ${(S.strictMs / 1000).toFixed(1)} s of fault-free viewing (rate ${rate}, bound ${VB.RATE_LO}..${VB.RATE_HI})`)
      if (S.strictMs > 20000 && S.strictStallMs > Math.max(VB.STALL_ONE * 1000, VB.STALL_TOTAL_FRAC * S.strictMs)) flag('player-stalls', `the player stood still for ${(S.strictStallMs / 1000).toFixed(1)} s of ${(S.strictMs / 1000).toFixed(1)} s with no fault on its channel`)
      return { viewer: 'browser', mode: 'browser', startupMs: S.firstFrameAt === null ? null : S.firstFrameAt - S.attachedAt, stallMs: Math.round(S.stallMs), longestStallMs: Math.round(S.longest), strictStallMs: Math.round(S.strictStallMs),
        longestStrictStallMs: Math.round(S.longestStrict), strictMs: Math.round(S.strictMs), stalls: S.stalls.slice(0, 40), recoveries: S.recov, pendingRecovery: S.pendingClear ? { fault: S.pendingClear.type, waitedMs: Date.now() - S.pendingClear.at } : null,
        mediaRate: rate, dimensions: [...S.dims], droppedFrames: S.maxDropped, totalFrames: S.total, audioBytesDecoded: S.aSeen, bufferedRangesMax: S.maxRanges, minBufferAheadSecs: S.minAhead === null ? null : +S.minAhead.toFixed(2), lastState: S.last, pageErrors: pageErrors.slice(0, 5), flags: S.flags }
    },
    async leave() { try { await page.goto(stack.web + '/#/movies', { timeout: 10000 }); await sleep(1500) } catch {} },
    async close() { S.stop = true; try { await page.close() } catch {} try { await browser.close() } catch {} },
  })
  return api
}

module.exports = { ensureSpa, open, open2 }
