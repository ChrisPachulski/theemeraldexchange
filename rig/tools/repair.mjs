#!/usr/bin/env node
// node rig/tools/repair.mjs   (Node 26, npm ci, the same binaries and FFmpeg
// settings as rig/run.sh). The raw rig fails on a decoder error by design.
// Here the production SPA must offer a repair, then play past the damage
// after one click. Only sign-in and unrelated library UI requests are mocked.
import assert from 'node:assert/strict'
import { copyFileSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { ensureSpa } from '../../sim/lib/browser.js'
import { serveWithPolicy } from '../../tests/e2e/helpers/cspServer.ts'
import { REGULAR_USER, installBackgroundMocks, mockMe } from '../../tests/e2e/helpers/mockApi.ts'
import { launchBrowser } from '../lib/browser.mjs'
import { CLOCK, ensureFixture } from '../lib/fixtures.mjs'
import { MATRIX } from '../lib/matrix.mjs'
import { classifyCommand, installFfmpegWrapper, parsePlan, recordedCommands } from '../lib/plan.mjs'
import { bootStack, killAllServices, scanLibrary } from '../lib/stack.mjs'

const repo = resolve(import.meta.dirname, '../..')
const cache = resolve(process.env.RIG_CACHE_DIR || join(repo, 'rig/.cache'))
mkdirSync(cache, { recursive: true })
const workDir = mkdtempSync(join(cache, 'repair-'))
const libraryRoot = join(workDir, 'movies')
const cases = ['t-corrupt-packets-mkv', 't-corrupt-irregular-gop-mkv']
const json = (body) => ({ contentType: 'application/json', body: JSON.stringify(body) })
let site, stack, browser

// Read the burnt-in clock independently of the timestamps, and require the
// visible scrubber to be on the same title second after the session changed.
function reached({ clock, goal }) {
  const video = document.querySelector('[data-testid="iptv-player-video"]')
  const seek = document.querySelector('input[aria-label="Seek"]')
  if (!video || video.paused || video.error || video.readyState < 2 || !(video.webkitAudioDecodedByteCount > 0)) return false
  if (Number(seek?.value) !== goal || !video.videoWidth) return false
  const canvas = document.createElement('canvas')
  canvas.width = video.videoWidth
  canvas.height = video.videoHeight
  const ctx = canvas.getContext('2d')
  ctx.drawImage(video, 0, 0)
  const white = (i) => ctx.getImageData(
    (clock.x0 + i * clock.pitch + clock.w / 2) * canvas.width,
    (clock.y + clock.h / 2) * canvas.height, 1, 1,
  ).data[0] > 128
  return white(4) && !white(5) && [0, 1, 2, 3].every((i) => white(i) === Boolean(goal & (1 << i)))
}

async function check({ fixture, title, file }, row, wrapper) {
  const page = await browser.newPage()
  page.setDefaultTimeout(25_000)
  await page.route(/^https?:\/\/(?!localhost)/, (r) => r.abort())
  await page.route(`${site.url}/api/**`, (r) => r.fulfill(json({ items: [] })))
  await installBackgroundMocks(page)
  await mockMe(page, REGULAR_USER)
  await page.route('**/api/limits', (r) => r.fulfill(json({ mediaEnabled: true })))
  await page.route('**/api/radarr/api/v3/movie', (r) => r.fulfill(json([{
    title, id: 1, tmdbId: 77, year: 2020, status: 'released', images: [], hasFile: true, monitored: true,
  }])))
  await page.route('**/api/media/movies*', (r) => r.fulfill(json({ items: [{ ...row, title, tmdb_id: 77 }], total: 1 })))

  const grants = []
  const watch = []
  let stopped = 0
  const forward = async (route) => {
    const req = route.request()
    const url = new URL(req.url())
    const response = await stack.api(url.pathname + url.search, { method: req.method(), body: req.postData() })
    const body = Buffer.from(await response.arrayBuffer())
    if (url.pathname.endsWith('/stop') && response.ok) stopped++
    if (url.pathname.includes('/playback/')) {
      const { delivery, videoCopied, startSecs, durationSecs, watchEpoch } = JSON.parse(body)
      grants.push({ ...req.postDataJSON(), delivery, videoCopied, startSecs, durationSecs, watchEpoch })
    }
    if (url.pathname === '/api/media/watch' && req.method() === 'POST') {
      watch.push({ ...req.postDataJSON(), status: response.status })
    }
    await route.fulfill({ status: response.status, contentType: response.headers.get('content-type'), body })
  }
  await page.route('**/api/media/playback/**', forward)
  await page.route('**/api/media/watch', forward)
  await page.route('**/api/transcode/**', forward)
  await page.addInitScript(() => {
    window.decodeFailures = []
    document.addEventListener('error', ({ target }) => {
      if (target instanceof HTMLVideoElement && target.dataset.testid === 'iptv-player-video' && target.error?.code === 3) {
        window.decodeFailures.push(target.currentTime)
      }
    }, true)
  })
  await page.goto(`${site.url}/#/movies`)
  await page.getByRole('tab', { name: /In library/ }).click()
  await page.getByRole('button', { name: new RegExp(title) }).first().click()
  await page.getByRole('button', { name: /^Play/ }).first().click()
  await page.getByTestId('iptv-player-video').waitFor()
  assert.equal(grants[0].delivery, 'hls')
  assert.equal(grants[0].videoCopied, true, 'expected a confirmed video copy in the first grant')
  assert.equal(grants[0].force_reencode, undefined)
  const repair = page.getByRole('button', { name: 'Try video conversion' })
  await repair.waitFor()
  assert.equal(grants.length, 1)
  await repair.click()
  // Both intact seconds after the damaged interval must be shown, in order.
  for (const goal of [fixture.reach - 1, fixture.reach]) {
    await page.waitForFunction(reached, { clock: CLOCK, goal }, { polling: 100 })
  }
  const failures = await page.evaluate(() => window.decodeFailures)
  assert.equal(failures.length, 1)
  assert.equal(stopped, 1, 'the failed session must release its slot')
  assert.equal(grants.length, 2)
  assert.equal(grants[1].delivery, 'hls')
  assert.equal(grants[1].durationSecs, grants[0].durationSecs)
  assert.equal(grants[1].start_secs, Math.floor(failures[0]))
  assert.ok(grants[1].startSecs <= grants[1].start_secs && grants[1].startSecs >= grants[1].start_secs - 2)
  assert.equal(grants[1].force_reencode, true)
  assert.notEqual(grants[1].videoCopied, true)
  assert.ok(grants[0].watchEpoch > 0 && grants[1].watchEpoch > grants[0].watchEpoch)
  // Exercise the real keepalive path after a re-grant. A late report from
  // the failed copy must not undo the position saved by the new session.
  const flushed = page.waitForResponse((r) => r.url().endsWith('/api/media/watch')
    && r.request().method() === 'POST' && r.request().postDataJSON().watch_epoch === grants[1].watchEpoch)
  await page.evaluate(() => {
    document.querySelector('[data-testid="iptv-player-video"]').pause()
    window.dispatchEvent(new Event('pagehide'))
  })
  await flushed
  const last = watch.filter((entry) => entry.watch_epoch === grants[1].watchEpoch).at(-1)
  assert.ok(last?.watch_sequence > 0 && last.status === 200, JSON.stringify(watch))
  const delayed = await stack.api('/api/media/watch', {
    method: 'POST',
    body: JSON.stringify({
      media_kind: 'movie', media_id: row.id, position_secs: 1, completed: false,
      watch_epoch: grants[0].watchEpoch, watch_sequence: 900,
    }),
  })
  assert.equal(delayed.status, 202)
  assert.equal((await delayed.json()).ignored, true)
  const history = await (await stack.api('/api/media/watch')).json()
  const saved = history.items.find((item) => item.media_kind === 'movie' && item.media_id === row.id)
  assert.equal(saved?.position_secs, last.position_secs)
  assert.ok(saved.position_secs >= fixture.reach - 1)
  const plans = recordedCommands(wrapper.logDir, file, new Set())
    .filter((argv) => classifyCommand(argv) === 'hls')
    .map((argv) => parsePlan([argv]).video)
  assert.ok(plans.includes('copy') && plans.some((plan) => plan.startsWith('encode ')), plans.join(', '))
  console.log(`${fixture.id}: decoded through second ${fixture.reach} with audio after error at ${failures[0].toFixed(3)} s, restarted at ${grants[1].startSecs} s (${plans.join(', ')})`)
  await page.close()
}

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(signal, () => { killAllServices(); process.exit(130) })
}
try {
  const clips = []
  for (const [i, id] of cases.entries()) {
    const fixture = MATRIX.find((c) => c.id === id)
    const { path, blocked } = await ensureFixture(fixture, cache, MATRIX)
    assert.ok(path, blocked)
    const title = i === 0 ? 'Regular Test Film' : 'Irregular Test Film'
    const dir = join(libraryRoot, `${title} (2020)`)
    mkdirSync(dir, { recursive: true })
    const file = join(dir, `${title} (2020).mkv`)
    copyFileSync(path, file)
    clips.push({ fixture, title, file })
  }
  const { spaDir, reason } = await ensureSpa({ repo, outDir: workDir })
  assert.ok(spaDir, reason)
  site = await serveWithPolicy(join(spaDir, 'dist'))
  const ffmpeg = process.env.RIG_SERVER_FFMPEG || '/usr/bin/ffmpeg'
  const wrapper = installFfmpegWrapper(workDir, ffmpeg, ffmpeg.replace(/ffmpeg$/, 'ffprobe'))
  stack = await bootStack({
    repoRoot: repo, workDir, libraryRoot, rigOrigin: site.url, stubBase: `${site.url}/stub`, wrapper, log: console.log,
  })
  const rows = await scanLibrary(stack, clips.length, console.log)
  browser = (await launchBrowser(repo)).browser
  for (const clip of clips) {
    const row = rows.find((row) => row.title === clip.title)
    assert.ok(row, `Library scan missed ${clip.title}`)
    await check(clip, row, wrapper)
  }
} finally {
  await browser?.close()
  await stack?.stop()
  await site?.close()
  rmSync(workDir, { recursive: true, force: true })
}
