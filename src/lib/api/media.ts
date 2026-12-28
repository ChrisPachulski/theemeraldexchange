// Thin fetch client for the authed media-core proxy mounted at
// /api/media (server/routes/media.ts). Mirrors radarr.ts: credentialed
// fetch + throwApiError on non-ok. media-core serializes serde
// snake_case with no rename, so we normalize to camelCase at this
// boundary and the rest of src stays camelCase-consistent.

import { throwApiError, ApiError } from './errors'
import { apiUrl } from './base'
import type { WatchCursor } from '../watchOrder'
import { mediaImage } from './images'
import { withTimeout, type RequestOpts } from './timeout'
import { notifySessionExpiredResponse } from '../sessionExpiry'
import { getPlaybackPrefs } from '../playbackPrefs'
import type { ContentMarks, FilterCategory } from '../familyFilters'
import type { FilmReview, MarkPatch, NewMark, ReviewFilms, ReviewKind, ReviewMark } from '../contentReview'

const BASE = '/api/media'

async function get<T>(
  path: string,
  params?: Record<string, string | number | boolean>,
  opts?: RequestOpts,
): Promise<T> {
  const { signal, timeout } = withTimeout(opts)
  let res: Response
  try {
    res = await fetch(apiUrl(`${BASE}${path}`, params), {
      credentials: 'include',
      signal,
    })
  } catch (err) {
    // Hard timeout -> readable error; caller cancel re-throws as cancellation.
    if (timeout.aborted) throw new ApiError(0, `Media ${path} timed out`)
    throw err
  }
  if (!res.ok) await throwApiError(res, `Media ${path}`)
  return res.json() as Promise<T>
}

async function post<T, B>(path: string, body: B, opts?: RequestOpts): Promise<T> {
  return send('POST', path, body, opts)
}

async function send<T, B>(method: 'POST' | 'PUT' | 'DELETE', path: string, body?: B, opts?: RequestOpts): Promise<T> {
  const { signal, timeout } = withTimeout(opts)
  let res: Response
  try {
    res = await fetch(apiUrl(`${BASE}${path}`), {
      method,
      ...(body === undefined ? {} : { headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }),
      credentials: 'include',
      signal,
    })
  } catch (err) {
    if (timeout.aborted) throw new ApiError(0, `Media ${path} timed out`)
    throw err
  }
  if (!res.ok) await throwApiError(res, `Media ${path}`)
  return res.json() as Promise<T>
}

// ── Raw row shapes (snake_case, exactly as media-core emits) ──────────

type RawMovieRow = {
  id: number
  tmdb_id: number | null
  imdb_id: string | null
  title: string
  year: number | null
  added_at: string
  file_id: number
  overview?: string | null
  poster_path?: string | null
  poster_blurhash?: string | null
  content_rating?: string | null
}

type RawShowRow = {
  id: number
  tmdb_id: number | null
  tvdb_id: number | null
  title: string
  year: number | null
  added_at: string
  imdb_id?: string | null
  overview?: string | null
  poster_path?: string | null
  poster_blurhash?: string | null
  content_rating?: string | null
}

/** Scanned file facts, independent of the negotiated playback stream. */
export type EpisodeFileInfo = {
  duration_secs: number | null
  video_height: number | null
  video_codec: string | null
  hdr_format: string | null
  audio: Array<{ language: string | null; codec: string | null; channels: number | null }>
  subtitles: Array<{ language: string | null; codec: string | null; forced: boolean }>
}

type RawEpisodeRow = {
  file_info?: EpisodeFileInfo
  id: number
  show_id: number
  season: number
  episode: number
  title: string | null
  air_date: string | null
  file_id: number
}

type RawYoutubeVideo = {
  id: number
  channel: string
  title: string
  upload_date: string | null
  duration_secs: number | null
  /** media-core emits this one key camelCase, root-relative. */
  thumbUrl: string | null
}

type RawMusicArtist = { id: number; name: string; album_count: number }

type RawMusicAlbum = {
  id: number
  artist_name: string
  title: string
  year: number | null
  track_count: number
  art_url: string | null
  art_blurhash?: string | null
}

type RawMusicTrack = {
  id: number
  title: string
  track_no: number | null
  duration_secs: number | null
}

// Some list routes carry `total`; the show-scoped /shows/{id}/episodes
// and /watch do NOT. Type it optional and default to items.length.
type RawListResponse<T> = { items: T[]; total?: number }

// ── Normalized (camelCase) types the SPA consumes ────────────────────

export type MediaMovie = {
  id: number
  tmdbId: number | null
  imdbId: string | null
  title: string
  year: number | null
  addedAt: string
  fileId: number
  overview: string | null
  posterPath: string | null
  /** Blurhash of the poster, null until media-core has described it. */
  posterBlurhash: string | null
  /** MPAA / TV certification from TMDB; null when unrated. */
  contentRating: string | null
}

export type MediaShow = {
  id: number
  tmdbId: number | null
  tvdbId: number | null
  title: string
  year: number | null
  addedAt: string
  imdbId: string | null
  overview: string | null
  posterPath: string | null
  /** Blurhash of the poster, null until media-core has described it. */
  posterBlurhash: string | null
  /** MPAA / TV certification from TMDB; null when unrated. */
  contentRating: string | null
}

export type MediaEpisode = {
  fileInfo?: EpisodeFileInfo
  id: number
  showId: number
  season: number
  episode: number
  title: string | null
  airDate: string | null
  fileId: number
}

/** `unreadable`: files and folders the server may not read, as a closed NAS share. */
export type ScanStatus = { scanning: boolean; unreadable: number; unreadableSample: string | null }

export type MediaListResponse<T> = { items: T[]; total: number }

/** A YouTube-library video (ytdl-sub channel folders). `thumbUrl` is already
 *  absolute (API origin), or null when the scan found no thumbnail. */
export type YoutubeVideo = {
  id: number
  channel: string
  title: string
  /** `YYYY-MM-DD`, when known. */
  uploadDate: string | null
  durationSecs: number | null
  thumbUrl: string | null
}

export type MusicArtist = { id: number; name: string; albumCount: number }

export type MusicAlbum = {
  id: number
  artistName: string
  title: string
  year: number | null
  trackCount: number
  /** Absolute album-art URL (sized for a list row), or null when the scan found no art. */
  artUrl: string | null
  artBlurhash: string | null
}

export type MusicTrack = {
  id: number
  title: string
  trackNo: number | null
  durationSecs: number | null
}

