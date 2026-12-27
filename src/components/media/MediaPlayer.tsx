import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode, type Ref } from 'react'
import IptvPlayer, { type SidecarSubtitle } from '../player/IptvPlayer'
import { MediaControls, type EpisodeNav, type FamilyFilterControls } from './MediaControls'
import { useSubtitles, type SubtitleMenu } from './useSubtitles'
import { usePictureSubtitleWait, type PictureSubtitleWaitView } from './usePictureSubtitleWait'
import { CastButton } from '../cast/CastButton'
import { cast } from '../../lib/cast/cast'
import { episodeCode } from './EpisodePicker'
import type { StreamGrant } from '../../lib/api/iptv'
import {
  mediaApi,
  type MediaChapter,
  type MediaEpisode,
  type MediaMarker,
  type PlayableKind,
  type PlaybackGrant,
} from '../../lib/api/media'
import { useReportWatch } from '../../lib/hooks/useMediaLibrary'
import { nextWatchOrder, watchCursor, type WatchCursor } from '../../lib/watchOrder'
import { useFamilyFilters } from '../../lib/hooks/usePolicy'
import { buildCutPlan, summarizePlan, type ContentMarks, type FilterCategory } from '../../lib/familyFilters'
import type { NewMark } from '../../lib/contentReview'
import { useAuth } from '../../lib/auth'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import { getPlaybackPrefs, subtitleCueVars, usePictureSubtitleWaitPref, usePlaybackPrefs } from '../../lib/playbackPrefs'
import { ResumePrompt } from './ResumePrompt'
import { TrendingRow } from '../search/TrendingRow'
import type { RelatedItem, TmdbRef } from '../../lib/api/tmdb'
import { useRelated } from '../../lib/hooks/useTmdbExtras'
import {
  absoluteProgress,
  isPlaybackComplete,
  createFrozenPlayheadWatchdog,
  episodeQueue,
  hlsPinnedDurationSecs,
  IDLE_GATE_MS,
  playerStartPosition,
  startPlaybackSession,
  STILL_WATCHING_AFTER,
  UP_NEXT_COUNTDOWN_SECS,
  upNextDue,
  type PlaybackSession,
} from './playbackSession'

type Props = {
  kind: PlayableKind
  id: number
  title: string
  /** Resume point from prior watch state. A positive value shows the
   *  resume-or-start-over prompt before any playback session starts. */
  startPositionSecs?: number
  /** Skip that prompt and resume straight away (a Continue Watching card is
   *  already the resume choice). */
  autoResume?: boolean
  /** The show's episodes (kind 'episode'): enables Up Next, prev/next and the
   *  episode queue. Picking one calls onPlayEpisode; the owner passes the new
   *  id/title/resume back in and the player swaps it in place (fullscreen and
   *  the modal survive, unlike a remount). */
  episodes?: MediaEpisode[]
  onPlayEpisode?: (ep: MediaEpisode) => void
  /** The title the end card's More like this is for (movie by TMDB id, show
   *  by TVDB id), as Apple's relatedKind/relatedId. Omit for no row. */
  related?: TmdbRef
  /** An end-card pick: the owner plays it in place or opens its detail. */
  onPickRelated?: (item: RelatedItem) => void
  onClose: () => void
  /** An admin judging a filter mark: the film plays whole (the admin's own
   *  filters are ignored, or the scene in question would be skipped) and leaves
   *  no trace in their watch progress. This is the bar shown over it. */
  reviewBar?: ReactNode
}

export type MediaPlayerViewProps = {
  title: string
  error: string | null
  /** The transcoder reaped the session mid-watch — offer a re-grant. */
  sessionLost: boolean
  /** Video-conversion recovery is releasing the failed session or re-granting. */
  recoveringVideo?: boolean
  streamGrant: StreamGrant | null
  startPositionSecs?: number
  /** Known total session duration for HLS grants — pins the player timeline
   *  to full length immediately (see hlsPinnedDurationSecs). */
  pinnedDurationSecs?: number | null
  /** Saved resume point awaiting a user choice: render the
   *  resume-or-start-over prompt instead of starting playback. */
  resumePromptSecs?: number | null
  /** Title time where the session's media timeline starts (-ss offset; 0 for
   *  fresh starts and progressive delivery). MediaControls adds it to the
   *  element position to display absolute title time. */
  sessionOffsetSecs?: number
  /** Full title length for the controls' scrubber/total readout. */
  titleDurationSecs?: number | null
  /** The grant's trick-play playlist: seek-preview thumbnails on the scrubber. */
  trickplayUrl?: string | null
  containerRef?: Ref<HTMLDivElement>
  /** A Cast device was picked: move this title there. Omit for no button. */
  onCast?: () => void
  onClose: () => void
  onRetry: () => void
  onRepair?: () => void
  onResume?: () => void
  onStartOver?: () => void
  /** A scrub below the session's -ss floor — re-grant at the target. */
  onSeekBeforeStart?: (targetSecs: number) => void
  onPositionUpdate: (positionSecs: number, durationSecs: number | null) => void
  onEnded: () => void
  /** Progressive playback genuinely struggled — re-grant with buffered (HLS)
   *  delivery at the current position (stall-escalation, see IptvPlayer). */
  onDeliveryStruggling?: () => void
  /** The engine's <video>, owned by MediaPlayer (the binge gates and the
   *  frozen-playhead watchdog drive it too). */
  videoEl?: HTMLVideoElement | null
  onVideoElement?: (video: HTMLVideoElement | null) => void
  markers?: ReadonlyArray<MediaMarker>
  chapters?: ReadonlyArray<MediaChapter>
  /** The subtitle menu, the chosen track, and what the engine says is playing. */
  subtitles?: SubtitleMenu
  subtitle?: SidecarSubtitle | null
  onAudioLanguage?: (language: string | null) => void
  episodeNav?: EpisodeNav | null
  /** "Up next" card over the credits: the next episode and seconds left. */
  upNext?: { episode: MediaEpisode; secondsLeft: number } | null
  onUpNextPlay?: () => void
  onUpNextCancel?: () => void
  /** "Still watching?" gate (playback is paused while it shows). */
  stillWatching?: boolean
  onKeepWatching?: () => void
  /** "Finished" card after a movie or a show's last episode (Apple
   *  EndCardView): Replay, Done and More like this for `related`. */
  endCard?: { onReplay: () => void; related?: TmdbRef; onPick?: (item: RelatedItem) => void } | null
  /** Family filters for this title (the person has one on): the notice shown
   *  from before playback starts, and the plan the controls apply. */
  familyFilter?: FamilyFilterControls | null
  /** Admin: place a mark by hand at the current position. */
  onAddMark?: (mark: NewMark) => Promise<unknown>
  reviewBar?: ReactNode
  /** Initial-grant hold while waiting for missing picture subtitles. */
  subtitleWait?: PictureSubtitleWaitView | null
}

