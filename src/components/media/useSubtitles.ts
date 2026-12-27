import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { mediaApi, type PlaybackGrant, type PlaybackSubtitleTrack } from '../../lib/api/media'
import { rememberShowSubtitle, showTrackMemory, startupSubtitleIndex, usePlaybackPrefs } from '../../lib/playbackPrefs'
import {
  findPickedTrack,
  grantSubtitleTracks,
  mergeSubtitleTracks,
  pollSubtitleTracks,
  subtitleLabels,
  type SubtitleLabel,
  type SubtitlePick,
  type SubtitlePollUpdate,
} from '../../lib/subtitleTracks'
import type { SidecarSubtitle } from '../player/IptvPlayer'

export type SubtitleStatus = 'idle' | 'checking' | 'pending' | 'failed' | 'exhausted'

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
  onSelect: (key: string | null) => void
  /** Recheck the current grant's subtitle list URL without requesting a new playback grant. */
  onRetry?: () => void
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
export function useSubtitles({
  grant,
  titleKey,
  showId,
  video,
  offsetSecs,
}: {
  grant: PlaybackGrant | null
  /** Identifies the title; a pick does not outlive it. */
  titleKey: string
  showId: number | null
  video: HTMLVideoElement | null
  offsetSecs: number
}): {
  menu: SubtitleMenu
  subtitle: SidecarSubtitle | null
  onAudioLanguage: (language: string | null) => void
} {
  const prefs = usePlaybackPrefs()
  // Both belong to one grant; a stale one is ignored.
  const [listed, setListed] = useState<{
    grant: PlaybackGrant
    tracks: PlaybackSubtitleTrack[]
    status: SubtitleStatus
  } | null>(null)
  const [retryState, setRetryState] = useState<{ grant: PlaybackGrant; count: number } | null>(null)
  const [audio, setAudio] = useState<{ grant: PlaybackGrant; language: string | null } | null>(null)
  const [picked, setPicked] = useState<{ titleKey: string; pick: SubtitlePick | null } | null>(null)
  const [ownTracks, setOwnTracks] = useState<PlaybackSubtitleTrack[]>([])
  const pollingRef = useRef(false)
  const subtitlesUrl = validSubtitlesUrl(grant?.subtitlesUrl)
  const retryCount = retryState?.grant === grant ? retryState.count : 0

  useEffect(() => {
    void retryCount
    if (!grant || !subtitlesUrl) return undefined
    pollingRef.current = true
    const stop = pollSubtitleTracks({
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

  const onRetry = useCallback(() => {
    if (!grant || !subtitlesUrl || pollingRef.current) return
    pollingRef.current = true
    setListed((prev) => ({
      grant,
      tracks: prev?.grant === grant ? prev.tracks : (grant.subtitles ?? []),
      status: 'checking',
    }))
    setRetryState((prev) => ({
      grant,
      count: prev?.grant === grant ? prev.count + 1 : 1,
    }))
  }, [grant, subtitlesUrl])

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
  const picturesUnavailable = (grant?.pictureSubtitleCount ?? 0) > offered.filter((track) => track.source === 'ocr').length

  return {
    menu: {
      options,
      selectedKey,
      pending: status === 'pending',
      status,
      picturesUnavailable,
      onSelect,
      ...(subtitlesUrl && current ? { onRetry } : {}),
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
  }
}
