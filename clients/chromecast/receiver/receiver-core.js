// The Emerald Exchange Cast receiver: everything that is logic rather than
// SDK wiring. No global `cast` here: the framework objects arrive as
// arguments, so vitest drives every branch with a mock (tests/contracts/
// clients-chromecast.test.ts) and receiver.js stays a thin shell.
//
// How playback is authorized (crates/gateway/src/proxy/media.rs, transcode.rs,
// media_token.rs). A title is never played from a bare URL:
//
//   POST /api/media/playback/:kind/:id      session cookie OR device Bearer
//     -> { delivery: 'hls' | 'progressive', url, heartbeatUrl, stopUrl,
//          durationSecs, subtitle }         every URL carries a `?t=` token
//
// The `?t=` stream token is bound to that one file or transcoder session, and
// the gateway rewrites HLS manifests so each variant and segment URI carries
// it too. Segments therefore need no header at all. A Cast device has no
// cookie jar worth the name, so the LOAD request's customData carries one of:
//
//   grant mode   customData.grant = the sender already called the grant
//                endpoint (with the caps this receiver reported) and passes
//                the result. Nothing long-lived leaves the sender.
//   bearer mode  customData.bearer = a device-token Bearer, customData.item =
//                { kind, id }. The receiver mints the grant itself, and can
//                also save watch progress. The Bearer goes only to the
//                configured server origin.

export const NAMESPACE = 'urn:x-cast:emerald.exchange'
export const HEARTBEAT_INTERVAL_MS = 10_000
export const PROGRESS_INTERVAL_MS = 10_000
/** Track id of the sidecar WebVTT a grant may carry. High, so it cannot
 *  collide with the ids the player assigns to in-manifest tracks. */
export const SIDECAR_TEXT_TRACK_ID = 9001

const MEDIA_KINDS = ['movie', 'episode', 'video', 'track']
const IPTV_TYPES = ['live', 'vod', 'series']

export class ReceiverError extends Error {
  /** @param {string} code  stable machine code, also sent to senders */
  constructor(code, message) {
    super(message ?? code)
    this.name = 'ReceiverError'
    this.code = code
  }
}

// --- customData -----------------------------------------------------------

/** https origin + optional path prefix, no trailing slash; null when unusable.
 *  http is accepted for a LAN server, though a Cast receiver page is https and
 *  the browser will then block the requests as mixed content. */
export function normalizeServerUrl(raw) {
  if (typeof raw !== 'string' || !raw.trim()) return null
  let url
  try {
    url = new URL(raw.trim())
  } catch {
    return null
  }
  if (url.protocol !== 'https:' && url.protocol !== 'http:') return null
  if (url.username || url.password || url.search || url.hash) return null
  return url.origin + url.pathname.replace(/\/+$/, '')
}

export function sameOrigin(url, serverUrl) {
  try {
    return new URL(url).origin === new URL(serverUrl).origin
  } catch {
    return false
  }
}

function absolutize(url, serverUrl) {
  if (typeof url !== 'string' || !url) return null
  const abs = url.startsWith('/') ? new URL(serverUrl).origin + url : url
  if (!sameOrigin(abs, serverUrl)) {
    // A grant pointing anywhere but the configured server is not ours.
    throw new ReceiverError('grant_foreign_origin', 'grant URL is not on the configured server')
  }
  return abs
}

/** The grant as the gateway returns it (root-relative URLs) or as the web
 *  client's mediaApi returns it (absolute), normalized to absolute. */
export function absolutizeGrant(raw, serverUrl) {
  if (!raw || typeof raw !== 'object') throw new ReceiverError('bad_grant', 'grant missing')
  if (raw.delivery !== 'hls' && raw.delivery !== 'progressive') {
    // IPTV's raw MPEG-TS byte proxy ('mpegts') has no Cast player.
    throw new ReceiverError('unsupported_delivery', `cannot play delivery "${raw.delivery}"`)
  }
  const url = absolutize(raw.url, serverUrl)
  if (!url) throw new ReceiverError('bad_grant', 'grant has no url')
  const sub = raw.subtitle && raw.subtitle.url ? raw.subtitle : null
  return {
    delivery: raw.delivery,
    url,
    durationSecs: Number.isFinite(raw.durationSecs) ? raw.durationSecs : null,
    heartbeatUrl: absolutize(raw.heartbeatUrl, serverUrl),
    stopUrl: absolutize(raw.stopUrl, serverUrl),
    sessionId: typeof raw.sessionId === 'string' ? raw.sessionId : null,
    mime: typeof raw.mime === 'string' ? raw.mime : null,
    subtitle: sub
      ? {
          url: absolutize(sub.url, serverUrl),
          language: typeof sub.language === 'string' ? sub.language : null,
          forced: Boolean(sub.forced),
        }
      : null,
  }
}