// The end card's More like this. Its own component so the player only needs
// a QueryClient once something has finished.
function EndCardRelated({ related, onPick }: { related: TmdbRef; onPick: (item: RelatedItem) => void }) {
  const items = useRelated(related).data ?? []
  if (items.length === 0) return null
  return (
    <TrendingRow
      items={items}
      onPick={(id) => {
        const item = items.find((r) => r.id === id)
        if (item) onPick(item)
      }}
      label="More like this"
    />
  )
}

/** Watch reporting while reviewing: nothing is saved. */
const noWatchReport: ReturnType<typeof useReportWatch> = () => undefined
const REPAIR_STOP_TIMEOUT_MS = 3_000

/** Presentational half of the player modal, exported so the node vitest env
 *  (no DOM — the stateful component's effects can't be mounted) can assert
 *  every UI state via static markup. */
export function MediaPlayerView({
  title,
  error,
  sessionLost,
  recoveringVideo,
  streamGrant,
  startPositionSecs,
  pinnedDurationSecs,
  resumePromptSecs,
  sessionOffsetSecs,
  titleDurationSecs,
  trickplayUrl,
  containerRef,
  onCast,
  onClose,
  onRetry,
  onRepair,
  onResume,
  onStartOver,
  onSeekBeforeStart,
  onPositionUpdate,
  onEnded,
  onDeliveryStruggling,
  videoEl,
  onVideoElement,
  markers,
  chapters,
  subtitles,
  subtitle,
  onAudioLanguage,
  episodeNav,
  upNext,
  onUpNextPlay,
  onUpNextCancel,
  stillWatching,
  onKeepWatching,
  endCard,
  familyFilter,
  onAddMark,
  reviewBar,
  subtitleWait,
}: MediaPlayerViewProps) {
  const promptingResume = !error && !streamGrant && resumePromptSecs != null
  const holdingSubtitles = !error && !promptingResume && subtitleWait != null
  // Session-relative produced edge of the growing HLS transcode, reported by
  // IptvPlayer — lets the control bar re-grant a forward seek past what ffmpeg
  // has produced (a plain element seek there stalls / snaps back).
  const [seekableEndSecs, setSeekableEndSecs] = useState<number | null>(null)
  const prefs = usePlaybackPrefs()
  // Subtitle appearance rides on CSS variables the ::cue rule reads (index.css).
  const cueVars = subtitleCueVars(prefs)
  return (
    <div
      ref={containerRef}
      className={holdingSubtitles ? 'iptv-player-modal iptv-player-modal--subtitle-wait' : 'iptv-player-modal'}
      role="dialog"
      aria-modal="true"
      aria-label={title}
      tabIndex={-1}
      data-subtitle-style={cueVars ? '' : undefined}
      style={(cueVars ?? undefined) as CSSProperties | undefined}
    >
      <div className="iptv-player-modal__header">
        <h2>{title}</h2>
        {onCast && <CastButton onConnected={onCast} />}
        <button
          className="iptv-player-modal__close"
          type="button"
          onClick={onClose}
          aria-label="Close player"
        >
          ×
        </button>
      </div>
      {reviewBar}
      {/* Informational only: it never takes focus or waits for an answer, so
          autoplay (Up Next, Continue Watching) runs straight through it. */}
      {familyFilter && (
        <p className="media-filter-notice" role="status">
          <span className="media-filter-notice__label">Family filters</span>
          {familyFilter.notice}
        </p>
      )}
      {error && (
        <div className="iptv-tab__status iptv-tab__status--error" role="alert">
          <p>{error}</p>
          {(sessionLost || onRepair) && (
            <button className="iptv-tab__retry" type="button" autoFocus={!!onRepair} onClick={onRepair ?? onRetry}>
              {onRepair ? 'Try video conversion' : 'Play again'}
            </button>
          )}
        </div>
      )}
      {promptingResume && (
        <ResumePrompt
          resumeSecs={resumePromptSecs}
          onResume={onResume ?? (() => undefined)}
          onStartOver={onStartOver ?? (() => undefined)}
        />
      )}
      {holdingSubtitles && (
        <div className="media-subtitle-wait">
          <p
            className="media-subtitle-wait__status"
            role="status"
            aria-live="polite"
            aria-busy={subtitleWait.waiting || undefined}
          >
            {subtitleWait.message}
          </p>
          <button
            className="media-subtitle-wait__play"
            type="button"
            autoFocus
            onClick={subtitleWait.onPlayNow}
          >
            Play now
          </button>
        </div>
      )}
      {!error && !streamGrant && !promptingResume && !holdingSubtitles && (
        <p className="iptv-tab__status" role={recoveringVideo ? 'status' : undefined}>
          {recoveringVideo
            ? 'This section couldn’t be decoded. Trying video conversion…'
            : 'Starting playback…'}
        </p>
      )}
      {streamGrant && !holdingSubtitles && (
        <>
          <IptvPlayer
            grant={streamGrant}
            autoPlay
            startPositionSecs={playerStartPosition(streamGrant.delivery, startPositionSecs)}
            pinnedDurationSecs={pinnedDurationSecs}
            vodHls
            nativeControls={false}
            preferredAudioLanguage={prefs.audioLanguage || undefined}
            subtitle={subtitle}
            onAudioLanguage={onAudioLanguage}
            onVideoElement={onVideoElement}
            onSeekableEndUpdate={setSeekableEndSecs}
            onPositionUpdate={onPositionUpdate}
            onEnded={onEnded}
            onDeliveryStruggling={onDeliveryStruggling}
          />
          {videoEl && (
            <MediaControls
              video={videoEl}
              offsetSecs={sessionOffsetSecs ?? 0}
              totalDurationSecs={titleDurationSecs ?? null}
              seekableEndSecs={seekableEndSecs}
              onSeekBelowOffset={onSeekBeforeStart ?? (() => undefined)}
              title={title}
              delivery={streamGrant.delivery === 'hls' ? 'hls' : 'progressive'}
              // Apple hides Skip while a binge overlay is up.
              markers={upNext || stillWatching ? undefined : markers}
              chapters={chapters}
              subtitles={subtitles}
              episodeNav={episodeNav}
              trickplayUrl={trickplayUrl}
              familyFilter={familyFilter}
              onAddMark={onAddMark}
            />
          )}
        </>
      )}
      {upNext && (
        <div className="media-up-next" role="group" aria-label="Up next">
          <div className="media-up-next__text">
            <p className="media-up-next__eyebrow">Up next</p>
            <p className="media-up-next__title">
              {episodeCode(upNext.episode)}
              {upNext.episode.title ? ` · ${upNext.episode.title}` : ''}
            </p>
            <p className="media-up-next__count" aria-live="polite">
              Playing in {upNext.secondsLeft}s
            </p>
          </div>
          <div className="media-up-next__actions">
            <button className="iptv-tab__retry" type="button" onClick={onUpNextPlay}>
              Play now
            </button>
            <button className="media-up-next__secondary" type="button" onClick={onUpNextCancel}>
              Watch credits
            </button>
          </div>
        </div>
      )}
      {stillWatching && (
        <div className="media-still-watching" role="group" aria-label="Still watching?">
          <p className="media-still-watching__title">Still watching?</p>
          <p>Playback paused after a long run.</p>
          <div className="media-resume__choices">
            <button className="iptv-tab__retry" type="button" onClick={onKeepWatching} autoFocus>
              Keep watching
            </button>
            <button className="iptv-tab__retry" type="button" onClick={onClose}>
              Stop
            </button>
          </div>
        </div>
      )}
      {endCard && (
        <div className="media-end-card" role="group" aria-label="Finished">
          <div className="media-end-card__head">
            <div className="media-up-next__text">
              <p className="media-up-next__eyebrow">Finished</p>
              <p className="media-end-card__title">{title}</p>
            </div>
            <div className="media-resume__choices">
              <button className="media-up-next__secondary" type="button" onClick={endCard.onReplay}>
                Replay
              </button>
              <button className="iptv-tab__retry" type="button" onClick={onClose} autoFocus>
                Done
              </button>
            </div>
          </div>
          {endCard.related && endCard.onPick && <EndCardRelated related={endCard.related} onPick={endCard.onPick} />}
        </div>
      )}
    </div>
  )
}

