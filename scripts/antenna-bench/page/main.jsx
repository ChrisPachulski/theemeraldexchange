// Measures channel changes. Knows nothing about how the player gets its media.
import { classify, createPlayer } from 'bench-player'
import { motion, steadyAt } from '../lib/motion.mjs'

const THUMB = [320, 180]
const canvas = document.createElement('canvas')
const ctx = canvas.getContext('2d', { willReadFrequently: true })

/** The picture on screen as 8-bit grey, base64. */
function grab(video, [w, h] = THUMB) {
  canvas.width = w
  canvas.height = h
  ctx.drawImage(video, 0, 0, w, h)
  const { data } = ctx.getImageData(0, 0, w, h)
  const out = new Uint8Array(w * h)
  // This Chromium shows untagged video as BT.709, SD included. Undoing the same
  // matrix gives back the coded luma, which is what the stream's own frames hold.
  for (let i = 0; i < out.length; i += 1) {
    out[i] = (data[i * 4] * 54 + data[i * 4 + 1] * 183 + data[i * 4 + 2] * 19) >> 8
  }
  let s = ''
  for (let i = 0; i < out.length; i += 8192) s += String.fromCharCode(...out.subarray(i, i + 8192))
  return btoa(s)
}

let active = null
const player = createPlayer(document.getElementById('player'), {
  onGrant: () => active && (active.granted = performance.now()),
  onVideo: (video) => active?.watch(video),
})
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

/** From the first `done` response of a kind: ms after the click, or null. */
function firstOf(kind, since) {
  for (const e of performance.getEntriesByType('resource')) {
    if (e.startTime < since || classify(e.name) !== kind || e.responseStatus !== 200) continue
    return e.responseEnd - since
  }
  return null
}

const CALL_GAP_MS = 250

/** Is the video what the viewer sees at its middle and around it? A card laid
 *  over it ("Reconnecting") is not a picture. */
function covered(video) {
  const { left, top, width, height } = video.getBoundingClientRect()
  return [[0.5, 0.5], [0.25, 0.3], [0.75, 0.3], [0.5, 0.2]].some(
    ([x, y]) => document.elementFromPoint(left + width * x, top + height * y) !== video,
  )
}

async function zap({ channel, timeoutMs, dwellMs, hoverMs = 0, lastShot = false }) {
  if (hoverMs) {
    player.hover(channel)
    await sleep(hoverMs)
  }
  performance.clearResourceTimings()
  const frames = [] // [when it was put on screen, media time]
  const shots = []
  const me = { ticks: [], calls: [] }
  const first = new Promise((resolve) => {
    me.watch = (video) => {
      me.video = video
      const tick = () => {
        if (active !== me) return
        const q = video.getVideoPlaybackQuality()
        me.ticks.push([performance.now() - click, video.currentTime, q.totalVideoFrames - q.droppedVideoFrames, video.playbackRate])
        requestAnimationFrame(tick)
      }
      tick()
      const onFrame = (_now, m) => {
        if (active !== me) return
        const at = Math.max(m.expectedDisplayTime, m.presentationTime)
        if (frames.length === 0 && covered(video)) {
          me.hidden = (me.hidden ?? 0) + 1
          video.requestVideoFrameCallback(onFrame)
          return
        }
        frames.push([at, m.mediaTime])
        me.calls.push(at - click)
        // The time above is already taken; reading the picture cannot move it.
        if (frames.length === 1) {
          me.size = [m.width, m.height]
          resolve('frame')
        }
        if (shots.length === 0 || (shots.length === 1 && at - frames[0][0] > 700)) {
          shots.push({ ms: at - click, unix_ms: performance.timeOrigin + at, gray: grab(video) })
        }
        video.requestVideoFrameCallback(onFrame)
      }
      video.requestVideoFrameCallback(onFrame)
    }
  })
  active = me
  const click = performance.now()
  let error = null
  const failed = player.tune(channel).then(
    () => new Promise(() => undefined),
    (e) => {
      error = `${e?.status ?? ''} ${e?.message ?? e}`.trim()
      return 'failed'
    },
  )
  const how = await Promise.race([first, failed, sleep(timeoutMs).then(() => 'timeout')])
  // Freshly landed resource entries are queued a task later.
  let stayMs = Math.max(50, dwellMs)
  if (how === 'frame') {
    const since = frames[0][0]
    await sleep(stayMs)
    // Whether the picture moves steadily takes a second to tell. A viewer who
    // leaves sooner is kept until it is known, for ten seconds at most.
    while (performance.now() - since < 10000 && steadyAt(me.ticks, me.calls, since - click, performance.now() - click) === null) await sleep(50)
    stayMs = performance.now() - since
    if (lastShot && me.video.isConnected) {
      shots.push({ last: true, ms: performance.now() - click, unix_ms: performance.timeOrigin + performance.now(), gray: grab(me.video) })
    }
  }
  const end = performance.now()
  active = null
  // Moving: the first of ten frames in a row with no gap over 100 ms.
  let moving = null
  for (let i = 0, run = 0; i < frames.length; i += 1) {
    run = i > 0 && frames[i][0] - frames[i - 1][0] <= 100 ? run + 1 : 0
    if (run === 9) {
      moving = frames[i - 9][0]
      break
    }
  }
  let frozen = 0
  let longest = 0
  const seen = frames.filter(([t]) => moving !== null && t >= moving).map(([t]) => t)
  for (const [i, t] of [...seen, end].entries()) {
    const gap = i === 0 ? 0 : t - seen[i - 1]
    if (gap > CALL_GAP_MS) frozen += gap
    longest = Math.max(longest, gap)
  }
  const round = (v) => (v === null ? null : Math.round(v * 10) / 10)
  const requests = performance.getEntriesByType('resource').filter((e) => e.startTime >= click && classify(e.name))
  return {
    outcome: how === 'frame' ? 'ok' : how,
    error: error ?? (how === 'timeout' ? document.querySelector('.iptv-live-cover, [role=alert]')?.textContent ?? null : null),
    click_unix_ms: Math.round(performance.timeOrigin + click),
    grant_ms: round(me.granted ? me.granted - click : null),
    manifest_ms: round(firstOf('manifest', click)),
    first_segment_ms: round(firstOf('segment', click)),
    first_frame_ms: round(frames.length ? frames[0][0] - click : null),
    moving_ms: round(moving === null ? null : moving - click),
    frozen_ms: round(frozen),
    longest_gap_ms: round(longest),
    ...(frames.length ? motion(me.ticks, me.calls, frames[0][0] - click, end - click) : { steady_ms: null, before_steady: null, freezes: [] }),
    stay_ms: how === 'frame' ? Math.round(stayMs) : null,
    // Everything the motion rule saw, so it can be applied again.
    timeline: { ticks: me.ticks.map((t) => t.map((v) => Math.round(v * 1000) / 1000)), calls: me.calls.map(round) },
    frames: frames.length,
    frames_under_a_cover: me.hidden ?? 0,
    size: me.size ?? null,
    refused: requests.filter((e) => e.responseStatus >= 400).map((e) => `${classify(e.name)} ${e.responseStatus}`),
    shots,
  }
}

