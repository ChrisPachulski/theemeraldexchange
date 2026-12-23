// Turns raw observations into pass | fail | blocked | harness-error.
//
// A case passes only on a DECODED first frame: requestVideoFrameCallback
// fired, the picture has a size, the frame is not black/flat, the clock moved
// on by at least a second with new frames, audio was decoded when the source
// has audio, and neither hls.js nor the media element reported an error.
// On top of that the fixtures carry a machine-readable clock, so the judge
// also checks WHICH second of the source the first frame shows.

/** hls.js mediaError details that only say "the buffer ran dry for a moment"
 *  (a slow transcode on a busy box). Recorded as warnings, never as a pass
 *  condition; everything else of type mediaError fails the case. */
const STALL_DETAILS = new Set(['bufferStalledError', 'bufferNudgeOnStall', 'bufferSeekOverHole'])

export function videoKey(s) {
  if (!s) return null
  const bits = s.bits > 8 ? 10 : 8
  if (['h264', 'hevc', 'av1', 'vp9'].includes(s.codec)) return `${s.codec}-${bits}`
  return s.codec
}
export function audioKey(s) {
  if (!s) return null
  if (s.codec === 'aac') return `aac-${s.channels > 6 ? 8 : s.channels > 2 ? 6 : 2}`
  return s.codec
}

function expectedAspect(v) {
  if (!v || !v.width || !v.height) return null
  let sar = 1
  const m = /^(\d+):(\d+)$/.exec(v.sar || '')
  if (m && Number(m[1]) > 0 && Number(m[2]) > 0) sar = Number(m[1]) / Number(m[2])
  let a = (v.width * sar) / v.height
  const rot = Math.abs(Number(v.rotation || 0)) % 180
  if (rot === 90) a = 1 / a
  return a
}

export function expectedFirstSec(c) {
  if (c.firstSec) return c.firstSec
  const start = c.request?.start_secs
  // A resumed session may begin on the keyframe at or before the offset. The
  // fixtures have a 2 s GOP, so that is at most 2 s early; anything earlier
  // means the session started a whole GOP too soon.
  if (start > 0) return [start - 2, start + 1]
  return [0, 1]
}