export type ScanStarted = { status: 'started'; jobId?: string | number }
export type ScanRunning = { status: 'running' }
export type ScanResponse = ScanStarted | ScanRunning

// ── Playback ─────────────────────────────────────────────────────────

/** Media kinds the playback grant accepts (server/routes/media.ts): 'video' is
 *  a YouTube-library video, 'track' a music track (always direct-play). */
export type PlayableKind = 'movie' | 'episode' | 'video' | 'track'
export type PictureSubtitleKind = 'movie' | 'episode' | 'video'

/** Capabilities advertised to the grant. snake_case to match the backend body
 *  (which forwards them to media-core's ClientCaps). */
export type PlaybackCaps = {
  containers: string[]
  video_codecs: string[]
  max_height?: number
  hdr: boolean
  /** Audio codecs this client can decode (backend default: ['aac']). */
  audio_codecs?: string[]
  /** Max AAC channels the MSE path can append (backend default: 2 — Chrome
   *  and Firefox reject a >2-channel AAC SourceBuffer append). */
  aac_max_channels?: number
  /** This client's HLS player can play HEVC carried in fMP4 segments, so the
   *  transcoder may copy-remux HEVC instead of re-encoding it. */
  hls_fmp4_hevc?: boolean
  /** This client hardware-decodes AV1 carried in fMP4 HLS segments. Only read
   *  by the transcoder's opt-in AV1 re-encode; sent only when true. */
  hls_fmp4_av1?: boolean
  /** The HLS path is hls.js, which switches alternate-audio renditions: the
   *  transcoder segments a title's extra audio tracks and the grant points at
   *  a master listing them, filling the player's Audio menu. */
  alt_audio?: boolean
}

/** True requests buffering. Only an explicit repair also asks for new encoded bytes. */
export type ForceHls = boolean | 'reencode'

type PlaybackRequest = PlaybackCaps & {
  ordered_progress?: boolean
  /** Optional resume offset. The backend forwards this to the HLS transcoder. */
  start_secs?: number
  /** Demand buffered (HLS) delivery even for a direct-play-eligible file.
   *  The transcoder resolves these to a lossless copy-remux session; sent by
   *  the player's stall-escalation path. */
  force_hls?: boolean
  /** A viewer requested conversion after the original video failed to decode. */
  force_reencode?: boolean
  /** The viewer's Quality cap (bits/s); omitted for Original. */
  max_bitrate?: number
}

/** What the backend hands back: a tokenised URL the <video>/hls.js player can
 *  load cross-origin, plus playback metadata. Mirrors the IPTV StreamGrant
 *  ({ delivery, url }) so the shared IptvPlayer consumes it directly. */
/** A pre-extracted sidecar subtitle for the HLS (transcode) path: a complete
 *  WebVTT served alongside the session and loaded as a `<track>`. Present only
 *  when the title carried a text subtitle. */
export type PlaybackSubtitle = {
  /** Absolute, token-bearing `.vtt` URL (same stream token as the segments). */
  url: string
  /** ISO language tag for `<track srclang>`, when known. */
  language: string | null
  /** Whether this is a forced/narrative track (shown by default). */
  forced: boolean
}

/** Where a subtitle track came from. */
export type SubtitleTrackSource = 'embedded' | 'external' | 'ocr' | 'generated'

/** One of a title's subtitle tracks: a complete WebVTT file. A grant lists
 *  every track that is ready when it is issued (`PlaybackGrant.subtitles`);
 *  tracks still being extracted on a first play turn up at
 *  `PlaybackGrant.subtitlesUrl`. */
export type PlaybackSubtitleTrack = {
  /** Stable id of the track within the title (`emb-2`, `ext-0`, `ocr-4`, `gen-1`). */
  key: string
  /** Absolute, token-bearing `.vtt` URL. */
  url: string
  /** Language tag as the file reports it (`eng`, `spa`), when known. */
  language: string | null
  /** The track's own label (`SDH`, `Signs & Songs`), when it has one. */
  title: string | null
  /** A forced/narrative track (foreign-dialogue lines only). */
  forced: boolean
  /** Written for the hearing impaired (carries sound descriptions). */
  sdh: boolean
  source: SubtitleTrackSource
  /** The cue times were corrected against the title's audio. */
  shifted: boolean
}

export type PlaybackGrant = {
  delivery: 'progressive' | 'hls'
  /** Only true when the server confirmed it copied the video into HLS. */
  videoCopied?: boolean
  watchEpoch?: number
  pictureSubtitleCount?: number
  forcedPictureSubtitleLanguages?: Array<string | null>
  /** Absolute, token-bearing stream/manifest URL. */
  url: string
  durationSecs: number | null
  /** Present only for the HLS (transcode) path — POST it to keep the session
   *  alive (the transcoder reaps idle sessions). */
  heartbeatUrl?: string | null
  /** Present only for the HLS (transcode) path — POST it on player close to
   *  free the transcoder's concurrency slot immediately (don't wait for the
   *  30s idle reaper). */
  stopUrl?: string | null
  sessionId?: string
  /** Sidecar subtitle for the transcode path; `null` when the title has none. */
  subtitle?: PlaybackSubtitle | null
  /** Every subtitle track ready now, in the file's order; empty when there is
   *  none (or none yet). Always set on a grant from `mediaApi.playback`.
   *  `subtitle` above remains the single track older players read. */
  subtitles?: PlaybackSubtitleTrack[]
  /** Absolute, token-bearing URL answering `{ subtitles, pending }` with the
   *  current list: fetch it (see `mediaApi.subtitleTracks`) to pick up tracks
   *  extracted after the grant. `null` when the title can have none. */
  subtitlesUrl?: string | null
  /** HLS only: title time of the session's first frame. A resume starts at the
   *  segment or keyframe before the offset asked for, so this can be a little
   *  less than it. `null` when the server does not know. */
  startSecs?: number | null
  /** The session's trick-play (I-frames-only) playlist, which drives the
   *  scrubber's seek previews. Re-encode sessions only; null otherwise. */
  trickplayUrl?: string | null
}

/** An intro/credits/recap window (media-core markers, title-scoped). */
export type MediaMarker = { type: 'intro' | 'credits' | 'recap'; startSecs: number; endSecs: number }

/** The `_ms` edges are absent from a media-core that predates them. */
type RawMarkerRow = {
  marker_type: MediaMarker['type']
  start_secs: number
  end_secs: number
  start_ms?: number | null
  end_ms?: number | null
}

/** A viewer's report on the family filters at one point of a title:
 *  `missed` = something should have been cut here, `wrong_cut` = this cut
 *  should not have happened. */
