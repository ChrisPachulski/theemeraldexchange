// The protocol half of casting: Google's sender SDK bootstrap, and the
// messages and LOAD request the Emerald receiver understands
// (clients/chromecast/receiver/receiver-core.js, clients/chromecast/README.md).
// What to play, when, and what happens after is castController.ts.
//
// The browser signs in with a cookie, which never leaves it. For each title
// the page mints a playback grant for the RECEIVER's capabilities and sends
// that: URLs bound by their `?t=` stream token to one title, expiring. This
// module has no way to send anything longer lived.

export const CAST_NAMESPACE = 'urn:x-cast:emerald.exchange'
export const CAST_SENDER_SDK_URL = 'https://www.gstatic.com/cv/js/sender/v1/cast_sender.js?loadCastFramework=1'

/** Mirrors PlaybackCaps in src/lib/api/media.ts (kept structural, not imported). */
export type CastCaps = {
  containers: string[]
  video_codecs: string[]
  max_height?: number
  hdr: boolean
  audio_codecs?: string[]
  aac_max_channels?: number
  hls_fmp4_hevc?: boolean
  alt_audio?: boolean
  dolby_vision?: boolean
}

/** What every Cast device plays. Used when the receiver does not answer the
 *  capability question in time; costs quality (a re-encode), never playback. */
export const CAST_FALLBACK_CAPS: CastCaps = {
  containers: ['mp4'],
  video_codecs: ['h264'],
  max_height: 1080,
  hdr: false,
  audio_codecs: ['aac'],
  aac_max_channels: 2,
  hls_fmp4_hevc: false,
  alt_audio: true,
  dolby_vision: false,
}

/** The fields of PlaybackGrant / StreamGrant the receiver reads. */
export type CastGrant = {
  delivery: 'progressive' | 'hls' | 'mpegts'
  url: string
  durationSecs?: number | null
  heartbeatUrl?: string | null
  stopUrl?: string | null
  mime?: string
  subtitle?: { url: string; language: string | null; forced: boolean } | null
}

export type CastItem =
  | { source?: 'media'; kind: 'movie' | 'episode' | 'video' | 'track'; id: number | string }
  | { source: 'iptv'; kind: 'live' | 'vod' | 'series'; id: number | string }

export type CastPrefs = {
  audioLanguage?: string
  subtitleLanguage?: string
  subtitles?: boolean
  maxBitrate?: number
}

export type CastMetadata = {
  title: string
  subtitle?: string
  /** Absolute image URL the Cast device can fetch without credentials. */
  imageUrl?: string
}

export type CastCustomData = {
  serverUrl: string
  grant: CastGrant
  item?: CastItem
  startSecs?: number
  prefs?: CastPrefs
}

export type CastTracks = {
  audio: Array<{ id: number; language: string | null; name: string | null }>
  text: Array<{ id: number; language: string | null; name: string | null }>
  activeAudio: number | null
  activeText: number[]
}

export type ReceiverMessage =
  | { type: 'caps'; caps: CastCaps }
  | ({ type: 'tracks' } & CastTracks)
  | { type: 'error'; code: string }
  | { type: 'session_lost' }
  | { type: 'edge'; secs: number | null }

/** What the receiver leaves in the media status it reports to senders. */
export type StatusCustomData = {
  item?: { source?: string; kind?: string; id?: string | number } | null
  delivery?: 'progressive' | 'hls'
  startSecs?: number
  durationSecs?: number | null
}

/** A cast that did not start. `code` is one of the receiver's error codes
 *  (README), `load_failed`, or `superseded` when a newer request replaced it. */
export class CastError extends Error {
  code: string
  constructor(code: string) {
    super(code)
    this.name = 'CastError'
    this.code = code
  }
}

// --- the slice of the Cast sender SDK this module touches -------------------

