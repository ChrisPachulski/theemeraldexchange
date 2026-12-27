import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { mediaApi, type PictureSubtitleKind, type PlayableKind, type PlaybackGrant, type PlaybackSubtitleTrack } from '../../lib/api/media'
import { rememberShowSubtitle, showTrackMemory, startupSubtitleIndex, usePlaybackPrefs } from '../../lib/playbackPrefs'
import {
  findPickedTrack,
  grantSubtitleTracks,
  isOpeningOcrTrack,
  mergeSubtitleTracks,
  pollSubtitleTracks,
  subtitleLabels,
  type SubtitleLabel,
  type SubtitlePick,
  type SubtitlePollUpdate,
} from '../../lib/subtitleTracks'
import type { SidecarSubtitle } from '../player/IptvPlayer'

export type SubtitleStatus = 'idle' | 'checking' | 'pending' | 'failed' | 'exhausted'
export type PicturePrepareStatus =
  | 'requesting' | 'done' | 'disabled' | 'unavailable' | 'inactive' | 'busy' | 'service_unavailable' | 'failed'

/** The subtitle menu's contents (MediaControls draws it). */
export type SubtitleMenu = {
  options: ReadonlyArray<SubtitleLabel & { key: string }>
  /** null = Off. */
  selectedKey: string | null
  /** More tracks are still being prepared. */
  pending: boolean
  /** Lookup state for the popover status line and manual recheck control. */
  status?: SubtitleStatus
  picturesUnavailable?: boolean
  picturePrepareStatus?: PicturePrepareStatus
  onSelect: (key: string | null) => void
  /** Recheck the current grant's subtitle list URL without requesting a new playback grant. */
  onRetry?: () => void
  /** Explicitly opt into on-demand OCR preparation for the active title. */
  onPreparePicture?: () => void
}

export function resolveSubtitleStatus(menu: Pick<SubtitleMenu, 'status' | 'pending'>): SubtitleStatus {
  return menu.status ?? (menu.pending ? 'pending' : 'idle')
}

function nextSubtitleStatus(
  prevStatus: SubtitleStatus | null,
  update: Pick<SubtitlePollUpdate, 'pending' | 'failed' | 'exhausted'>,
): SubtitleStatus {
  if (update.pending) {
    if (!update.failed) return 'pending'
    return prevStatus === 'pending' ? 'pending' : 'checking'
  }
  if (update.failed) return 'failed'
  if (update.exhausted) return 'exhausted'
  return 'idle'
}

function isPictureSubtitleKind(kind: PlayableKind | undefined): kind is PictureSubtitleKind {
  return kind === 'movie' || kind === 'episode' || kind === 'video'
}

function classifyPrepareError(err: unknown): PicturePrepareStatus {
  const e = err && typeof err === 'object' ? (err as { status?: unknown; code?: unknown }) : null
  if (e?.code === 'picture_read_disabled') return 'disabled'
  if (e?.code === 'playback_inactive') return 'inactive'
  if (e?.code === 'picture_read_busy' || e?.status === 429) return 'busy'
  if (e?.code === 'picture_read_unavailable' || e?.status === 422 || e?.status === 404) return 'unavailable'
  if (e?.status === 503) return 'service_unavailable'
  return 'failed'
}

function validSubtitlesUrl(url: string | null | undefined): string | null {
  const trimmed = url?.trim()
  if (!trimmed) return null
  if (trimmed.startsWith('/')) return trimmed
  try {
    const parsed = new URL(trimmed)
    return parsed.protocol === 'http:' || parsed.protocol === 'https:' ? trimmed : null
  } catch {
    return null
  }
}

/** Subtitle tracks the element itself exposes (inside an mp4 or an HLS
 *  manifest), as opposed to the <track> the player adds. */
function ownTextTracks(video: HTMLVideoElement): TextTrack[] {
  const ours = Array.from(video.querySelectorAll<HTMLTrackElement>('track[data-sidecar]'), (el) => el.track)
  return Array.from(video.textTracks ?? []).filter(
    (t) => (t.kind === 'subtitles' || t.kind === 'captions') && !ours.includes(t),
  )
}

const OWN_KEY = 'native-'

function describeOwnTrack(t: TextTrack, i: number): PlaybackSubtitleTrack {
  return {
    key: `${OWN_KEY}${i}`,
    url: '',
    language: t.language || null,
    title: t.label || null,
    forced: false,
    sdh: false,
    source: 'embedded',
    shifted: false,
  }
}

function showOwnTrack(video: HTMLVideoElement, selectedKey: string | null): void {
  ownTextTracks(video).forEach((t, i) => {
    const mode = selectedKey === `${OWN_KEY}${i}` ? 'showing' : 'disabled'
    if (t.mode !== mode) t.mode = mode
  })
}