export type ContentReport = {
  kind: PlayableKind
  id: number
  report: 'missed' | 'wrong_cut'
  positionMs: number
  category?: FilterCategory
}

type ContentReportBody = {
  media_kind: PlayableKind
  media_id: number
  kind: 'missed' | 'wrong_cut'
  position_ms: number
  category?: FilterCategory
}

/** A stored report as an admin reads it (GET /content-reports). */
export type ContentReportRow = {
  id: number
  kind: 'missed' | 'wrong_cut'
  position_ms: number
  category: FilterCategory | null
  created_at: string
}

/** A chapter embedded in the title's file (media-core reads it with ffprobe). */
export type MediaChapter = { title: string | null; startSecs: number; endSecs: number }

type RawChapterRow = { title: string | null; start_secs: number; end_secs: number }

/** A persisted watch-progress row (camelCase-normalised from media-core). */
export type WatchEntry = {
  showId?: number | null
  showTmdbId?: number | null
  movieTmdbId?: number | null
  mediaKind: PlayableKind
  mediaId: number
  positionSecs: number
  durationSecs: number | null
  watchedAt: string
  completed: boolean
  /** Display metadata media-core joins onto each row (null when the title is
   *  gone). For an episode `title` is the episode's own name; `showTitle`,
   *  `season` and `episode` are set only for episodes. `posterPath` is TMDB
   *  relative. */
  title: string | null
  showTitle: string | null
  posterPath: string | null
  posterBlurhash: string | null
  season: number | null
  episode: number | null
}

type RawWatchRow = {
  show_id?: number | null
  show_tmdb_id?: number | null
  movie_tmdb_id?: number | null
  media_kind: PlayableKind
  media_id: number
  position_secs: number
  duration_secs: number | null
  watched_at: string
  completed: number | boolean
  title?: string | null
  show_title?: string | null
  poster_path?: string | null
  poster_blurhash?: string | null
  season?: number | null
  episode?: number | null
}

/** Conservative fallback playback capabilities — the canonical web-safe
 *  profile (mp4 + h264 + SDR + stereo AAC) every browser plays. Used when the
 *  MediaCapabilities probe is unavailable (old browsers, node tests) or
 *  rejects. NOTE: deliberately NO screen-height gate — browsers downscale a
 *  4K source on a smaller display natively, and forcing those titles through
 *  the transcoder traded a perfect picture for a 1080p re-encode. */
export function browserCaps(): PlaybackCaps {
  return {
    containers: ['mp4'],
    video_codecs: ['h264'],
    max_height: 2160,
    hdr: false,
    audio_codecs: ['aac'],
    aac_max_channels: 2,
    hls_fmp4_hevc: false,
  }
}

// ── Real capability probing ──────────────────────────────────────────
//
// `navigator.mediaCapabilities.decodingInfo` is the only probe that is
// resolution-, bit-depth- and CHANNEL-aware. The legacy checks lie in exactly
// the ways that used to grey-box this app: `isTypeSupported('mp4a.40.2')`
// says yes while Chrome's MSE rejects the 6-channel AAC append, and codec
// strings say yes for HEVC on machines with no hardware decoder. Everything
// below resolves to the conservative `browserCaps()` baseline on any error,
// so a probe failure can only ever cost quality, never playback.

/** The HDR members of VideoConfiguration as literal unions (typed locally so
 *  both tsconfig DOM libs — one predates the fields, one ships them as enums —
 *  accept the same code). Browsers that don't know a member ignore it per
 *  WebIDL; unknown VALUES reject, which the catch maps to false. */
type ProbeTransferFunction = 'srgb' | 'hlg' | 'pq'
type ProbeHdrMetadataType = 'smpteSt2086' | 'smpteSt2094-10' | 'smpteSt2094-40'
type ProbeColorGamut = 'srgb' | 'p3' | 'rec2020'

type HdrVideoConfiguration = VideoConfiguration & {
  transferFunction?: ProbeTransferFunction
  hdrMetadataType?: ProbeHdrMetadataType
  colorGamut?: ProbeColorGamut
}

/** decodingInfo for a video config; false on rejection/absence. */
function probeVideo(
  contentType: string,
  opts: {
    type: 'media-source' | 'file'
    width?: number
    height?: number
    bitrate?: number
    transferFunction?: ProbeTransferFunction
    hdrMetadataType?: ProbeHdrMetadataType
    colorGamut?: ProbeColorGamut
  },
): Promise<boolean> {
  try {
    const video: HdrVideoConfiguration = {
      contentType,
      width: opts.width ?? 1920,
      height: opts.height ?? 1080,
      bitrate: opts.bitrate ?? 8_000_000,
      framerate: 30,
    }
    if (opts.transferFunction) video.transferFunction = opts.transferFunction
    if (opts.hdrMetadataType) video.hdrMetadataType = opts.hdrMetadataType
    if (opts.colorGamut) video.colorGamut = opts.colorGamut
    return navigator.mediaCapabilities
      .decodingInfo({ type: opts.type, video })
      .then((r) => r.supported)
      .catch(() => false)
  } catch {
    return Promise.resolve(false)
  }
}

/** decodingInfo for a 1080p media-source video config, keeping the
 *  `powerEfficient` answer: `supported` alone says a decoder exists, not that
 *  it is a hardware one. */
function probeVideoDecoder(contentType: string): Promise<{ supported: boolean; powerEfficient?: boolean }> {
  const none = { supported: false }
  try {
    return navigator.mediaCapabilities
      .decodingInfo({
        type: 'media-source',
        video: { contentType, width: 1920, height: 1080, bitrate: 8_000_000, framerate: 30 },
      })
      .then((r) => ({ supported: r.supported, powerEfficient: r.powerEfficient }))
      .catch(() => none)
  } catch {
    return Promise.resolve(none)
  }
}

/** `MediaSource.isTypeSupported` (or iOS Safari's ManagedMediaSource): the
 *  very check hls.js runs on a variant's CODECS before it will load it.
 *  `null` when the page has no MSE or the method is missing, i.e. the native
 *  HLS player will be used and this check does not apply. */
function mseTypeSupported(contentType: string): boolean | null {
  if (typeof window === 'undefined') return null
  const w = window as unknown as Record<string, { isTypeSupported?: (t: string) => boolean } | undefined>
  const mse = w.MediaSource ?? w.ManagedMediaSource
  if (typeof mse?.isTypeSupported !== 'function') return null
  try {
    return mse.isTypeSupported(contentType)
  } catch {
    return false
  }
}