type MediaInfoLike = {
  contentId?: string
  contentType: string
  streamType?: string
  metadata?: unknown
  customData?: unknown
  duration?: number
}
type LoadRequestLike = { currentTime?: number; autoplay?: boolean; customData?: unknown }
export type MediaSessionLike = {
  playerState?: string
  idleReason?: string | null
  media?: { customData?: StatusCustomData | null; metadata?: { title?: string } | null; duration?: number | null } | null
  addUpdateListener(listener: (alive: boolean) => void): void
  removeUpdateListener?(listener: (alive: boolean) => void): void
  editTracksInfo(request: unknown, ok: () => void, err: (e: unknown) => void): void
}
export type CastSessionLike = {
  loadMedia(request: LoadRequestLike): Promise<unknown>
  sendMessage(namespace: string, message: unknown): Promise<unknown>
  addMessageListener(namespace: string, listener: (namespace: string, message: string) => void): void
  removeMessageListener(namespace: string, listener: (namespace: string, message: string) => void): void
  getMediaSession?(): MediaSessionLike | null
  getCastDevice?(): { friendlyName?: string } | null
}
export type CastContextLike = {
  setOptions(options: { receiverApplicationId: string; autoJoinPolicy: string; resumeSavedSession?: boolean }): void
  getCurrentSession(): CastSessionLike | null
  requestSession(): Promise<unknown>
  endCurrentSession(stopCasting: boolean): void
  getCastState(): string
  addEventListener(type: string, listener: (event: { castState?: string; sessionState?: string }) => void): void
}
/** cast.framework.RemotePlayer: the media status as the SDK keeps it. */
export type RemotePlayerLike = {
  isConnected: boolean
  isMediaLoaded: boolean
  isPaused: boolean
  isMuted: boolean
  canControlVolume: boolean
  volumeLevel: number
  currentTime: number
  playerState: string | null
}
export type RemotePlayerControllerLike = {
  addEventListener(type: string, listener: () => void): void
  playOrPause(): void
  seek(): void
  setVolumeLevel(): void
  muteOrUnmute(): void
  stop(): void
}
type CastFrameworkLike = {
  CastContext: { getInstance(): CastContextLike }
  RemotePlayer: new () => RemotePlayerLike
  RemotePlayerController: new (player: RemotePlayerLike) => RemotePlayerControllerLike
  RemotePlayerEventType: { ANY_CHANGE: string }
  CastContextEventType: { CAST_STATE_CHANGED: string; SESSION_STATE_CHANGED: string }
}
type ChromeCastLike = {
  AutoJoinPolicy: { ORIGIN_SCOPED: string }
  media: {
    MediaInfo: new (contentId: string, contentType: string) => MediaInfoLike
    LoadRequest: new (mediaInfo: MediaInfoLike) => LoadRequestLike
    GenericMediaMetadata: new () => { title?: string; subtitle?: string; images?: Array<{ url: string }> }
    EditTracksInfoRequest: new (activeTrackIds: number[]) => unknown
    StreamType: { BUFFERED: string; LIVE: string }
  }
}
type CastGlobals = {
  chrome?: { cast?: ChromeCastLike }
  cast?: { framework?: CastFrameworkLike }
  __onGCastApiAvailable?: (available: boolean) => void
}

function globals(): CastGlobals {
  return globalThis as unknown as CastGlobals
}

export function castSdk(): { chromeCast: ChromeCastLike; framework: CastFrameworkLike; context: CastContextLike } {
  const g = globals()
  const chromeCast = g.chrome?.cast
  const framework = g.cast?.framework
  if (!chromeCast || !framework) throw new Error('Cast SDK is not loaded')
  return { chromeCast, framework, context: framework.CastContext.getInstance() }
}

// --- SDK bootstrap ----------------------------------------------------------

let sdkPromise: Promise<boolean> | null = null

/** Inject Google's sender SDK once. Resolves false where Cast does not exist
 *  (anything but Chromium-based browsers), true once the framework is ready. */
export function loadCastSdk(doc: Document = document): Promise<boolean> {
  if (sdkPromise) return sdkPromise
  sdkPromise = new Promise<boolean>((resolve) => {
    const g = globals()
    if (g.cast?.framework && g.chrome?.cast) {
      resolve(true)
      return
    }
    g.__onGCastApiAvailable = (available) => resolve(available)
    const script = doc.createElement('script')
    script.src = CAST_SENDER_SDK_URL
    script.async = true
    script.onerror = () => {
      // Offline or blocked now is not for ever: the next player asks again.
      sdkPromise = null
      script.remove()
      resolve(false)
    }
    doc.head.appendChild(script)
  })
  return sdkPromise
}

/** For tests. */
export function resetCastSdkForTests(): void {
  sdkPromise = null
}

/** Register the custom receiver. `receiverApplicationId` is the id Google
 *  issues when the receiver URL is registered in the Cast Developer Console;
 *  pass it from configuration (VITE_CAST_APP_ID), never hard-code it. */
export function initCast(receiverApplicationId: string): void {
  if (!/^[0-9A-F]{8}$/.test(receiverApplicationId)) {
    throw new Error('Cast application id must be 8 hex characters (Cast Developer Console)')
  }
  const { chromeCast, context } = castSdk()
  context.setOptions({
    receiverApplicationId,
    // A reload, or another tab of this site, finds the running session again.
    autoJoinPolicy: chromeCast.AutoJoinPolicy.ORIGIN_SCOPED,
    resumeSavedSession: true,
  })
}