function parseItem(raw) {
  if (!raw || typeof raw !== 'object') return null
  const id = typeof raw.id === 'number' ? String(raw.id) : raw.id
  if (typeof id !== 'string' || !/^[A-Za-z0-9_-]{1,64}$/.test(id)) {
    throw new ReceiverError('bad_item', 'item.id missing or malformed')
  }
  if (raw.source === 'iptv') {
    if (!IPTV_TYPES.includes(raw.kind)) throw new ReceiverError('bad_item', 'unknown iptv kind')
    return { source: 'iptv', kind: raw.kind, id }
  }
  if (!MEDIA_KINDS.includes(raw.kind)) throw new ReceiverError('bad_item', 'unknown media kind')
  return { source: 'media', kind: raw.kind, id }
}

/** Validate a LOAD request's customData. Throws ReceiverError on anything the
 *  receiver must not act on. */
export function parseCustomData(data) {
  if (!data || typeof data !== 'object') throw new ReceiverError('no_custom_data', 'LOAD carried no customData')
  const serverUrl = normalizeServerUrl(data.serverUrl)
  if (!serverUrl) throw new ReceiverError('bad_server_url', 'customData.serverUrl missing or invalid')
  const bearer = typeof data.bearer === 'string' && data.bearer.trim() ? data.bearer.trim() : null
  if (bearer && /\s/.test(bearer)) throw new ReceiverError('bad_bearer', 'bearer contains whitespace')
  const item = parseItem(data.item)
  const grant = data.grant ? absolutizeGrant(data.grant, serverUrl) : null
  if (!grant && !(bearer && item)) {
    throw new ReceiverError('nothing_to_play', 'customData needs a grant, or a bearer plus an item')
  }
  const startSecs = Number.isFinite(data.startSecs) && data.startSecs > 0 ? Math.floor(data.startSecs) : 0
  const prefs = data.prefs && typeof data.prefs === 'object' ? data.prefs : {}
  return {
    serverUrl,
    bearer,
    item,
    grant,
    startSecs,
    attachBearerToSegments: Boolean(data.attachBearerToSegments) && Boolean(bearer),
    prefs: {
      audioLanguage: typeof prefs.audioLanguage === 'string' ? prefs.audioLanguage : null,
      subtitleLanguage: typeof prefs.subtitleLanguage === 'string' ? prefs.subtitleLanguage : null,
      subtitles: prefs.subtitles === true,
      maxBitrate: Number.isFinite(prefs.maxBitrate) && prefs.maxBitrate > 0 ? Math.floor(prefs.maxBitrate) : null,
    },
  }
}

// --- capabilities ---------------------------------------------------------

/** What this Cast device can play, in the grant endpoint's vocabulary
 *  (src/lib/api/media.ts PlaybackCaps, media-core ClientCaps).
 *  @param {(mime: string, codecs?: string, w?: number, h?: number, fps?: number) => boolean} canDisplayType
 *         CastReceiverContext#canDisplayType
 *  @param {{is_hdr_supported?: boolean, is_dv_supported?: boolean} | null} [device]
 *         CastReceiverContext#getDeviceCapabilities() */