/**
 * Local-media player modal. With a saved resume point it first asks
 * resume-or-start-over (nothing plays until the user picks); then fetches a
 * playback grant (direct-play or transcoded HLS), reuses the shared
 * IptvPlayer engine, persists watch progress (throttled, with a final flush
 * on close), and heartbeats transcode sessions so they aren't reaped
 * mid-watch. The grant/heartbeat/stop lifecycle lives in startPlaybackSession
 * (./playbackSession.ts) where it is unit-tested. With a show's `episodes` it
 * also runs the binge flow (Up Next, prev/next, queue, Still watching?).
 */
function MediaPlayerInner({
  kind,
  id,
  title,
  startPositionSecs,
  autoResume,
  episodes,
  onPlayEpisode,
  related,
  onPickRelated,
  onClose,
  reviewBar,
  accountScope,
  isAdmin,
  hasAccountSwitched,
}: Props & {
  accountScope: string
  isAdmin: boolean
  hasAccountSwitched: () => boolean
}) {
  const waitForPictureSubtitles = usePictureSubtitleWaitPref(accountScope)
  const reviewing = reviewBar != null
  const [grant, setGrant] = useState<PlaybackGrant | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [sessionLost, setSessionLost] = useState(false)
  // Bumped by "Play again" after a session-lost 404 to re-run the grant flow.
  const [sessionKey, setSessionKey] = useState(0)
  // Attempt at most one repair per title. Bind the conversion to that one
  // grant so later seeks, quality changes and retries use the normal plan.
  const [repair, setRepair] = useState<
    | { stage: 'offered'; at: number }
    | { stage: 'recovering'; at: number }
    | { stage: 'active'; sessionKey: number }
    | null
  >(null)
  const repairing = repair?.stage === 'active' && repair.sessionKey === sessionKey
  const recoveringVideo = repair?.stage === 'recovering' || (repairing && !grant && !error)
  const sessionActiveRef = useRef(false)
  const activePlaybackRef = useRef(false)
  const pendingReleaseCleanupRef = useRef<(() => void) | null>(null)
  const cursor = useRef<WatchCursor | null>(null)
  const saveWatch = useReportWatch(kind, id, cursor)
  const report = reviewing ? noWatchReport : saveWatch
  // Where the CURRENT session starts in title time. null = a saved resume
  // point exists and the user hasn't chosen resume-or-start-over yet (no
  // session runs). Set by the prompt choice, then overwritten by stall
  // escalation or a below-floor back-seek (both re-grant at a new start).
  const hasResumePoint = (startPositionSecs ?? 0) > 0
  const initialStartSecs = !hasResumePoint ? 0 : autoResume ? Math.floor(startPositionSecs ?? 0) : null
  const [effectiveStartSecs, setEffectiveStartSecs] = useState<number | null>(initialStartSecs)
  // Latest (position, duration) so unmount/close can flush an exact resume point.
  // An offered resume point is not a playback sample. Closing the prompt
  // must not touch history, even in StrictMode's cleanup cycle.
  const latest = useRef<{ pos: number; dur: number | null; sampled?: boolean; ended?: boolean }>({
    pos: startPositionSecs ?? 0,
    dur: null,
  })
  // The live session in a ref so onEnded/pagehide can stop it without
  // re-subscribing on every grant change.
  const sessionRef = useRef<PlaybackSession | null>(null)
  // Stall escalation (one-way, once per mount): when progressive playback
  // genuinely struggles, re-grant with buffered (HLS) delivery resumed at the
  // captured position.
  const forceHlsRef = useRef(false)
  // Ref twin of effectiveStartSecs for the stable callbacks below (they must
  // keep their identity across renders — IptvPlayer's engine effect lists
  // them — so they can't close over state).
  const effectiveStartRef = useRef<number | null>(initialStartSecs)
  const [videoEl, setVideoEl] = useState<HTMLVideoElement | null>(null)
  const [markerState, setMarkerState] = useState<{ id: number; items: MediaMarker[] } | null>(null)
  const [chapterState, setChapterState] = useState<{ id: number; items: MediaChapter[] } | null>(null)
  // Binge state: the Up Next countdown (null = no card), the Still watching?
  // gate ('advance' = it is holding back an auto-advance), and refs for the
  // stable position callback.
  const [upNextSecs, setUpNextSecs] = useState<number | null>(null)
  const [stillWatching, setStillWatching] = useState<'idle' | 'advance' | null>(null)
  const upNextCancelledRef = useRef(false)
  const unattendedAdvancesRef = useRef(0)
  const lastInteractionRef = useRef(0)

  const queue = useMemo(
    () => (kind === 'episode' && episodes ? episodeQueue(episodes, id) : null),
    [kind, episodes, id],
  )
  const nextEpisode = queue?.next ?? null
  // The end card covers a movie and a show's last episode; Up Next owns the rest.
  const [ended, setEnded] = useState(false)
  const showEndCard = ended && (kind === 'movie' || (queue != null && !nextEpisode))

  // In-place episode swap (Up Next, queue, prev/next): the owner hands in a new
  // id. Reset this render's session state for it (React's adjust-state-on-prop
  // pattern) and resume silently at the episode's saved point, as Apple's
  // binge swap does; the old session stops and its position flushes through
  // the effect cleanups below.
  const [shownId, setShownId] = useState(id)
  const [hasSwapped, setHasSwapped] = useState(false)
  if (shownId !== id) {
    setShownId(id)
    setHasSwapped(true)
    setRepair(null)
    setGrant(null)
    setError(null)
    setSessionLost(false)
    setEffectiveStartSecs(Math.floor(startPositionSecs ?? 0))
    setUpNextSecs(null)
    setStillWatching(null)
    setEnded(false)
  }
  // The swapped-out engine can still deliver a queued timeupdate after the
  // commit; this (set synchronously at commit) lets its stale callback bail
  // instead of arming the new episode's Up Next from the old position.
  const activeIdRef = useRef(id)
  useLayoutEffect(() => {
    activeIdRef.current = id
  }, [id])
  // The ref half of that reset. Runs after every effect cleanup (so the old
  // episode's final flush has read `latest`) and before the session effect.
  const refsForIdRef = useRef(id)
  useEffect(() => {
    if (refsForIdRef.current === id) return
    refsForIdRef.current = id
    forceHlsRef.current = false
    effectiveStartRef.current = effectiveStartSecs
    latest.current = { pos: effectiveStartSecs ?? 0, dur: null }
    upNextCancelledRef.current = false
  }, [id, effectiveStartSecs])

  // Plain-div dialog: useModalA11y supplies Escape-to-close, the focus trap,
  // and focus restoration that aria-modal="true" promises (LiveTab pattern).
  const modalRef = useModalA11y<HTMLDivElement>(onClose)
  // An episode swap unmounts the control that was clicked (Play now, a queue
  // row); pull focus back into the dialog so Escape and the trap keep working.
  useEffect(() => {
    const modal = modalRef.current
    if (modal && !modal.contains(document.activeElement)) modal.focus()
  }, [id, modalRef])

  // Casting: the player closes and the title goes on at the same point on the
  // device, from the "now casting" panel (CastLayer). Music stays here: the
  // receiver page is a video player. So does a title whose scenes this person
  // has skipped, and one under review: the device plays it whole.
  const ownFilters = useFamilyFilters()
  const castable = kind !== 'track' && ownFilters == null && !reviewing
  const sendToCast = (startSecs: number, subtitles?: boolean) => {
    const after = sessionRef.current?.stop()
    onClose()
    void cast.play({ source: 'media', kind, id, title, episodes }, startSecs, { after, subtitles, openPanel: true })
  }
  // Latest-ref twin, so the session effect can use it without restarting the
  // session on every owner re-render.
  const sendToCastRef = useRef(sendToCast)
  const castableRef = useRef(castable)
  useEffect(() => {
    sendToCastRef.current = sendToCast
    castableRef.current = castable
  })
  const playedHereRef = useRef(false)

  // One playback session per (title, chosen start, retry attempt). A new id
  // (episode swap) starts a fresh session; the resume prompt gates the first
  // session (null = still asking); "Play again" bumps sessionKey to re-grant
  // after the transcoder reaped the previous session.
  useEffect(() => {
    void sessionKey
    if (effectiveStartSecs == null) return undefined
    // Already casting: a title picked while browsing plays on the device.
    if (castableRef.current && !playedHereRef.current && cast.connected()) {
      sendToCastRef.current(effectiveStartSecs)
      return undefined
    }
    playedHereRef.current = true
    sessionActiveRef.current = false
    const session = startPlaybackSession({
      kind,
      id,
      // 0 (fresh start / start-over) goes as "no offset" so the grant wire
      // shape stays identical to a non-resumable title.
      startPositionSecs: effectiveStartSecs > 0 ? effectiveStartSecs : undefined,
      forceHls: repairing ? 'reencode' : forceHlsRef.current,
      api: mediaApi,
      handlers: {
        onGrant: (next) => {
          sessionActiveRef.current = true
          cursor.current = watchCursor(next.watchEpoch)
          setGrant(next)
        },
        onGrantError: (message) => {
          sessionActiveRef.current = false
          setError(message)
        },
        onSessionLost: () => {
          // The stream is a corpse (transcoder 404). Tear the player down and
          // surface a re-grant-able error instead of a frozen video.
          sessionActiveRef.current = false
          setGrant(null)
          setSessionLost(true)
          setError('Playback session expired; the transcoder shut it down.')
        },
      },
    })
    sessionRef.current = session
    return () => {
      pendingReleaseCleanupRef.current?.()
      sessionActiveRef.current = false
      sessionRef.current = null
      session.dispose()
    }
  }, [kind, id, effectiveStartSecs, sessionKey, repairing])

  // Skip Intro / Skip Credits windows, once per title. Missing markers (or an
  // older media-core without the route) just mean no Skip button.
  useEffect(() => {
    let live = true
    mediaApi
      .markers(kind, id)
      .then((items) => {
        if (live) setMarkerState({ id, items })
      })
      .catch(() => undefined)
    return () => {
      live = false
    }
  }, [kind, id])
  const markers = markerState?.id === id ? markerState.items : undefined

  // The file's embedded chapters, once per title (none, or an older
  // media-core without the route, just means no Chapters list).
  useEffect(() => {
    let live = true
    mediaApi
      .chapters(kind, id)
      .then((items) => {
        if (live) setChapterState({ id, items })
      })
      .catch(() => undefined)
    return () => {
      live = false
    }
  }, [kind, id])
  const chapters = chapterState?.id === id ? chapterState.items : undefined

  // Family filters: the person's settings and, once per title, the film's
  // content marks. Nothing is fetched while every filter is off. Playback
  // never waits on either read: the filters are a help, not a gate. A failed
  // read (or a media-core without the route) is reported as such.
  const filters = reviewing ? null : ownFilters
  const filterable = filters != null && (kind === 'movie' || kind === 'episode')
  const [marksState, setMarksState] = useState<{ kind: PlayableKind; id: number; marks: ContentMarks | null } | null>(
    null,
  )
  useEffect(() => {
    if (!filterable) return undefined
    let live = true
    mediaApi
      .contentMarks(kind, id)
      .then(
        (marks) => marks,
        () => null,
      )
      .then((marks) => {
        if (live) setMarksState({ kind, id, marks })
      })
    return () => {
      live = false
    }
  }, [kind, id, filterable])
  const marksLoaded = filterable && marksState?.kind === kind && marksState.id === id
  const marks = marksLoaded ? marksState.marks : null
  const filterDurationMs =
    grant?.durationSecs != null ? grant.durationSecs * 1000 : (marks?.analysis?.duration_ms ?? null)
  const cuts = useMemo(
    () => (marks ? buildCutPlan(marks.items, filters, filterDurationMs) : []),
    [marks, filters, filterDurationMs],
  )
  const filterNotice = !marksLoaded
    ? null
    : marks
      ? (summarizePlan(cuts, { checked: marks.analysis?.checked ?? [], byEar: marks.analysis?.by_ear, filters })?.text ?? null)
      : 'Family filters could not be loaded. Nothing will be skipped.'

  // "Play again" (session lost or frozen) re-grants where playback stopped,
  // not where the session started.
  const retry = useCallback(() => {
    const resumeAt = Math.floor(latest.current.pos)
    effectiveStartRef.current = resumeAt
    setEffectiveStartSecs(resumeAt)
    setError(null)
    setSessionLost(false)
    setSessionKey((key) => key + 1)
  }, [])

  // Frozen-playhead watchdog (see createFrozenPlayheadWatchdog): a wedged
  // transcoder leaves the picture frozen with a healthy heartbeat. Free the
  // slot and offer the same re-grant as a reaped session.
  useEffect(() => {
    if (!videoEl || !grant) return undefined
    const frozen = createFrozenPlayheadWatchdog()
    const timer = setInterval(() => {
      const stalled = frozen({
        position: videoEl.currentTime,
        paused: videoEl.paused || videoEl.ended,
        // HAVE_FUTURE_DATA: below it the element is starved, waiting on data.
        starved: videoEl.readyState < 3,
        now: Date.now(),
      })
      if (!stalled) return
      sessionActiveRef.current = false
      void sessionRef.current?.stop()
      setGrant(null)
      setSessionLost(true)
      setError('Playback stalled; the stream stopped delivering video.')
    }, 1000)
    return () => clearInterval(timer)
  }, [videoEl, grant])

  // Resume prompt choices. Both set the session start; the session effect
  // takes it from there.
  const chooseStart = useCallback((startSecs: number) => {
    effectiveStartRef.current = startSecs
    setEffectiveStartSecs(startSecs)
  }, [])
  const onResume = useCallback(
    () => chooseStart(Math.floor(startPositionSecs ?? 0)),
    [chooseStart, startPositionSecs],
  )
  const onStartOver = useCallback(() => chooseStart(0), [chooseStart])

  // Progressive playback proved unhealthy (≥2 confirmed stall episodes —
  // IptvPlayer's escalator fires this at most once). Capture the playhead,
  // flip the session to forced-HLS, and remount via the existing sessionKey
  // machinery. setGrant(null) shows "Starting playback…" during the ~2-5 s
  // swap. Empty deps keep the identity stable across renders so IptvPlayer's
  // engine effect doesn't tear down on unrelated re-renders.
  const onDeliveryStruggling = useCallback(() => {
    if (forceHlsRef.current) return
    forceHlsRef.current = true
    const captured = Math.floor(latest.current.pos)
    effectiveStartRef.current = captured
    setGrant(null)
    setEffectiveStartSecs(captured)
    setSessionKey((key) => key + 1)
  }, [])

  // A scrub below the session's -ss floor (the MediaControls scrubber spans
  // the whole title, including the region before this session's start):
  // re-grant the session at the target so the whole seekbar is genuinely
  // playable.
  const onSeekBeforeStart = useCallback((targetSecs: number) => {
    effectiveStartRef.current = targetSecs
    latest.current.pos = targetSecs
    setGrant(null)
    setEffectiveStartSecs(targetSecs)
    setSessionKey((key) => key + 1)
  }, [])

  // A Quality change mid-play re-grants at the current position (the server
  // applies the cap per grant; Apple swaps its peak bitrate live), through the
  // same re-grant as a below-floor seek. While the resume prompt is still up
  // there is no session yet, and the first grant carries the new cap anyway.
  const { maxBitrate, audioLanguage } = usePlaybackPrefs()
  const grantedCapRef = useRef(maxBitrate)
  useEffect(() => {
    if (grantedCapRef.current === maxBitrate) return
    grantedCapRef.current = maxBitrate
    if (effectiveStartRef.current == null) return
    onSeekBeforeStart(Math.floor(latest.current.pos))
  }, [maxBitrate, onSeekBeforeStart])

  // Final flush on unmount, and for the outgoing episode on an in-place swap,
  // so the resume point reflects where they actually stopped, not the last
  // throttled tick. (The session's stop fires from the session effect's own
  // cleanup.)
  useEffect(() => {
    return () => {
      if (hasAccountSwitched()) return
      const { pos, dur } = latest.current
      if (latest.current.sampled && pos > 0) {
        const completed = latest.current.ended || isPlaybackComplete(pos, dur)
        report(pos, dur, completed, true)
      }
    }
  }, [report, kind, id, hasAccountSwitched])

  // A hard page unload (tab close / navigation) doesn't run React cleanup, so
  // the unmount flush above never fires and the last resume point was lost.
  // Flush via mediaApi.flushWatch (fetch keepalive — see its doc for why not
  // sendBeacon) on pagehide, and also free the transcoder slot there
  // (mediaApi.stop keepalives too). visibilitychange→hidden additionally
  // flushes progress — it's the last event mobile browsers reliably fire
  // before killing a background tab — but must NOT stop the session: a
  // backgrounded tab may keep playing audio or come right back.
  useEffect(() => {
    const flushProgress = () => {
      if (reviewing || hasAccountSwitched()) return
      const { pos, dur } = latest.current
      if (!latest.current.sampled || pos <= 0) return
      const completed = latest.current.ended || isPlaybackComplete(pos, dur)
      mediaApi.flushWatch({
        kind, id, positionSecs: pos, durationSecs: dur, completed, ...nextWatchOrder(cursor.current),
      })
    }
    const onPageHide = () => {
      flushProgress()
      void sessionRef.current?.stop()
    }
    const onVisibilityChange = () => {
      if (document.visibilityState === 'hidden') flushProgress()
    }
    window.addEventListener('pagehide', onPageHide)
    document.addEventListener('visibilitychange', onVisibilityChange)
    return () => {
      window.removeEventListener('pagehide', onPageHide)
      document.removeEventListener('visibilitychange', onVisibilityChange)
    }
  }, [kind, id, reviewing, hasAccountSwitched])

  // Idle clock for the Still watching? gate: any click or key inside the
  // player counts as the viewer being present.
  useEffect(() => {
    const el = modalRef.current
    const touch = () => {
      lastInteractionRef.current = Date.now()
    }
    touch()
    el?.addEventListener('pointerdown', touch)
    el?.addEventListener('keydown', touch)
    return () => {
      el?.removeEventListener('pointerdown', touch)
      el?.removeEventListener('keydown', touch)
    }
  }, [modalRef])

  // Stable StreamGrant reference: a new object each render would make
  // IptvPlayer tear down and rebuild its (HLS) engine on every render.
  const streamGrant = useMemo<StreamGrant | null>(
    () => (grant ? { url: grant.url, delivery: grant.delivery } : null),
    [grant],
  )

  const onPositionUpdate = useCallback(
    (positionSecs: number, durationSecs: number | null) => {
      if (activeIdRef.current !== id || latest.current.ended || hasAccountSwitched()) return
      const { pos, dur, completed } = absoluteProgress({
        delivery: grant?.delivery ?? 'progressive',
        grantDurationSecs: grant?.durationSecs ?? null,
        // The session starts at the EFFECTIVE start (prompt choice, then
        // escalation/back-seek re-grants), not the original resume prop.
        startPositionSecs: effectiveStartRef.current ?? startPositionSecs,
        positionSecs,
        durationSecs,
      })
      latest.current = { pos, dur, sampled: true }
      report(pos, dur, completed)
      // Binge gates (Apple's tickOverlays): nothing new arms while Still
      // watching? is up.
      if (stillWatching) return
      if (videoEl && !videoEl.paused && Date.now() - lastInteractionRef.current > IDLE_GATE_MS) {
        videoEl.pause()
        setUpNextSecs(null)
        setStillWatching('idle')
      } else if (
        nextEpisode &&
        !upNextCancelledRef.current &&
        getPlaybackPrefs().autoplayNext &&
        upNextDue(pos, dur)
      ) {
        setUpNextSecs((s) => s ?? UP_NEXT_COUNTDOWN_SECS)
      } else if (!upNextDue(pos, dur)) {
        // Seeked back out of the final window: the countdown no longer applies.
        setUpNextSecs(null)
      }
    },
    [report, grant?.delivery, grant?.durationSecs, startPositionSecs, id, stillWatching, nextEpisode, videoEl, hasAccountSwitched],
  )

  const onEnded = useCallback(() => {
    if (activeIdRef.current !== id || latest.current.ended || hasAccountSwitched()) return
    latest.current.ended = true
    sessionActiveRef.current = false
    const dur = latest.current.dur ?? grant?.durationSecs ?? null
    report(latest.current.pos, dur, true, true)
    // Free the transcoder slot immediately (also stops the heartbeat).
    void sessionRef.current?.stop()
    setEnded(true)
  }, [id, report, grant?.durationSecs, hasAccountSwitched])

  // A skip cut runs to the film's end: that is the end of the film. With a
  // next episode queued the countdown takes over (the cut may have jumped
  // the window that normally arms it).
  const onCutReachesEnd = useCallback(() => {
    videoEl?.pause()
    onEnded()
    if (nextEpisode && !upNextCancelledRef.current && getPlaybackPrefs().autoplayNext) {
      setUpNextSecs((s) => s ?? UP_NEXT_COUNTDOWN_SECS)
    }
  }, [videoEl, onEnded, nextEpisode])
  const onReportContent = useCallback(
    (report: 'missed' | 'wrong_cut', positionMs: number, category?: FilterCategory) =>
      mediaApi.reportContent({ kind, id, report, positionMs, category }),
    [kind, id],
  )
  const onAddMark = useMemo(
    () =>
      isAdmin && (kind === 'movie' || kind === 'episode')
        ? (mark: NewMark) => mediaApi.addMark(kind, id, mark)
        : undefined,
    [isAdmin, kind, id],
  )
  const familyFilter = useMemo<FamilyFilterControls | null>(
    () =>
      filterNotice == null ? null : { cuts, notice: filterNotice, onReport: onReportContent, onCutReachesEnd },
    [filterNotice, cuts, onReportContent, onCutReachesEnd],
  )

  // End-card Replay: the session stopped at the end, so re-grant from 0.
  const replay = useCallback(() => {
    setEnded(false)
    latest.current = { pos: 0, dur: null }
    effectiveStartRef.current = 0
    setGrant(null)
    setEffectiveStartSecs(0)
    setSessionKey((key) => key + 1)
  }, [])

  // A tap (queue, prev/next, Play now) is attended and resets the binge count.
  const pickEpisode = useCallback(
    (ep: MediaEpisode) => {
      unattendedAdvancesRef.current = 0
      onPlayEpisode?.(ep)
    },
    [onPlayEpisode],
  )

  // Countdown ran out: advance, unless this would be the third unattended
  // advance in a row, in which case pause on Still watching? instead.
  const autoAdvance = useCallback(() => {
    setUpNextSecs(null)
    if (!nextEpisode) return
    if (unattendedAdvancesRef.current >= STILL_WATCHING_AFTER - 1) {
      videoEl?.pause()
      setStillWatching('advance')
      return
    }
    unattendedAdvancesRef.current += 1
    onPlayEpisode?.(nextEpisode)
  }, [nextEpisode, onPlayEpisode, videoEl])

  // The countdown runs from arming to zero on one interval; the latest
  // autoAdvance comes through a ref so owner re-renders don't restart it.
  const autoAdvanceRef = useRef(autoAdvance)
  useEffect(() => {
    autoAdvanceRef.current = autoAdvance
  })
  const upNextArmed = upNextSecs != null
  useEffect(() => {
    if (!upNextArmed) return undefined
    let left = UP_NEXT_COUNTDOWN_SECS
    const timer = setInterval(() => {
      left -= 1
      if (left > 0) {
        setUpNextSecs(left)
        return
      }
      clearInterval(timer)
      autoAdvanceRef.current()
    }, 1000)
    return () => clearInterval(timer)
  }, [upNextArmed])

  const keepWatching = () => {
    const gate = stillWatching
    unattendedAdvancesRef.current = 0
    lastInteractionRef.current = Date.now()
    setStillWatching(null)
    if (gate === 'advance' && nextEpisode) pickEpisode(nextEpisode)
    else void videoEl?.play().catch(() => undefined)
  }

  const episodeNav = useMemo<EpisodeNav | null>(
    () =>
      queue && onPlayEpisode
        ? { episodes: queue.episodes, currentId: id, prev: queue.prev, next: queue.next, onPick: pickEpisode }
        : null,
    [queue, id, onPlayEpisode, pickEpisode],
  )

  // Pin the HLS media timeline to the session's REMAINING length (the -ss
  // session starts at 0); MediaControls re-adds the offset for display.
  const pinnedDurationSecs = grant
    ? hlsPinnedDurationSecs({
        delivery: grant.delivery,
        grantDurationSecs: grant.durationSecs ?? null,
        startPositionSecs: grant.startSecs ?? effectiveStartSecs ?? 0,
      })
    : null

  // Where the session's media 0 sits in title time, for the control bar's
  // absolute display and for the subtitles, which are timed on the title. The
  // server's word first: it starts at the segment before the offset asked for.
  // Only HLS sessions are offset (-ss); progressive serves
  // the whole file, its element timeline is already absolute.
  const sessionOffsetSecs =
    grant?.delivery === 'hls' ? Math.max(0, grant.startSecs ?? effectiveStartSecs ?? 0) : 0

  // Track active playback independently of videoEl.paused because browsers can
  // pause an element on decoder error, while non-error pauses are intentional.
  useEffect(() => {
    if (!videoEl) {
      activePlaybackRef.current = false
      return undefined
    }
    activePlaybackRef.current = !videoEl.paused && !videoEl.ended && !videoEl.error
    const markPlaying = () => { activePlaybackRef.current = true }
    const markPaused = () => { if (!videoEl.error) activePlaybackRef.current = false }
    const markEnded = () => { activePlaybackRef.current = false }
    videoEl.addEventListener('play', markPlaying)
    videoEl.addEventListener('playing', markPlaying)
    videoEl.addEventListener('pause', markPaused)
    videoEl.addEventListener('ended', markEnded)
    return () => {
      activePlaybackRef.current = false
      videoEl.removeEventListener('play', markPlaying)
      videoEl.removeEventListener('playing', markPlaying)
      videoEl.removeEventListener('pause', markPaused)
      videoEl.removeEventListener('ended', markEnded)
    }
  }, [videoEl])

  // Keep keyboard focus inside the modal when recovery unmounts the controls.
  useEffect(() => {
    if (!recoveringVideo) return
    const modal = modalRef.current
    if (modal && !modal.contains(document.activeElement)) modal.focus()
  }, [recoveringVideo, modalRef])

  // A corrupt packet can stop the decoder with a full buffer and no fatal
  // hls.js event. Retrying the copied segment would serve the same bytes.
  useEffect(() => {
    if (!videoEl || grant?.delivery !== 'hls' || (!grant.videoCopied && !repairing)) return
    let handled = false
    const onDecodeError = () => {
      const failedSession = sessionRef.current
      if (
        handled ||
        !failedSession ||
        videoEl.error?.code !== 3 ||
        activeIdRef.current !== id ||
        !sessionActiveRef.current ||
        latest.current.ended
      ) return // MEDIA_ERR_DECODE
      handled = true
      sessionActiveRef.current = false
      const rawAt = sessionOffsetSecs + videoEl.currentTime
      const at = Number.isFinite(rawAt) ? Math.max(0, Math.floor(rawAt)) : Math.max(0, Math.floor(sessionOffsetSecs))
      let stopDone: Promise<unknown>
      try {
        stopDone = failedSession.stop()
      } catch {
        stopDone = Promise.resolve()
      }
      setGrant(null)
      setUpNextSecs(null)
      if (repair != null) {
        void stopDone.catch(() => undefined)
        setError('Playback stopped. This section still couldn’t be decoded.')
        return
      }
      const offerManual = (message: string) => {
        setRepair({ stage: 'offered', at })
        setError(message)
      }
      const autoRecover =
        activePlaybackRef.current &&
        document.visibilityState === 'visible' &&
        !reviewing &&
        stillWatching == null &&
        !ended
      if (!autoRecover) {
        void stopDone.catch(() => undefined)
        offerManual('This section couldn’t be decoded. The server can try converting the video from here.')
        return
      }
      setError(null)
      setSessionLost(false)
      setRepair({ stage: 'recovering', at })
      pendingReleaseCleanupRef.current?.()
      let settled = false
      const timer = setTimeout(() => {
        if (settled) return
        settled = true
        pendingReleaseCleanupRef.current = null
        if (sessionRef.current !== failedSession || activeIdRef.current !== id) return
        offerManual('Previous stream took too long to stop. Try video conversion when ready.')
      }, REPAIR_STOP_TIMEOUT_MS)
      const cleanup = () => {
        settled = true
        clearTimeout(timer)
        if (pendingReleaseCleanupRef.current === cleanup) {
          pendingReleaseCleanupRef.current = null
        }
      }
      pendingReleaseCleanupRef.current = cleanup
      const finish = () => {
        if (settled) return
        cleanup()
        if (sessionRef.current !== failedSession || activeIdRef.current !== id) return
        if (document.visibilityState !== 'visible') {
          offerManual('This section couldn’t be decoded. The server can try converting the video from here.')
          return
        }
        setError(null)
        setRepair({ stage: 'active', sessionKey: sessionKey + 1 })
        onSeekBeforeStart(at)
      }
      void stopDone.then(finish, finish)
    }
    videoEl.addEventListener('error', onDecodeError)
    return () => videoEl.removeEventListener('error', onDecodeError)
  }, [grant, videoEl, sessionOffsetSecs, id, repair, repairing, reviewing, stillWatching, ended, sessionKey, onSeekBeforeStart])

  const { menu: subtitles, subtitle, onAudioLanguage, pictureWait } = useSubtitles({
    grant,
    kind,
    id,
    titleKey: `${kind}-${id}`,
    showId: queue?.episodes.find((e) => e.id === id)?.showId ?? null,
    video: videoEl,
    offsetSecs: sessionOffsetSecs,
    accountScope,
  })
  const fromStart =
    effectiveStartSecs === 0 && !(autoResume && hasResumePoint) && (grant?.startSecs ?? 0) <= 0
  const subtitleWait = usePictureSubtitleWait({
    enabled: waitForPictureSubtitles,
    accountScope,
    kind,
    grant,
    eligibleForMount: !reviewing && sessionKey === 0 && !hasSwapped && !repairing,
    fromStart,
    audioLanguage,
    menu: subtitles,
    pictureWait,
  })
  const waitingForSubtitles = subtitleWait != null
  const wasWaitingRef = useRef(false)
  useEffect(() => {
    const endedWait = wasWaitingRef.current && !waitingForSubtitles
    wasWaitingRef.current = waitingForSubtitles
    if (!endedWait) return
    const modal = modalRef.current
    if (modal && !modal.contains(document.activeElement)) modal.focus()
  }, [waitingForSubtitles, modalRef])

  return (
    <MediaPlayerView
      title={title}
      error={error}
      sessionLost={sessionLost}
      recoveringVideo={recoveringVideo}
      streamGrant={streamGrant}
      startPositionSecs={effectiveStartSecs ?? startPositionSecs}
      pinnedDurationSecs={pinnedDurationSecs}
      resumePromptSecs={effectiveStartSecs == null ? (startPositionSecs ?? null) : null}
      sessionOffsetSecs={sessionOffsetSecs}
      titleDurationSecs={grant?.durationSecs ?? null}
      trickplayUrl={grant?.trickplayUrl ?? null}
      containerRef={modalRef}
      onCast={castable ? () => sendToCast(
        latest.current.pos,
        // The device matches what shows here; it decides when there is nothing to match.
        subtitles.options.length > 0 ? subtitles.selectedKey != null : undefined,
      ) : undefined}
      onClose={onClose}
      onRetry={retry}
      onRepair={repair?.stage === 'offered' ? () => {
        // The button unmounts during the new grant. Keep Escape in the dialog.
        modalRef.current?.focus()
        setError(null)
        setRepair({ stage: 'active', sessionKey: sessionKey + 1 })
        onSeekBeforeStart(repair.at)
      } : undefined}
      onResume={onResume}
      onStartOver={onStartOver}
      onSeekBeforeStart={onSeekBeforeStart}
      onPositionUpdate={onPositionUpdate}
      onEnded={onEnded}
      onDeliveryStruggling={onDeliveryStruggling}
      videoEl={videoEl}
      onVideoElement={setVideoEl}
      markers={markers}
      chapters={chapters}
      subtitles={subtitles}
      subtitle={subtitle}
      onAudioLanguage={onAudioLanguage}
      episodeNav={episodeNav}
      upNext={upNextSecs != null && nextEpisode ? { episode: nextEpisode, secondsLeft: upNextSecs } : null}
      onUpNextPlay={() => nextEpisode && pickEpisode(nextEpisode)}
      onUpNextCancel={() => {
        upNextCancelledRef.current = true
        setUpNextSecs(null)
      }}
      stillWatching={stillWatching != null}
      onKeepWatching={keepWatching}
      endCard={showEndCard ? { onReplay: replay, related, onPick: onPickRelated } : null}
      familyFilter={familyFilter}
      onAddMark={onAddMark}
      reviewBar={reviewBar}
      subtitleWait={subtitleWait}
    />
  )
}