/** The sample-entry forms the transcoder actually delivers in fMP4 HLS:
 *  `hvc1` for HEVC (copy and re-encode alike) and `av01` for AV1. */
const HLS_HEVC_TYPE = 'video/mp4; codecs="hvc1.1.6.L120.90"'
const HLS_AV1_TYPE = 'video/mp4; codecs="av01.0.08M.08"'

/** decodingInfo for an audio config; false on rejection/absence. */
function probeAudio(
  contentType: string,
  channels: number,
  type: 'media-source' | 'file',
): Promise<boolean> {
  try {
    return navigator.mediaCapabilities
      .decodingInfo({
        type,
        audio: {
          contentType,
          // The spec types `channels` as a DOMString.
          channels: String(channels),
          bitrate: 256_000,
          samplerate: 48_000,
        },
      })
      .then((r) => r.supported)
      .catch(() => false)
  } catch {
    return Promise.resolve(false)
  }
}

async function buildProbedCaps(): Promise<PlaybackCaps> {
  if (typeof navigator === 'undefined' || !navigator.mediaCapabilities?.decodingInfo) {
    return browserCaps()
  }
  // Canonical strings (Jellyfin-web/StaZhu): hev1.* = in-band parameter sets
  // (the MSE/hls.js form), hvc1.* = out-of-band (the progressive-mp4 form
  // Apple requires). HEVC is advertised only when BOTH Main and Main 10 pass
  // — the backend treats "hevc" as implying Main 10 (it is the normal HEVC
  // profile wherever HEVC is hardware-decoded at all).
  const [
    hevcMseDecoder,
    av1MseDecoder,
    hevcMse10,
    hevcFile10,
    av1File,
    hdr10,
    aac6,
    eac3Mse,
    eac3File,
    ac3Mse,
    ac3File,
  ] = await Promise.all([
    probeVideoDecoder('video/mp4; codecs="hev1.1.6.L120.90"'),
    probeVideoDecoder(HLS_AV1_TYPE),
    probeVideo('video/mp4; codecs="hev1.2.4.L153.B0"', {
      type: 'media-source',
      width: 3840,
      height: 2160,
      bitrate: 40_000_000,
    }),
    probeVideo('video/mp4; codecs="hvc1.2.4.L153.B0"', {
      type: 'file',
      width: 3840,
      height: 2160,
      bitrate: 40_000_000,
    }),
    probeVideo('video/mp4; codecs="av01.0.08M.08"', { type: 'file' }),
    // hdr=true means "send me the 10-bit PQ stream untouched; I decode the
    // metadata and tone-map for my own display" — NOT "I have an HDR panel".
    probeVideo('video/mp4; codecs="hvc1.2.4.L153.B0"', {
      type: 'file',
      width: 3840,
      height: 2160,
      bitrate: 40_000_000,
      transferFunction: 'pq',
      hdrMetadataType: 'smpteSt2086',
      colorGamut: 'rec2020',
    }),
    // The Chrome 6-channel-AAC liar-catcher: isTypeSupported says yes, the
    // actual SourceBuffer append fails. decodingInfo knows the truth.
    probeAudio('audio/mp4; codecs="mp4a.40.2"', 6, 'media-source'),
    probeAudio('audio/mp4; codecs="ec-3"', 6, 'media-source'),
    probeAudio('audio/mp4; codecs="ec-3"', 6, 'file'),
    probeAudio('audio/mp4; codecs="ac-3"', 6, 'media-source'),
    probeAudio('audio/mp4; codecs="ac-3"', 6, 'file'),
  ])

  const hevcMseMain = hevcMseDecoder.supported
  const hevc = hevcMseMain && hevcMse10 && hevcFile10
  // HEVC in fMP4 HLS (a copy-remux, or the transcoder's opt-in HEVC
  // re-encode) needs the MSE-side decode, since hls.js appends the segments
  // raw. Where hls.js will play the grant, the `hvc1` form the server sends
  // must also pass the isTypeSupported check hls.js applies to a variant.
  // A software (not power-efficient) decoder still counts: withholding the bit
  // would turn today's free HEVC copy into a re-encode on a capped transcoder.
  const hlsFmp4Hevc =
    hevcMseMain &&
    hevcMse10 &&
    mseTypeSupported(HLS_HEVC_TYPE) !== false
  // AV1 has a software decoder in nearly every browser, so "supported" means
  // little: advertise it only for a decoder positively reported as power
  // efficient (hardware), and only where hls.js/MSE accepts the type.
  const hlsFmp4Av1 =
    av1MseDecoder.supported &&
    av1MseDecoder.powerEfficient === true &&
    mseTypeSupported(HLS_AV1_TYPE) === true
  // audio_codecs drives BOTH direct play (progressive file) AND the
  // transcoder's copy-into-HLS decision, so a codec is advertised only when
  // both delivery paths can decode it (Safari/Edge yes; Chrome/Firefox no).
  const eac3 = eac3Mse && eac3File
  const ac3 = ac3Mse && ac3File
  return {
    // Never 'mkv': no browser progressive-plays matroska (the backend
    // hard-denies it too — defense in depth).
    containers: ['mp4'],
    video_codecs: ['h264', ...(hevc ? ['hevc'] : []), ...(av1File ? ['av1'] : [])],
    max_height: 2160,
    hdr: hdr10,
    audio_codecs: ['aac', ...(eac3 ? ['eac3'] : []), ...(ac3 ? ['ac3'] : [])],
    aac_max_channels: aac6 ? 6 : 2,
    hls_fmp4_hevc: hlsFmp4Hevc,
    // Sent only when true, so the grant of every other browser is unchanged.
    ...(hlsFmp4Av1 ? { hls_fmp4_av1: true } : {}),
    alt_audio: hlsJsPlayback(),
  }
}

/** hls.js (MSE) plays our HLS grants wherever MediaSource exists (see
 *  IptvPlayer's selectHlsEngine). Without it the browser's native HLS loads
 *  the URL, and that player must keep the plain playlist the transcoder
 *  tailors to it, so alternate audio is only requested with MSE. */
function hlsJsPlayback(): boolean {
  return typeof window !== 'undefined' && ('MediaSource' in window || 'ManagedMediaSource' in window)
}

let probedCapsPromise: Promise<PlaybackCaps> | null = null

/** The real, probed capabilities of this browser — resolved once per page
 *  load and cached (the probes are pure feature detection; nothing about
 *  them changes within a session). Falls back to `browserCaps()` on any
 *  failure, so callers can always await this safely. */