export function castCaps(canDisplayType, device) {
  const can = (...args) => {
    try {
      return canDisplayType(...args) === true
    } catch {
      return false
    }
  }
  const uhd = can('video/mp4', 'avc1.640033', 3840, 2160, 30) || can('video/mp4', 'hev1.1.6.L150.B0', 3840, 2160, 30)
  const fullHd = can('video/mp4', 'avc1.640028', 1920, 1080, 30)
  // "hevc" means Main 10 to the backend, as for the web client.
  const hevc = can('video/mp4', 'hev1.1.6.L120.90') && can('video/mp4', 'hev1.2.4.L120.90')
  const eac3 = can('audio/mp4', 'ec-3')
  const ac3 = can('audio/mp4', 'ac-3')
  return {
    // Chromecast does not play Matroska; anything else is remuxed to HLS.
    containers: ['mp4'],
    video_codecs: ['h264', ...(hevc ? ['hevc'] : [])],
    max_height: uhd ? 2160 : fullHd ? 1080 : 720,
    hdr: hevc && Boolean(device && device.is_hdr_supported),
    audio_codecs: ['aac', ...(eac3 ? ['eac3'] : []), ...(ac3 ? ['ac3'] : [])],
    // Multichannel AAC over MSE is unverified on Cast hardware: stay stereo.
    // Surround travels as E-AC-3/AC-3 where the device (or its sink) decodes it.
    aac_max_channels: 2,
    hls_fmp4_hevc: hevc,
    // The Cast player switches HLS alternate-audio renditions, so ask for the
    // master playlist that lists every audio track.
    alt_audio: true,
    // Raw Dolby Vision is never requested: is_dv_supported says the display
    // chain can show it, not that this pipeline applies the RPU correctly.
    dolby_vision: false,
  }
}

// --- grant (bearer mode) --------------------------------------------------

function grantPath(item) {
  if (item.source === 'iptv') {
    // `client=avplayer` selects the HLS remux instead of the raw .ts proxy.
    const query = item.kind === 'live' ? '?client=avplayer' : ''
    return `/api/iptv/stream/${item.kind}/${encodeURIComponent(item.id)}/grant${query}`
  }
  return `/api/media/playback/${item.kind}/${encodeURIComponent(item.id)}`
}

/** POST the grant endpoint with the device Bearer.
 *  @param {{serverUrl: string, bearer: string, item: object, caps: object,
 *           startSecs?: number, maxBitrate?: number|null, fetch: typeof fetch}} a */
export async function requestGrant(a) {
  const body = a.item.source === 'iptv' ? undefined : { ...a.caps }
  if (body && a.startSecs > 0) body.start_secs = Math.floor(a.startSecs)
  if (body && a.maxBitrate) body.max_bitrate = a.maxBitrate
  let res
  try {
    res = await a.fetch(a.serverUrl + grantPath(a.item), {
      method: 'POST',
      // No cookie: a Bearer beside a cookie would put the request back under
      // the gateway's Origin gate (crates/auth/src/csrf.rs bearer_only).
      credentials: 'omit',
      headers: {
        Authorization: `Bearer ${a.bearer}`,
        ...(body ? { 'Content-Type': 'application/json' } : {}),
      },
      ...(body ? { body: JSON.stringify(body) } : {}),
    })
  } catch {
    // Unreachable, or the receiver's origin is not in the server's
    // ALLOWED_ORIGINS (a CORS failure looks the same from here).
    throw new ReceiverError('server_unreachable', 'could not reach the server')
  }
  if (res.status === 401) throw new ReceiverError('unauthorized', 'the device token was refused')
  if (res.status === 403) throw new ReceiverError('forbidden', 'not allowed to play this title')
  if (res.status === 404) throw new ReceiverError('not_found', 'title not found')
  if (!res.ok) throw new ReceiverError('grant_failed', `grant answered ${res.status}`)
  let raw
  try {
    raw = await res.json()
  } catch {
    throw new ReceiverError('grant_failed', 'grant was not JSON')
  }
  return absolutizeGrant(raw, a.serverUrl)
}

// --- LOAD -----------------------------------------------------------------

/** The text of a media playlist; for a master, of its first variant. Null when
 *  it cannot be read. */
