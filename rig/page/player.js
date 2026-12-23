// In-page half of the rig. Runs in headless Chromium on a page served by the
// rig's own origin (which reverse-proxies /api/* to the REAL gateway, the way
// the Vite dev server does), so cookies, CSRF Origin checks, stream tokens and
// hls.js XHRs behave exactly as they do for the SPA.
//
// It asks for playback the way src/lib/api/media.ts does (probed caps ->
// POST /api/media/playback/{kind}/{id}), then plays the grant the way
// src/components/player/IptvPlayer.tsx does (progressive: <video src>;
// hls: hls.js with the SPA's buildHlsConfig(true) + attachHlsSource), and
// returns raw observations. Pass/fail is decided in Node (lib/judge.mjs).
//
// window.__rigSpa is injected by the SPA adapter (lib/spaAdapter.mjs) when the
// checkout's player source could be extracted; otherwise the fallbacks below
// (plain hls.js defaults, a local copy of the capability probe) are used and
// the result says so.

/* global Hls */
(() => {
  const CLOCK = window.__rigClock

  // ── capability probe fallback (mirror of buildProbedCaps in media.ts) ─────
  async function fallbackProbedCaps() {
    const base = { containers: ['mp4'], video_codecs: ['h264'], max_height: 2160, hdr: false, audio_codecs: ['aac'], aac_max_channels: 2, hls_fmp4_hevc: false }
    if (!navigator.mediaCapabilities?.decodingInfo) return base
    const pv = (contentType, o) => navigator.mediaCapabilities
      .decodingInfo({ type: o.type, video: { contentType, width: o.width ?? 1920, height: o.height ?? 1080, bitrate: o.bitrate ?? 8e6, framerate: 30, ...(o.hdr || {}) } })
      .then((r) => r.supported).catch(() => false)
    const pa = (contentType, channels, type) => navigator.mediaCapabilities
      .decodingInfo({ type, audio: { contentType, channels: String(channels), bitrate: 256000, samplerate: 48000 } })
      .then((r) => r.supported).catch(() => false)
    const uhd = { width: 3840, height: 2160, bitrate: 40e6 }
    const [hm, h10, hf10, av1, hdr10, aac6, e3m, e3f, a3m, a3f] = await Promise.all([
      pv('video/mp4; codecs="hev1.1.6.L120.90"', { type: 'media-source' }),
      pv('video/mp4; codecs="hev1.2.4.L153.B0"', { type: 'media-source', ...uhd }),
      pv('video/mp4; codecs="hvc1.2.4.L153.B0"', { type: 'file', ...uhd }),
      pv('video/mp4; codecs="av01.0.08M.08"', { type: 'file' }),
      pv('video/mp4; codecs="hvc1.2.4.L153.B0"', { type: 'file', ...uhd, hdr: { transferFunction: 'pq', hdrMetadataType: 'smpteSt2086', colorGamut: 'rec2020' } }),
      pa('audio/mp4; codecs="mp4a.40.2"', 6, 'media-source'),
      pa('audio/mp4; codecs="ec-3"', 6, 'media-source'),
      pa('audio/mp4; codecs="ec-3"', 6, 'file'),
      pa('audio/mp4; codecs="ac-3"', 6, 'media-source'),
      pa('audio/mp4; codecs="ac-3"', 6, 'file'),
    ])
    const hevc = hm && h10 && hf10
    return {
      containers: ['mp4'],
      video_codecs: ['h264', ...(hevc ? ['hevc'] : []), ...(av1 ? ['av1'] : [])],
      max_height: 2160,
      hdr: hdr10,
      audio_codecs: ['aac', ...(e3m && e3f ? ['eac3'] : []), ...(a3m && a3f ? ['ac3'] : [])],
      aac_max_channels: aac6 ? 6 : 2,
      hls_fmp4_hevc: hm && h10,
      alt_audio: 'MediaSource' in window || 'ManagedMediaSource' in window,
    }
  }

  async function honestCaps() {
    const spa = window.__rigSpa?.caps
    if (spa?.probedCaps) {
      try {
        return { caps: await spa.probedCaps(), source: 'spa:src/lib/api/media.ts probedCaps()' }
      } catch (e) {
        return { caps: await fallbackProbedCaps(), source: `fallback (spa probedCaps threw: ${e})` }
      }
    }
    return { caps: await fallbackProbedCaps(), source: 'fallback (rig copy of the probe)' }
  }
  window.rigHonestCaps = honestCaps

  const redact = (u) => (typeof u === 'string' ? u.replace(/([?&]t=)[^&]+/g, '$1<token>') : u)

  // ── frame sampling ────────────────────────────────────────────────────────
  const canvas = document.createElement('canvas')
  const ctx = canvas.getContext('2d', { willReadFrequently: true })
  function sampleFrame(video) {
    const vw = video.videoWidth
    const vh = video.videoHeight
    if (!vw || !vh) return null
    const cw = 320
    const ch = Math.max(2, Math.round((cw * vh) / vw))
    if (canvas.width !== cw || canvas.height !== ch) {
      canvas.width = cw
      canvas.height = ch
    }
    let px
    try {
      ctx.drawImage(video, 0, 0, cw, ch)
      px = ctx.getImageData(0, 0, cw, ch).data
    } catch (e) {
      return { error: String(e) }
    }
    const n = cw * ch
    const luma = new Uint8Array(n)
    let sum = 0
    let sum2 = 0
    let min = 255
    let max = 0
    let chroma = 0
    for (let i = 0, p = 0; i < n; i++, p += 4) {
      const r = px[p]
      const g = px[p + 1]
      const b = px[p + 2]
      const y = (r * 54 + g * 183 + b * 19) >> 8
      luma[i] = y
      sum += y
      sum2 += y * y
      if (y < min) min = y
      if (y > max) max = y
      chroma += Math.max(r, g, b) - Math.min(r, g, b)
    }
    const mean = sum / n
    const std = Math.sqrt(Math.max(0, sum2 / n - mean * mean))
    const region = (fx0, fy0, fx1, fy1) => {
      const x0 = Math.floor(fx0 * cw)
      const x1 = Math.max(x0 + 1, Math.floor(fx1 * cw))
      const y0 = Math.floor(fy0 * ch)
      const y1 = Math.max(y0 + 1, Math.floor(fy1 * ch))
      let s = 0
      let c = 0
      for (let y = y0; y < y1; y++) for (let x = x0; x < x1; x++) {
        s += luma[y * cw + x]
        c++
      }
      return s / c
    }
    // Clock strip: slots 0-3 = bits of the source second, 4 = white, 5 = black.
    let clock = null
    if (CLOCK) {
      const slot = (b) => {
        const cx = CLOCK.x0 + CLOCK.pitch * b + CLOCK.w / 2
        const cy = CLOCK.y + CLOCK.h / 2
        return region(cx - CLOCK.w * 0.25, cy - CLOCK.h * 0.25, cx + CLOCK.w * 0.25, cy + CLOCK.h * 0.25)
      }
      const white = slot(4)
      const black = slot(5)
      if (white - black > 70) {
        const thr = (white + black) / 2
        let sec = 0
        for (let b = 0; b < 4; b++) if (slot(b) > thr) sec |= 1 << b
        clock = sec
      }
    }
    // Where a burned-in subtitle line would be: the share of near-white
    // pixels in the bottom band (compared in and out of the cue windows).
    let bright = 0
    let band = 0
    for (let y = Math.floor(ch * 0.8); y < Math.floor(ch * 0.96); y++) for (let x = Math.floor(cw * 0.05); x < Math.floor(cw * 0.95); x++) {
      band++
      if (luma[y * cw + x] > 225) bright++
    }
    return {
      mean: +mean.toFixed(1), std: +std.toFixed(1), min, max, chroma: +(chroma / n).toFixed(1),
      clock, sub_bright: +(bright / Math.max(1, band)).toFixed(4),
      luma,
    }
  }
  function lumaDiff(a, b) {
    if (!a || !b || a.length !== b.length) return null
    let d = 0
    for (let i = 0; i < a.length; i++) d += Math.abs(a[i] - b[i])
    return +(d / a.length).toFixed(2)
  }
  const strip = (f) => {
    if (!f) return f
    const { luma, ...rest } = f
    return rest
  }

  // ── the playback probe ────────────────────────────────────────────────────
  window.rigPlay = async function rigPlay(o) {
    const T0 = performance.now()
    const ms = () => Math.round(performance.now() - T0)
    const res = {
      stage: 'caps', events: [], hls_errors: [], warnings: [],
      player: { hls_config: null, attach: null, caps: null, hls_version: typeof Hls !== 'undefined' ? Hls.version : null },
    }
    const ev = (name, data) => {
      if (res.events.length < 160) res.events.push(data === undefined ? [ms(), name] : [ms(), name, data])
    }
    let hls = null
    let video = null
    let heartbeat = null
    let stopUrl = null
    const cleanup = async () => {
      if (heartbeat) clearInterval(heartbeat)
      try {
        hls?.destroy()
      } catch { /* already gone */ }
      if (video) {
        try {
          video.pause()
          video.removeAttribute('src')
          video.load()
          video.remove()
        } catch { /* ignore */ }
      }
      if (stopUrl) await fetch(stopUrl, { method: 'POST', keepalive: true }).catch(() => undefined)
    }
    try {
      // 1. capabilities, as media.ts advertises them
      const honest = await honestCaps()
      res.player.caps = honest.source
      res.honest_caps = honest.caps
      let caps = honest.caps
      if (o.capsProfile === 'wide' || o.capsProfile === 'wide-dv') {
        // A client that decodes everything (the server's copy-remux paths).
        caps = { ...caps, video_codecs: ['h264', 'hevc', 'av1'], hdr: true, audio_codecs: ['aac', 'eac3', 'ac3'], aac_max_channels: 6, hls_fmp4_hevc: true, alt_audio: true }
        if (o.capsProfile === 'wide-dv') caps.dolby_vision = true
      } else if (o.capsProfile === 'native') {
        // This browser's real codecs, but asking for the playlist a native
        // HLS player (AVPlayer) is served.
        caps = { ...caps, native_hls: true }
        delete caps.alt_audio
      }
      res.caps = caps

      // 2. the grant (mediaApi.playback)
      res.stage = 'grant'
      const body = { ...caps }
      if (o.startSecs > 0) body.start_secs = Math.floor(o.startSecs)
      if (o.forceHls) body.force_hls = true
      const tPlay = performance.now()
      let r
      try {
        r = await fetch(`/api/media/playback/${o.kind}/${o.id}`, {
          method: 'POST', credentials: 'include', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
        })
      } catch (e) {
        res.grant_error = String(e)
        return res
      }
      res.grant_status = r.status
      const text = await r.text()
      res.grant_ms = Math.round(performance.now() - tPlay)
      let grant = null
      try {
        grant = JSON.parse(text)
      } catch { /* not json */ }
      if (!r.ok || !grant || !grant.url) {
        res.grant_body = text.slice(0, 400)
        return res
      }
      stopUrl = grant.stopUrl || null
      res.grant = {
        delivery: grant.delivery, url: redact(grant.url), durationSecs: grant.durationSecs ?? null, sessionId: grant.sessionId ?? null,
        startSecs: grant.startSecs ?? null, subtitles: Array.isArray(grant.subtitles) ? grant.subtitles.length : null, subtitlesUrl: grant.subtitlesUrl ? redact(grant.subtitlesUrl).split('?')[0] : null,
        subtitle: grant.subtitle ? { url: redact(grant.subtitle.url), language: grant.subtitle.language ?? null, forced: !!grant.subtitle.forced } : null,
        trickplay: !!grant.trickplayUrl, heartbeat: !!grant.heartbeatUrl,
      }
      if (grant.heartbeatUrl) {
        heartbeat = setInterval(() => {
          fetch(grant.heartbeatUrl, { method: 'POST', keepalive: true }).then((h) => {
            if (h.status === 404) ev('heartbeat-404')
          }, () => undefined)
        }, 10000)
      }

      // 3. the player (IptvPlayer)
      res.stage = 'play'
      video = document.createElement('video')
      video.muted = true
      video.playsInline = true
      video.style.width = '640px'
      document.body.appendChild(video)
      for (const n of ['loadedmetadata', 'loadeddata', 'canplay', 'playing', 'waiting', 'stalled', 'seeking', 'seeked', 'ended', 'error', 'durationchange', 'emptied']) {
        video.addEventListener(n, () => ev(`video:${n}`, +video.currentTime.toFixed(3)))
      }
      let waitingAfterFirst = 0
      let first = null
      let firstSample = null
      let lastSample = null
      let lastMeta = null
      let frames = 0
      let subFramesInWindow = 0
      let subFramesOutside = 0
      let brightIn = 0
      let brightOut = 0
      const clockSeen = []
      let maxClock = -1
      video.addEventListener('waiting', () => {
        if (first) waitingAfterFirst++
      })
      const inCue = (sec) => (o.cueSeconds || []).includes(sec)
      // A progressive file resumed at an offset is seeked by the client once
      // metadata is in; the browser may paint the file's very first frame
      // before that seek lands. The "first frame" of a resume is the first
      // one presented after the seek.
      let awaitingSeek = grant.delivery !== 'hls' && o.startSecs > 0
      // where the playhead starts counting from (a progressive resume starts at the offset)
      const playBase = awaitingSeek ? o.startSecs : 0
      if (awaitingSeek) {
        video.addEventListener('seeked', () => {
          awaitingSeek = false
        }, { once: true })
      }
      const onFrame = (_now, meta) => {
        if (awaitingSeek) {
          video.requestVideoFrameCallback(onFrame)
          return
        }
        frames++
        lastMeta = meta
        const s = sampleFrame(video)
        if (s && !s.error) {
          if (!first) {
            first = { ttff_ms: Math.round(performance.now() - tPlay), at_ms: ms(), mediaTime: meta.mediaTime, width: meta.width, height: meta.height, currentTime: video.currentTime }
            firstSample = s
            ev('first-frame', first.mediaTime)
          }
          lastSample = s
          if (s.clock != null && clockSeen[clockSeen.length - 1] !== s.clock && clockSeen.length < 40) clockSeen.push(s.clock)
          if (s.clock != null && s.clock > maxClock) maxClock = s.clock
          if (s.clock != null && o.cueSeconds?.length) {
            if (inCue(s.clock)) {
              subFramesInWindow++
              brightIn += s.sub_bright
            } else {
              subFramesOutside++
              brightOut += s.sub_bright
            }
          }
        } else if (s?.error && !res.sample_error) {
          res.sample_error = s.error
        }
        video.requestVideoFrameCallback(onFrame)
      }
      video.requestVideoFrameCallback(onFrame)

      let fatal = null
      let recoveries = 0
      let fatalCount = 0
      if (grant.delivery === 'hls') {
        if (typeof Hls === 'undefined' || !Hls.isSupported()) {
          res.harness_error = 'hls.js unavailable or MSE unsupported in this browser'
          return res
        }
        const spa = window.__rigSpa?.hls
        let config = {}
        if (spa?.buildHlsConfig) {
          try {
            config = spa.buildHlsConfig(true)
            res.player.hls_config = 'spa:src/components/player/IptvPlayer.tsx buildHlsConfig(true)'
          } catch (e) {
            res.player.hls_config = `fallback: hls.js defaults (spa buildHlsConfig threw: ${e})`
          }
        } else {
          res.player.hls_config = 'fallback: hls.js defaults'
        }
        hls = new Hls({ ...config })
        res.hls = { levels: null, audio_tracks: null, subtitle_tracks: null, level: null, buffer_codecs: null, frags_loaded: 0, frag_kinds: {} }
        hls.on(Hls.Events.MANIFEST_PARSED, (_e, d) => {
          res.hls.levels = (d.levels || []).map((l) => ({ videoCodec: l.videoCodec ?? null, audioCodec: l.audioCodec ?? null, width: l.width ?? null, height: l.height ?? null, bitrate: l.bitrate ?? null }))
          res.hls.audio_tracks = (d.audioTracks || []).map((t) => ({ name: t.name, lang: t.lang ?? null, default: !!t.default }))
          res.hls.subtitle_tracks = (d.subtitleTracks || []).length
          ev('hls:manifest-parsed')
        })
        hls.on(Hls.Events.LEVEL_LOADED, (_e, d) => {
          const det = d.details
          const f0 = det.fragments?.[0]
          const snap = {
            live: det.live, type: det.type ?? null, fragments: det.fragments?.length ?? 0, totalduration: +(det.totalduration ?? 0).toFixed(3),
            targetduration: det.targetduration, startSN: det.startSN, endlist: !det.live,
            first_frag: f0 ? redact(f0.relurl || '').split('?')[0] : null, init_segment: !!f0?.initSegment,
            first_frag_start: f0 ? f0.start : null, has_discontinuity: (det.fragments || []).some((f, i) => i > 0 && f.cc !== det.fragments[i - 1].cc),
          }
          if (!res.hls.level) ev('hls:level-loaded', snap.fragments)
          res.hls.level = snap
        })
        hls.on(Hls.Events.BUFFER_CODECS, (_e, d) => {
          const out = {}
          for (const k of Object.keys(d)) out[k] = { codec: d[k].codec ?? null, levelCodec: d[k].levelCodec ?? null, container: d[k].container ?? null }
          res.hls.buffer_codecs = { ...(res.hls.buffer_codecs || {}), ...out }
        })
        hls.on(Hls.Events.FRAG_LOADED, (_e, d) => {
          res.hls.frags_loaded++
          const k = d.frag?.type || 'main'
          res.hls.frag_kinds[k] = (res.hls.frag_kinds[k] || 0) + 1
        })
        hls.on(Hls.Events.ERROR, (_e, d) => {
          const rec = {
            at_ms: ms(), type: String(d.type), details: String(d.details), fatal: !!d.fatal,
            http: d.response?.code ?? null, reason: d.reason ?? d.error?.message ?? d.err?.message ?? null,
            url: redact(d.url || d.frag?.url || '').slice(-80) || null, currentTime: +video.currentTime.toFixed(3),
          }
          if (res.hls_errors.length < 40) res.hls_errors.push(rec)
          ev(`hls:error:${rec.details}${rec.fatal ? ':FATAL' : ''}`)
          if (d.fatal) {
            if (!fatal) fatal = rec
            fatalCount++
            // The SPA retries a fatal network error (reload/startLoad). Do the
            // same a few times so the result can say whether the viewer would
            // eventually have got a picture; the fatal event is still recorded.
            if (String(d.type) === 'networkError' && recoveries < 4) {
              recoveries++
              setTimeout(() => {
                try {
                  if (hls.levels.length > 0) hls.startLoad()
                  else hls.loadSource(grant.url)
                } catch { /* destroyed */ }
              }, 1000 * recoveries)
            }
          }
        })
        if (spa?.attachHlsSource) {
          try {
            spa.attachHlsSource(hls, Hls.Events, video, grant.url, true)
            res.player.attach = 'spa:attachHlsSource(vodHls=true)'
          } catch (e) {
            res.player.attach = `fallback: loadSource/attachMedia (spa attachHlsSource threw: ${e})`
            hls.loadSource(grant.url)
            hls.attachMedia(video)
          }
        } else {
          res.player.attach = 'fallback: loadSource/attachMedia'
          hls.loadSource(grant.url)
          hls.attachMedia(video)
        }
      } else {
        // Progressive: the original file through the gateway's range proxy.
        res.player.attach = 'progressive: <video src>'
        video.src = grant.url
        if (o.startSecs > 0) {
          video.addEventListener('loadedmetadata', () => {
            video.currentTime = o.startSecs
          }, { once: true })
        }
      }
      // ── subtitles ─────────────────────────────────────────────────────
      // Two contracts, discovered from the grant:
      //  * `grant.subtitles` (tracks ready now) and `grant.subtitlesUrl`
      //    (ask again while `pending`): the player lists tracks itself;
      //  * the older single `grant.subtitle` sidecar.
      // Either way every offered track's WebVTT is fetched and its cues kept,
      // then the track a viewer would see is mounted as a <track>.
      const spaSubs = window.__rigSpa?.subs || {}
      const subs = {
        route: [], tracks: [], polls: 0, pending: false, list_status: null, settled_ms: null, selection: null,
        auto_key: null, shown_key: null, offset_secs: 0, start_secs: grant.startSecs ?? null, on_screen: [], mounted_ms: null, track_cues_after_shift: null,
      }
      res.subs = subs
      const sleep = (t) => new Promise((x) => setTimeout(x, t))
      const parseVtt = (text) => {
        const cues = []
        const lines = String(text).replace(/\r/g, '').split('\n')
        const ts = (v) => {
          const p = v.split(':').map(Number)
          return p.length === 3 ? p[0] * 3600 + p[1] * 60 + p[2] : p[0] * 60 + p[1]
        }
        for (let i = 0; i < lines.length; i++) {
          const m = /^((?:\d+:)?\d\d:\d\d\.\d{3})\s+-->\s+((?:\d+:)?\d\d:\d\d\.\d{3})/.exec(lines[i])
          if (!m) continue
          const body = []
          for (i++; i < lines.length && lines[i].trim() !== ''; i++) body.push(lines[i])
          cues.push({ start: +ts(m[1]).toFixed(3), end: +ts(m[2]).toFixed(3), text: body.join(' ').replace(/<[^>]+>/g, '').replace(/\{[^}]*\}/g, '').trim() })
        }
        return cues
      }
      const known = new Map()
      const addTracks = (list, via) => {
        for (const t of Array.isArray(list) ? list : []) {
          if (!t || typeof t.url !== 'string' || !t.url) continue
          const key = typeof t.key === 'string' && t.key ? t.key : 'legacy'
          if (known.has(key)) continue
          known.set(key, { key, url: t.url, language: t.language ?? null, title: t.title ?? null, forced: t.forced === true, sdh: t.sdh === true, source: t.source ?? null, via, at_ms: ms(), http: null, cues: null })
        }
      }
      const loadCues = async (t) => {
        // The older sidecar is published a moment after the grant: retry as the SPA's <track> does.
        for (let attempt = 0; attempt < 10 && t.cues == null; attempt++) {
          try {
            const r = await fetch(t.url, { credentials: 'include' })
            t.http = r.status
            if (r.ok) {
              const text = await r.text()
              t.is_webvtt = /^\uFEFF?WEBVTT/.test(text)
              t.cues = parseVtt(text)
              break
            }
          } catch (e) {
            t.http = String(e)
          }
          await sleep(600)
        }
      }
      const listsTracks = Array.isArray(grant.subtitles) || typeof grant.subtitlesUrl === 'string'
      if (Array.isArray(grant.subtitles)) {
        subs.route.push('grant.subtitles')
        addTracks(grant.subtitles, 'grant')
      }
      if (known.size === 0 && grant.subtitle?.url) {
        subs.route.push('grant.subtitle')
        addTracks([{ key: 'legacy', ...grant.subtitle }], 'grant.subtitle')
      }
      let subsSettled = false
      const subsDone = (async () => {
        if (typeof grant.subtitlesUrl === 'string' && grant.subtitlesUrl) {
          subs.route.push('subtitlesUrl')
          const t0 = performance.now()
          let failures = 0
          for (let n = 0; ; n++) {
            const delay = spaSubs.subtitlePollDelayMs ? spaSubs.subtitlePollDelayMs(n) : n === 0 ? 0 : Math.min(1000 * 2 ** (n - 1), 60000)
            if (performance.now() - t0 + delay > (o.subsWaitMs ?? 60000)) break
            await sleep(delay)
            subs.polls++
            try {
              const r = await fetch(grant.subtitlesUrl, { credentials: 'include' })
              subs.list_status = r.status
              if (!r.ok) {
                if (++failures >= 5) break
                subs.pending = true
                continue
              }
              const body = await r.json()
              addTracks(body.subtitles, `list poll ${n}`)
              subs.pending = body.pending === true
              if (!subs.pending) break
            } catch (e) {
              subs.list_status = String(e)
              if (++failures >= 5) break
            }
          }
        }
        // Once the server lists tracks, the single legacy sidecar is the same
        // subtitle again and the player drops it (grantSubtitleTracks).
        if (known.size > 1) known.delete('legacy')
        await Promise.all([...known.values()].map(loadCues))
        subs.settled_ms = ms()
        subsSettled = true
      })()
      // HLS sessions run on their own clock from the resume point; cue files are in title time.
      subs.offset_secs = grant.delivery === 'hls' ? Math.max(0, grant.startSecs ?? o.startSecs ?? 0) : 0
      let track = null
      const mountSubtitle = () => {
        const list = [...known.values()]
        const playingAudio = hls && hls.audioTracks?.length ? (hls.audioTracks[Math.max(0, hls.audioTrack)]?.lang || null) : null
        subs.playing_audio_language = playingAudio
        let auto = null
        if (listsTracks && spaSubs.startupSubtitleIndex) {
          try {
            const prefs = spaSubs.DEFAULT_PLAYBACK_PREFS || { subtitleMode: 'off', subtitleLanguage: 'en', audioLanguage: 'en' }
            const i = spaSubs.startupSubtitleIndex({ tracks: list, memory: null, prefs, playingAudioLanguage: playingAudio })
            auto = i >= 0 ? list[i] : null
            subs.selection = 'spa: startupSubtitleIndex with DEFAULT_PLAYBACK_PREFS'
          } catch (e) {
            subs.selection = `fallback (startupSubtitleIndex threw: ${e})`
            auto = list.find((t) => t.forced) || null
          }
        } else if (listsTracks) {
          subs.selection = 'fallback: a forced track in the audio language (en), else none'
          auto = list.find((t) => t.forced && (!t.language || /^en/i.test(t.language))) || null
        } else {
          // the single-sidecar player: <track default={subtitle.forced}>
          subs.selection = 'single sidecar: <track default={forced}>'
          auto = list.find((t) => t.forced) || null
        }
        subs.auto_key = auto ? auto.key : null
        // What gets mounted: the automatic choice, else the track a viewer
        // would pick from the menu (the wanted language, plain before forced).
        const want = o.subs?.language || 'en'
        const lang = (t) => !t.language || t.language.toLowerCase().startsWith(want.slice(0, 2))
        const shown = auto || list.filter((t) => t.cues && lang(t)).sort((a, b) => Number(a.forced) - Number(b.forced))[0] || list.find((t) => t.cues) || null
        if (!shown) return
        subs.shown_key = shown.key
        track = document.createElement('track')
        track.kind = 'subtitles'
        track.setAttribute('data-sidecar', '')
        track.src = shown.url
        track.srclang = shown.language || 'und'
        track.addEventListener('error', () => ev('track:error'))
        track.addEventListener('load', () => {
          ev('track:load')
          // Only the player that lists tracks itself moves cues onto the
          // session's clock; the single-sidecar player mounts the file as is.
          const off = listsTracks ? subs.offset_secs : 0
          subs.applied_offset_secs = off
          if (off) {
            if (spaSubs.shiftCues) {
              spaSubs.shiftCues(track.track, off)
              subs.shift = 'spa: shiftCues'
            } else {
              subs.shift = 'fallback: cue times minus the session start'
              for (const cue of Array.from(track.track.cues || [])) {
                if (cue.endTime <= off) {
                  track.track.removeCue(cue)
                  continue
                }
                cue.startTime = Math.max(0, cue.startTime - off)
                cue.endTime -= off
              }
            }
          }
          subs.track_cues_after_shift = Array.from(track.track.cues || []).slice(0, 6).map((c) => ({ start: +c.startTime.toFixed(3), end: +c.endTime.toFixed(3), text: String(c.text).slice(0, 80) }))
        })
        video.appendChild(track)
        track.track.mode = 'showing'
        subs.mounted_ms = ms()
      }
      let lastShownText
      const sampleOnScreen = () => {
        if (!track) return
        const cue = track.track.activeCues && track.track.activeCues[0]
        const text = cue ? String(cue.text).replace(/<[^>]+>/g, '').trim() : null
        if (text !== lastShownText && subs.on_screen.length < 30) {
          lastShownText = text
          subs.on_screen.push({ t: +video.currentTime.toFixed(2), text })
        }
      }
      video.play().catch((e) => {
        res.play_rejected = String(e)
        ev('play-rejected', String(e))
      })

      // 4. watch until the pass conditions hold, an error is final, or time is up
      const deadline = performance.now() + o.deadlineMs
      const need = o.needAdvance ?? (grant.delivery === 'hls' ? o.needAdvanceHls : o.needAdvanceProgressive) ?? 1.0
      res.need_advance = need
      res.reach_sec = o.reachSec ?? null
      let done = null
      let lastTime = -1
      let lastMove = performance.now()
      while (performance.now() < deadline) {
        await new Promise((x) => setTimeout(x, 100))
        if (subsSettled && !track && subs.mounted_ms == null) {
          subs.mounted_ms = ms()
          mountSubtitle()
        }
        sampleOnScreen()
        if (video.error) {
          done = 'video-error'
          break
        }
        // A fatal media/other error is final. A fatal network error gets the
        // SPA-style retries above; once those are spent it is final too.
        if (fatal && (String(fatal.type) !== 'networkError' || fatalCount > 4)) {
          done = 'hls-fatal'
          break
        }
        // The clock runs (audio plays) but no picture ever arrives: the video
        // track is undecodable. No point waiting out the whole deadline.
        if (!first && video.currentTime - playBase > 4 && video.readyState >= 2) {
          done = 'clock-runs-without-video'
          break
        }
        if (first) {
          const advanced = video.currentTime - first.currentTime
          const audioOk = !o.hasAudio || (video.webkitAudioDecodedByteCount || 0) > 0
          // Subtitle cases keep playing until the track list has settled and
          // the mounted track has had 2.5 s (or the title's end) to show a cue.
          const subsOk = !o.subs || (subsSettled && (!track || performance.now() - T0 - subs.mounted_ms > 2500))
          const textOk = true
          const reachOk = !o.reachSec || maxClock >= o.reachSec
          if (advanced >= need && frames >= 5 && audioOk && subsOk && textOk && reachOk) {
            done = 'conditions-met'
            break
          }
          if (video.ended) {
            done = 'ended'
            break
          }
          // Frozen for 15 s with nothing more coming: call it, do not sit out
          // the whole deadline.
          if (video.currentTime !== lastTime) {
            lastTime = video.currentTime
            lastMove = performance.now()
          } else if (performance.now() - lastMove > 15000) {
            done = 'stalled-15s'
            break
          }
        }
      }
      res.finished = done || 'deadline'

      // 4b. the Audio menu: switch rendition and keep playing
      if (o.switchAudio != null && done === 'conditions-met') {
        const sw = { requested: o.switchAudio, tracks: hls ? hls.audioTracks.length : 0, switched: false, advanced: 0, audio_bytes_delta: 0, ok: false }
        res.audio_switch = sw
        if (hls && hls.audioTracks.length > o.switchAudio) {
          const t0 = video.currentTime
          const b0 = video.webkitAudioDecodedByteCount || 0
          hls.on(Hls.Events.AUDIO_TRACK_SWITCHED, () => {
            sw.switched = true
            ev('hls:audio-track-switched', hls.audioTrack)
          })
          hls.audioTrack = o.switchAudio
          const until = performance.now() + 20000
          while (performance.now() < until && !video.error && !fatal) {
            await new Promise((x) => setTimeout(x, 100))
            sw.advanced = +(video.currentTime - t0).toFixed(3)
            sw.audio_bytes_delta = (video.webkitAudioDecodedByteCount || 0) - b0
            if (sw.switched && sw.advanced >= 2 && sw.audio_bytes_delta > 4000) break
            if (video.ended) break
          }
          sw.track = hls.audioTrack
          sw.ok = sw.switched && sw.advanced >= 2 && sw.audio_bytes_delta > 4000 && !video.error && !fatal
        }
      }
      res.elapsed_ms = ms()

      // 5. observations
      const q = video.getVideoPlaybackQuality?.()
      const ranges = []
      for (let i = 0; i < video.buffered.length; i++) ranges.push([+video.buffered.start(i).toFixed(3), +video.buffered.end(i).toFixed(3)])
      const cues = []
      let cueCount = 0
      for (const t of video.textTracks) {
        cueCount += t.cues ? t.cues.length : 0
        if (t.cues) for (const c of t.cues) if (cues.length < 3) cues.push({ start: c.startTime, end: c.endTime, text: String(c.text || '').slice(0, 60) })
      }
      res.video = {
        currentTime: +video.currentTime.toFixed(3), duration: Number.isFinite(video.duration) ? +video.duration.toFixed(3) : String(video.duration),
        videoWidth: video.videoWidth, videoHeight: video.videoHeight, readyState: video.readyState, networkState: video.networkState,
        paused: video.paused, ended: video.ended, buffered: ranges,
        error: video.error ? { code: video.error.code, message: video.error.message } : null,
        frames_presented: frames, total_frames: q?.totalVideoFrames ?? null, dropped_frames: q?.droppedVideoFrames ?? null, corrupted_frames: q?.corruptedVideoFrames ?? null,
        audio_decoded_bytes: video.webkitAudioDecodedByteCount ?? null, video_decoded_bytes: video.webkitVideoDecodedByteCount ?? null,
        waiting_after_first_frame: waitingAfterFirst,
      }
      res.first = first
      res.first_frame = strip(firstSample)
      res.last_frame = strip(lastSample)
      res.frame_diff = lumaDiff(firstSample?.luma, lastSample?.luma)
      res.advanced = first ? +(video.currentTime - first.currentTime).toFixed(3) : 0
      res.clock_seen = clockSeen
      res.max_clock = maxClock
      // The list may still be settling when playback is over (a short clip, a slow first read).
      if (o.subs && !subsSettled) await Promise.race([subsDone, sleep(Math.max(0, (o.subsWaitMs ?? 60000) + 5000 - ms()))])
      if (subsSettled && !track && subs.mounted_ms == null) {
        subs.mounted_ms = ms()
        mountSubtitle()
      }
      subs.settled = subsSettled
      subs.route = subs.route.length ? subs.route.join(' + ') : 'none'
      subs.tracks = [...known.values()].map((t) => ({ key: t.key, language: t.language, title: t.title, forced: t.forced, sdh: t.sdh, source: t.source, via: t.via, at_ms: t.at_ms, http: t.http, is_webvtt: t.is_webvtt ?? null, cue_count: t.cues ? t.cues.length : null, cues: (t.cues || []).slice(0, 8), url: redact(t.url).split('?')[0] }))
      subs.text_tracks = video.textTracks.length
      subs.cue_count = Math.max(cueCount, ...subs.tracks.map((t) => t.cue_count || 0), 0)
      subs.played = first ? [+first.currentTime.toFixed(2), +video.currentTime.toFixed(2)] : null
      subs.burn = { frames_in_cue: subFramesInWindow, frames_outside: subFramesOutside, bright_in: subFramesInWindow ? +(brightIn / subFramesInWindow).toFixed(4) : null, bright_out: subFramesOutside ? +(brightOut / subFramesOutside).toFixed(4) : null }
      res.fatal = fatal
      res.network_recoveries = recoveries
      if (hls) {
        res.hls.audio_track_count = hls.audioTracks?.length ?? 0
        res.hls.current_level_codecs = hls.levels?.[Math.max(0, hls.currentLevel)]?.attrs?.CODECS ?? null
      }
      res.stage = 'done'
      return res
    } catch (e) {
      res.harness_error = `in-page probe threw: ${e?.stack || e}`
      return res
    } finally {
      await cleanup()
    }
  }

  // ── browser decode self-test (one clip) ───────────────────────────────────
  // mode 'file': <video src>. mode 'mse': fragmented mp4/webm appended to a
  // SourceBuffer with the given mime. Reports whether video frames were
  // presented and whether audio bytes were decoded.
  window.rigSelfTest = async function rigSelfTest({ url, mode, mime, wantVideo, wantAudio, timeoutMs = 8000 }) {
    const out = { mode, mime: mime ?? null, video: false, audio: false, error: null, type_supported: null }
    const video = document.createElement('video')
    video.muted = true
    video.playsInline = true
    document.body.appendChild(video)
    let frames = 0
    const onFrame = () => {
      frames++
      video.requestVideoFrameCallback(onFrame)
    }
    video.requestVideoFrameCallback(onFrame)
    try {
      if (mode === 'mse') {
        out.type_supported = MediaSource.isTypeSupported(mime)
        if (!out.type_supported) {
          out.error = 'MediaSource.isTypeSupported=false'
          return out
        }
        const msrc = new MediaSource()
        video.src = URL.createObjectURL(msrc)
        await new Promise((r) => msrc.addEventListener('sourceopen', r, { once: true }))
        const sb = msrc.addSourceBuffer(mime)
        const buf = await (await fetch(url)).arrayBuffer()
        await new Promise((resolve, reject) => {
          sb.addEventListener('updateend', resolve, { once: true })
          sb.addEventListener('error', () => reject(new Error('SourceBuffer error on append')), { once: true })
          sb.appendBuffer(buf)
        })
        try {
          msrc.endOfStream()
        } catch { /* already errored */ }
      } else {
        video.src = url
      }
      video.play().catch(() => undefined)
      const end = performance.now() + timeoutMs
      while (performance.now() < end) {
        await new Promise((r) => setTimeout(r, 80))
        const a = (video.webkitAudioDecodedByteCount || 0) > 0
        const v = frames > 1 && video.videoWidth > 0
        if (video.error) break
        if ((!wantVideo || v) && (!wantAudio || a) && video.currentTime > 0.25) break
      }
      out.video = frames > 1 && video.videoWidth > 0
      out.audio = (video.webkitAudioDecodedByteCount || 0) > 0
      if (video.error) out.error = `MediaError ${video.error.code}: ${video.error.message}`
      return out
    } catch (e) {
      out.error = String(e?.message || e)
      return out
    } finally {
      try {
        video.removeAttribute('src')
        video.load()
        video.remove()
      } catch { /* ignore */ }
    }
  }
})()