export function probedCaps(): Promise<PlaybackCaps> {
  probedCapsPromise ??= buildProbedCaps().catch(() => browserCaps())
  return probedCapsPromise
}

/** Test seam: reset the probe cache (vitest re-runs with fresh mocks). */
export function resetProbedCapsForTest(): void {
  probedCapsPromise = null
}

// ── Normalizers ──────────────────────────────────────────────────────

function normMovie(r: RawMovieRow): MediaMovie {
  return {
    id: r.id,
    tmdbId: r.tmdb_id ?? null,
    imdbId: r.imdb_id ?? null,
    title: r.title,
    year: r.year ?? null,
    addedAt: r.added_at,
    fileId: r.file_id,
    overview: r.overview ?? null,
    posterPath: r.poster_path ?? null,
    posterBlurhash: r.poster_blurhash ?? null,
    contentRating: r.content_rating ?? null,
  }
}

function normShow(r: RawShowRow): MediaShow {
  return {
    id: r.id,
    tmdbId: r.tmdb_id ?? null,
    tvdbId: r.tvdb_id ?? null,
    title: r.title,
    year: r.year ?? null,
    addedAt: r.added_at,
    imdbId: r.imdb_id ?? null,
    overview: r.overview ?? null,
    posterPath: r.poster_path ?? null,
    posterBlurhash: r.poster_blurhash ?? null,
    contentRating: r.content_rating ?? null,
  }
}

function normEpisode(r: RawEpisodeRow): MediaEpisode {
  return {
    ...(r.file_info ? { fileInfo: r.file_info } : {}),
    id: r.id,
    showId: r.show_id,
    season: r.season,
    episode: r.episode,
    title: r.title ?? null,
    airDate: r.air_date ?? null,
    fileId: r.file_id,
  }
}

// Thumbnails/art are root-relative and sit behind the session cookie: resolve
// them against the API origin so a plain <img> sends the (SameSite=None in
// prod) cookie to the right host.
function normYoutubeVideo(r: RawYoutubeVideo): YoutubeVideo {
  return {
    id: r.id,
    channel: r.channel,
    title: r.title,
    uploadDate: r.upload_date ?? null,
    durationSecs: r.duration_secs ?? null,
    thumbUrl: r.thumbUrl ? apiUrl(r.thumbUrl) : null,
  }
}

function normMusicArtist(r: RawMusicArtist): MusicArtist {
  return { id: r.id, name: r.name, albumCount: r.album_count }
}

// The music list's 48px art tile, crisp at 3x.
const ALBUM_ART_WIDTH = 185

function normMusicAlbum(r: RawMusicAlbum): MusicAlbum {
  return {
    id: r.id,
    artistName: r.artist_name,
    title: r.title,
    year: r.year ?? null,
    trackCount: r.track_count,
    artUrl: r.art_url ? mediaImage('album', r.id, ALBUM_ART_WIDTH) : null,
    artBlurhash: r.art_blurhash ?? null,
  }
}

function normMusicTrack(r: RawMusicTrack): MusicTrack {
  return {
    id: r.id,
    title: r.title,
    trackNo: r.track_no ?? null,
    durationSecs: r.duration_secs ?? null,
  }
}

function normList<R, T>(
  raw: RawListResponse<R>,
  map: (r: R) => T,
): MediaListResponse<T> {
  const items = (raw.items ?? []).map(map)
  // `total` is absent on the show-scoped episodes route — fall back to
  // the page length so callers never see undefined.
  return { items, total: raw.total ?? items.length }
}

type RawPlaybackGrant = {
  delivery: 'progressive' | 'hls'
  videoCopied?: boolean
  watchEpoch?: number
  pictureSubtitleCount?: number
  forcedPictureSubtitleLanguages?: unknown
  url: string
  durationSecs: number | null
  heartbeatUrl?: string | null
  stopUrl?: string | null
  sessionId?: string
  subtitle?: { url: string; language?: string | null; forced?: boolean } | null
  subtitles?: RawSubtitleTrack[] | null
  subtitlesUrl?: string | null
  startSecs?: number | null
  trickplayUrl?: string | null
}

type RawSubtitleTrack = {
  key?: string
  url?: string
  language?: string | null
  title?: string | null
  forced?: boolean
  sdh?: boolean
  source?: string
  shifted?: boolean
}

const SUBTITLE_SOURCES: readonly SubtitleTrackSource[] = ['embedded', 'external', 'ocr', 'generated']

/** The grant's (or list route's) tracks with absolute URLs. An entry without
 *  a key or URL is dropped; an unknown source reads as `embedded`, so a newer
 *  server cannot break an older client. The embedded ?t= token is preserved. */
export function absolutizeSubtitleTracks(
  tracks: RawSubtitleTrack[] | null | undefined,
): PlaybackSubtitleTrack[] {
  if (!Array.isArray(tracks)) return []
  const out: PlaybackSubtitleTrack[] = []
  for (const t of tracks) {
    if (!t || typeof t.key !== 'string' || !t.key || typeof t.url !== 'string' || !t.url) continue
    out.push({
      key: t.key,
      url: t.url.startsWith('/') ? apiUrl(t.url) : t.url,
      language: t.language ?? null,
      title: t.title ?? null,
      forced: t.forced === true,
      sdh: t.sdh === true,
      source: SUBTITLE_SOURCES.includes(t.source as SubtitleTrackSource)
        ? (t.source as SubtitleTrackSource)
        : 'embedded',
      shifted: t.shifted === true,
    })
  }
  return out
}

const MAX_FORCED_PICTURE_SUBTITLE_LANGUAGES = 32
const ISO_SUBTITLE_LANGUAGE = /^[a-z]{2,3}(?:-[a-z0-9]{2,8}){0,3}$/

function parseForcedPictureSubtitleLanguages(raw: unknown): Array<string | null> | undefined {
  if (!Array.isArray(raw)) return undefined
  const out: Array<string | null> = []
  const seen = new Set<string | null>()
  for (const entry of raw) {
    if (out.length >= MAX_FORCED_PICTURE_SUBTITLE_LANGUAGES) break
    let value: string | null
    if (entry === null) {
      value = null
    } else if (typeof entry === 'string') {
      const normalized = entry.trim().toLowerCase()
      if (
        !normalized ||
        normalized.length > 32 ||
        normalized === 'und' ||
        normalized.startsWith('und-') ||
        !ISO_SUBTITLE_LANGUAGE.test(normalized)
      ) {
        continue
      }
      value = normalized
    } else {
      continue
    }
    if (seen.has(value)) continue
    seen.add(value)
    out.push(value)
  }
  return out.length > 0 ? out : undefined
}