// --- pure builders ----------------------------------------------------------

/** The receiver's part of a grant, and nothing else: an IPTV grant's
 *  sessionId, for one, spells out the member's id. */
export function grantForReceiver(grant: CastGrant): CastGrant {
  if (grant.delivery === 'mpegts') {
    throw new Error('raw MPEG-TS cannot be cast; request the HLS remux grant instead')
  }
  const { delivery, url, durationSecs, heartbeatUrl, stopUrl, mime, subtitle } = grant
  return {
    delivery,
    url,
    durationSecs: durationSecs ?? null,
    heartbeatUrl: heartbeatUrl ?? null,
    stopUrl: stopUrl ?? null,
    ...(mime ? { mime } : {}),
    subtitle: subtitle ? { url: subtitle.url, language: subtitle.language, forced: subtitle.forced } : null,
  }
}

/** customData for a LOAD. Throws on the combinations the receiver refuses. */
export function buildCustomData(input: CastCustomData): CastCustomData {
  const serverUrl = input.serverUrl.replace(/\/+$/, '')
  if (!/^https?:\/\/[^/\s]+/.test(serverUrl)) throw new Error('serverUrl must be an absolute http(s) URL')
  if (!input.grant) throw new Error('castTitle needs a grant')
  const out: CastCustomData = { serverUrl, grant: grantForReceiver(input.grant) }
  if (input.item) out.item = input.item
  if (input.startSecs && input.startSecs > 0) out.startSecs = Math.floor(input.startSecs)
  if (input.prefs) out.prefs = input.prefs
  return out
}

/** The content id shown in media status. Deliberately NOT the stream URL:
 *  status is broadcast to every sender connected to the device, and the URL
 *  carries the stream token. */
export function contentIdFor(data: CastCustomData): string {
  if (data.item) return `emerald:${data.item.source ?? 'media'}:${data.item.kind}:${data.item.id}`
  return 'emerald:grant'
}

/** Absolute title progress from a Cast media status sample. An HLS session's
 *  timeline starts at the resume offset (the transcoder seeks server-side),
 *  so the offset is added back; a progressive file reports real time. */
export function progressFromStatus(args: {
  delivery: 'progressive' | 'hls'
  startSecs?: number
  currentTime: number
  grantDurationSecs: number | null
  mediaDurationSecs?: number | null
}): { positionSecs: number; durationSecs: number | null; completed: boolean } {
  const hls = args.delivery === 'hls'
  const positionSecs = (hls ? (args.startSecs ?? 0) : 0) + (Number.isFinite(args.currentTime) ? args.currentTime : 0)
  const dur = hls ? args.grantDurationSecs : (args.mediaDurationSecs ?? args.grantDurationSecs)
  const known = dur != null && Number.isFinite(dur) && dur > 0
  const completed = known && (positionSecs >= dur - Math.min(30, dur * 0.1) || positionSecs / dur >= 0.95)
  return { positionSecs, durationSecs: known ? dur : null, completed }
}

// --- session helpers --------------------------------------------------------

function parseMessage(raw: string): ReceiverMessage | null {
  try {
    const msg = JSON.parse(raw) as ReceiverMessage
    return msg && typeof msg === 'object' && typeof msg.type === 'string' ? msg : null
  } catch {
    return null
  }
}

/** Subscribe to receiver messages (tracks, errors, a reaped session).
 *  Returns the unsubscribe function. */
export function onReceiverMessage(session: CastSessionLike, handler: (msg: ReceiverMessage) => void): () => void {
  const listener = (_ns: string, raw: string) => {
    const msg = parseMessage(raw)
    if (msg) handler(msg)
  }
  session.addMessageListener(CAST_NAMESPACE, listener)
  return () => session.removeMessageListener(CAST_NAMESPACE, listener)
}

/** Ask the receiver one question; null when it does not answer in time. */
function ask<T extends ReceiverMessage['type']>(
  session: CastSessionLike,
  question: 'caps?' | 'edge?',
  answer: T,
  timeoutMs: number,
): Promise<Extract<ReceiverMessage, { type: T }> | null> {
  return new Promise((resolve) => {
    let settled = false
    const finish = (msg: Extract<ReceiverMessage, { type: T }> | null) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      off()
      resolve(msg)
    }
    const off = onReceiverMessage(session, (msg) => {
      if (msg.type === answer) finish(msg as Extract<ReceiverMessage, { type: T }>)
    })
    const timer = setTimeout(() => finish(null), timeoutMs)
    session.sendMessage(CAST_NAMESPACE, { type: question }).catch(() => finish(null))
  })
}