export function judge(c, source, obs, plan, ctx) {
  const fails = []
  const warns = []
  const out = (status, reason) => ({ status, reason, warnings: warns, checks: fails })
  if (!obs) return out('harness-error', 'no observations returned from the page')
  if (obs.harness_error) return out('harness-error', obs.harness_error)
  if (obs.stage === 'caps') return out('harness-error', 'capability probe did not complete')

  // ── grant ────────────────────────────────────────────────────────────────
  if (obs.stage === 'grant') {
    if (obs.grant_error) return out('harness-error', `grant request did not reach the gateway: ${obs.grant_error}`)
    if (obs.grant_status === 401) return out('harness-error', `gateway rejected the rig session (401): ${obs.grant_body}`)
    return out('fail', `playback grant failed: HTTP ${obs.grant_status} ${String(obs.grant_body || '').replace(/\s+/g, ' ').slice(0, 160)}`)
  }
  const v = obs.video || {}
  const srcVideo = source?.streams?.find((s) => s.type === 'video') ?? null
  const srcAudio = source?.streams?.filter((s) => s.type === 'audio') ?? []
  const hasAudio = c.audio !== false && srcAudio.length > 0

  // ── errors ───────────────────────────────────────────────────────────────
  if (v.error) fails.push(`MediaError code ${v.error.code}: ${v.error.message || '(no message)'}`)
  for (const e of obs.hls_errors || []) {
    const tag = `${e.type}/${e.details}${e.http ? ` HTTP ${e.http}` : ''}${e.reason ? ` (${String(e.reason).slice(0, 90)})` : ''}`
    const recovered = e.fatal && e.type === 'networkError' && obs.first && obs.first.at_ms > e.at_ms
    if (e.fatal) fails.push(`fatal hls.js error ${tag} at ${e.at_ms} ms${recovered ? ` — an SPA-style retry then got a first frame at ${obs.first.at_ms} ms` : ''}`)
    else if (e.type === 'mediaError' && !STALL_DETAILS.has(e.details)) fails.push(`hls.js media error ${tag}`)
    else warns.push(`non-fatal hls.js ${tag}`)
  }
  // de-duplicate repeated identical error lines
  for (const list of [fails, warns]) {
    const seen = new Map()
    for (const f of list.splice(0)) seen.set(f.replace(/ at \d+ ms/, ''), (seen.get(f.replace(/ at \d+ ms/, '')) || 0) + 1)
    for (const [k, n] of seen) list.push(n > 1 ? `${k} (x${n})` : k)
  }

  // ── a decoded frame ──────────────────────────────────────────────────────
  if (!obs.first) {
    const h = obs.hls
    const net = (ctx.requests || []).filter((r) => r.status >= 400).slice(0, 3).map((r) => `${r.status} ${r.path.split('?')[0].split('/').pop()}`)
    fails.push(
      `no decoded video frame within ${Math.round((obs.elapsed_ms || 0) / 1000)} s (readyState ${v.readyState}, ${v.videoWidth}x${v.videoHeight}, ` +
        `buffered ${JSON.stringify(v.buffered || [])}${h ? `, ${h.frags_loaded} fragments loaded, playlist ${h.level ? `${h.level.fragments} fragments` : 'never loaded'}` : ''}` +
        `${net.length ? `, HTTP errors: ${net.join(', ')}` : ''})`,
    )
  } else {
    if (!(v.videoWidth > 0 && v.videoHeight > 0)) fails.push('video has no dimensions (videoWidth 0)')
    const f = obs.first_frame
    if (!f) fails.push(`could not sample the frame onto a canvas${obs.sample_error ? `: ${obs.sample_error}` : ''}`)
    else if (f.max < 40) fails.push(`first frame is black (max luma ${f.max})`)
    else if (f.std < 6) fails.push(`first frame is a flat field (luma mean ${f.mean}, std ${f.std}) — not a decoded picture`)
    const need = obs.need_advance ?? c.needAdvance ?? 1.0
    if (!(obs.advanced >= need)) {
      fails.push(`playback did not advance ${need} s past the first frame (advanced ${obs.advanced} s to currentTime ${v.currentTime}, finished: ${obs.finished}, buffered ${JSON.stringify(v.buffered || [])})`)
    } else if (obs.frame_diff != null && obs.frame_diff < 0.3 && (v.frames_presented || 0) < 5) {
      fails.push(`picture is frozen: the clock advanced ${obs.advanced} s but the frame did not change (${v.frames_presented} frames presented)`)
    }
    if ((v.frames_presented || 0) < 5 && obs.advanced >= need) fails.push(`only ${v.frames_presented} video frames presented while the clock advanced ${obs.advanced} s`)

    if (c.reach != null && !(obs.max_clock >= c.reach)) {
      fails.push(`playback never reached source second ${c.reach}: the picture got to second ${obs.max_clock < 0 ? '?' : obs.max_clock} (seen ${JSON.stringify(obs.clock_seen)}), currentTime ${v.currentTime} of ${v.duration}, finished: ${obs.finished}, buffered ${JSON.stringify(v.buffered || [])}`)
    }
    // which second of the source is on screen
    const [lo, hi] = expectedFirstSec(c)
    if (f && f.clock == null) warns.push('clock strip unreadable in the first frame (position check skipped)')
    else if (f) {
      // the strip counts mod 16: accept the residues of the window's seconds
      const okSet = new Set()
      for (let t = Math.max(0, Math.floor(lo)); t <= Math.ceil(hi) && okSet.size < 16; t++) okSet.add(t % 16)
      if (!okSet.has(f.clock)) {
        fails.push(`first frame shows source second ${f.clock}${hi > 15 ? ' (mod 16)' : ''}, expected ${Math.max(0, lo)}–${hi}${hi > 15 ? ` (mod 16: ${[...okSet].join(', ')})` : ''}${c.request?.start_secs ? ` for start_secs=${c.request.start_secs}` : ''}`)
      }
    }
    // picture shape
    const want = expectedAspect(srcVideo)
    if (want && v.videoWidth > 0) {
      const got = v.videoWidth / v.videoHeight
      if (Math.abs(got / want - 1) > 0.04) fails.push(`picture shape is wrong: displayed ${v.videoWidth}x${v.videoHeight} (${got.toFixed(3)}), source display aspect is ${want.toFixed(3)}`)
    }
    // audio
    if (hasAudio && !(v.audio_decoded_bytes > 0)) fails.push(`no audio decoded although the source has ${srcAudio.map((a) => `${a.codec} ${a.channels}ch`).join(', ')}`)
    if (!hasAudio && v.audio_decoded_bytes > 0) warns.push('audio decoded although the source has none')
    if (v.corrupted_frames > 0) warns.push(`${v.corrupted_frames} corrupted frames reported by the decoder`)
    if (v.waiting_after_first_frame > 0) warns.push(`${v.waiting_after_first_frame} buffering stall(s) after the first frame`)
    if (c.expectMap && plan?.maps && obs.grant?.delivery === 'hls' && !plan.maps.split(' ').some((m) => m.replace('?', '') === c.expectMap)) {
      fails.push(`wrong audio track: ffmpeg was told -map ${plan.maps}, expected ${c.expectMap}`)
    }
    // every source audio track should be on offer when the player asked for
    // alternate renditions (HLS only; a progressive file has no Audio menu)
    if (hasAudio && srcAudio.length > 1 && obs.grant?.delivery === 'hls' && obs.caps?.alt_audio) {
      const offered = obs.hls?.audio_tracks?.length ?? 0
      if (offered < srcAudio.length) fails.push(`the Audio menu offers ${offered} of the source's ${srcAudio.length} audio tracks`)
    }
    if (c.switchAudio != null) {
      const sw = obs.audio_switch
      if (!sw) fails.push('audio track switch was not attempted (playback never got that far)')
      else if (!sw.ok) fails.push(`switching to audio track ${sw.requested} failed: ${sw.tracks} tracks offered, switched=${sw.switched}, playback advanced ${sw.advanced} s, audio decoded ${sw.audio_bytes_delta} B after the switch`)
    }
    // subtitles
    if (c.subs === 'text' && !(obs.subs?.cue_count > 0)) {
      fails.push(`text subtitle not delivered: no cues (grant.subtitle ${obs.grant?.subtitle ? 'present' : 'absent'}, ${obs.subs?.text_tracks ?? 0} text tracks, hls subtitle tracks ${obs.hls?.subtitle_tracks ?? 0}, delivery ${obs.grant?.delivery})`)
    }
    if (c.subs === 'image') {
      const s = obs.subs || {}
      if (!(s.image_frames_in_cue_window > 0)) warns.push('no frame inside a subtitle cue window was sampled')
      if (!(s.image_box_seen_frames > 0)) {
        fails.push(`image subtitle not on screen: ${s.image_frames_in_cue_window ?? 0} frames sampled inside the cue window, none show the subtitle box (plan subtitle: ${plan?.subtitle ?? 'n/a'})`)
      }
    }
  }

  // ── blocked: the plan needs a working Vulkan device and the host has none.
  // Checked before pass: on a Vulkan that renders garbage even a "decoded,
  // non-flat" frame proves nothing about the server.
  const usesVulkan = (plan?.commands || []).some((k) => k.role === 'hls' && k.argv.includes('vulkan'))
  if (usesVulkan && ctx.host && ctx.host.vulkan === false) {
    return out('blocked', `needs a working Vulkan GPU: the transcoder's plan (${plan.video}) runs libplacebo on Vulkan, and on this host ffmpeg's Vulkan device is absent or renders a test frame incorrectly [observed here: ${fails[0] || 'a frame was presented, but it cannot be trusted'}]`)
  }
  if (obs.first_frame && obs.first_frame.chroma < 45 && fails.length === 0) warns.push(`picture is weakly saturated (mean chroma ${obs.first_frame.chroma}; the source pattern is fully saturated colour bars)`)
  if (obs.warmed && !obs.warmed.ok) warns.push(obs.warmed.detail)
  if (plan?.hls_spawns > 1) warns.push(`the transcoder spawned ffmpeg ${plan.hls_spawns} times for this one session (respawn after an ffmpeg exit, or a re-seek)${plan.respawn_seeks ? `: later -ss ${plan.respawn_seeks}` : ''}`)
  // A commit whose web player never asks for alternate audio has no Audio
  // menu on the HLS path: there is nothing to switch.
  if (c.switchAudio != null && obs.honest_caps && !obs.honest_caps.alt_audio && obs.grant?.delivery === 'hls') {
    return out('blocked', "this commit's web player does not request alternate audio renditions (no alt_audio in the caps it sends), so there is no Audio menu to switch")
  }
  if (fails.length === 0) return out('pass', null)


  // ── blocked: a correct passthrough this Chromium cannot decode ───────────
  const st = ctx.selftest || {}
  const delivered = (ctx.requests || []).some((r) => r.status >= 200 && r.status < 300 && r.bytes > 0 && /\.(ts|m4s|mp4)(\?|$)|\/stream\//.test(r.path))
  const passthrough = []
  const mode = obs.grant?.delivery === 'progressive' ? 'file' : 'mse'
  if (obs.grant?.delivery === 'progressive' || plan?.video === 'copy' || /^copy/.test(plan?.video || '')) passthrough.push(['video', videoKey(srcVideo)])
  if (obs.grant?.delivery === 'progressive' || /^copy/.test(plan?.audio || '')) passthrough.push(['audio', audioKey(srcAudio[0])])
  const undecodable = passthrough.filter(([, k]) => k && st[k] && st[k][mode] && st[k][mode].ok === false)
  if (undecodable.length) {
    const names = undecodable.map(([t, k]) => `${t} ${k}`).join(' and ')
    if (/^wide/.test(c.request?.caps || '') && delivered) {
      return out('blocked', `needs branded Chrome: the server passed through ${names} (as the advertised wide caps allow) and this Chromium cannot decode it [observed: ${fails[0]}]`)
    }
    fails.push(`the server passed through ${names}, which this browser cannot decode (${mode}) — the probed caps sent with the request are in the case details`)
  }
  return out('fail', fails.join('; '))
}
