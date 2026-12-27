// Casting, as the app sees it: one controller for the page, holding what is on
// the Cast device and everything the player screens and the "now casting" bar
// can ask of it. Framework-free (React reads it through useCast.ts) and
// injected at the api boundary, so tests drive it with a fake SDK.
//
// Who does what: the receiver owns the stream once loaded (heartbeat, stop,
// see receiver-core.js). This side mints each grant with the page's session,
// saves watch progress, moves to the next episode and mints a new grant when
// the running one dies. When several tabs of the site are open they all see
// the session; only one (a Web Lock) does that upkeep.

import { ApiError } from '../api/errors'
import { nextWatchOrder, watchCursor, type WatchCursor } from '../watchOrder'
import type { MediaEpisode, PlayableKind, PlaybackCaps, PlaybackGrant, WatchEntry, WatchSaveEntry } from '../api/media'
import type { StreamGrant } from '../api/iptv'
import type { PlaybackPrefs } from '../playbackPrefs'
import { episodeQueue, isPlaybackComplete, STILL_WATCHING_AFTER } from '../../components/media/playbackSession'
import { reconnectWaitMs } from '../../components/iptv/liveReconnect'
import {
  CastError,
  castSdk,
  castTitle,
  initCast,
  loadCastSdk,
  onReceiverMessage,
  progressFromStatus,
  requestProducedEdge,
  requestTracks,
  setActiveTracks,
  type CastGrant,
  type CastPrefs,
  type CastSessionLike,
  type CastTracks,
  type MediaSessionLike,
  type ReceiverMessage,
  type RemotePlayerControllerLike,
  type RemotePlayerLike,
} from './castSender'

export type CastTitle =
  | { source: 'media'; kind: PlayableKind; id: number; title: string; episodes?: MediaEpisode[] }
  | { source: 'live'; id: string; title: string; guideCategoryIds: number[]; favorites: number[] }

/** off: no session. connecting: the device picker is up. idle: connected,
 *  nothing playing. error: connected, the title did not play. lost: the session
 *  ended without being asked to; the viewer can pick up here. */
export type CastPhase = 'off' | 'connecting' | 'loading' | 'playing' | 'idle' | 'error' | 'lost'

export type CastSnapshot = {
  /** Configured, supported by the browser, and a device is on the network. */
  available: boolean
  phase: CastPhase
  device: string | null
  title: CastTitle | null
  paused: boolean
  buffering: boolean
  positionSecs: number
  durationSecs: number | null
  volume: number
  muted: boolean
  canSetVolume: boolean
  tracks: CastTracks | null
  error: string | null
  /** The title on screen reached its end. */
  finished: boolean
  panelOpen: boolean
  /** Casting stopped: play this here, from there. Cleared by takeLocal(). */
  local: { title: CastTitle; positionSecs: number } | null
}

export type CastDeps = {
  appId: () => string | null
  serverUrl: () => string
  media: {
    playback: (kind: PlayableKind, id: number, caps?: PlaybackCaps, startSecs?: number, forceHls?: boolean) => Promise<PlaybackGrant>
    saveWatch: (entry: WatchSaveEntry) => Promise<unknown>
    flushWatch: (entry: WatchSaveEntry) => void
    watch: () => Promise<WatchEntry[]>
    stop: (url: string) => unknown
  }
  iptv: {
    grantLive: (streamId: string) => Promise<StreamGrant>
    killSession: (sessionId: string) => Promise<unknown>
  }
  prefs: () => PlaybackPrefs
}

type Record_ = {
  sub: string
  title: CastTitle
  startSecs: number
  delivery: 'progressive' | 'hls'
  durationSecs: number | null
  /** The sender saves progress. Never attach this cursor to receiver data. */
  cursor?: WatchCursor | null
  /** Live only: the tuner slot to free. */
  sessionId?: string
}

/** What this page knows about the title on the device. `mine`: started by this
 *  member in this browser, so its progress is theirs to save. */