async function readMediaPlaylist(url, fetchImpl) {
  const read = async (u) => {
    const res = await fetchImpl(u, { credentials: 'omit' })
    return res.ok ? await res.text() : null
  }
  try {
    const text = await read(url)
    if (!text || !/#EXT-X-STREAM-INF/.test(text) || /#EXT-X-MAP/.test(text)) return text || null
    const lines = text.split(/\r?\n/)
    const i = lines.findIndex((l) => l.startsWith('#EXT-X-STREAM-INF'))
    const variant = lines.slice(i + 1).find((l) => l.trim() && !l.startsWith('#'))
    return variant ? await read(new URL(variant.trim(), url).toString()) : null
  } catch {
    return null
  }
}

/** fMP4 playlists carry EXT-X-MAP; MPEG-TS ones do not. Null when the playlist
 *  cannot be read (the player then uses its own detection). */
export async function detectHlsSegmentFormat(url, fetchImpl) {
  const text = await readMediaPlaylist(url, fetchImpl)
  if (!text) return null
  return /#EXT-X-MAP/.test(text) ? 'fmp4' : 'ts'
}

/** How far the transcoder has got, in seconds of this session's timeline. A
 *  seek past it finds no segment, so the sender asks before a long jump and
 *  starts a new session there instead. Null when unknown. */
export async function producedEdgeSecs(url, fetchImpl) {
  const text = await readMediaPlaylist(url, fetchImpl)
  if (!text) return null
  const durations = [...text.matchAll(/#EXTINF:([\d.]+)/g)].map((m) => Number(m[1]))
  return durations.length ? durations.reduce((a, b) => a + b, 0) : null
}

/** MEDIA_STATUS goes to every sender connected to the device, and the URLs of
 *  a grant carry its stream token: send the status without them. A copy, so
 *  the player keeps its own. */
export function withoutStreamUrls(status) {
  if (!status || !status.media) return status
  const copy = (o, changes) => Object.assign(Object.create(Object.getPrototypeOf(o)), o, changes)
  const { contentId, tracks } = status.media
  const media = copy(status.media, {
    contentUrl: undefined,
    ...(/[?&]t=/.test(contentId || '') ? { contentId: 'emerald:grant' } : {}),
    ...(tracks ? { tracks: tracks.map((t) => copy(t, { trackContentId: undefined })) } : {}),
  })
  return copy(status, { media })
}

/** Point a LOAD request at a grant. `messages` is cast.framework.messages. */
export function applyGrantToLoadRequest(loadRequestData, grant, opts, messages) {
  const media = loadRequestData.media
  const hls = grant.delivery === 'hls'
  media.contentUrl = grant.url
  media.contentId = media.contentId || grant.url
  media.contentType = hls ? 'application/x-mpegurl' : grant.mime || 'video/mp4'
  media.streamType = opts.live ? messages.StreamType.LIVE : messages.StreamType.BUFFERED
  if (hls && opts.segmentFormat === 'fmp4') {
    media.hlsSegmentFormat = messages.HlsSegmentFormat.FMP4
    media.hlsVideoSegmentFormat = messages.HlsVideoSegmentFormat.FMP4
  } else if (hls && opts.segmentFormat === 'ts') {
    media.hlsSegmentFormat = messages.HlsSegmentFormat.TS
    media.hlsVideoSegmentFormat = messages.HlsVideoSegmentFormat.MPEG2_TS
  }
  // An HLS session starts at the resume offset server-side (ffmpeg -ss), so
  // its own timeline begins at 0 and lasts the remainder. A progressive file
  // has the real timeline: seek into it.
  if (hls) {
    loadRequestData.currentTime = 0
    if (grant.durationSecs != null && !opts.live) {
      media.duration = Math.max(0, grant.durationSecs - (opts.startSecs || 0))
    }
  } else {
    if (opts.startSecs > 0) loadRequestData.currentTime = opts.startSecs
    if (grant.durationSecs != null) media.duration = grant.durationSecs
  }
  if (grant.subtitle) {
    const track = new messages.Track(SIDECAR_TEXT_TRACK_ID, messages.TrackType.TEXT)
    track.trackContentId = grant.subtitle.url
    track.trackContentType = 'text/vtt'
    track.subtype = messages.TextTrackType.SUBTITLES
    track.language = grant.subtitle.language || 'und'
    track.name = grant.subtitle.forced ? 'Forced' : grant.subtitle.language || 'Subtitles'
    media.tracks = [...(media.tracks || []).filter((t) => t.trackId !== SIDECAR_TEXT_TRACK_ID), track]
    const wanted = grant.subtitle.forced || opts.subtitles === true
    const active = (loadRequestData.activeTrackIds || []).filter((id) => id !== SIDECAR_TEXT_TRACK_ID)
    loadRequestData.activeTrackIds = wanted ? [...active, SIDECAR_TEXT_TRACK_ID] : active
  }
  return loadRequestData
}

/** After PLAYER_LOAD_COMPLETE: apply the viewer's language choices through
 *  the track managers. In-manifest tracks (HLS audio renditions, embedded
 *  WebVTT) only exist once the manifest is parsed, hence not at LOAD time. */
export function applyTrackPreferences(playerManager, prefs) {
  const applied = { audio: false, text: false }
  if (prefs.audioLanguage) {
    try {
      const audio = playerManager.getAudioTracksManager()
      if (audio.getTracksByLanguage(prefs.audioLanguage).length > 0) {
        audio.setActiveByLanguage(prefs.audioLanguage)
        applied.audio = true
      }
    } catch {
      /* no audio track manager for this media */
    }
  }
  if (prefs.subtitleLanguage) {
    try {
      const text = playerManager.getTextTracksManager()
      if (text.getTracksByLanguage(prefs.subtitleLanguage).length > 0) {
        text.setActiveByLanguage(prefs.subtitleLanguage)
        applied.text = true
      }
    } catch {
      /* no text tracks */
    }
  }
  return applied
}

/** What a sender needs to draw its Audio / Subtitles menus. Selection itself
 *  uses the standard media channel (EDIT_TRACKS_INFO), which the framework
 *  already implements for both kinds. */
export function describeTracks(playerManager) {
  const out = { audio: [], text: [], activeAudio: null, activeText: [] }
  try {
    const audio = playerManager.getAudioTracksManager()
    out.audio = audio.getTracks().map((t) => ({ id: t.trackId, language: t.language ?? null, name: t.name ?? null }))
    out.activeAudio = audio.getActiveId()
  } catch {
    /* none */
  }
  try {
    const text = playerManager.getTextTracksManager()
    out.text = text.getTracks().map((t) => ({ id: t.trackId, language: t.language ?? null, name: t.name ?? null }))
    out.activeText = text.getActiveIds() || []
  } catch {
    /* none */
  }
  return out
}

// --- network requests -----------------------------------------------------

/** PlaybackConfig manifest/segment/captions request handler body. The Bearer
 *  is attached only to the configured server, and by default only where the
 *  URL carries no `t=` stream token: tokenized URLs are already authorized,
 *  and an Authorization header would turn every cross-origin segment GET into
 *  a preflighted request. `attachBearerToSegments` sends it everywhere on the
 *  server origin regardless. */
export function authorizeRequest(requestInfo, ctx) {
  if (!ctx || !ctx.bearer || !requestInfo || !requestInfo.url) return requestInfo
  if (!sameOrigin(requestInfo.url, ctx.serverUrl)) return requestInfo
  let hasToken = false
  try {
    hasToken = Boolean(new URL(requestInfo.url).searchParams.get('t'))
  } catch {
    return requestInfo
  }
  if (hasToken && !ctx.attachBearerToSegments) return requestInfo
  requestInfo.headers = { ...(requestInfo.headers || {}), Authorization: `Bearer ${ctx.bearer}` }
  // Never a cookie beside the Bearer (see requestGrant).
  requestInfo.withCredentials = false
  return requestInfo
}

// --- session upkeep -------------------------------------------------------

/** Heartbeat a transcoder session and stop it on close: the same lifecycle as
 *  src/components/media/playbackSession.ts. Both URLs carry their `?t=`. */
export function createSessionKeeper({ grant, fetch: fetchImpl, onLost, intervalMs = HEARTBEAT_INTERVAL_MS, timers = globalThis }) {
  let timer = null
  let stopUrl = grant.stopUrl
  const clear = () => {
    if (timer !== null) {
      timers.clearInterval(timer)
      timer = null
    }
  }
  if (grant.heartbeatUrl) {
    timer = timers.setInterval(() => {
      fetchImpl(grant.heartbeatUrl, { method: 'POST', credentials: 'omit', keepalive: true }).then(
        (res) => {
          // 404: the transcoder reaped the session. 401: the stream token
          // expired (or the member is gone), so no segment will load either.
          if ((res.status !== 404 && res.status !== 401) || timer === null) return
          clear()
          stopUrl = null
          onLost?.()
        },
        () => undefined,
      )
    }, intervalMs)
  }
  return {
    stop() {
      clear()
      const url = stopUrl
      stopUrl = null
      if (url) fetchImpl(url, { method: 'POST', credentials: 'omit', keepalive: true }).catch(() => undefined)
    },
  }
}

/** Title position from the player's own clock (see applyGrantToLoadRequest
 *  for why HLS adds the resume offset). Completion rule: playbackSession.ts. */
export function absoluteProgress({ delivery, startSecs, currentTime, grantDurationSecs, playerDurationSecs }) {
  const hls = delivery === 'hls'
  const pos = (hls ? startSecs || 0 : 0) + (Number.isFinite(currentTime) ? currentTime : 0)
  const dur = hls ? grantDurationSecs : (Number.isFinite(playerDurationSecs) ? playerDurationSecs : grantDurationSecs)
  const known = dur != null && Number.isFinite(dur) && dur > 0
  const completed = known && (pos >= dur - Math.min(30, dur * 0.1) || pos / dur >= 0.95)
  return { pos, dur: known ? dur : null, completed }
}

/** POST /api/media/watch (bearer mode, library titles only). */
export function saveProgress({ serverUrl, bearer, item, progress, fetch: fetchImpl }) {
  if (!bearer || !item || item.source !== 'media' || item.kind === 'track') return Promise.resolve(false)
  const body = {
    media_kind: item.kind,
    media_id: Number(item.id),
    position_secs: Math.max(0, Math.floor(progress.pos)),
    ...(progress.dur != null ? { duration_secs: Math.floor(progress.dur) } : {}),
    completed: Boolean(progress.completed),
  }
  if (!Number.isSafeInteger(body.media_id)) return Promise.resolve(false)
  return fetchImpl(`${serverUrl}/api/media/watch`, {
    method: 'POST',
    credentials: 'omit',
    keepalive: true,
    headers: { Authorization: `Bearer ${bearer}`, 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  }).then(
    (res) => res.ok,
    () => false,
  )
}

// --- the receiver ---------------------------------------------------------

/** Wire the logic above to a Cast framework. Returns the handlers so tests
 *  can call them; receiver.js only calls start().
 *  @param {{cast: any, fetch: typeof fetch, timers?: any, log?: (...a: any[]) => void}} deps */
export function createReceiver({ cast, fetch: fetchImpl, timers = globalThis, log = () => {} }) {
  const fw = cast.framework
  const messages = fw.messages
  const context = fw.CastReceiverContext.getInstance()
  const playerManager = context.getPlayerManager()
  /** State of the title on screen. */
  let current = null

  const caps = () => {
    let device = null
    try {
      device = context.getDeviceCapabilities()
    } catch {
      /* not ready before start() */
    }
    return castCaps((...a) => context.canDisplayType(...a), device)
  }

  const broadcast = (message) => {
    try {
      context.sendCustomMessage(NAMESPACE, undefined, message)
    } catch (e) {
      log('custom message failed', e)
    }
  }

  const endCurrent = () => {
    if (!current) return
    current.keeper?.stop()
    if (current.progressTimer != null) timers.clearInterval(current.progressTimer)
    reportProgress()
    current = null
  }

  function reportProgress() {
    if (!current || !current.data.bearer || !current.data.item) return
    const progress = absoluteProgress({
      delivery: current.grant.delivery,
      startSecs: current.data.startSecs,
      currentTime: playerManager.getCurrentTimeSec(),
      grantDurationSecs: current.grant.durationSecs,
      playerDurationSecs: playerManager.getDurationSec(),
    })
    if (progress.pos <= 0) return
    void saveProgress({
      serverUrl: current.data.serverUrl,
      bearer: current.data.bearer,
      item: current.data.item,
      progress,
      fetch: fetchImpl,
    })
  }

  function fail(error) {
    const code = error instanceof ReceiverError ? error.code : 'load_failed'
    log('load refused:', code, error?.message)
    broadcast({ type: 'error', code })
    const data = new messages.ErrorData(messages.ErrorType.LOAD_FAILED)
    data.reason = messages.ErrorReason.INVALID_REQUEST
    data.customData = { code }
    return data
  }

  async function onLoad(loadRequestData) {
    let data
    try {
      const media = loadRequestData.media || (loadRequestData.media = {})
      data = parseCustomData(media.customData || loadRequestData.customData)
      endCurrent()
      const grant =
        data.grant ??
        (await requestGrant({
          serverUrl: data.serverUrl,
          bearer: data.bearer,
          item: data.item,
          caps: caps(),
          startSecs: data.startSecs,
          maxBitrate: data.prefs.maxBitrate,
          fetch: fetchImpl,
        }))
      const segmentFormat = grant.delivery === 'hls' ? await detectHlsSegmentFormat(grant.url, fetchImpl) : null
      const live = data.item?.source === 'iptv' && data.item.kind === 'live'
      applyGrantToLoadRequest(
        loadRequestData,
        grant,
        { startSecs: data.startSecs, segmentFormat, subtitles: data.prefs.subtitles, live },
        messages,
      )
      // The tokens and the Bearer must not be echoed to every connected
      // sender in MEDIA_STATUS: drop them from the media the player reports.
      media.customData = { serverUrl: data.serverUrl, item: data.item, delivery: grant.delivery, startSecs: data.startSecs, durationSecs: grant.durationSecs }
      loadRequestData.customData = undefined
      current = {
        data,
        grant,
        loaded: false,
        keeper: createSessionKeeper({
          grant,
          fetch: fetchImpl,
          timers,
          onLost: () => {
            broadcast({ type: 'session_lost' })
            playerManager.stop()
          },
        }),
        progressTimer: data.bearer && data.item ? timers.setInterval(reportProgress, PROGRESS_INTERVAL_MS) : null,
      }
      return loadRequestData
    } catch (e) {
      return fail(e)
    }
  }

  const requestHandler = (requestInfo) => authorizeRequest(requestInfo, current?.data)

  /** A LOAD that replaces a playing title runs the interceptor first and only
   *  then finishes the old media as INTERRUPTED. By that time `current` is the
   *  new title, which must keep its transcoder session. */
  function onFinished(event) {
    if (!current) return
    if (!current.loaded && event && event.endedReason === messages.EndedReason.INTERRUPTED) return
    endCurrent()
  }

  function onLoadComplete() {
    if (!current) return
    current.loaded = true
    applyTrackPreferences(playerManager, current.data.prefs)
    broadcast({ type: 'tracks', ...describeTracks(playerManager) })
  }

  function onCustomMessage(event) {
    const msg = event?.data
    if (!msg || typeof msg !== 'object') return
    if (msg.type === 'caps?') {
      context.sendCustomMessage(NAMESPACE, event.senderId, { type: 'caps', caps: caps() })
    } else if (msg.type === 'tracks?') {
      context.sendCustomMessage(NAMESPACE, event.senderId, { type: 'tracks', ...describeTracks(playerManager) })
    } else if (msg.type === 'edge?') {
      const reply = (secs) => context.sendCustomMessage(NAMESPACE, event.senderId, { type: 'edge', secs })
      if (current?.grant.delivery === 'hls') void producedEdgeSecs(current.grant.url, fetchImpl).then(reply)
      else reply(null)
    }
  }

  function start() {
    playerManager.setMessageInterceptor(messages.MessageType.LOAD, onLoad)
    playerManager.setMessageInterceptor(messages.MessageType.MEDIA_STATUS, withoutStreamUrls)
    const playbackConfig = new fw.PlaybackConfig()
    playbackConfig.manifestRequestHandler = requestHandler
    playbackConfig.segmentRequestHandler = requestHandler
    playbackConfig.captionsRequestHandler = requestHandler
    playerManager.addEventListener(fw.events.EventType.PLAYER_LOAD_COMPLETE, onLoadComplete)
    playerManager.addEventListener(fw.events.EventType.MEDIA_FINISHED, onFinished)
    playerManager.addEventListener(fw.events.EventType.REQUEST_STOP, endCurrent)
    context.addCustomMessageListener(NAMESPACE, onCustomMessage)
    context.addEventListener(fw.system.EventType.SHUTDOWN, endCurrent)
    const options = new fw.CastReceiverOptions()
    options.playbackConfig = playbackConfig
    options.customNamespaces = { [NAMESPACE]: fw.system.MessageType.JSON }
    // Audio/subtitle menus are driven from the sender; keep the device's own
    // "tracks" command available to remotes and assistants too.
    options.supportedCommands = messages.Command.ALL_BASIC_MEDIA | messages.Command.EDIT_TRACKS
    context.start(options)
    return options
  }

  return { start, onLoad, onLoadComplete, onFinished, onCustomMessage, requestHandler, endCurrent, caps, state: () => current }
}