// The grant's url/heartbeatUrl are returned root-relative; resolve them through
// apiUrl so the <video>/hls.js element loads them from the API origin (which in
// prod is a different host than the SPA). The embedded ?t= token is preserved.
function absolutizeGrant(g: RawPlaybackGrant): PlaybackGrant {
  const forcedPictureSubtitleLanguages = parseForcedPictureSubtitleLanguages(
    g.forcedPictureSubtitleLanguages,
  )
  return {
    delivery: g.delivery,
    ...(g.delivery === 'hls' && g.videoCopied === true && { videoCopied: true }),
    ...(g.watchEpoch != null && Number.isSafeInteger(g.watchEpoch) && g.watchEpoch > 0 && { watchEpoch: g.watchEpoch }),
    ...(g.pictureSubtitleCount != null && Number.isSafeInteger(g.pictureSubtitleCount) && g.pictureSubtitleCount > 0
      && { pictureSubtitleCount: g.pictureSubtitleCount }),
    ...(forcedPictureSubtitleLanguages && { forcedPictureSubtitleLanguages }),
    url: g.url.startsWith('/') ? apiUrl(g.url) : g.url,
    durationSecs: g.durationSecs ?? null,
    heartbeatUrl: g.heartbeatUrl
      ? g.heartbeatUrl.startsWith('/')
        ? apiUrl(g.heartbeatUrl)
        : g.heartbeatUrl
      : null,
    stopUrl: g.stopUrl
      ? g.stopUrl.startsWith('/')
        ? apiUrl(g.stopUrl)
        : g.stopUrl
      : null,
    sessionId: g.sessionId,
    // The sidecar `.vtt` URL is root-relative like the manifest; resolve it
    // through apiUrl so the <track> loads from the API origin (cross-origin in
    // prod). The embedded ?t= stream token is preserved.
    subtitle:
      g.subtitle && g.subtitle.url
        ? {
            url: g.subtitle.url.startsWith('/') ? apiUrl(g.subtitle.url) : g.subtitle.url,
            language: g.subtitle.language ?? null,
            forced: g.subtitle.forced ?? false,
          }
        : null,
    subtitles: absolutizeSubtitleTracks(g.subtitles),
    subtitlesUrl: g.subtitlesUrl
      ? g.subtitlesUrl.startsWith('/')
        ? apiUrl(g.subtitlesUrl)
        : g.subtitlesUrl
      : null,
    startSecs: g.startSecs ?? null,
    trickplayUrl: g.trickplayUrl
      ? g.trickplayUrl.startsWith('/')
        ? apiUrl(g.trickplayUrl)
        : g.trickplayUrl
      : null,
  }
}

function normWatch(r: RawWatchRow): WatchEntry {
  return {
    showId: r.show_id,
    showTmdbId: r.show_tmdb_id,
    movieTmdbId: r.movie_tmdb_id,
    mediaKind: r.media_kind,
    mediaId: r.media_id,
    positionSecs: r.position_secs,
    durationSecs: r.duration_secs ?? null,
    watchedAt: r.watched_at,
    completed: Boolean(r.completed),
    title: r.title ?? null,
    showTitle: r.show_title ?? null,
    posterPath: r.poster_path ?? null,
    posterBlurhash: r.poster_blurhash ?? null,
    season: r.season ?? null,
    episode: r.episode ?? null,
  }
}

type WatchUpsertBody = {
  watch_epoch?: number
  watch_sequence?: number
  media_kind: PlayableKind
  media_id: number
  position_secs: number
  duration_secs?: number
  completed: boolean
}

export type WatchSaveEntry = {
  order?: WatchCursor
  kind: PlayableKind
  id: number
  positionSecs: number
  durationSecs?: number | null
  completed?: boolean
}

/** Shared body builder for saveWatch (in-session upsert) and flushWatch
 *  (keepalive unload flush) so the two can't drift. */
function watchUpsertBody(entry: WatchSaveEntry): WatchUpsertBody {
  return {
    ...(entry.order && { watch_epoch: entry.order.epoch, watch_sequence: entry.order.sequence }),
    media_kind: entry.kind,
    media_id: entry.id,
    position_secs: Math.max(0, Math.floor(entry.positionSecs)),
    ...(entry.durationSecs != null && Number.isFinite(entry.durationSecs)
      ? { duration_secs: Math.floor(entry.durationSecs) }
      : {}),
    completed: entry.completed ?? false,
  }
}

// media-core's list routes clamp `limit` to 1..=200 and default to 50 when
// it's omitted. The "Play Direct" tmdbId index needs EVERY local title, not
// the first page — calling /movies with no limit only ever indexed 50 titles,
// so the button silently vanished for the rest of a large library. Page
// through at the max page size and concatenate. The cap is a runaway guard
// (200 pages = 40k titles, far above any real homelab library).
const LIST_PAGE_SIZE = 200
const MAX_LIST_PAGES = 200

async function fetchAllPages<R, T>(
  path: string,
  map: (r: R) => T,
  req?: RequestOpts,
  params?: Record<string, string | number>,
): Promise<T[]> {
  const out: T[] = []
  for (let page = 0; page < MAX_LIST_PAGES; page++) {
    const raw = await get<RawListResponse<R>>(
      path,
      { ...params, limit: LIST_PAGE_SIZE, offset: page * LIST_PAGE_SIZE },
      req,
    )
    const items = (raw.items ?? []).map(map)
    out.push(...items)
    if (items.length < LIST_PAGE_SIZE) break
  }
  return out
}

type RawCollectionSummary = {
  id: number
  name: string
  item_count: number
  movie_count?: number
  show_count?: number
}

// ── Public API ───────────────────────────────────────────────────────