type Running = Omit<Record_, 'sub'> & { mine: boolean }

const RECORD_KEY = 'eex.cast'
const SAVE_INTERVAL_MS = 10_000
/** A forward jump up to this far is plain buffering; past it, ask first. */
const NEAR_SEEK_SECS = 30
/** As MediaControls: a target this close past the edge is worth waiting for. */
const EDGE_EPSILON_SECS = 5
/** How long the SDK gets to find a running session after a page load. */
const REJOIN_MS = 15_000
const SETTLED_SECS = 30
const MEDIA_RETRY_WAITS_MS = [0, 3_000]

const OFF: CastSnapshot = {
  available: false,
  phase: 'off',
  device: null,
  title: null,
  paused: false,
  buffering: false,
  positionSecs: 0,
  durationSecs: null,
  volume: 1,
  muted: false,
  canSetVolume: false,
  tracks: null,
  error: null,
  finished: false,
  panelOpen: false,
  local: null,
}

export function castErrorText(err: unknown): string {
  if (err instanceof ApiError) {
    if (err.status === 401) return 'Your session expired. Sign in again, then cast.'
    if (err.status === 403) return 'Your account can’t play this title.'
    if (err.status === 404) return 'That title is no longer in the library.'
    if (err.status === 429) return 'All playback slots are in use. Close another stream, then try again.'
    return 'The server couldn’t start this title. Try again.'
  }
  switch (err instanceof CastError ? err.code : '') {
    case 'no_session':
      return 'The Cast device disconnected.'
    case 'unsupported_delivery':
      return 'This stream can’t be cast.'
    case 'grant_foreign_origin':
    case 'bad_grant':
    case 'bad_server_url':
      return 'The Cast device refused the stream address.'
    case 'expired':
      return 'The Cast device lost the stream.'
    default:
      return 'The Cast device couldn’t play this. Try again.'
  }
}

const sameTitle = (a: CastTitle | null, b: CastTitle | null) =>
  !!a && !!b && a.source === b.source && String(a.id) === String(b.id) && (a.source !== 'media' || b.source !== 'media' || a.kind === b.kind)

/** A fresh grant only helps when the server or the network failed; a refusal
 *  won't change by asking again. */
const isTransient = (err: unknown) => (err instanceof ApiError ? err.status === 0 || err.status >= 500 : !(err instanceof CastError))

const sleep = (ms: number) => new Promise<void>((done) => setTimeout(done, ms))

function readRecord(): Record_ | null {
  try {
    const r = JSON.parse(localStorage.getItem(RECORD_KEY) ?? 'null') as Record_ | null
    return r && typeof r === 'object' && r.title && typeof r.sub === 'string' ? r : null
  } catch {
    return null
  }
}

function writeRecord(record: Record_ | null): void {
  try {
    if (record) localStorage.setItem(RECORD_KEY, JSON.stringify(record))
    else localStorage.removeItem(RECORD_KEY)
  } catch {
    /* storage unavailable: a reload then falls back to the device's status */
  }
}

/** The episode after (or before) the one casting, in show order. */
export function castNeighbours(title: CastTitle | null): { prev: MediaEpisode | null; next: MediaEpisode | null } {
  if (title?.source !== 'media' || title.kind !== 'episode' || !title.episodes) return { prev: null, next: null }
  const { prev, next } = episodeQueue(title.episodes, title.id)
  return { prev, next }
}

/** "Show — S01E02 · Name" for a neighbour, from the current title's own label
 *  (EpisodePicker's episodeLabel wrote it). */
function labelFor(current: string, ep: MediaEpisode): string {
  const code = `S${String(ep.season).padStart(2, '0')}E${String(ep.episode).padStart(2, '0')}`
  const show = current.replace(/ — S\d+E\d+.*$/, '')
  return ep.title ? `${show} — ${code} · ${ep.title}` : `${show} — ${code}`
}

export type CastController = ReturnType<typeof createCastController>