/** One channel looked at closely, for the picture check. */
async function inspect({ channel, seconds, stills }) {
  const cues = []
  let sound = null
  let tracks = []
  let element = null
  const frames = []
  active = {
    watch(video) {
      element = video
      const ac = new AudioContext()
      const src = ac.createMediaElementSource(video)
      const split = ac.createChannelSplitter(6)
      src.channelInterpretation = 'discrete'
      split.channelInterpretation = 'discrete'
      src.connect(split)
      const meters = Array.from({ length: 6 }, (_, i) => {
        const a = ac.createAnalyser()
        a.fftSize = 2048
        split.connect(a, i)
        return a
      })
      sound = () => meters.map((a) => {
        const b = new Float32Array(a.fftSize)
        a.getFloatTimeDomainData(b)
        return Math.sqrt(b.reduce((s, v) => s + v * v, 0) / b.length)
      })
      video.textTracks.addEventListener('addtrack', ({ track }) => {
        tracks.push({ track, as_added: track.mode })
      })
      const onFrame = (_n, m) => {
        frames.push(m.mediaTime)
        video.requestVideoFrameCallback(onFrame)
      }
      video.requestVideoFrameCallback(onFrame)
    },
  }
  await player.tune(channel)
  const until = performance.now() + 30000
  while (frames.length < 10 && performance.now() < until) await sleep(100)
  if (frames.length < 10) return { error: 'no picture in 30 s' }
  // A track the page never turned on parses its cues but hides them from script.
  const modes = tracks.map((t) => ({ kind: t.track.kind, label: t.track.label, mode_left_by_app: t.track.mode }))
  for (const t of tracks) if (t.track.mode === 'disabled') t.track.mode = 'hidden'
  await sleep(1000)
  const from = frames.length
  const before = element.getVideoPlaybackQuality()
  const rms = []
  const t0 = performance.now()
  while (performance.now() - t0 < seconds * 1000) {
    rms.push(sound())
    await sleep(250)
  }
  const seen = frames.slice(from)
  // The browser's own count. A busy page can skip frame callbacks for pictures
  // that were shown, so the callback rate alone reads low.
  const after = element.getVideoPlaybackQuality()
  const quality = {
    seconds: (after.creationTime - before.creationTime) / 1000,
    total: after.totalVideoFrames - before.totalVideoFrames,
    dropped: after.droppedVideoFrames - before.droppedVideoFrames,
  }
  for (const { track } of tracks) {
    for (const c of track.cues ?? []) cues.push({ start: c.startTime, text: c.text })
  }
  // The stills come after the rate is measured: reading them costs frames.
  const size = [element.videoWidth, element.videoHeight]
  const pictures = []
  for (let i = 0; i < stills; i += 1) {
    await new Promise((r) => element.requestVideoFrameCallback(r))
    pictures.push(grab(element, size))
    await sleep(120)
  }
  const gaps = seen.slice(1).map((t, i) => t - seen[i]).filter((g) => g > 0).sort((a, b) => a - b)
  return {
    size,
    // Pictures shown per second of wall clock, by the browser's count.
    shown_fps: (quality.total - quality.dropped) / quality.seconds,
    quality,
    presented_fps: (seen.length - 1) / (seen.at(-1) - seen[0]),
    median_frame_gap_ms: gaps[Math.floor(gaps.length / 2)] * 1000,
    audio_rms: rms[0].map((_, c) => Math.max(...rms.map((r) => r[c]))),
    text_tracks: modes,
    app_menu_subtitles: [...document.querySelectorAll('select')].map((s) => [...s.options].map((o) => o.text)),
    cues,
    pictures,
  }
}

performance.setResourceTimingBufferSize(5000)
window.bench = { zap, inspect, stop: () => player.stop() }