export const mediaApi = {
  movies: (q?: string, req?: RequestOpts) =>
    get<RawListResponse<RawMovieRow>>('/movies', q ? { q } : undefined, req).then(
      (raw) => normList(raw, normMovie),
    ),
  shows: (q?: string, req?: RequestOpts) =>
    get<RawListResponse<RawShowRow>>('/shows', q ? { q } : undefined, req).then(
      (raw) => normList(raw, normShow),
    ),
  /** Every local movie (paged past the 50/200 list cap) — for the
   *  tmdbId→id "Play Direct" index, which must cover the whole library. */
  allMovies: (req?: RequestOpts): Promise<MediaMovie[]> =>
    fetchAllPages<RawMovieRow, MediaMovie>('/movies', normMovie, req),
  /** Every local show (paged) — for the show "Watch episodes" index. */
  allShows: (req?: RequestOpts): Promise<MediaShow[]> =>
    fetchAllPages<RawShowRow, MediaShow>('/shows', normShow, req),
  collections: (req?: RequestOpts) =>
    get<{ items: RawCollectionSummary[] }>('/collections', undefined, req).then(({ items }) =>
      items.map(({ id, name, item_count, movie_count, show_count }) => ({
        id, name, itemCount: item_count, movieCount: movie_count, showCount: show_count,
      })),
    ),
  collection: (id: number, req?: RequestOpts) =>
    get<{ items: Array<{ media_kind: string; media_id: number }> }>(`/collections/${id}`, undefined, req).then(({ items }) =>
      items.map(({ media_kind, media_id }) => ({ mediaKind: media_kind, mediaId: media_id })),
    ),
  /** The library scan as an administrator sees it. */
  scanStatus: (req?: RequestOpts): Promise<ScanStatus> =>
    get<{ state: string; last_report?: { unreadable?: number; unreadable_sample?: string | null } | null }>(
      '/scan/status',
      undefined,
      req,
    ).then((raw) => ({
      scanning: raw.state === 'running',
      unreadable: raw.last_report?.unreadable ?? 0,
      unreadableSample: raw.last_report?.unreadable_sample ?? null,
    })),
  /** Scan the media folder now (administrators; otherwise it is hourly). */
  startScan: () => post<unknown, object>('/scan', {}),
  episodes: (showId: number, req?: RequestOpts) =>
    get<RawListResponse<RawEpisodeRow>>(`/shows/${showId}/episodes`, undefined, req).then(
      (raw) => normList(raw, normEpisode),
    ),
  /** Episodes by title or overview across every show (FTS, show order). */
  searchEpisodes: (q: string, limit: number, req?: RequestOpts) =>
    get<RawListResponse<RawEpisodeRow>>('/episodes', { q, limit }, req).then((raw) =>
      normList(raw, normEpisode),
    ),
  scan: () => post<ScanResponse, Record<string, never>>('/scan', {}),

  /** YouTube channel names, most recent upload first. */
  youtubeChannels: (req?: RequestOpts) =>
    get<{ items: { name: string }[] }>('/youtube/channels', undefined, req).then((r) =>
      (r.items ?? []).map((c) => c.name),
    ),
  /** Newest-first videos, optionally one channel's. */
  youtubeVideos: (channel: string | null, limit: number, req?: RequestOpts) =>
    get<RawListResponse<RawYoutubeVideo>>(
      '/youtube/videos',
      channel ? { channel, limit } : { limit },
      req,
    ).then((r) => (r.items ?? []).map(normYoutubeVideo)),

  /** Music browse (Artists -> Albums -> Tracks). Paged past the 200 list cap
   *  so the tab, which has no pager, always shows the whole level. */
  musicArtists: (req?: RequestOpts) =>
    fetchAllPages<RawMusicArtist, MusicArtist>('/music/artists', normMusicArtist, req),
  musicAlbums: (artistId: number, req?: RequestOpts) =>
    fetchAllPages<RawMusicAlbum, MusicAlbum>('/music/albums', normMusicAlbum, req, {
      artist_id: artistId,
    }),
  musicTracks: (albumId: number, req?: RequestOpts) =>
    fetchAllPages<RawMusicTrack, MusicTrack>('/music/tracks', normMusicTrack, req, {
      album_id: albumId,
    }),

  /** Request a playback grant. Returns a tokenised URL the player loads.
   *  With no explicit caps, the REAL probed capabilities of this browser are
   *  advertised (cached after the first call), so HEVC/HDR/E-AC-3 titles
   *  direct-play or copy-remux wherever the browser proved it can decode
   *  them instead of being blanket re-encoded. */
  playback: async (
    kind: PlayableKind,
    id: number,
    caps?: PlaybackCaps,
    startPositionSecs?: number,
    forceHls?: ForceHls,
  ) => {
    const body: PlaybackRequest = { ...(caps ?? (await probedCaps())) }
    if (kind === 'movie' || kind === 'episode' || kind === 'video') body.ordered_progress = true
    if (startPositionSecs != null && Number.isFinite(startPositionSecs) && startPositionSecs > 0) {
      body.start_secs = Math.floor(startPositionSecs)
    }
    if (forceHls) body.force_hls = true
    if (forceHls === 'reencode') body.force_reencode = true
    const { maxBitrate } = getPlaybackPrefs()
    if (maxBitrate > 0) body.max_bitrate = maxBitrate
    return post<RawPlaybackGrant, PlaybackRequest>(`/playback/${kind}/${id}`, body).then(absolutizeGrant)
  },

  /** Skip Intro / Recap / Credits windows for one title (empty when none set). */
  markers: (kind: PlayableKind, id: number, req?: RequestOpts): Promise<MediaMarker[]> =>
    get<{ items?: RawMarkerRow[] }>('/markers', { media_kind: kind, media_id: id }, req).then((r) =>
      (r.items ?? []).map((m) => ({
        type: m.marker_type,
        startSecs: m.start_ms != null ? m.start_ms / 1000 : m.start_secs,
        endSecs: m.end_ms != null ? m.end_ms / 1000 : m.end_secs,
      })),
    ),

  /** Family-filter marks for one title, ordered by start. `analysis: null`
   *  means the film has not been checked. Marks stay in the wire shape
   *  (snake_case ms): they feed buildCutPlan, shared with the other clients. */
  contentMarks: (kind: PlayableKind, id: number, req?: RequestOpts): Promise<ContentMarks> =>
    get<Partial<ContentMarks>>(`/content-marks/${kind}/${id}`, undefined, req).then((r) => ({
      analysis: r.analysis ?? null,
      items: r.items ?? [],
    })),

  /** "Missed one" / "Should not have cut" at the current position. */
  reportContent: (report: ContentReport, req?: RequestOpts) =>
    post<{ ok: boolean }, ContentReportBody>(
      '/content-reports',
      {
        media_kind: report.kind,
        media_id: report.id,
        kind: report.report,
        position_ms: Math.max(0, Math.round(report.positionMs)),
        ...(report.category ? { category: report.category } : {}),
      },
      req,
    ),

  /** Admin: every analyzed title, the ones still needing review first. */
  reviewFilms: (req?: RequestOpts): Promise<ReviewFilms> =>
    get<Partial<ReviewFilms>>('/content-marks/review', undefined, req).then((r) => ({
      auto: r.auto ?? [],
      films: r.films ?? [],
    })),

  /** Admin: every mark of one title with its status. */
  reviewFilm: (kind: ReviewKind, id: number, req?: RequestOpts): Promise<FilmReview> =>
    get<Partial<FilmReview>>(`/content-marks/review/${kind}/${id}`, undefined, req).then((r) => ({
      title: r.title ?? null,
      auto: r.auto ?? [],
      analysis: r.analysis ?? null,
      items: r.items ?? [],
    })),

  /** Admin: approve, reject or adjust one mark. */
  updateMark: (id: number, patch: MarkPatch, req?: RequestOpts) =>
    send<{ ok: boolean; mark: ReviewMark }, MarkPatch>('PUT', `/content-marks/${id}`, patch, req),

  /** Admin: remove one mark for good. */
  deleteMark: (id: number, req?: RequestOpts) =>
    send<{ ok: boolean }, undefined>('DELETE', `/content-marks/${id}`, undefined, req),

  /** Admin: "done with these categories". Rejects with 409 while one of their
   *  suggestions is waiting. */
  signOffCategories: (kind: ReviewKind, id: number, categories: FilterCategory[], req?: RequestOpts) =>
    post<{ ok: boolean; reviewed: string[] }, { media_kind: ReviewKind; media_id: number; categories: FilterCategory[] }>(
      '/content-marks/reviewed',
      { media_kind: kind, media_id: id, categories },
      req,
    ),

  /** Admin: place a mark by hand. It applies to everyone whose filters cover it. */
  addMark: (kind: ReviewKind, id: number, mark: NewMark, req?: RequestOpts) =>
    post<{ ok: boolean; id: number }, Record<string, string | number>>(
      '/content-marks/manual',
      {
        media_kind: kind,
        media_id: id,
        category: mark.category,
        level: mark.level,
        start_ms: Math.max(0, Math.round(mark.startMs)),
        end_ms: Math.round(mark.endMs),
        action: mark.category === 'language' ? 'mute' : 'skip',
      },
      req,
    ),

  /** Admin: viewers' reports about one title, newest first. */
  contentReports: (kind: ReviewKind, id: number, req?: RequestOpts): Promise<ContentReportRow[]> =>
    get<{ items?: ContentReportRow[] }>('/content-reports', { media_kind: kind, media_id: id }, req).then(
      (r) => r.items ?? [],
    ),

  /** The file's embedded chapters (empty when it carries none). */
  chapters: (kind: PlayableKind, id: number, req?: RequestOpts): Promise<MediaChapter[]> =>
    get<{ items?: RawChapterRow[] }>(`/chapters/${kind}/${id}`, undefined, req).then((r) =>
      (r.items ?? []).map((c) => ({ title: c.title, startSecs: c.start_secs, endSecs: c.end_secs })),
    ),

  /** The current user's watch-progress rows. */
  watch: (req?: RequestOpts) =>
    get<{ items: RawWatchRow[] }>('/watch', undefined, req).then((r) =>
      (r.items ?? []).map(normWatch),
    ),

  /** Upsert watch progress for one title. */
  saveWatch: (entry: WatchSaveEntry) =>
    post<{ ok: boolean }, WatchUpsertBody>('/watch', watchUpsertBody(entry)),

  /** Final watch-progress flush for page unload (tab close / navigation)
   *  and visibility loss. fetch keepalive (the mediaApi.stop pattern)
   *  rather than navigator.sendBeacon: the upstream media-core handler
   *  is an axum Json extractor that REQUIRES Content-Type
   *  application/json, and a cross-origin beacon with a JSON Blob needs
   *  a CORS preflight the Beacon API cannot perform — it would silently
   *  fail on the Netlify-SPA-to-NAS-API split. keepalive fetches survive
   *  document teardown and support credentials + preflight in every
   *  current browser. Fire-and-forget; no timeout signal (unload-time
   *  timers don't reliably run). A response received before teardown
   *  still reports a 401 through the shared session-expiry event. */
  flushWatch: (entry: WatchSaveEntry): void => {
    void fetch(apiUrl(`${BASE}/watch`), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      credentials: 'include',
      body: JSON.stringify(watchUpsertBody(entry)),
      keepalive: true,
    })
      .then(notifySessionExpiredResponse)
      .catch(() => undefined)
  },

  /** Keep a transcode session alive. The absolute heartbeatUrl already carries
   *  its ?t= token, so no credentials are needed. Resolves to the HTTP status
   *  (undefined on network failure) so the player can tell a reaped session
   *  (404 — stop and re-grant) from a transient blip (keep beating). */
  heartbeat: (url: string): Promise<number | undefined> =>
    fetch(url, { method: 'POST', keepalive: true }).then(
      (res) => res.status,
      () => undefined,
    ),

  /** Stop a transcode session, freeing its concurrency slot immediately.
   *  Fire-and-forget with keepalive so it still flushes during page unload
   *  (pagehide/tab close). The absolute stopUrl carries its own ?t= token. */
  stop: (url: string) =>
    fetch(url, { method: 'POST', keepalive: true }).catch(() => undefined),

  /** The title's subtitle tracks as they stand now, from a grant's absolute
   *  `subtitlesUrl` (which carries its own ?t= token). `pending` means an
   *  extraction is still adding tracks, so it is worth asking again. Never
   *  rejects: a failed lookup is an empty, settled list marked `failed`, so a
   *  poller can tell a network blip from "this title has none". */
  subtitleTracks: async (
    url: string,
    req?: RequestOpts,
  ): Promise<{ tracks: PlaybackSubtitleTrack[]; pending: boolean; failed?: true }> => {
    try {
      const res = await fetch(url, { credentials: 'include', signal: req?.signal })
      if (!res.ok) return { tracks: [], pending: false, failed: true }
      const body = (await res.json()) as { subtitles?: RawSubtitleTrack[] | null; pending?: boolean }
      return { tracks: absolutizeSubtitleTracks(body.subtitles), pending: body.pending === true }
    } catch {
      return { tracks: [], pending: false, failed: true }
    }
  },

  /** Request explicit on-demand OCR preparation for an eligible playing title. */
  preparePictureSubtitles: (kind: PictureSubtitleKind, id: number, req?: RequestOpts): Promise<{ pending: boolean }> =>
    post<unknown, Record<string, never>>(`/subtitles/${kind}/${id}/prepare-picture`, {}, req).then((body) => {
      if (!body || typeof body !== 'object' || typeof (body as { pending?: unknown }).pending !== 'boolean') {
        throw new ApiError(0, 'Invalid picture subtitle response')
      }
      return { pending: (body as { pending: boolean }).pending }
    }),
}