/**
 * The playing title's subtitles: which tracks there are (the grant's, plus
 * those that become ready later), which one shows, and the viewer's pick. The
 * startup choice (per-show memory, then the playback prefs) stands until the
 * viewer picks; a pick holds across re-grants of the same title.
 */
export type SubtitlePictureWaitState = {
  checked: boolean
  hasReadySubtitles: boolean
  explicitOff: boolean
  subtitlesUrlValid: boolean
}

export function useSubtitles({
  grant,
  kind,
  id,
  titleKey,
  showId,
  video,
  offsetSecs,
  accountScope = '',
}: {
  grant: PlaybackGrant | null
  kind?: PlayableKind
  id?: number
  /** Identifies the title; a pick does not outlive it. */
  titleKey: string
  showId: number | null
  video: HTMLVideoElement | null
  offsetSecs: number
  /** Authenticated user sub; changing it aborts in-flight picture preparation. */
  accountScope?: string
}): {
  menu: SubtitleMenu
  subtitle: SidecarSubtitle | null
  onAudioLanguage: (language: string | null) => void
  pictureWait: SubtitlePictureWaitState
} {
  const prefs = usePlaybackPrefs()
  // Both belong to one grant; a stale one is ignored.
  const [listed, setListed] = useState<{
    grant: PlaybackGrant
    tracks: PlaybackSubtitleTrack[]
    status: SubtitleStatus
  } | null>(null)
  const [retryState, setRetryState] = useState<{ grant: PlaybackGrant; count: number } | null>(null)
  const [prepareState, setPrepareState] = useState<{
    grant: PlaybackGrant
    accountScope: string
    status: PicturePrepareStatus
  } | null>(null)
  const [audio, setAudio] = useState<{ grant: PlaybackGrant; language: string | null } | null>(null)
  const [picked, setPicked] = useState<{ titleKey: string; pick: SubtitlePick | null } | null>(null)
  const [ownTracks, setOwnTracks] = useState<PlaybackSubtitleTrack[]>([])
  const pollingRef = useRef(false)
  const prepareAbortRef = useRef<AbortController | null>(null)
  const subtitlesUrl = validSubtitlesUrl(grant?.subtitlesUrl)
  const retryCount = retryState?.grant === grant ? retryState.count : 0
  const pictureKind = isPictureSubtitleKind(kind) ? kind : null

  useEffect(() => {
    void retryCount
    if (!grant || !subtitlesUrl) return undefined
    pollingRef.current = true
    const stop = pollSubtitleTracks({
      opening: Boolean(grant.forcedPictureSubtitleLanguages?.length),
      fetchList: (signal) => mediaApi.subtitleTracks(subtitlesUrl, { signal }),
      onList: (update) => {
        if (!update.pending) pollingRef.current = false
        setListed((prev) => {
          const sameGrant = prev?.grant === grant
          const base = sameGrant ? prev.tracks : (grant.subtitles ?? [])
          const status = nextSubtitleStatus(sameGrant ? prev.status : null, update)
          return { grant, tracks: mergeSubtitleTracks(base, update.tracks), status }
        })
      },
    })
    return () => {
      pollingRef.current = false
      stop()
    }
  }, [grant, subtitlesUrl, retryCount])

  useEffect(() => {
    void grant
    void pictureKind
    void id
    void accountScope
    return () => {
      prepareAbortRef.current?.abort()
      prepareAbortRef.current = null
    }
  }, [grant, pictureKind, id, accountScope])

  const triggerRecheck = useCallback((targetGrant: PlaybackGrant, nextStatus: 'checking' | 'pending') => {
    pollingRef.current = true
    setListed((prev) => ({
      grant: targetGrant,
      tracks: prev?.grant === targetGrant ? prev.tracks : (targetGrant.subtitles ?? []),
      status: nextStatus,
    }))
    setRetryState((prev) => ({ grant: targetGrant, count: prev?.grant === targetGrant ? prev.count + 1 : 1 }))
  }, [])

  const onRetry = useCallback(() => {
    if (!grant || !subtitlesUrl || pollingRef.current || prepareAbortRef.current) return
    triggerRecheck(grant, 'checking')
  }, [grant, subtitlesUrl, triggerRecheck])

  const current = listed?.grant === grant ? listed : null
  const offered = useMemo(
    () => (current?.tracks.length ? current.tracks : grantSubtitleTracks(grant)),
    [current, grant],
  )
  // The element's own tracks are the same subtitles again when the server
  // offers a list, so they only count without one.
  const tracks = offered.length > 0 ? offered : ownTracks

  const playingAudio = audio?.grant === grant ? (audio?.language ?? null) : null
  const selected = useMemo(() => {
    if (picked?.titleKey === titleKey) return picked.pick && findPickedTrack(tracks, picked.pick)
    const i = startupSubtitleIndex({
      tracks,
      memory: showId != null ? showTrackMemory(showId) : null,
      prefs,
      playingAudioLanguage: playingAudio,
    })
    return i >= 0 ? tracks[i] : null
  }, [picked, titleKey, tracks, showId, prefs, playingAudio])
  const selectedKey = selected?.key ?? null

  // Keep the element's own tracks to the choice: Safari turns one on by itself.
  useEffect(() => {
    if (!video) return undefined
    const list = video.textTracks as TextTrackList | undefined
    const apply = () => showOwnTrack(video, selectedKey)
    const refresh = () => {
      const next = ownTextTracks(video).map(describeOwnTrack)
      setOwnTracks((prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next))
      apply()
    }
    refresh()
    list?.addEventListener?.('addtrack', refresh)
    list?.addEventListener?.('removetrack', refresh)
    list?.addEventListener?.('change', apply)
    return () => {
      list?.removeEventListener?.('addtrack', refresh)
      list?.removeEventListener?.('removetrack', refresh)
      list?.removeEventListener?.('change', apply)
    }
  }, [video, selectedKey])

  const onSelect = useCallback(
    (key: string | null) => {
      const track = tracks.find((t) => t.key === key) ?? null
      setPicked({ titleKey, pick: track })
      if (showId != null) rememberShowSubtitle(showId, track && (track.language || 'und'), track ?? {})
    },
    [tracks, titleKey, showId],
  )
  const onAudioLanguage = useCallback(
    (language: string | null) => {
      if (grant) setAudio((prev) => (prev?.grant === grant && prev.language === language ? prev : { grant, language }))
    },
    [grant],
  )

  const options = useMemo(() => {
    const labels = subtitleLabels(tracks)
    return tracks.map((t, i) => ({ key: t.key, ...labels[i] }))
  }, [tracks])

  const status: SubtitleStatus = current?.status ?? 'idle'
  const ocrCount = offered.filter((track) => track.source === 'ocr' && !isOpeningOcrTrack(track)).length
  const hasOpeningOcr = offered.some(isOpeningOcrTrack)
  const pictureCount = grant?.pictureSubtitleCount ?? 0
  const picturesUnavailable = pictureCount > ocrCount
  const unpreparedPictures = pictureCount > 0 && ocrCount === 0
  const prepareStatus =
    unpreparedPictures && prepareState?.grant === grant && prepareState.accountScope === accountScope
      ? prepareState.status
      : undefined
  const activePrepare = status === 'idle' && hasOpeningOcr && prepareStatus === 'done'
    ? 'failed'
    : prepareStatus
  const canPreparePicture =
    grant != null && pictureKind != null && id != null && subtitlesUrl != null && current != null &&
    unpreparedPictures && activePrepare !== 'done' && activePrepare !== 'disabled' && activePrepare !== 'unavailable'

  const onPreparePicture = useCallback(() => {
    if (!canPreparePicture || !grant || !pictureKind || id == null || status !== 'idle' || pollingRef.current || prepareAbortRef.current) return
    const controller = new AbortController()
    prepareAbortRef.current = controller
    setPrepareState({ grant, accountScope, status: 'requesting' })
    void mediaApi.preparePictureSubtitles(pictureKind, id, { signal: controller.signal }).then(
      (res) => {
        if (controller.signal.aborted || prepareAbortRef.current !== controller) return
        prepareAbortRef.current = null
        setPrepareState({ grant, accountScope, status: 'done' })
        triggerRecheck(grant, res.pending ? 'pending' : 'checking')
      },
      (err) => {
        if (controller.signal.aborted || prepareAbortRef.current !== controller) return
        prepareAbortRef.current = null
        setPrepareState({ grant, accountScope, status: classifyPrepareError(err) })
      },
    )
  }, [canPreparePicture, grant, pictureKind, id, accountScope, status, triggerRecheck])

  const explicitOff =
    (picked?.titleKey === titleKey && picked.pick === null) ||
    (showId != null && showTrackMemory(showId)?.subtitleOff === true)

  return {
    menu: {
      options,
      selectedKey,
      pending: status === 'pending',
      status,
      picturesUnavailable,
      ...(activePrepare ? { picturePrepareStatus: activePrepare } : {}),
      onSelect,
      ...(subtitlesUrl && current ? { onRetry } : {}),
      ...(canPreparePicture ? { onPreparePicture } : {}),
    },
    subtitle: selected?.url
      ? {
          url: selected.url,
          language: selected.language,
          label: options.find((o) => o.key === selected.key)?.name ?? '',
          offsetSecs,
        }
      : null,
    onAudioLanguage,
    pictureWait: {
      checked: current != null,
      hasReadySubtitles: offered.some((track) => Boolean(track.url)),
      explicitOff,
      subtitlesUrlValid: subtitlesUrl != null,
    },
  }
}