/** Ask the connected receiver what it can decode. Falls back to the
 *  conservative profile after `timeoutMs`. */
export async function requestReceiverCaps(session: CastSessionLike, timeoutMs = 2000): Promise<CastCaps> {
  return (await ask(session, 'caps?', 'caps', timeoutMs))?.caps ?? CAST_FALLBACK_CAPS
}

/** How much of the running HLS session the transcoder has produced, in
 *  seconds of that session's timeline. Null when unknown. */
export async function requestProducedEdge(session: CastSessionLike, timeoutMs = 2000): Promise<number | null> {
  return (await ask(session, 'edge?', 'edge', timeoutMs))?.secs ?? null
}

/** Have the receiver send its `tracks` message (to whoever listens). */
export function requestTracks(session: CastSessionLike): void {
  session.sendMessage(CAST_NAMESPACE, { type: 'tracks?' }).catch(() => undefined)
}

export type CastTitleOptions = {
  serverUrl: string
  item: CastItem
  metadata: CastMetadata
  startSecs?: number
  prefs?: CastPrefs
  /** Mint the grant for the receiver's capabilities, e.g.
   *  `(caps, start) => mediaApi.playback(kind, id, caps, start)`. */
  mintGrant: (caps: CastCaps, startSecs?: number) => Promise<CastGrant>
  /** Live TV: no seeking, no duration. */
  live?: boolean
  /** Free a grant that was minted but never reached the device. */
  release?: (grant: CastGrant) => void
  /** True once a newer request replaced this one. */
  superseded?: () => boolean
}

/** Load a title on the connected Cast device (grant mode). */
export async function castTitle(opts: CastTitleOptions): Promise<{ grant: CastGrant; customData: CastCustomData }> {
  const { chromeCast, context } = castSdk()
  const session = context.getCurrentSession()
  if (!session) throw new CastError('no_session')
  const caps = await requestReceiverCaps(session)
  if (opts.superseded?.()) throw new CastError('superseded')
  const grant = await opts.mintGrant(caps, opts.startSecs)
  const giveUp = (code: string): never => {
    opts.release?.(grant)
    throw new CastError(code)
  }
  if (opts.superseded?.()) giveUp('superseded')
  const customData = buildCustomData({
    serverUrl: opts.serverUrl,
    grant,
    item: opts.item,
    startSecs: opts.startSecs,
    prefs: opts.prefs,
  })
  const contentType = grant.delivery === 'hls' ? 'application/x-mpegurl' : (grant.mime ?? 'video/mp4')
  const mediaInfo = new chromeCast.media.MediaInfo(contentIdFor(customData), contentType)
  mediaInfo.streamType = opts.live ? chromeCast.media.StreamType.LIVE : chromeCast.media.StreamType.BUFFERED
  const metadata = new chromeCast.media.GenericMediaMetadata()
  metadata.title = opts.metadata.title
  if (opts.metadata.subtitle) metadata.subtitle = opts.metadata.subtitle
  if (opts.metadata.imageUrl) metadata.images = [{ url: opts.metadata.imageUrl }]
  mediaInfo.metadata = metadata
  mediaInfo.customData = customData
  const request = new chromeCast.media.LoadRequest(mediaInfo)
  request.autoplay = true
  // The receiver names its reason on the custom namespace just before the SDK
  // reports a bare "load failed".
  let reason = 'load_failed'
  const off = onReceiverMessage(session, (msg) => {
    if (msg.type === 'error') reason = msg.code
  })
  try {
    // Resolves with an error code in some SDK versions, rejects in others.
    if (await session.loadMedia(request)) giveUp(reason)
  } catch (e) {
    if (e instanceof CastError) throw e
    giveUp(reason)
  } finally {
    off()
  }
  return { grant, customData }
}

/** Switch audio / subtitle tracks: the ids come from the receiver's `tracks`
 *  message. One audio id at most; any number of text ids (usually 0 or 1). */
export function setActiveTracks(trackIds: number[]): Promise<void> {
  const { chromeCast, context } = castSdk()
  const media = context.getCurrentSession()?.getMediaSession?.()
  if (!media) return Promise.reject(new Error('nothing is playing on the Cast device'))
  return new Promise<void>((resolve, reject) => {
    media.editTracksInfo(new chromeCast.media.EditTracksInfoRequest(trackIds), resolve, reject)
  })
}
