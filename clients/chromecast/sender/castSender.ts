// Web sender for The Emerald Exchange Cast receiver.
//
// Self-contained on purpose: no imports from src/, so it can be dropped into
// the web client (or copied to src/lib/cast/) without touching anything else.
// The integration points are spelled out in ../README.md ("Web sender hook").
//
// Flow, grant mode (what the cookie-authenticated web client uses):
//   1. loadCastSdk() + initCast(receiverApplicationId)
//   2. the user picks a device (<google-cast-launcher> or requestSession())
//   3. castTitle(): ask the receiver what it can decode, mint a playback
//      grant for THOSE capabilities with the page's own session, and LOAD it.
//      Only the grant's token-bound URLs travel to the device.
//   4. reportProgress(): the receiver has no session to save watch progress
//      with in this mode, so the sender does it from media status updates.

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
  sessionId?: string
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
  grant?: CastGrant
  /** Bearer mode only: a device token. Prefer grant mode from a browser. */
  bearer?: string
  attachBearerToSegments?: boolean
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

// --- the slice of the Cast sender SDK this module touches -------------------

type MediaInfoLike = {
  contentType: string
  streamType?: string
  metadata?: unknown
  customData?: unknown
  duration?: number
}
type LoadRequestLike = { currentTime?: number; autoplay?: boolean; customData?: unknown }
type CastSessionLike = {
  loadMedia(request: LoadRequestLike): Promise<unknown>
  sendMessage(namespace: string, message: unknown): Promise<unknown>
  addMessageListener(namespace: string, listener: (namespace: string, message: string) => void): void
  removeMessageListener(namespace: string, listener: (namespace: string, message: string) => void): void
  getMediaSession?(): { editTracksInfo(request: unknown, ok: () => void, err: (e: unknown) => void): void } | null
}
type CastContextLike = {
  setOptions(options: { receiverApplicationId: string; autoJoinPolicy: string }): void
  getCurrentSession(): CastSessionLike | null
  requestSession(): Promise<unknown>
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
  cast?: { framework?: { CastContext: { getInstance(): CastContextLike } } }
  __onGCastApiAvailable?: (available: boolean) => void
}

function globals(): CastGlobals {
  return globalThis as unknown as CastGlobals
}

function sdk(): { chromeCast: ChromeCastLike; context: CastContextLike } {
  const g = globals()
  const chromeCast = g.chrome?.cast
  const framework = g.cast?.framework
  if (!chromeCast || !framework) throw new Error('Cast SDK is not loaded')
  return { chromeCast, context: framework.CastContext.getInstance() }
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
    script.onerror = () => resolve(false)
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
  const { chromeCast, context } = sdk()
  context.setOptions({ receiverApplicationId, autoJoinPolicy: chromeCast.AutoJoinPolicy.ORIGIN_SCOPED })
}

// --- pure builders ----------------------------------------------------------

/** customData for a LOAD. Throws on the combinations the receiver refuses. */
export function buildCustomData(input: CastCustomData): CastCustomData {
  const serverUrl = input.serverUrl.replace(/\/+$/, '')
  if (!/^https?:\/\/[^/\s]+/.test(serverUrl)) throw new Error('serverUrl must be an absolute http(s) URL')
  if (!input.grant && !(input.bearer && input.item)) {
    throw new Error('castTitle needs a grant, or a bearer plus an item')
  }
  if (input.grant?.delivery === 'mpegts') {
    throw new Error('raw MPEG-TS cannot be cast; request the HLS remux grant instead')
  }
  const out: CastCustomData = { serverUrl }
  if (input.grant) out.grant = input.grant
  if (input.bearer) out.bearer = input.bearer
  if (input.bearer && input.attachBearerToSegments) out.attachBearerToSegments = true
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

/** Ask the connected receiver what it can decode. Falls back to the
 *  conservative profile after `timeoutMs`. */
export function requestReceiverCaps(session: CastSessionLike, timeoutMs = 2000): Promise<CastCaps> {
  return new Promise<CastCaps>((resolve) => {
    let settled = false
    const finish = (caps: CastCaps) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      off()
      resolve(caps)
    }
    const off = onReceiverMessage(session, (msg) => {
      if (msg.type === 'caps') finish(msg.caps)
    })
    const timer = setTimeout(() => finish(CAST_FALLBACK_CAPS), timeoutMs)
    session.sendMessage(CAST_NAMESPACE, { type: 'caps?' }).catch(() => finish(CAST_FALLBACK_CAPS))
  })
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
}

/** Load a title on the connected Cast device (grant mode). */
export async function castTitle(opts: CastTitleOptions): Promise<{ grant: CastGrant; customData: CastCustomData }> {
  const { chromeCast, context } = sdk()
  const session = context.getCurrentSession()
  if (!session) throw new Error('no Cast session: call requestSession() first')
  const caps = await requestReceiverCaps(session)
  const grant = await opts.mintGrant(caps, opts.startSecs)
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
  await session.loadMedia(request)
  return { grant, customData }
}

/** Switch audio / subtitle tracks: the ids come from the receiver's `tracks`
 *  message. One audio id at most; any number of text ids (usually 0 or 1). */
export function setActiveTracks(trackIds: number[]): Promise<void> {
  const { chromeCast, context } = sdk()
  const media = context.getCurrentSession()?.getMediaSession?.()
  if (!media) return Promise.reject(new Error('nothing is playing on the Cast device'))
  return new Promise<void>((resolve, reject) => {
    media.editTracksInfo(new chromeCast.media.EditTracksInfoRequest(trackIds), resolve, reject)
  })
}
