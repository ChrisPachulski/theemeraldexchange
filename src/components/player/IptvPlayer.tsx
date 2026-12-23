/* eslint-disable react-refresh/only-export-components -- this file exports pure
   track-switcher helpers alongside the default IptvPlayer component so they can be
   unit-tested directly; fast-refresh is irrelevant for these pure functions. */
import { mediaAuthorization } from '../../tv/packaged'
import { useEffect, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { isTvMode } from '../../tv/mode'
import type HlsInstance from 'hls.js'
import type { HlsConfig } from 'hls.js'
import type { StreamGrant } from '../../lib/api/iptv'
import { alignLiveStart, createLiveCushion, createLiveHold, isLiveRemux, withEarlyStart, withPromptPlaylists } from './liveCushion'
import { canonicalLanguage, languageName, preferredTrackIndex } from '../../lib/playbackPrefs'
import './IptvPlayer.css'

export type TrackOption = {
  id: number
  label: string
}

type MediaTrackLike = {
  id?: string
  label?: string
  language?: string
  enabled?: boolean
}

type MediaTrackListLike = {
  length: number
  [index: number]: MediaTrackLike
}

type VideoWithTracks = HTMLVideoElement & {
  audioTracks?: MediaTrackListLike
}

type HlsPlayer = {
  audioTracks: Array<{ name?: string; lang?: string }>
  subtitleTracks: Array<{ name?: string; lang?: string }>
  audioTrack: number
  subtitleTrack: number
  destroy: () => void
}

type MpegtsPlayer = {
  attachMediaElement: (video: HTMLMediaElement) => void
  detachMediaElement: () => void
  load: () => void
  unload: () => void
  play: () => Promise<void> | void
  destroy: () => void
  on: (event: string, handler: (...args: unknown[]) => void) => void
}

export type IptvPlayerProps = {
  grant: StreamGrant
  autoPlay?: boolean
  startPositionSecs?: number
  /** A finite VOD title (local-media transcode), not a live channel. hls.js
   *  treats the session's growing EVENT playlist as LIVE until ENDLIST and
   *  by default starts at the live edge — fine for IPTV, but a faster-than-
   *  realtime transcode (a copy-remux runs at I/O speed) is MINUTES ahead by
   *  the time the player attaches, so a movie would open minutes in. VOD
   *  pins startPosition to 0 (a resume offset is baked server-side via -ss,
   *  so the session timeline always begins at the intended position). */
  vodHls?: boolean
  /** The session's known total media duration (secs). An HLS transcode grows
   *  its playlist as ffmpeg writes segments, so the element's duration — the
   *  total time the native controls render — creeps from ~a minute up to the
   *  full title over the first ~30 s of a session. The grant already knows
   *  the real total: pin MediaSource.duration to it at attach so the
   *  timeline reads full-length from the first frame. */
  pinnedDurationSecs?: number | null
  /** Render the browser's native control bar (default). MediaPlayer passes
   *  false and draws its own controls instead: a resumed HLS session's media
   *  timeline is the raw -ss session (starts at 0:00), so only an app-drawn
   *  bar can present absolute title time. (hls.js's `timelineOffset` — the
   *  one mechanism that could shift the MEDIA timeline — is broken on the
   *  growing EVENT playlists these sessions serve: its live code paths mix
   *  offset and playlist coordinates, discarding startPosition, double-adding
   *  the offset, and refusing seeks behind the live-sync point. Lab- and
   *  production-verified; do not reintroduce it.) */
  nativeControls?: boolean
  /** Hands the owner the underlying <video> element on mount (null on
   *  unmount) so custom controls can drive play/pause/seek/volume directly. */
  onVideoElement?: (video: HTMLVideoElement | null) => void
  onPositionUpdate?: (pos: number, durationSecs: number | null) => void
  /** HLS only: session-relative end of what the transcoder has PRODUCED so far
   *  (the growing EVENT playlist's edge), reported on each playlist refresh.
   *  Lets app controls re-grant a forward seek past the produced edge instead
   *  of dying on a segment that doesn't exist yet. */
  onSeekableEndUpdate?: (sessionSecs: number) => void
  onEnded?: () => void
  /** Fired on the <video> `playing` event (the engine is actually advancing). */
  onPlaying?: () => void
  /** Live IPTV whose owner can mint a fresh grant: a swept session (410), a
   *  spent network-retry budget, a stream hls.js can no longer parse or
   *  decode, or an off-air channel is handed to the owner
   *  (to re-grant, or show its offline card) instead of an in-player dead end.
   *  Retrying the same grant can't recover a swept session. */
  onLiveLost?: (reason: LiveLostReason) => void
  /** A finite MPEG-TS asset (catch-up), not a live feed: no live stall-reload
   *  (a reload restarted the programme from the top) and its natural end
   *  fires onEnded. */
  finite?: boolean
  /** Progressive delivery only: fired ONCE when the stream has genuinely
   *  struggled (≥2 confirmed stall episodes in 120 s, user seeks excluded).
   *  The owner is expected to re-grant with buffered (HLS) delivery at the
   *  current position. Absent prop = no escalation (IPTV unaffected). Also
   *  fired when the browser can't decode the progressive file at all. */
  onDeliveryStruggling?: () => void
  /** Audio language to select when the stream offers several audio tracks
   *  (Safari's native audioTracks, or hls.js alternate-audio renditions).
   *  Absent = keep the engine's pick (IPTV). */
  preferredAudioLanguage?: string
  /** The subtitle to show (the local-media player's choice), or null for none.
   *  Changing it never touches the engine. */
  subtitle?: SidecarSubtitle | null
  /** The language of the audio track that is playing, whenever the engine's
   *  track list or its selection changes; null when it doesn't say. */
  onAudioLanguage?: (language: string | null) => void
}

export function labelForTrack(track: { name?: string; lang?: string; label?: string; language?: string }, index: number): string {
  const label = track.name || track.label || track.lang || track.language
  if (!label) return `Track ${index + 1}`
  // A bare language tag (the transcoder names its renditions "spa") reads as
  // the language ("Spanish"); any other label is shown as given.
  if (label === (track.lang || track.language)) {
    const code = canonicalLanguage(label)
    const name = languageName(code)
    if (name !== code) return name
  }
  return label
}

export function audioOptionsFromVideo(video: VideoWithTracks): TrackOption[] {
  const tracks = video.audioTracks
  if (!tracks?.length) return []
  return Array.from({ length: tracks.length }, (_, id) => ({
    id,
    label: labelForTrack(tracks[id], id),
  }))
}

export function subtitleOptionsFromVideo(video: HTMLVideoElement): TrackOption[] {
  const tracks = video.textTracks
  if (!tracks?.length) return []
  return Array.from({ length: tracks.length }, (_, id) => ({
    id,
    label: labelForTrack(tracks[id], id),
  }))
}

// Captions carried inside the picture (CEA-608) are no hls.js subtitle track:
// hls.js makes a text track of kind "captions" on the element when the first
// one is decoded. They are listed after the playlist's own tracks, with ids
// from CAPTIONS_ID on (the element's track index).
export const CAPTIONS_ID = 1000

export function captionOptionsFromVideo(video: HTMLVideoElement): TrackOption[] {
  const tracks = video.textTracks
  return Array.from({ length: tracks?.length ?? 0 }, (_, i) => i)
    .filter((i) => tracks[i].kind === 'captions')
    .map((i) => ({ id: CAPTIONS_ID + i, label: `${tracks[i].label || 'Captions'} (CC)` }))
}

/** Show one caption track (or none: -1); the others keep collecting. */
export function setCaptionTrack(video: HTMLVideoElement, trackId: number): void {
  for (let i = 0; i < video.textTracks.length; i += 1) {
    if (video.textTracks[i].kind === 'captions') {
      video.textTracks[i].mode = CAPTIONS_ID + i === trackId ? 'showing' : 'hidden'
    }
  }
}

export function selectedAudioFromVideo(video: VideoWithTracks): number {
  const tracks = video.audioTracks
  if (!tracks?.length) return 0
  for (let i = 0; i < tracks.length; i += 1) {
    if (tracks[i].enabled) return i
  }
  return 0
}

function nativeAudioLanguage(video: VideoWithTracks): string | null {
  return video.audioTracks?.[selectedAudioFromVideo(video)]?.language || null
}

export function selectedSubtitleFromVideo(video: HTMLVideoElement): number {
  const tracks = video.textTracks
  for (let i = 0; i < tracks.length; i += 1) {
    if (tracks[i].mode === 'showing') return i
  }
  return -1
}

function safePlay(video: HTMLVideoElement): void {
  void video.play().catch(() => undefined)
}

/** mpegts.js hands back the element's play() promise, which rejects when a
 *  channel change or a reload interrupts it: the next play() has it covered. */
function playEngine(player: MpegtsPlayer): void {
  void Promise.resolve(player.play()).catch(() => undefined)
}

/** A VOD remux can have audio at zero and video one AAC frame later. Chrome
 * exposes only the intersection as playable. Start at its first sample so
 * hls.js doesn't have to recover from a stall at zero: it would land a tenth
 * of a second past the gap, which on a tuner channel is all there is yet.
 * Live positioning, explicit seeks and larger gaps stay under the normal player
 * policy. */
export function attachHlsSource(
  hls: HlsInstance,
  events: typeof HlsInstance.Events,
  video: HTMLVideoElement,
  url: string,
  startsAtZero: boolean,
) {
  if (startsAtZero) {
    const alignStart = () => {
      const buffered = video.buffered
      if (!buffered.length) return
      hls.off(events.FRAG_BUFFERED, alignStart)
      if (video.seeking || video.currentTime !== 0) return
      const start = buffered.start(0)
      if (start > 0 && start <= 0.1) video.currentTime = start
    }
    hls.on(events.FRAG_BUFFERED, alignStart)
  }
  hls.loadSource(url)
  hls.attachMedia(video)
}

export function setNativeAudioTrack(video: VideoWithTracks, trackId: number): void {
  const tracks = video.audioTracks
  if (!tracks?.length) return
  for (let i = 0; i < tracks.length; i += 1) {
    tracks[i].enabled = i === trackId
  }
}

export function setNativeSubtitleTrack(video: HTMLVideoElement, trackId: number): void {
  for (let i = 0; i < video.textTracks.length; i += 1) {
    video.textTracks[i].mode = i === trackId ? 'showing' : 'disabled'
  }
}

// Minimal structural type for the hls.js handle we mutate. Mirrors the
// properties IptvPlayer assigns; kept local so tests need no hls.js import.
export type HlsTrackController = { audioTrack: number; subtitleTrack: number }

// Applies an audio-track selection to whichever engine is active and reports
// the selection that should be reflected in component state. HLS takes
// precedence (live path); otherwise the native <video> audioTracks are used.
// Returns the trackId that was applied, or null when there is no switchable
// engine (so the caller can skip the setState).
export function applyAudioTrack(
  hls: HlsTrackController | null,
  video: VideoWithTracks | null,
  trackId: number,
): number | null {
  if (hls) {
    hls.audioTrack = trackId
    return trackId
  }
  if (!video) return null
  const tracks = video.audioTracks
  if (!tracks?.length) return null
  setNativeAudioTrack(video, trackId)
  return trackId
}

// Subtitle counterpart. HLS precedence; otherwise native textTracks via
// setNativeSubtitleTrack. trackId === -1 means "Off" and is always applicable
// on the native path (setNativeSubtitleTrack disables all tracks), so unlike
// audio there is no length guard — return the applied id when a video exists.
export function applySubtitleTrack(
  hls: HlsTrackController | null,
  video: HTMLVideoElement | null,
  trackId: number,
): number | null {
  if (hls) {
    hls.subtitleTrack = trackId
    return trackId
  }
  if (!video) return null
  setNativeSubtitleTrack(video, trackId)
  return trackId
}

// ── HLS engine selection ─────────────────────────────────────────────
//
// Which engine plays an HLS grant: hls.js (MSE) or the browser's native
// <video> HLS. MSE wins whenever it is available. Native HLS is a fallback
// ONLY for engines without MSE (iOS Safari) — desktop Chrome reports
// canPlayType('application/vnd.apple.mpegurl') === 'maybe' yet cannot actually
// play HLS in a <video>, so trusting canPlayType first silently routes Chrome
// to a dead native path (video.src = .m3u8 → MEDIA_ERR_SRC_NOT_SUPPORTED, a
// blank player frozen at 0:00). Regression: a Chrome update flipped that MIME
// from '' to 'maybe', breaking all transcoded playback until this went
// MSE-first.
export type HlsEngine = 'mse' | 'native' | 'unsupported'

export function selectHlsEngine(mseSupported: boolean, nativeHlsCanPlay: string): HlsEngine {
  if (mseSupported) return 'mse'
  if (nativeHlsCanPlay) return 'native' // 'maybe' | 'probably' — any non-empty string
  return 'unsupported'
}

// ── Playlist load policy ─────────────────────────────────────────────
//
// hls.js's default manifest/playlist policy waits maxLoadTimeMs = 20 s
// before abandoning a load whose headers arrived but whose body never
// completes — and that exact failure recurs on the tunnel path (the
// edge intermittently drops a manifest response mid-body), so every
// fresh transcode session risked a silent 20 s spinner before the
// instant-retry succeeded. A playlist is a few KB: once the first byte
// lands the body must follow within seconds, so time out fast and lean
// on free immediate retries instead. Applies to live IPTV too — a
// stalled level reload mid-watch otherwise eats the same 20 s.
// (Segments keep their own generous fragLoadPolicy: big bodies on a
// modest uplink legitimately take tens of seconds.)
export const HLS_PLAYLIST_LOAD_POLICY = {
  default: {
    maxTimeToFirstByteMs: 6000,
    maxLoadTimeMs: 8000,
    timeoutRetry: { maxNumRetry: 4, retryDelayMs: 0, maxRetryDelayMs: 0 },
    errorRetry: { maxNumRetry: 4, retryDelayMs: 1000, maxRetryDelayMs: 4000 },
  },
} as const

// ── hls.js config ───────────────────────────────────────────────
//
// Live HLS (the remux path) over the same proxy → cloudflared →
// edge transport as mpegts. Default hls.js sits near the live edge
// and underruns on tunnel jitter, so favor a resilient buffer over
// low latency: sit a few segments back, allow a deep forward
// buffer, bridge small gaps, and retry fragments generously. A few
// seconds of latency is irrelevant for IPTV; uninterrupted playback
// is everything.
//
// hls.js THROWS at construction ("Illegal hls.js config: don't mix up
// liveSyncDurationCount/liveMaxLatencyDurationCount and liveSyncDuration/
// liveMaxLatencyDuration") when one config carries both the segment-COUNT
// and the DURATION latency keys. Each branch below therefore uses exactly
// one style: VOD is count-based, live is duration-based. Mixing them made
// every live channel on the web player die before the manifest was fetched.
//
// `tuner`: an antenna channel. Its segments are regular and come from this
// house's own encoder, which starts a few seconds back and offers blocking
// playlist reloads: ask for the next segment right away (lowLatencyMode), stay
// close, and leave the playback rate to createTunerCushion.
export function buildHlsConfig(vodHls: boolean, tuner = false) {
  return {
    lowLatencyMode: tuner && !vodHls,
    maxBufferHole: 0.5,
    enableWorker: true,
    // Fast-failing playlist loads (see HLS_PLAYLIST_LOAD_POLICY): the
    // default 20 s body timeout turned an edge-dropped manifest
    // response into a 20 s startup spinner on fresh sessions.
    manifestLoadPolicy: HLS_PLAYLIST_LOAD_POLICY,
    playlistLoadPolicy: HLS_PLAYLIST_LOAD_POLICY,
    // Generous fragment retries over the tunnel path: cloudflared TTFB
    // can be seconds, and a 10-20 MB fMP4 copy segment at a modest
    // uplink legitimately takes tens of seconds — bailing early turns
    // a slow fetch into a fatal error. (fragLoadPolicy supersedes the
    // deprecated fragLoadingMaxRetry* keys.)
    fragLoadPolicy: {
      default: {
        maxTimeToFirstByteMs: 15000,
        maxLoadTimeMs: 65000,
        timeoutRetry: { maxNumRetry: 3, retryDelayMs: 500, maxRetryDelayMs: 4000 },
        errorRetry: { maxNumRetry: 4, retryDelayMs: 2000, maxRetryDelayMs: 16000 },
      },
    },
    // Local-media VOD sessions grow an EVENT playlist that hls.js
    // treats as live until ENDLIST, which trips TWO live behaviors a
    // finite title must not get:
    //  * the default live-edge START — a faster-than-realtime encode
    //    (copy-remuxes run at I/O speed) is minutes ahead by attach
    //    time, so the movie opened minutes in → pin startPosition 0
    //    (any resume offset is baked server-side via ffmpeg -ss, so
    //    session position 0 IS the resume point);
    //  * the max-latency CATCH-UP SEEK — with a finite cap, hls.js
    //    force-seeks the playhead toward the runaway "edge" mid-watch
    //    (observed: playback jumped 0:00 → 7:48 as the remux outran
    //    it) → Infinity disables the forced seek for VOD while IPTV
    //    keeps the bounded latency window it needs.
    //
    // Buffer budgets are split VOD vs live because the BYTE cap is the
    // real governor: hls.js stops fetching at maxBufferSize regardless
    // of the time targets, and the default 60 MB held only 3-6 of the
    // 10-20 MB fMP4 copy segments — one slow tunnel fetch from an
    // underrun. 120 MB stays under Chrome's ~150 MB SourceBuffer
    // ceiling (drop it first if QuotaExceededError ever appears).
    // backBufferLength must be FINITE: the default (Infinity) grows the
    // SourceBuffer until the browser evicts mid-play — the documented
    // stall-an-hour-into-a-movie failure mode.
    ...(vodHls
      ? {
          startPosition: 0,
          liveSyncDurationCount: 4,
          liveMaxLatencyDurationCount: Infinity,
          maxBufferLength: 60,
          maxMaxBufferLength: 120,
          maxBufferSize: 120 * 1024 * 1024,
          backBufferLength: 60,
        }
      : tuner
      ? {
          // Never far behind the broadcast: further than this it seeks.
          liveSyncDuration: 3,
          liveMaxLatencyDuration: 10,
          maxBufferLength: 20,
          maxMaxBufferLength: 60,
          backBufferLength: 10,
          maxLiveSyncPlaybackRate: 1,
        }
      : {
          // Duration-based, NOT count-based. This provider's keyframes are
          // wildly irregular, so the remux emits 0.5–3.7 s segments; a
          // 4-SEGMENT sync window could be as little as ~4 s of cushion and
          // underran constantly (freeze every few seconds after ~10 min).
          // Sit a fixed ~15 s back and don't force a catch-up seek until
          // ~60 s behind, matched to the server's ~80 s window
          // (hls_list_size 40). No *Count keys may appear here: hls.js
          // rejects a config that mixes the count and duration styles.
          liveSyncDuration: 15,
          liveMaxLatencyDuration: 60,
          maxBufferLength: 40,
          maxMaxBufferLength: 120,
          backBufferLength: 10,
          // hls.js never touches playbackRate: the live cushion owns it
          // (see liveCushion.ts). hls.js's catch-up runs in low-latency
          // mode only, which is off above; 1 keeps it off in any mode.
          maxLiveSyncPlaybackRate: 1,
        }),
  }
}

const CUSHION_PROGRESS = ['playing', 'timeupdate', 'waiting'] as const
const CUSHION_INTERRUPT = ['pause', 'seeking'] as const

// ── Fatal hls.js error recovery ──────────────────────────────────────
//
// hls.js fatal errors fall into three classes with different recovery
// contracts (https://github.com/video-dev/hls.js/blob/master/docs/API.md):
//   network — reload the source (startLoad), with backoff + a retry cap;
//   media   — the documented ladder: recoverMediaError(), then
//             swapAudioCodec()+recoverMediaError() if a second fatal media
//             error lands inside MEDIA_RECOVERY_WINDOW_MS, then give up.
//             Without the ladder a persistent MSE append rejection (the
//             5.1-AAC grey-box class) loops recoverMediaError() forever on
//             a frozen player. Errors spaced wider than the window reset
//             the ladder so an occasional transient glitch never kills a
//             long session.
//   other   — unrecoverable; destroy and surface a message.
// A live owner (onLost) is handed the two dead ends instead of the message:
// a fresh grant gets a fresh server session, which is what plays again after
// a provider changes codec mid-stream.

export type FatalHlsErrorKind = 'network' | 'media' | 'other'
export type LiveLostReason = 'offline' | 'gone' | 'exhausted' | 'undecodable'

// Minimal structural slice of the hls.js instance the handler drives; kept
// local so tests need no hls.js import (same convention as HlsTrackController).
export type RecoverableHls = {
  startLoad: () => void
  recoverMediaError: () => void
  swapAudioCodec: () => void
  destroy: () => void
}


// ── HLS stall watchdog ───────────────────────────────────────────────
//
// hls.js does not fire its own ERROR event on a simple buffer underrun —
// it just stops advancing and the <video> emits `waiting`. Without a
// watchdog on the hls path, the player freezes silently until hls.js
// exhausts fragLoadingMaxRetry (up to 8 × 8 s = 64 s) and surfaces a
// fatal error. This watchdog mirrors the mpegts stall recovery: on a
// `waiting`/`stalled` event, wait 4 s for the buffer to refill on its
// own; if the playhead still hasn't moved, call startLoad() to re-issue
// the stalled segment request. `onProgress` (bound to `playing` +
// `timeupdate`) cancels a pending stall timer.
export type HlsStallRecoverer = { startLoad: () => void }

export function createHlsStallWatchdog(opts: {
  hls: HlsStallRecoverer
  video: { currentTime: number }
  isCancelled: () => boolean
  schedule?: (fn: () => void, delayMs: number) => number
  clearScheduled?: (id: number) => void
}): { onStall: () => void; onProgress: () => void; cleanup: () => void } {
  const { hls, video, isCancelled } = opts
  const schedule =
    opts.schedule ?? ((fn, delayMs) => window.setTimeout(fn, delayMs) as unknown as number)
  const clearScheduled = opts.clearScheduled ?? ((id) => window.clearTimeout(id))

  const STALL_WINDOW_MS = 4000
  let stallTimer: number | null = null
  let stallMark = 0

  const clearStall = () => {
    if (stallTimer !== null) {
      clearScheduled(stallTimer)
      stallTimer = null
    }
  }

  const onStall = () => {
    if (stallTimer !== null) return // already waiting
    stallMark = video.currentTime
    stallTimer = schedule(() => {
      stallTimer = null
      if (isCancelled()) return
      if (video.currentTime <= stallMark + 0.1) hls.startLoad()
    }, STALL_WINDOW_MS)
  }

  const onProgress = () => {
    clearStall()
  }

  const cleanup = () => {
    clearStall()
  }

  return { onStall, onProgress, cleanup }
}

// ── Tuner cushion ────────────────────────────────────────────────────
//
// A tuner channel starts on its first fraction of a second. One that was tuned
// already has seconds behind it at once; one tuned just now gets its media in
// real time and would play from hand to mouth. So while there is little ahead
// the picture runs a touch slower (the pitch is kept), which builds a cushion
// instead of stopping to buffer. With more ahead than it needs (after a stop
// the picture is that much older) it runs a touch faster, back to now.
//
// With next to nothing ahead it runs slower still: a key picture takes long to
// arrive, and the next one is at most a second away. The rate is left alone
// until the picture moves; changing it while the sound starts holds both up.
export const TUNER_CUSHION = {
  settle: 0.2,
  least: 0.35,
  slowest: 0.88,
  low: 0.8,
  enough: 1.6,
  rate: 0.93,
  high: 4,
  highEnough: 3,
  highRate: 1.06,
}

export function createTunerCushion(video: {
  currentTime: number
  playbackRate: number
  buffered: { length: number; start: (i: number) => number; end: (i: number) => number }
}): () => void {
  let rate = 1
  let began: number | null = null
  return () => {
    const t = video.currentTime
    began ??= t
    if (Math.abs(t - began) < TUNER_CUSHION.settle) return
    let ahead = 0
    for (let i = 0; i < video.buffered.length; i += 1) {
      if (video.buffered.start(i) <= t + 0.1 && video.buffered.end(i) > t) ahead = video.buffered.end(i) - t
    }
    const was = rate
    if (ahead < TUNER_CUSHION.least) rate = TUNER_CUSHION.slowest
    else if (ahead < TUNER_CUSHION.low) rate = TUNER_CUSHION.rate
    else if (ahead > TUNER_CUSHION.high) rate = TUNER_CUSHION.highRate
    else if (rate < 1 ? ahead >= TUNER_CUSHION.enough : ahead <= TUNER_CUSHION.highEnough) rate = 1
    if (rate !== was) video.playbackRate = rate
  }
}

// ── Going on after a stop ────────────────────────────────────────────
//
// Every time Chromium's audio output runs dry it wants twice as much buffered
// before it goes on, up to seconds, and a channel tuned just now gets its media
// in real time: the second or third stop would last seconds with half a second
// in hand. A seek makes it start over with its first, small threshold, so a
// player that stands with enough ahead is moved on by a hair. A little more is
// asked for each time, so a stream that comes too slowly does not stutter.
export const UNSTICK = { every: 50, ahead: 0.3, more: 0.2, most: 0.9, hair: 0.001 }

export function createUnstick(video: {
  currentTime: number
  paused: boolean
  seeking: boolean
  buffered: { length: number; start: (i: number) => number; end: (i: number) => number }
}): { onWaiting: () => void; stop: () => void } {
  let timer: ReturnType<typeof setInterval> | null = null
  let at = 0
  let need = UNSTICK.ahead
  const stop = () => {
    if (timer !== null) clearInterval(timer)
    timer = null
  }
  const onWaiting = () => {
    // The nudge itself is a seek, which waits too.
    if (timer !== null || video.seeking) return
    at = video.currentTime
    timer = setInterval(() => {
      const t = video.currentTime
      if (t !== at || video.paused) return stop()
      for (let i = 0; i < video.buffered.length; i += 1) {
        if (video.buffered.start(i) <= t + 0.1 && video.buffered.end(i) - t >= need) {
          stop()
          need = Math.min(need + UNSTICK.more, UNSTICK.most)
          video.currentTime = t + UNSTICK.hair
          return
        }
      }
    }, UNSTICK.every)
  }
  return { onWaiting, stop }
}

// ── Progressive stall escalator ──────────────────────────────────────
//
// Progressive direct play hands the ORIGINAL file to the native <video>;
// the browser owns the readahead (~2 s over the tunnel) and nothing
// server-side deepens it. When THIS stream on THIS connection genuinely
// struggles, the player escalates once into the managed HLS pipeline
// (lossless copy-remux + the tuned hls.js buffer) via `onEscalate`.
//
// Scoring: a stall EPISODE is a `waiting`/`stalled` event after playback
// has begun while the user is NOT seeking (seeks fire `waiting` on this
// path and say nothing about delivery health), confirmed by ~1 s of a
// non-advancing playhead (a refill that recovers faster never counts).
// One rebuffer = one episode: an open episode absorbs further stall
// events and only closes after ≥5 s of continuous progress. The SECOND
// counted episode inside a rolling 120 s window fires `onEscalate()`
// exactly once, then the escalator disarms permanently — escalation is a
// one-way, once-per-mount decision.
export const ESCALATE_EPISODE_THRESHOLD = 2
export const ESCALATE_WINDOW_MS = 120_000
export const ESCALATE_CONFIRM_MS = 1000
export const ESCALATE_EPISODE_CLOSE_MS = 5000

export function createProgressiveStallEscalator(opts: {
  video: { currentTime: number; seeking: boolean }
  onEscalate: () => void
  isCancelled: () => boolean
  schedule?: (fn: () => void, delayMs: number) => number
  clearScheduled?: (id: number) => void
  now?: () => number
}): { onStall: () => void; onProgress: () => void; cleanup: () => void } {
  const { video, onEscalate, isCancelled } = opts
  const schedule =
    opts.schedule ?? ((fn, delayMs) => window.setTimeout(fn, delayMs) as unknown as number)
  const clearScheduled = opts.clearScheduled ?? ((id) => window.clearTimeout(id))
  const now = opts.now ?? (() => Date.now())

  let begun = false
  let disarmed = false
  let confirmTimer: number | null = null
  let episodeOpen = false
  let progressSince: number | null = null
  let lastTime = 0
  let episodeTimes: number[] = []

  const clearConfirm = () => {
    if (confirmTimer !== null) {
      clearScheduled(confirmTimer)
      confirmTimer = null
    }
  }

  const countEpisode = () => {
    const t = now()
    episodeTimes = episodeTimes.filter((at) => t - at <= ESCALATE_WINDOW_MS)
    episodeTimes.push(t)
    episodeOpen = true
    progressSince = null
    if (episodeTimes.length >= ESCALATE_EPISODE_THRESHOLD) {
      disarmed = true
      clearConfirm()
      onEscalate()
    }
  }

  const onStall = () => {
    if (disarmed || isCancelled()) return
    if (!begun || video.seeking) return
    if (episodeOpen) {
      // Same rebuffer — restart the close clock, don't count again.
      progressSince = null
      return
    }
    if (confirmTimer !== null) return
    const stallMark = video.currentTime
    confirmTimer = schedule(() => {
      confirmTimer = null
      if (disarmed || isCancelled() || video.seeking) return
      if (video.currentTime <= stallMark + 0.1) countEpisode()
    }, ESCALATE_CONFIRM_MS)
  }

  const onProgress = () => {
    if (disarmed || isCancelled()) return
    const t = video.currentTime
    const advanced = t > lastTime + 0.01
    lastTime = t
    if (!advanced) return
    if (!begun && t > 0) begun = true
    clearConfirm()
    if (episodeOpen) {
      const ts = now()
      if (progressSince === null) {
        progressSince = ts
      } else if (ts - progressSince >= ESCALATE_EPISODE_CLOSE_MS) {
        episodeOpen = false
        progressSince = null
      }
    }
  }

  const cleanup = () => {
    clearConfirm()
  }

  return { onStall, onProgress, cleanup }
}

// ── HLS known-duration pin ───────────────────────────────────────────
//
// A VOD transcode session serves an EVENT playlist that GROWS as ffmpeg
// writes segments, and hls.js derives MediaSource.duration from the
// playlist — so the native controls' total time creeps upward until the
// transcode finishes (ENDLIST). The grant carries the probed full-title
// duration, so pin MediaSource.duration to it the moment the source
// attaches. hls.js only ever GROWS the duration (BufferController skips
// the update when the element already reports a larger finite duration),
// so a single early pin holds; re-asserting on each playlist refresh
// covers the attach-races and the recoverMediaError() re-attach path
// (which builds a fresh, unpinned MediaSource). Once ENDLIST lands the
// pin stops: hls.js + MSE endOfStream() snap the duration to the exact
// muxed total, which is authoritative over the probe estimate.
export type PinnableMediaSource = { duration: number; readyState: string }

export function createHlsDurationPin(opts: {
  durationSecs: number
  isCancelled: () => boolean
}): {
  onMediaAttached: (evt: unknown, data: { mediaSource?: PinnableMediaSource | null }) => void
  onLevelUpdated: (evt: unknown, data: { details: { live: boolean } }) => void
} {
  const { durationSecs, isCancelled } = opts
  let mediaSource: PinnableMediaSource | null = null

  const pin = () => {
    if (isCancelled() || !mediaSource) return
    // Setting duration is only legal on an open MediaSource; 'ended' means
    // endOfStream() already fixed the true total — never fight that.
    if (mediaSource.readyState !== 'open') return
    // NaN (nothing buffered yet) fails this comparison too, so a fresh
    // MediaSource always takes the pin. Never shrink an already-larger
    // duration: if the playlist outgrows the probe estimate, it wins.
    if (mediaSource.duration >= durationSecs) return
    try {
      mediaSource.duration = durationSecs
    } catch {
      // A SourceBuffer append was mid-flight (setting duration then throws
      // InvalidStateError); the next playlist refresh retries.
    }
  }

  return {
    onMediaAttached: (_evt, data) => {
      mediaSource = data.mediaSource ?? null
      pin()
    },
    onLevelUpdated: (_evt, data) => {
      if (data.details.live) pin()
    },
  }
}

export const MAX_NET_RETRIES = 8
export const MEDIA_RECOVERY_WINDOW_MS = 3000
// After this much continuous playback the fatal-network retry budget is
// refilled (mirrors the mpegts stall-recovery stableTimer at 12s). Without it
// the budget of 8 NEVER replenished across a session: a 2-hour movie over the
// tunnel that surfaces an occasional edge-drop fatal every ~15 min would burn
// the 9th and permanently kill playback with a misleading "warming up" dead end.
export const NET_RETRY_RESET_MS = 12_000

// hls.js surfaces the failed load's HTTP response on a fatal error. We inspect
// only the status + body text, so keep a minimal structural slice.
export type FatalHlsErrorResponse = { code?: number; text?: string } | undefined

export type FatalHlsErrorHandler = {
  onFatalError: (kind: FatalHlsErrorKind, response?: FatalHlsErrorResponse) => void
  // Call on real playback progress (playing / timeupdate). Refills the network
  // retry budget after a stable window and flips the exhaustion copy to the
  // mid-watch "Stream interrupted" message.
  notifyProgress: () => void
}

// Terminal server state: the channel is off the air upstream (every candidate
// feed is a dead placeholder — server emits 503 {error:'channel_offline_upstream'}).
// hls.js reports the 503 manifest load as a fatal NETWORK error; without
// recognizing it the player burns all 8 retries (~20-60s spinner) and then
// shows the misleading "transcoder warming up" copy instead of "off the air",
// which the tvOS client surfaces immediately.
function isChannelOfflineUpstream(response: FatalHlsErrorResponse): boolean {
  if (!response || response.code !== 503) return false
  return typeof response.text === 'string' && response.text.includes('channel_offline_upstream')
}

export function createFatalHlsErrorHandler(opts: {
  hls: RecoverableHls
  isCancelled: () => boolean
  setError: (message: string) => void
  // See IptvPlayerProps.onLiveLost. Absent = the in-player messages below.
  onLost?: (reason: LiveLostReason) => void
  schedule?: (fn: () => void, delayMs: number) => void
  now?: () => number
}): FatalHlsErrorHandler {
  const { hls, isCancelled, setError, onLost } = opts
  const schedule = opts.schedule ?? ((fn, delayMs) => window.setTimeout(fn, delayMs))
  const now = opts.now ?? (() => Date.now())

  let netRetries = 0
  let mediaRecoverStep = 0
  let lastMediaErrorAt = 0
  let hasPlayed = false
  let stablePending = false

  const notifyProgress = () => {
    if (isCancelled()) return
    hasPlayed = true
    // One armed reset per stable window (mirrors the mpegts stableTimer guard).
    if (stablePending) return
    stablePending = true
    schedule(() => {
      stablePending = false
      netRetries = 0
    }, NET_RETRY_RESET_MS)
  }

  const onFatalError = (kind: FatalHlsErrorKind, response?: FatalHlsErrorResponse) => {
    if (isCancelled()) return
    const giveUp = (reason: LiveLostReason, message: string) => {
      hls.destroy()
      if (onLost) onLost(reason)
      else setError(message)
    }
    if (kind === 'network') {
      // Terminal off-air state: don't consume the retry budget or show the
      // warming-up copy — surface the accurate, non-spinning message at once.
      if (isChannelOfflineUpstream(response)) {
        giveUp('offline', 'This channel is off the air right now. Try another channel.')
        return
      }
      // The server swept this grant's session: every retry on it is another 410.
      if (onLost && response?.code === 410) {
        giveUp('gone', '')
        return
      }
      if (netRetries >= MAX_NET_RETRIES) {
        giveUp(
          'exhausted',
          hasPlayed
            ? 'Stream interrupted. Retry to reconnect.'
            : 'Couldn’t start playback. The transcoder may still be warming up; try again in a moment.',
        )
        return
      }
      netRetries += 1
      // Backoff a touch so a warm-up 503 has time to resolve.
      schedule(() => {
        if (!isCancelled()) hls.startLoad()
      }, Math.min(500 * netRetries, 3000))
      return
    }
    if (kind === 'media') {
      const t = now()
      if (t - lastMediaErrorAt > MEDIA_RECOVERY_WINDOW_MS) mediaRecoverStep = 0
      lastMediaErrorAt = t
      mediaRecoverStep += 1
      if (mediaRecoverStep === 1) {
        hls.recoverMediaError()
      } else if (mediaRecoverStep === 2) {
        hls.swapAudioCodec()
        hls.recoverMediaError()
      } else {
        giveUp('undecodable', 'Playback failed; this stream couldn’t be decoded. Close and re-open to retry.')
      }
      return
    }
    // E.g. the demuxer throwing on a segment whose video is no longer the
    // codec the stream started with.
    giveUp('undecodable', 'Playback failed.')
  }

  return { onFatalError, notifyProgress }
}

// On a first play the .vtt is extracted by a SEPARATE one-shot ffmpeg pass that
// demuxes the whole container, so on a large remux it lands tens of seconds
// AFTER the grant (≈54s on a UHD BluRay). The transcoder publishes it
// atomically, so the asset 404s until every cue is present. Retry the load
// with backoff until the cues arrive (or the budget runs out). Bounded: no
// runaway.
export const MAX_SUBTITLE_LOAD_ATTEMPTS = 30
export function subtitleRetryDelayMs(attempt: number): number {
  // 0.5s → 1 → 2 → 4 → capped 5s. ~30 attempts ≈ 2.5 min — comfortably past
  // the worst observed extraction while still terminating if it never lands.
  return Math.min(500 * 2 ** attempt, 5000)
}

/** The subtitle track to show over the video. */
export type SidecarSubtitle = {
  /** Absolute, token-bearing WebVTT URL. */
  url: string
  language: string | null
  label: string
  /** Title time of the media timeline's 0. The file's cues are in title time,
   *  but a resumed HLS session's media starts at the resume point. */
  offsetSecs: number
}

/** Move a loaded track's cues from title time onto the media timeline. */
export function shiftCues(track: Pick<TextTrack, 'cues' | 'removeCue'>, offsetSecs: number): void {
  if (!offsetSecs) return
  for (const cue of Array.from(track.cues ?? [])) {
    if (cue.endTime <= offsetSecs) {
      track.removeCue(cue)
      continue
    }
    cue.startTime = Math.max(0, cue.startTime - offsetSecs)
    cue.endTime -= offsetSecs
  }
}

/** The chosen subtitle as a <track>. The file is fetched here and handed to the
 *  <track> as a same-origin blob: a cross-origin `src` would need `crossorigin`
 *  on the <video>, and changing that attribute reloads the media. So a track
 *  can come, go or be swapped at any time while the picture keeps playing.
 *  Mount it keyed by URL and offset: one instance loads one file, once. */
export function SidecarSubtitleTrack({ subtitle }: { subtitle: SidecarSubtitle }) {
  const { url, offsetSecs } = subtitle
  const [src, setSrc] = useState<string | null>(null)
  const trackRef = useRef<HTMLTrackElement>(null)
  useEffect(() => {
    const abort = new AbortController()
    let timer: ReturnType<typeof setTimeout> | undefined
    let objectUrl: string | null = null
    const load = async (attempt: number) => {
      const text = await fetch(url, { signal: abort.signal })
        .then((res) => (res.ok ? res.text() : null))
        .catch(() => null)
      if (abort.signal.aborted) return
      if (text !== null) {
        objectUrl = URL.createObjectURL(new Blob([text], { type: 'text/vtt' }))
        setSrc(objectUrl)
      } else if (attempt + 1 < MAX_SUBTITLE_LOAD_ATTEMPTS) {
        timer = setTimeout(() => void load(attempt + 1), subtitleRetryDelayMs(attempt))
      }
    }
    void load(0)
    return () => {
      abort.abort()
      clearTimeout(timer)
      if (objectUrl) URL.revokeObjectURL(objectUrl)
    }
  }, [url])
  // 'hidden' makes the browser parse the file without drawing it, so no cue
  // shows before its time is right.
  useEffect(() => {
    const el = trackRef.current
    if (!el || !src) return undefined
    const onLoad = () => {
      shiftCues(el.track, offsetSecs)
      el.track.mode = 'showing'
    }
    el.addEventListener('load', onLoad)
    el.track.mode = 'hidden'
    return () => el.removeEventListener('load', onLoad)
  }, [src, offsetSecs])
  if (!src) return null
  return (
    <track
      ref={trackRef}
      data-sidecar=""
      kind="subtitles"
      src={src}
      srcLang={subtitle.language ?? undefined}
      label={subtitle.label}
    />
  )
}

export default function IptvPlayer({
  grant,
  autoPlay = false,
  startPositionSecs,
  vodHls = false,
  pinnedDurationSecs,
  nativeControls = true,
  onVideoElement,
  onPositionUpdate,
  onSeekableEndUpdate,
  onEnded,
  onPlaying,
  onLiveLost,
  finite = false,
  onDeliveryStruggling,
  preferredAudioLanguage,
  subtitle = null,
  onAudioLanguage,
}: IptvPlayerProps) {
  const videoRef = useRef<HTMLVideoElement | null>(null)
  const hlsRef = useRef<HlsPlayer | null>(null)
  const [audioTracks, setAudioTracks] = useState<TrackOption[]>([])
  const [subtitleTracks, setSubtitleTracks] = useState<TrackOption[]>([])
  const [selectedAudio, setSelectedAudio] = useState(0)
  const [selectedSubtitle, setSelectedSubtitle] = useState(-1)
  const [error, setError] = useState<string | null>(null)
  // Bumped by the in-player Retry button: re-runs the setup effect (a fresh
  // engine on the same grant) so an exhausted-budget / interrupted stream has a
  // recovery affordance instead of a dead-end message the user can only escape
  // by closing the modal.
  const [reloadNonce, setReloadNonce] = useState(0)
  // Read by the hls.js engine when its track list arrives; a ref so a prefs
  // change never tears the engine down.
  const preferredAudioRef = useRef(preferredAudioLanguage)
  useEffect(() => {
    preferredAudioRef.current = preferredAudioLanguage
  }, [preferredAudioLanguage])
  // Same for the engine's callbacks: a parent passing one inline (a new
  // function every render) tore the engine down on every re-render. Only
  // whether each is given changes how the engine is built.
  const callbacksRef = useRef({ onDeliveryStruggling, onSeekableEndUpdate, onLiveLost, onAudioLanguage })
  useEffect(() => {
    callbacksRef.current = { onDeliveryStruggling, onSeekableEndUpdate, onLiveLost, onAudioLanguage }
  }, [onDeliveryStruggling, onSeekableEndUpdate, onLiveLost, onAudioLanguage])
  const escalates = Boolean(onDeliveryStruggling)
  const reportsSeekableEnd = Boolean(onSeekableEndUpdate)
  const reportsLiveLost = Boolean(onLiveLost)

  // Hand the element to the owner (custom controls). Mount-scoped: the
  // <video> itself persists across engine swaps, so this fires once.
  useEffect(() => {
    onVideoElement?.(videoRef.current)
    return () => onVideoElement?.(null)
  }, [onVideoElement])

  useEffect(() => {
    const video = videoRef.current
    if (!video) return undefined

    const updateNativeTracks = () => {
      const videoWithTracks = video as VideoWithTracks
      setAudioTracks(audioOptionsFromVideo(videoWithTracks))
      setSubtitleTracks(subtitleOptionsFromVideo(video))
      setSelectedAudio(selectedAudioFromVideo(videoWithTracks))
      setSelectedSubtitle(selectedSubtitleFromVideo(video))
    }

    const onLoadedMetadata = () => {
      // Under hls.js the engine owns the track lists; the element's native
      // lists are empty in Chrome and would wipe them.
      if (!hlsRef.current) updateNativeTracks()
      // The viewer's audio language (playbackPrefs), applied once the native
      // track list is known (hls.js grants apply it on AUDIO_TRACKS_UPDATED).
      const audio = (video as VideoWithTracks).audioTracks
      if (preferredAudioLanguage && audio && audio.length > 1) {
        const i = preferredTrackIndex(Array.from({ length: audio.length }, (_, k) => audio[k]), preferredAudioLanguage)
        if (i >= 0 && applyAudioTrack(null, video, i) !== null) setSelectedAudio(i)
      }
      if (!hlsRef.current) callbacksRef.current.onAudioLanguage?.(nativeAudioLanguage(video))
      if (startPositionSecs && Number.isFinite(startPositionSecs) && startPositionSecs > 0) {
        video.currentTime = startPositionSecs
      }
    }
    const onTimeUpdate = () => {
      const durationSecs = Number.isFinite(video.duration) ? video.duration : null
      onPositionUpdate?.(video.currentTime, durationSecs)
    }
    const onVideoEnded = () => onEnded?.()
    const onVideoPlaying = () => onPlaying?.()
    video.addEventListener('timeupdate', onTimeUpdate)
    video.addEventListener('ended', onVideoEnded)
    video.addEventListener('playing', onVideoPlaying)
    video.addEventListener('loadedmetadata', onLoadedMetadata)

    return () => {
      video.removeEventListener('timeupdate', onTimeUpdate)
      video.removeEventListener('ended', onVideoEnded)
      video.removeEventListener('playing', onVideoPlaying)
      video.removeEventListener('loadedmetadata', onLoadedMetadata)
    }
  }, [onEnded, onPlaying, onPositionUpdate, startPositionSecs, preferredAudioLanguage])

  useEffect(() => {
    const videoElement = videoRef.current
    if (!videoElement) return undefined
    const video: HTMLVideoElement = videoElement

    let cancelled = false
    let cleanupEngine: (() => void) | undefined
    const onDeliveryStruggling = escalates ? () => callbacksRef.current.onDeliveryStruggling?.() : undefined
    const onSeekableEndUpdate = reportsSeekableEnd
      ? (secs: number) => callbacksRef.current.onSeekableEndUpdate?.(secs)
      : undefined
    const onLiveLost = reportsLiveLost ? (reason: LiveLostReason) => callbacksRef.current.onLiveLost?.(reason) : undefined

    const resetTracks = () => {
      setAudioTracks([])
      setSubtitleTracks([])
      setSelectedAudio(0)
      setSelectedSubtitle(-1)
    }

    const resetVideo = () => {
      video.pause()
      video.removeAttribute('src')
      video.load()
    }

    const updateNativeTracks = () => {
      const videoWithTracks = video as VideoWithTracks
      setAudioTracks(audioOptionsFromVideo(videoWithTracks))
      setSubtitleTracks(subtitleOptionsFromVideo(video))
      setSelectedAudio(selectedAudioFromVideo(videoWithTracks))
      setSelectedSubtitle(selectedSubtitleFromVideo(video))
    }

    async function setup() {
      setError(null)
      resetTracks()
      hlsRef.current = null

      if (grant.delivery === 'progressive') {
        video.src = grant.url
        updateNativeTracks()
        if (onDeliveryStruggling) {
          const escalator = createProgressiveStallEscalator({
            video,
            onEscalate: onDeliveryStruggling,
            isCancelled: () => cancelled,
          })
          // A file the browser can't decode (or a container/codec it rejects)
          // leaves a dead player; the transcoder's HLS path can still play it.
          // MediaError codes 3 (MEDIA_ERR_DECODE) and 4 (MEDIA_ERR_SRC_NOT_SUPPORTED).
          const onVideoError = () => {
            const code = video.error?.code
            if (!cancelled && (code === 3 || code === 4)) onDeliveryStruggling()
          }
          video.addEventListener('waiting', escalator.onStall)
          video.addEventListener('stalled', escalator.onStall)
          video.addEventListener('playing', escalator.onProgress)
          video.addEventListener('timeupdate', escalator.onProgress)
          video.addEventListener('error', onVideoError)
          cleanupEngine = () => {
            escalator.cleanup()
            video.removeEventListener('waiting', escalator.onStall)
            video.removeEventListener('stalled', escalator.onStall)
            video.removeEventListener('playing', escalator.onProgress)
            video.removeEventListener('timeupdate', escalator.onProgress)
            video.removeEventListener('error', onVideoError)
          }
        }
        if (autoPlay) safePlay(video)
        return
      }

      if (grant.delivery === 'hls') {
        const Hls = (await import('hls.js')).default
        if (cancelled) return

        const engine = selectHlsEngine(Hls.isSupported(), video.canPlayType('application/vnd.apple.mpegurl'))
        if (engine === 'native') {
          video.src = grant.url
          updateNativeTracks()
          if (autoPlay) safePlay(video)
          return
        }
        if (engine === 'unsupported') {
          setError('HLS playback is not supported in this browser.')
          return
        }
        // engine === 'mse' — drive the <video> through hls.js below.
        const live = !vodHls && grant.source !== 'tuner' && grant.earlyStart === true && isLiveRemux(grant.url)
        const sourceUrl = live ? withEarlyStart(grant.url) : grant.url

        // The last error response's body, read as it arrives: hls.js can abort
        // the XHR on a 4xx/5xx before handing over the error, and an aborted
        // XHR's responseText is empty, so the server's reason (an off-air
        // channel's channel_offline_upstream) would be lost to a race.
        let lastErrorResponse: { code: number; body: string } | null = null
        const cushion = live ? createLiveCushion({ video, isCancelled: () => cancelled }) : null
        const hold =
          live && autoPlay
            ? createLiveHold({ video, edge: () => hls.latestLevelDetails?.edge, play: () => safePlay(video) })
            : null
        const hls: HlsInstance = new Hls({
          ...buildHlsConfig(vodHls, grant.source === 'tuner'),
          ...(cushion && {
            pLoader: withPromptPlaylists(
              Hls.DefaultConfig.loader as HlsConfig['pLoader'] & {},
              () => hold?.isHolding() || cushion.isThin(),
              (secs) => hold?.onListed(secs),
            ),
          }),
          xhrSetup: (xhr: XMLHttpRequest, url: string) => {
            // A packaged TV authenticates every playlist, segment and key
            // request with its device token (never sent to another origin).
            const authorization = mediaAuthorization(url)
            if (authorization) {
              if (xhr.readyState === 0) xhr.open('GET', url, true)
              xhr.setRequestHeader('Authorization', authorization)
            }
            xhr.addEventListener('readystatechange', () => {
              // A segment request is an arraybuffer, and reading its
              // responseText throws: every refused segment was a page error.
              if (xhr.responseType !== '' && xhr.responseType !== 'text') return
              if (xhr.readyState >= 3 && xhr.status >= 400 && xhr.responseText) {
                lastErrorResponse = { code: xhr.status, body: xhr.responseText }
              }
            })
          },
        })
        hlsRef.current = hls

        // A live antenna channel, or a recording of one.
        const antenna = grant.source === 'tuner' || grant.url.includes('/api/dvr/')
        const updateHlsTracks = () => {
          if (cancelled) return
          setAudioTracks(hls.audioTracks.map((track, id) => ({ id, label: labelForTrack(track, id) })))
          setSubtitleTracks([
            ...hls.subtitleTracks.map((track, id) => ({ id, label: labelForTrack(track, id) })),
            ...(antenna ? captionOptionsFromVideo(video) : []),
          ])
          setSelectedAudio(hls.audioTrack)
          const showing = Array.from(video.textTracks ?? []).findIndex(
            (t) => t.kind === 'captions' && t.mode === 'showing',
          )
          setSelectedSubtitle(showing >= 0 ? CAPTIONS_ID + showing : hls.subtitleTrack)
          callbacksRef.current.onAudioLanguage?.(hls.audioTracks[hls.audioTrack]?.lang || null)
        }
        // Captions turn up when the first one is decoded, and can be switched
        // from the browser's own controls.
        const textTracks = video.textTracks as TextTrackList | undefined
        textTracks?.addEventListener?.('addtrack', updateHlsTracks)
        textTracks?.addEventListener?.('change', updateHlsTracks)
        const tunerCushion = grant.source === 'tuner' ? createTunerCushion(video) : null
        const unstick = tunerCushion ? createUnstick(video) : null
        if (tunerCushion) video.addEventListener('timeupdate', tunerCushion)
        if (unstick) video.addEventListener('waiting', unstick.onWaiting)

        hls.on(Hls.Events.MANIFEST_PARSED, updateHlsTracks)
        hls.on(Hls.Events.AUDIO_TRACKS_UPDATED, updateHlsTracks)
        hls.on(Hls.Events.AUDIO_TRACK_SWITCHED, updateHlsTracks)
        hls.on(Hls.Events.SUBTITLE_TRACKS_UPDATED, updateHlsTracks)
        // A local-media master lists the title's audio tracks as alternate
        // renditions: start on the viewer's audio language, as Apple does.
        // Once per engine, so a later track-list refresh never overrides a
        // pick the viewer made in the Audio menu.
        let audioPreferenceApplied = false
        hls.on(Hls.Events.AUDIO_TRACKS_UPDATED, () => {
          const preferred = preferredAudioRef.current
          if (cancelled || audioPreferenceApplied || !preferred || hls.audioTracks.length < 2) return
          audioPreferenceApplied = true
          const i = preferredTrackIndex(
            hls.audioTracks.map((t) => ({ language: t.lang, label: t.name })),
            preferred,
          )
          if (i >= 0 && i !== hls.audioTrack) {
            hls.audioTrack = i
            setSelectedAudio(i)
          }
        })

        // Fatal-error recovery. Without this a transient manifest/segment error
        // — e.g. a transcoder still emitting its first segment (HTTP 503 during
        // warm-up) — leaves a blank <video> with no feedback. Retry network
        // errors (reloading the manifest), run the documented media-error
        // recovery ladder, and only give up with a visible message after a
        // bounded number of attempts.
        const fatal = createFatalHlsErrorHandler({
          hls: {
            // Before the manifest parses, startLoad() has nothing to resume and
            // the player would hang on a startup retry; reload the source.
            startLoad: () => (hls.levels.length > 0 ? hls.startLoad() : hls.loadSource(sourceUrl)),
            recoverMediaError: () => hls.recoverMediaError(),
            swapAudioCodec: () => hls.swapAudioCodec(),
            destroy: () => hls.destroy(),
          },
          isCancelled: () => cancelled,
          setError,
          onLost: onLiveLost,
        })
        hls.on(Hls.Events.ERROR, (_evt, data) => {
          if (cancelled || !data.fatal) return
          const rawResponse = (data as { response?: { code?: number; text?: string } }).response
          // hls.js puts the HTTP statusText in response.text, never the body; the
          // server's reason (channel_offline_upstream) is only in the XHR's body.
          const xhr = (data as { networkDetails?: unknown }).networkDetails
          const body =
            (xhr instanceof XMLHttpRequest && (xhr.responseType === '' || xhr.responseType === 'text')
              ? xhr.responseText
              : undefined) ||
            (lastErrorResponse && lastErrorResponse.code === rawResponse?.code ? lastErrorResponse.body : undefined)
          const response = rawResponse
            ? { code: rawResponse.code, text: body || rawResponse.text }
            : undefined
          fatal.onFatalError(
            data.type === Hls.ErrorTypes.NETWORK_ERROR
              ? 'network'
              : data.type === Hls.ErrorTypes.MEDIA_ERROR
                ? 'media'
                : 'other',
            response,
          )
        })
        // Refill the network-retry budget on real progress and switch the
        // exhaustion copy to the mid-watch message once playback has begun.
        const onFatalProgress = () => fatal.notifyProgress()
        video.addEventListener('playing', onFatalProgress)
        video.addEventListener('timeupdate', onFatalProgress)

        // Buffer-underrun stall watchdog for the hls.js path. hls.js does
        // not surface a fatal ERROR on a simple underrun — it just stalls
        // and fires `waiting` on the <video>. Without this, a brief
        // cloudflared jitter can freeze the player silently for up to 64 s
        // (fragLoadingMaxRetry × fragLoadingMaxRetryTimeout) before a fatal
        // error surfaces. The watchdog calls startLoad() after 4 s of
        // no-progress, matching the mpegts recovery pattern.
        const stallWatchdog = createHlsStallWatchdog({
          hls,
          video,
          isCancelled: () => cancelled,
        })

        // Full-length timeline from the first frame: pin MediaSource.duration
        // to the grant's known total instead of letting it creep up with the
        // growing transcode playlist (see createHlsDurationPin).
        if (pinnedDurationSecs != null && Number.isFinite(pinnedDurationSecs) && pinnedDurationSecs > 0) {
          const durationPin = createHlsDurationPin({
            durationSecs: pinnedDurationSecs,
            isCancelled: () => cancelled,
          })
          hls.on(Hls.Events.MEDIA_ATTACHED, durationPin.onMediaAttached)
          hls.on(Hls.Events.LEVEL_UPDATED, durationPin.onLevelUpdated)
        }
        // Report the produced edge (last fragment end) so app controls can
        // re-grant a forward seek past what ffmpeg has transcoded. totalduration
        // is the sum of fragment durations — the produced length of the 0-based
        // VOD EVENT playlist. hls.destroy() in cleanupEngine drops this listener.
        if (onSeekableEndUpdate) {
          hls.on(
            Hls.Events.LEVEL_UPDATED,
            (_evt: unknown, data: { details: { totalduration?: number } }) => {
              const edge = data.details.totalduration
              if (typeof edge === 'number' && Number.isFinite(edge)) onSeekableEndUpdate(edge)
            },
          )
        }
        video.addEventListener('waiting', stallWatchdog.onStall)
        video.addEventListener('stalled', stallWatchdog.onStall)
        video.addEventListener('playing', stallWatchdog.onProgress)
        video.addEventListener('timeupdate', stallWatchdog.onProgress)

        if (cushion) {
          const alignStart = () => {
            if (alignLiveStart(video)) hls.off(Hls.Events.FRAG_BUFFERED, alignStart)
          }
          hls.on(Hls.Events.FRAG_BUFFERED, alignStart)
          for (const e of CUSHION_PROGRESS) video.addEventListener(e, cushion.onProgress)
          for (const e of CUSHION_INTERRUPT) video.addEventListener(e, cushion.onInterrupt)
        }

        attachHlsSource(hls, Hls.Events, video, sourceUrl, vodHls || grant.source === 'tuner')
        cleanupEngine = () => {
          stallWatchdog.cleanup()
          textTracks?.removeEventListener?.('addtrack', updateHlsTracks)
          textTracks?.removeEventListener?.('change', updateHlsTracks)
          if (tunerCushion) {
            video.removeEventListener('timeupdate', tunerCushion)
            video.playbackRate = 1
          }
          if (unstick) {
            video.removeEventListener('waiting', unstick.onWaiting)
            unstick.stop()
          }
          video.removeEventListener('waiting', stallWatchdog.onStall)
          video.removeEventListener('stalled', stallWatchdog.onStall)
          video.removeEventListener('playing', stallWatchdog.onProgress)
          video.removeEventListener('timeupdate', stallWatchdog.onProgress)
          video.removeEventListener('playing', onFatalProgress)
          video.removeEventListener('timeupdate', onFatalProgress)
          hold?.cleanup()
          if (cushion) {
            for (const e of CUSHION_PROGRESS) video.removeEventListener(e, cushion.onProgress)
            for (const e of CUSHION_INTERRUPT) video.removeEventListener(e, cushion.onInterrupt)
            cushion.cleanup()
          }
          hls.destroy()
        }
        updateHlsTracks()
        if (autoPlay) safePlay(video)
        // WebKit lets an element play without a click once a click has played
        // it: take that now, while the viewer's click still counts.
        if (hold) video.pause()
        return
      }

      const mpegtsModule = (await import('mpegts.js')) as unknown as {
        default: {
          isSupported: () => boolean
          createPlayer: (mds: object, config?: object) => MpegtsPlayer
          Events: Record<string, string>
          ErrorTypes: Record<string, string>
        }
      }
      const mpegts = mpegtsModule.default
      if (cancelled) return
      if (!mpegts.isSupported()) {
        setError('MPEG-TS playback is not supported in this browser.')
        return
      }

      // Live MPEG-TS reaches the browser via backend proxy → cloudflared
      // tunnel → CF edge — a path with real jitter. The config favors a
      // resilient buffer over minimal latency; the recovery + stall watchdog
      // below turn a transient underrun into a brief reconnect instead of
      // the frozen "spinner of death".
      //   - enableStashBuffer (~1 MB): the jitter shock-absorber. Without
      //     it the demuxer starves on every hiccup.
      //   - liveBufferLatencyChasing: FALSE. When true, mpegts.js hard-SEEKS
      //     the playhead toward the live edge whenever latency grows — a
      //     ~6s MSE-flushing jump that itself reads as a freeze (and a wider
      //     window makes the jump bigger). We'd rather drift a few seconds
      //     behind live (fine for IPTV) and stay smooth.
      //   - enableWorker: demux off the main thread.
      //   - fixAudioTimestampGap: ride over occasional upstream TS gaps.
      const player: MpegtsPlayer = mpegts.createPlayer(
        { type: 'mpegts', isLive: !finite, url: grant.url },
        {
          enableWorker: true,
          enableStashBuffer: true,
          stashInitialSize: 1024,
          lazyLoad: false,
          lazyLoadMaxDuration: 0,
          deferLoadAfterSourceOpen: false,
          liveBufferLatencyChasing: false,
          autoCleanupSourceBuffer: true,
          autoCleanupMaxBackwardDuration: 30,
          autoCleanupMinBackwardDuration: 10,
          fixAudioTimestampGap: true,
          reuseRedirectedURL: true,
          // Sent by the loader on the main thread and in the worker alike.
          ...(mediaAuthorization(grant.url) ? { headers: { Authorization: mediaAuthorization(grant.url) as string } } : {}),
        },
      )

      // ── Recovery + stall watchdog ───────────────────────────────────────
      // A silent bandwidth underrun fires the video element's `waiting`
      // event but NOT mpegts' ERROR — so without a watchdog the player just
      // freezes on the spinner forever (the "smooth ~10s then dies" symptom).
      // Both the ERROR path and a sustained stall funnel into recover(),
      // which reloads the engine to resume at the live edge, with exponential
      // backoff so a jitter burst can't burn the whole budget in seconds, and
      // a reset after a stable playing window so a later blip starts fresh.
      let recoveries = 0
      let recovering = false
      let stallTimer: number | null = null
      let stableTimer: number | null = null
      let stallMark = 0
      let escalated = false
      const RECOVERY_CAP = 8

      const recover = () => {
        if (cancelled || recovering) return
        // A raw TS the in-browser demuxer cannot keep in sync (mpegts.js logs
        // "sync_byte ... not 0x47" and freezes ~7s in, no ERROR event) never
        // heals by reloading. After one failed reload hand the channel to the
        // server's ffmpeg remux (HLS), which re-syncs the packets, instead of
        // burning the reload budget on the same frozen picture.
        if (onDeliveryStruggling && recoveries >= 1 && !escalated) {
          escalated = true
          onDeliveryStruggling()
          return
        }
        if (recoveries >= RECOVERY_CAP) {
          setError('Live stream interrupted. Close and re-open the channel to retry.')
          return
        }
        recovering = true
        const delay = Math.min(500 * 2 ** recoveries, 8000)
        recoveries += 1
        window.setTimeout(() => {
          if (cancelled) return
          try {
            player.unload()
            player.load()
            playEngine(player)
          } catch {
            /* a later waiting/error will retry */
          }
          recovering = false
        }, delay)
      }

      const clearStall = () => {
        if (stallTimer !== null) {
          window.clearTimeout(stallTimer)
          stallTimer = null
        }
      }
      const onStall = () => {
        if (stallTimer !== null || recovering) return
        stallMark = video.currentTime
        // Give the buffer a few seconds to refill on its own; only force a
        // live-edge reload if the playhead genuinely hasn't advanced.
        stallTimer = window.setTimeout(() => {
          stallTimer = null
          if (cancelled) return
          if (video.currentTime <= stallMark + 0.1) recover()
        }, 4000)
      }
      const onProgress = () => {
        clearStall()
        if (stableTimer === null) {
          stableTimer = window.setTimeout(() => {
            recoveries = 0
            stableTimer = null
          }, 12000)
        }
      }

      if (finite) {
        // A reload restarts a finite programme from the top, so fail visibly instead.
        player.on(mpegts.Events.ERROR, () => {
          if (!cancelled) setError('Playback failed. Close and re-open the programme to retry.')
        })
      } else {
        player.on(mpegts.Events.ERROR, () => {
          if (cancelled) return
          recover()
        })
        video.addEventListener('waiting', onStall)
        video.addEventListener('stalled', onStall)
        video.addEventListener('playing', onProgress)
        video.addEventListener('timeupdate', onProgress)
      }

      player.attachMediaElement(video)
      player.load()
      cleanupEngine = () => {
        clearStall()
        if (stableTimer !== null) window.clearTimeout(stableTimer)
        video.removeEventListener('waiting', onStall)
        video.removeEventListener('stalled', onStall)
        video.removeEventListener('playing', onProgress)
        video.removeEventListener('timeupdate', onProgress)
        player.unload()
        player.detachMediaElement()
        player.destroy()
      }
      updateNativeTracks()
      if (autoPlay) playEngine(player)
    }

    void setup()

    return () => {
      cancelled = true
      cleanupEngine?.()
      hlsRef.current = null
      resetVideo()
      resetTracks()
    }
  }, [autoPlay, grant, vodHls, pinnedDurationSecs, escalates, reportsSeekableEnd, reportsLiveLost, finite, reloadNonce])

  const chooseAudioTrack = (trackId: number) => {
    const applied = applyAudioTrack(
      hlsRef.current,
      videoRef.current as VideoWithTracks | null,
      trackId,
    )
    if (applied !== null) setSelectedAudio(applied)
    // hls.js reports its own switch (AUDIO_TRACK_SWITCHED).
    if (!hlsRef.current && videoRef.current) onAudioLanguage?.(nativeAudioLanguage(videoRef.current))
  }

  const chooseSubtitleTrack = (trackId: number) => {
    if (hlsRef.current && videoRef.current) {
      setCaptionTrack(videoRef.current, trackId)
      if (trackId >= CAPTIONS_ID) {
        hlsRef.current.subtitleTrack = -1
        setSelectedSubtitle(trackId)
        return
      }
    }
    const applied = applySubtitleTrack(hlsRef.current, videoRef.current, trackId)
    if (applied !== null) setSelectedSubtitle(applied)
  }

  // This selector is hls.js-first: chooseSubtitleTrack drives hls.subtitleTrack
  // (in-manifest HLS subs), which is correct for IPTV but cannot reach a native
  // sidecar <track> on the MSE path. When the app draws its own controls
  // (nativeControls=false — the local-media MediaPlayer), MediaControls has the
  // subtitle menu and the owner passes the choice in as `subtitle`, so suppress
  // this duplicate, non-functional-for-sidecar selector. IPTV (nativeControls=true)
  // keeps it for genuine in-manifest subtitle tracks.
  const showSubtitleSelect = nativeControls && subtitleTracks.length > 0

  const [trackSlot, setTrackSlot] = useState<Element | null>(null)
  // Runs after every render on purpose: the bar (and its slot) mounts after
  // the <video> does, and goes away with it.
  // eslint-disable-next-line react-hooks/exhaustive-deps -- the setter is a no-op unless the slot changed
  useEffect(() => {
    if (!isTvMode()) return
    const slot = videoRef.current?.closest('.iptv-player-modal')?.querySelector('[data-tv-track-slot]') ?? null
    setTrackSlot((current) => (current === slot ? current : slot))
  })

  // The audio / subtitle pickers. In TV mode they sit inside the control bar,
  // beside the subtitles control (MediaControls leaves a slot for them), so
  // the two things a viewer looks for together are together, and arrow keys
  // move the way the screen reads. Without a bar (live TV) they stay here.
  const trackRow = (audioTracks.length > 0 || showSubtitleSelect) && (
    <div className="iptv-player__controls">
      {audioTracks.length > 0 && (
        <label className="iptv-player__selector">
          Audio
          <select value={selectedAudio} onChange={(e) => chooseAudioTrack(Number(e.target.value))}>
            {audioTracks.map((track) => (
              <option key={track.id} value={track.id}>{track.label}</option>
            ))}
          </select>
        </label>
      )}

      {showSubtitleSelect && (
        <label className="iptv-player__selector">
          Subtitles
          <select value={selectedSubtitle} onChange={(e) => chooseSubtitleTrack(Number(e.target.value))}>
            <option value={-1}>Off</option>
            {subtitleTracks.map((track) => (
              <option key={track.id} value={track.id}>{track.label}</option>
            ))}
          </select>
        </label>
      )}
    </div>
  )

  return (
    <div className="iptv-player">
      <video
        ref={videoRef}
        data-testid="iptv-player-video"
        className="iptv-player__video"
        src={grant.delivery === 'progressive' ? grant.url : undefined}
        controls={nativeControls}
        playsInline
        // Progressive direct play streams the ORIGINAL file over the tunnel;
        // the browser's readahead is the only buffer it gets, and with
        // preload="metadata" Chrome trickles shallow range requests that
        // underrun on any jitter. "auto" tells it to buffer ahead
        // aggressively. MSE deliveries ignore preload (hls.js/mpegts.js own
        // the SourceBuffer), so gating on delivery is about intent, not need.
        preload={grant.delivery === 'progressive' ? 'auto' : 'metadata'}
      >
        {subtitle && <SidecarSubtitleTrack key={`${subtitle.url}@${subtitle.offsetSecs}`} subtitle={subtitle} />}
      </video>

      {trackSlot ? createPortal(trackRow, trackSlot) : trackRow}

      {error && (
        <div className="iptv-player__error" role="alert">
          <p>{error}</p>
          <button
            type="button"
            className="iptv-player__retry"
            onClick={() => {
              setError(null)
              setReloadNonce((n) => n + 1)
            }}
          >
            Retry
          </button>
        </div>
      )}
    </div>
  )
}