/** Fail closed on authenticated account change so the next user never inherits an active grant. */
export function MediaPlayer(props: Props) {
  const { user, isAdmin } = useAuth()
  const accountScope = typeof user?.sub === 'string' ? user.sub.trim() : ''
  const [ownerScope, setOwnerScope] = useState(accountScope)
  const [accountSwitched, setAccountSwitched] = useState(false)
  const accountSwitchedRef = useRef(false)
  const closedForSwitchRef = useRef(false)
  const onCloseRef = useRef(props.onClose)
  const hasAccountSwitched = useCallback(() => accountSwitchedRef.current, [])
  useEffect(() => {
    onCloseRef.current = props.onClose
  })

  if (!accountSwitched) {
    if (!ownerScope && accountScope) setOwnerScope(accountScope)
    else if (ownerScope && accountScope !== ownerScope) setAccountSwitched(true)
  }

  useLayoutEffect(() => {
    if (accountSwitched) accountSwitchedRef.current = true
  }, [accountSwitched])

  useEffect(() => {
    if (!accountSwitched || closedForSwitchRef.current) return
    closedForSwitchRef.current = true
    onCloseRef.current()
  }, [accountSwitched])

  if (accountSwitched) return null
  return (
    <MediaPlayerInner
      {...props}
      accountScope={accountScope}
      isAdmin={isAdmin}
      hasAccountSwitched={hasAccountSwitched}
    />
  )
}

export default MediaPlayer
