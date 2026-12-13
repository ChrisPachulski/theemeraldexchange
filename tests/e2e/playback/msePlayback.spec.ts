import { createRequire } from 'module'
import { readFileSync } from 'fs'
import { test, expect } from '@playwright/test'
import type Hls from 'hls.js'
import { loginAsAdmin } from '../helpers/session'

// Real-codec MSE playback gate (playwright project `playback-chrome`).
//
// WHY THIS EXISTS: the grey-box playback bug class (manifest 200, valid
// segment ffprobes, yet the video never advances) lives in the browser's
// MediaSource append path and is INVISIBLE to every server-side check —
// e.g. Chrome rejecting a 6-channel AAC SourceBuffer append killed whole
// fragments while every HTTP exchange looked healthy. This spec plays a
// COMMITTED real H.264+AAC HLS fixture (tests/fixtures/hls, see its
// README for the ffmpeg provenance) through the REAL gateway transcode
// proxy (/api/transcode → stub transcoder serving the fixture) in REAL
// Chrome, and fails on any MSE/media error or a stalled clock.
//
// Use Chrome with H.264/AAC decoders. CI installs the Chrome channel.
// Local runs can point EEX_CHROME_PATH at Google Chrome for Testing.

const require = createRequire(import.meta.url)
// Serve the local hls.js build (same dependency the SPA bundles) into the
// page rather than pulling a CDN copy — the gate must not depend on
// network reachability or test a different player version than we ship.
const HLS_JS_SOURCE = readFileSync(require.resolve('hls.js/dist/hls.min.js'), 'utf-8')

type PlaybackProbe = {
  currentTime: number
  videoWidth: number
  fatalErrors: string[]
  mediaErrors: string[]
  videoError: string | null
  usedMse: boolean
}

test('real Chrome plays the H.264+AAC HLS fixture through the backend proxy with zero MSE errors', async ({
  page,
  baseURL,
}) => {
  // Real session cookie (tests/e2e/helpers/session.ts); hls.js's same-origin
  // XHRs then authenticate against the real transcode proxy exactly like the
  // SPA player's segment fetches do.
  await loginAsAdmin(page, baseURL)

  // Any same-origin page works as the MSE host; the SPA shell itself is
  // covered by the integration project. The fixture manifest is served by
  // the REAL backend: browser → vite proxy → gateway /api/transcode auth +
  // proxy + manifest handling → stub transcoder → committed fixture.
  await page.goto('/')
  await page.addScriptTag({ content: HLS_JS_SOURCE })

  const probe = await page.evaluate(async (playerPath): Promise<PlaybackProbe> => {
    // Vite serves the same startup policy as the shipping player. Keep the
    // test's event observer separate so it sees every media error.
    const { attachHlsSource, buildHlsConfig }: typeof import('../../../src/components/player/IptvPlayer') =
      await import(playerPath)
    const w = window as unknown as { Hls: typeof Hls }
    if (!w.Hls.isSupported()) {
      return {
        currentTime: 0,
        videoWidth: 0,
        fatalErrors: ['Hls.isSupported() === false (no MSE in this browser?)'],
        mediaErrors: [],
        videoError: null,
        usedMse: false,
      }
    }

    const video = document.createElement('video')
    video.muted = true // allow autoplay without a user gesture
    video.playsInline = true
    document.body.appendChild(video)

    const fatalErrors: string[] = []
    const mediaErrors: string[] = []
    const hls = new w.Hls(buildHlsConfig(true))
    hls.on(w.Hls.Events.ERROR, (_evt, data) => {
      const tag = `${String(data.type)}/${String(data.details)}`
      // Any MEDIA_ERROR (bufferAppendError & friends) is the regression
      // class this gate exists for — record them all, fatal or not,
      // because hls.js "recovers" non-fatally from appends that silently
      // produce the grey box.
      if (String(data.type) === 'mediaError') {
        const ranges = Array.from({ length: video.buffered.length }, (_, i) =>
          [video.buffered.start(i), video.buffered.end(i)],
        )
        mediaErrors.push(`${tag} at ${video.currentTime}s, buffered ${JSON.stringify(ranges)}`)
      }
      if (data.fatal) fatalErrors.push(tag)
    })

    attachHlsSource(hls, w.Hls.Events, video, '/api/transcode/session/e2e-fixture/index.m3u8', true)
    try {
      await video.play()
    } catch (e) {
      fatalErrors.push(`video.play() rejected: ${String(e)}`)
    }

    // Wait for the clock to pass 2s (fixture is 5s long) or time out.
    const deadline = Date.now() + 20_000
    while (video.currentTime <= 2 && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 200))
    }

    return {
      currentTime: video.currentTime,
      videoWidth: video.videoWidth,
      fatalErrors,
      mediaErrors,
      videoError: video.error ? `${video.error.code}: ${video.error.message}` : null,
      usedMse: true,
    }
  }, '/src/components/player/IptvPlayer.tsx')

  expect(probe.usedMse, 'MSE unavailable — wrong browser for this gate').toBe(true)
  expect(probe.videoError, 'HTMLMediaElement error during playback').toBeNull()
  expect(probe.mediaErrors, 'hls.js MEDIA_ERROR events (MSE append failures)').toEqual([])
  expect(probe.fatalErrors, 'fatal hls.js errors').toEqual([])
  expect(probe.videoWidth, 'the video track never opened').toBeGreaterThan(0)
  // The actual grey-box assertion: the playback clock really advanced.
  expect(probe.currentTime, 'video.currentTime never passed 2s — playback stalled').toBeGreaterThan(2)
})