export function createCastController(deps: CastDeps) {
  let snapshot = OFF
  const listeners = new Set<() => void>()
  const savedListeners = new Set<() => void>()

  let ready: Promise<boolean> | null = null
  let remote: RemotePlayerLike | null = null
  let remoteControl: RemotePlayerControllerLike | null = null
  /** The member signed in to this page; only their own cast is resumed. */
  let user: string | null = null
  let session: CastSessionLike | null = null
  let offMessages: (() => void) | null = null
  let media: MediaSessionLike | null = null
  let record: Running | null = null
  /** Bumped by everything that changes what should be on the device; an older
   *  async step that finds it moved on drops out. */
  let op = 0
  let loading: { title: CastTitle; startSecs: number } | null = null
  let endingHere = false
  let leader = false
  let releaseLock: (() => void) | null = null
  let failures = 0
  let settleFrom = 0
  let lastSavedAt = 0
  let holdClockUntil = 0
  let unattended = 0
  /** Track choices made on the panel, carried to the next grant. */
  let chosen: CastPrefs = {}

  const set = (patch: Partial<CastSnapshot>) => {
    snapshot = { ...snapshot, ...patch }
    listeners.forEach((l) => l())
  }

  // --- upkeep only one tab does ----------------------------------------------

  const lead = () => {
    if (leader || releaseLock) return
    const locks = typeof navigator === 'undefined' ? undefined : navigator.locks
    if (!locks) {
      leader = true
      return
    }
    let released = false
    releaseLock = () => {
      released = true
    }
    void locks
      .request('eex.cast', () => {
        if (released) return undefined
        leader = true
        return new Promise<void>((done) => {
          releaseLock = done
        })
      })
      .catch(() => undefined)
  }
  const unlead = () => {
    leader = false
    releaseLock?.()
    releaseLock = null
  }

  const progress = (): WatchSaveEntry | null => {
    const { title, positionSecs, durationSecs } = snapshot
    if (!record?.mine || title?.source !== 'media' || positionSecs <= 0) return null
    const cursor = record.cursor
    // Another tab may have held the leader lock while this one was idle.
    const stored = cursor && readRecord()
    const persisted = stored?.cursor
    const same = cursor && persisted && persisted.epoch === cursor.epoch && stored.sub === user
    if (same && Number.isSafeInteger(persisted.sequence)) {
      cursor.sequence = Math.max(cursor.sequence, persisted.sequence)
    }
    const order = nextWatchOrder(cursor)
    if (same) writeRecord({ ...stored, cursor })
    return { kind: title.kind, id: title.id, positionSecs, durationSecs, completed: isPlaybackComplete(positionSecs, durationSecs), ...order }
  }
  const save = (force = false, completed?: boolean) => {
    const now = Date.now()
    if (!force && (!leader || now - lastSavedAt < SAVE_INTERVAL_MS)) return
    const entry = progress()
    if (!entry) return
    lastSavedAt = now
    void deps.media
      .saveWatch(completed ? { ...entry, completed } : entry)
      .then(() => savedListeners.forEach((l) => l()))
      .catch(() => undefined)
  }
  const onPageHide = () => {
    const entry = leader && snapshot.phase === 'playing' ? progress() : null
    if (entry) deps.media.flushWatch(entry)
  }

  // --- the device's own state ------------------------------------------------

  const onRemoteChange = () => {
    if (!remote || !session) return
    const patch: Partial<CastSnapshot> = {
      volume: remote.volumeLevel,
      muted: remote.isMuted,
      canSetVolume: remote.canControlVolume,
    }
    if (snapshot.phase === 'playing' && remote.isMediaLoaded && record) {
      patch.paused = remote.isPaused
      patch.buffering = remote.playerState === 'BUFFERING'
      if (Date.now() >= holdClockUntil) {
        patch.positionSecs = progressFromStatus({
          delivery: record.delivery,
          startSecs: record.startSecs,
          currentTime: remote.currentTime,
          grantDurationSecs: record.durationSecs,
        }).positionSecs
      }
    }
    if ((Object.keys(patch) as Array<keyof CastSnapshot>).some((k) => patch[k] !== snapshot[k])) set(patch)
    if (snapshot.phase === 'playing' && !remote.isPaused) {
      if (Math.abs(snapshot.positionSecs - settleFrom) > SETTLED_SECS) failures = 0
      save()
    }
    // A tab that joined (or reloaded) before the first status arrived.
    if (snapshot.phase === 'idle' && !record && remote.isMediaLoaded) adopt()
  }

  const onMediaUpdate = (alive = true) => {
    const m = media
    if (!m || (alive && m.playerState !== 'IDLE') || snapshot.phase !== 'playing') return
    // A status that vanished without a reason: the position tells the end of
    // the title from a stop.
    const unexplained = isPlaybackComplete(snapshot.positionSecs, snapshot.durationSecs) ? 'FINISHED' : 'CANCELLED'
    switch (m.idleReason ?? unexplained) {
      case 'FINISHED':
        // A live channel has no end: the feed dropped.
        if (snapshot.title?.source === 'live') void recover('expired')
        else void onFinished()
        return
      case 'ERROR':
        void recover('load_failed')
        return
      case 'CANCELLED':
        // Stopped with the TV remote or from another phone.
        save(true)
        freeTuner()
        record = null
        op += 1
        set({ phase: 'idle', finished: false, buffering: false })
        return
      default:
        // INTERRUPTED: another title replaced it; its own status follows.
        if (!loading) {
          record = null
          set({ phase: 'idle', title: null })
        }
    }
  }

  const watchMedia = () => {
    media?.removeUpdateListener?.(onMediaUpdate)
    media = session?.getMediaSession?.() ?? null
    media?.addUpdateListener(onMediaUpdate)
  }

  const onMessage = (msg: ReceiverMessage) => {
    if (msg.type === 'tracks') {
      const { audio, text, activeAudio, activeText } = msg
      set({ tracks: { audio, text, activeAudio, activeText } })
    } else if (msg.type === 'session_lost' && snapshot.phase === 'playing') {
      void recover('expired')
    }
  }

  /** Take over a title already on the device: after a reload, or cast from
   *  another tab. */
  const adopt = () => {
    const status = session?.getMediaSession?.()
    if (!status?.media || status.playerState === 'IDLE') return
    const data = status.media.customData
    const item = data?.item
    if (!item?.kind || item.id == null) return
    const stored = readRecord()
    const seen: CastTitle =
      item.source === 'iptv'
        ? { source: 'live', id: String(item.id), title: status.media.metadata?.title ?? 'Live TV', guideCategoryIds: [], favorites: [] }
        : { source: 'media', kind: item.kind as PlayableKind, id: Number(item.id), title: status.media.metadata?.title ?? 'Now casting' }
    const known = stored && sameTitle(stored.title, seen) ? stored : null
    record = {
      mine: known != null,
      title: known?.title ?? seen,
      startSecs: data?.startSecs ?? known?.startSecs ?? 0,
      delivery: data?.delivery ?? known?.delivery ?? 'progressive',
      durationSecs: data?.durationSecs ?? known?.durationSecs ?? null,
      sessionId: known?.sessionId,
      cursor: known?.cursor,
    }
    watchMedia()
    failures = 0
    lastSavedAt = Date.now()
    set({ phase: 'playing', title: record.title, durationSecs: record.durationSecs, error: null, finished: false, tracks: null })
    onRemoteChange()
    settleFrom = snapshot.positionSecs
    if (session) requestTracks(session)
  }

  const attach = () => {
    const { context } = castSdk()
    const current = context.getCurrentSession()
    if (!current || current === session) return
    // Someone else signed in on this browser since: not their cast to run.
    const stored = readRecord()
    if (stored && user && stored.sub !== user) {
      writeRecord(null)
      context.endCurrentSession(false)
      return
    }
    offMessages?.()
    session = current
    offMessages = onReceiverMessage(current, onMessage)
    lead()
    set({
      device: current.getCastDevice?.()?.friendlyName || 'your TV',
      ...(loading ? {} : { phase: 'idle' as const, error: null }),
    })
    if (!loading) adopt()
    onRemoteChange()
  }

  const detach = () => {
    offMessages?.()
    offMessages = null
    media?.removeUpdateListener?.(onMediaUpdate)
    media = null
    session = null
    record = null
    loading = null
    chosen = {}
    writeRecord(null)
    unlead()
  }

  /** Give the live channel's provider connection back. */
  const freeTuner = async () => {
    const sid = record?.sessionId
    if (!sid) return
    record!.sessionId = undefined
    await deps.iptv.killSession(sid).catch(() => undefined)
  }

  const onSessionEnded = () => {
    if (!session || endingHere) return
    op += 1
    const { title, positionSecs, phase } = snapshot
    const unfinished = title && phase !== 'idle'
    if (unfinished && leader) save(true)
    void freeTuner()
    detach()
    set({
      ...OFF,
      available: snapshot.available,
      ...(unfinished ? { phase: 'lost' as const, device: snapshot.device, title, positionSecs, durationSecs: snapshot.durationSecs } : {}),
    })
  }

  // --- playing ---------------------------------------------------------------

  const loadPrefs = (title: CastTitle, subtitles?: boolean): CastPrefs => {
    if (title.source === 'live') return {}
    const p = deps.prefs()
    const on = subtitles ?? (p.subtitleMode === 'always' || undefined)
    return {
      ...(p.audioLanguage ? { audioLanguage: p.audioLanguage } : {}),
      ...(on != null ? { subtitles: on } : {}),
      ...(on ? { subtitleLanguage: p.subtitleLanguage } : {}),
      ...chosen,
    }
  }

  type PlayOptions = {
    /** Local playback being torn down: its slot is free once this settles. */
    after?: Promise<unknown>
    /** Subtitles were showing locally. */
    subtitles?: boolean
    openPanel?: boolean
    forceHls?: boolean
    /** An automatic retry, which must not reset the failure count. */
    retry?: boolean
  }

  /** Put a title on the connected device from `startSecs`. */
  const play = async (title: CastTitle, startSecs = 0, opts: PlayOptions = {}): Promise<void> => {
    const start = title.source === 'live' ? 0 : Math.max(0, Math.floor(startSecs))
    if (loading && sameTitle(loading.title, title) && loading.startSecs === start) return
    const mine = ++op
    const stale = () => mine !== op
    if (snapshot.phase === 'playing' && snapshot.title && !sameTitle(snapshot.title, title)) save(true)
    if (!opts.retry) failures = 0
    if (opts.subtitles !== undefined) chosen = { ...chosen, subtitles: opts.subtitles }
    const again = sameTitle(snapshot.title, title)
    const before = { snapshot, record }
    loading = { title, startSecs: start }
    set({
      phase: 'loading',
      title,
      positionSecs: start,
      durationSecs: again ? snapshot.durationSecs : null,
      tracks: again ? snapshot.tracks : null,
      error: null,
      finished: false,
      paused: false,
      buffering: false,
      local: null,
      ...(opts.openPanel ? { panelOpen: true } : {}),
    })
    const live = title.source === 'live'
    let tuner: string | undefined
    let cursor: WatchCursor | null = null
    try {
      await Promise.race([opts.after ?? Promise.resolve(), sleep(3_000)])
      // One provider connection per member: free the last channel first, or
      // the server hands its slot to the new one and then drops both.
      await freeTuner()
      const { grant } = await castTitle({
        serverUrl: deps.serverUrl(),
        item: title.source === 'live' ? { source: 'iptv', kind: 'live', id: title.id } : { kind: title.kind as 'movie', id: title.id },
        metadata: { title: title.title },
        startSecs: start,
        prefs: loadPrefs(title, opts.subtitles),
        live,
        superseded: stale,
        mintGrant: async (caps) => {
          if (title.source === 'live') {
            const g = await deps.iptv.grantLive(title.id)
            tuner = g.sessionId
            return g
          }
          const mint = async () => {
            const next = await deps.media.playback(title.kind, title.id, caps, start, opts.forceHls)
            cursor = watchCursor(next.watchEpoch)
            return next
          }
          try {
            return await mint()
          } catch (err) {
            // The title on screen may hold the only transcoder slot.
            if (!(err instanceof ApiError) || ![429, 502, 503].includes(err.status) || !remote?.isMediaLoaded || stale()) throw err
            remoteControl?.stop()
            await sleep(500)
            return mint()
          }
        },
        release: (g: CastGrant) => {
          if (g.stopUrl) void deps.media.stop(g.stopUrl)
          if (tuner) void deps.iptv.killSession(tuner).catch(() => undefined)
        },
      })
      if (stale()) return
      loading = null
      record = {
        mine: true,
        title,
        startSecs: start,
        delivery: grant.delivery === 'hls' ? 'hls' : 'progressive',
        durationSecs: live ? null : (grant.durationSecs ?? null),
        sessionId: tuner,
        cursor,
      }
      writeRecord({ ...record, sub: user ?? '' })
      settleFrom = start
      lastSavedAt = Date.now()
      watchMedia()
      set({ phase: 'playing', durationSecs: record.durationSecs })
      onRemoteChange()
    } catch (err) {
      if (stale()) return
      loading = null
      if (opts.retry && isTransient(err)) return void recover('expired')
      record = null
      // Refused before it reached the device, which still plays the last
      // title (or this one, from before a seek): keep driving that.
      if (before.snapshot.phase === 'playing' && before.record && before.record.title.source === 'media' && media?.playerState !== 'IDLE' && remote?.isMediaLoaded) {
        record = before.record
        const { panelOpen } = snapshot
        set({ ...before.snapshot, panelOpen, error: castErrorText(err) })
        return
      }
      if (err instanceof CastError && err.code === 'no_session') {
        set({ ...OFF, available: snapshot.available, phase: 'lost', device: snapshot.device, title, positionSecs: start })
        return
      }
      set({ phase: 'error', error: castErrorText(err), buffering: false })
    }
  }

  /** The stream died under the viewer (expired token, reaped session, a
   *  dropped channel): a fresh grant where it stopped, a few times. */
  const recover = async (code: string) => {
    const { title, positionSecs } = snapshot
    if (!title || !record) return
    const direct = record.delivery === 'progressive'
    const wait = title.source === 'live' ? reconnectWaitMs(failures) : (MEDIA_RETRY_WAITS_MS[failures] ?? null)
    if (!leader || !record.mine || wait == null) {
      save(true)
      void freeTuner()
      record = null
      op += 1
      set({ phase: 'error', error: castErrorText(new CastError(code)), buffering: false })
      return
    }
    failures += 1
    const mine = ++op
    set({ phase: 'loading' })
    await freeTuner()
    await sleep(wait)
    if (mine !== op) return
    // A direct-play file the device choked on goes through the transcoder.
    await play(title, positionSecs, { retry: true, forceHls: direct && code === 'load_failed' })
  }

  const resumeAt = async (kind: PlayableKind, id: number): Promise<number> => {
    const rows = await deps.media.watch().catch(() => [])
    const row = rows.find((r) => r.mediaKind === kind && r.mediaId === id)
    return row && !row.completed ? row.positionSecs : 0
  }

  const playEpisode = async (ep: MediaEpisode) => {
    const { title } = snapshot
    if (title?.source !== 'media') return
    if (snapshot.phase === 'playing') save(true)
    const mine = ++op
    const next: CastTitle = { ...title, id: ep.id, title: labelFor(title.title, ep) }
    const start = await resumeAt(title.kind, ep.id)
    if (mine === op) await play(next, start)
  }

  const onFinished = async () => {
    const { title, durationSecs } = snapshot
    op += 1
    set({ phase: 'idle', finished: true, buffering: false, ...(durationSecs ? { positionSecs: durationSecs } : {}) })
    const mine = leader && record?.mine
    if (mine) save(true, true)
    record = null
    if (!mine) return
    const { next } = castNeighbours(title)
    // As the local player: the third unattended advance in a row waits.
    if (!next || !deps.prefs().autoplayNext || unattended >= STILL_WATCHING_AFTER - 1) return
    unattended += 1
    await playEpisode(next)
  }

  const onSession = (state?: string) => {
    if (state === 'SESSION_STARTED' || state === 'SESSION_RESUMED') attach()
    else if (state === 'SESSION_ENDED') onSessionEnded()
  }

  // --- the public surface ------------------------------------------------------

  /** Load Google's SDK (once) and join any running session. False when casting
   *  is not configured or this browser cannot do it. */
  const prepare = (): Promise<boolean> => {
    const appId = deps.appId()
    if (!appId) return Promise.resolve(false)
    ready ??= loadCastSdk()
      .then((loaded) => {
        if (!loaded) {
          ready = null
          return false
        }
        const { framework, context } = castSdk()
        const onDevices = () => {
          const available = context.getCastState() !== 'NO_DEVICES_AVAILABLE'
          if (available !== snapshot.available) set({ available })
        }
        context.addEventListener(framework.CastContextEventType.CAST_STATE_CHANGED, onDevices)
        context.addEventListener(framework.CastContextEventType.SESSION_STATE_CHANGED, (e) => onSession(e.sessionState))
        initCast(appId)
        remote = new framework.RemotePlayer()
        remoteControl = new framework.RemotePlayerController(remote)
        remoteControl.addEventListener(framework.RemotePlayerEventType.ANY_CHANGE, onRemoteChange)
        window.addEventListener('pagehide', onPageHide)
        onDevices()
        attach()
        return true
      })
      .catch(() => false)
    return ready
  }

  const connected = () => session !== null

  /** Ask the viewer for a device. False when they closed the picker. */
  const connect = async (): Promise<boolean> => {
    if (connected()) return true
    // A double click must not open two pickers and hand the title over twice.
    if (snapshot.phase === 'connecting') return false
    const back = snapshot.phase === 'lost' ? snapshot : null
    set({ phase: 'connecting', error: null })
    if (!(await prepare())) {
      set(back ?? { phase: 'off' })
      return false
    }
    try {
      await castSdk().context.requestSession()
      attach()
    } catch (code) {
      set({ ...(back ?? { phase: 'off' as const }), error: code === 'cancel' ? null : 'Couldn’t connect to that device. Try again.' })
      return false
    }
    if (connected()) return true
    set({ phase: 'off' })
    return false
  }

  const seek = async (targetSecs: number) => {
    const { title, phase, durationSecs } = snapshot
    if (phase !== 'playing' || title?.source !== 'media' || !record || !remote || !session) return
    unattended = 0
    const target = Math.max(0, Math.min(targetSecs, durationSecs ?? Infinity))
    const own = record.delivery === 'hls' ? target - record.startSecs : target
    if (record.delivery === 'hls') {
      // An HLS session starts at its resume point and grows as it is encoded:
      // nothing before the one, or past the other, is there to seek to.
      if (own < 0) return play(title, target)
      if (own > remote.currentTime + NEAR_SEEK_SECS) {
        const mine = op
        const edge = await requestProducedEdge(session)
        if (mine !== op) return
        if (edge == null || own > edge + EDGE_EPSILON_SECS) return play(title, target)
      }
    }
    holdClockUntil = Date.now() + 1_000
    if (snapshot.error) set({ error: null })
    remote.currentTime = own
    remoteControl?.seek()
    set({ positionSecs: target })
  }

  const applyTracks = async (audio: number | null, text: number[]) => {
    if (!snapshot.tracks) return
    const before = snapshot.tracks
    set({ tracks: { ...before, activeAudio: audio, activeText: text } })
    try {
      await setActiveTracks([...(audio == null ? [] : [audio]), ...text])
    } catch {
      set({ tracks: before })
      if (session) requestTracks(session)
    }
  }

  /** Stop the device and hand the title back to this browser. */
  const stopCasting = async () => {
    if (!session) return
    const { title, positionSecs, phase, available } = snapshot
    const resume = title && phase !== 'idle' ? { title, positionSecs } : null
    op += 1
    if (phase === 'playing') save(true)
    endingHere = true
    try {
      castSdk().context.endCurrentSession(true)
    } finally {
      endingHere = false
    }
    const freed = freeTuner()
    detach()
    set({ ...OFF, available })
    await freed
    if (resume && snapshot.phase === 'off') set({ local: resume })
  }

  return {
    subscribe: (l: () => void) => {
      listeners.add(l)
      return () => {
        listeners.delete(l)
      }
    },
    getSnapshot: () => snapshot,
    /** Called after each saved resume point, to refresh Continue Watching. */
    onSaved: (l: () => void) => {
      savedListeners.add(l)
      return () => {
        savedListeners.delete(l)
      }
    },
    /** Who is signed in. Rejoins their cast after a reload; loads nothing when
     *  this browser was not casting. */
    start: (sub: string) => {
      user = sub
      if (!readRecord()) return
      // The TV may have finished or been switched off while no page was open:
      // then there is nothing to rejoin, and nothing to load the SDK for again.
      void prepare().then(async (ok) => {
        if (!ok) return
        await sleep(REJOIN_MS)
        if (!session) writeRecord(null)
      })
    },
    /** Signed out, or the session ran out. The device plays on (its grant is
     *  its own), but this browser lets go of it: whoever signs in next must
     *  not find it here, or have it saved as theirs. */
    signedOut: () => {
      user = null
      if (!session) return
      op += 1
      detach()
      castSdk().context.endCurrentSession(false)
      set({ ...OFF, available: snapshot.available })
    },
    prepare,
    connect,
    connected,
    play,
    /** The same title again, where it stopped (after an error, or a stop from
     *  the TV remote). */
    resume: () => {
      const { title, positionSecs, finished } = snapshot
      if (title) void play(title, finished ? 0 : positionSecs)
    },
    playEpisode: (ep: MediaEpisode) => {
      unattended = 0
      return playEpisode(ep)
    },
    togglePlay: () => {
      unattended = 0
      if (snapshot.error) set({ error: null })
      remoteControl?.playOrPause()
    },
    seek,
    setVolume: (level: number) => {
      if (!remote) return
      remote.volumeLevel = Math.max(0, Math.min(1, level))
      remoteControl?.setVolumeLevel()
      set({ volume: remote.volumeLevel })
    },
    toggleMute: () => remoteControl?.muteOrUnmute(),
    selectAudio: (id: number) => {
      const t = snapshot.tracks
      const language = t?.audio.find((a) => a.id === id)?.language
      if (language) chosen = { ...chosen, audioLanguage: language }
      return t ? applyTracks(id, t.activeText) : Promise.resolve()
    },
    /** null turns subtitles off. */
    selectText: (id: number | null) => {
      const t = snapshot.tracks
      const language = t?.text.find((x) => x.id === id)?.language
      chosen = { ...chosen, subtitles: id != null, subtitleLanguage: id != null ? (language ?? undefined) : undefined }
      return t ? applyTracks(t.activeAudio, id == null ? [] : [id]) : Promise.resolve()
    },
    stopCasting,
    /** Pick up a lost cast in this browser. */
    playHere: () => {
      const { title, positionSecs, available, phase } = snapshot
      if (!title) return
      if (phase === 'lost') set({ ...OFF, available, local: { title, positionSecs } })
      else void stopCasting()
    },
    dismiss: () => set({ ...OFF, available: snapshot.available }),
    takeLocal: () => {
      const { local } = snapshot
      if (local) set({ local: null })
      return local
    },
    setPanel: (panelOpen: boolean) => set({ panelOpen }),
  }
}
