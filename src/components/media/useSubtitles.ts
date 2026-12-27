import { useCallback, useEffect, useMemo, useState } from 'react'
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
} from '../../lib/subtitleTracks'
import type { SidecarSubtitle } from '../player/IptvPlayer'

/** The subtitle menu's contents (MediaControls draws it). */
export type SubtitleMenu = {
  options: ReadonlyArray<SubtitleLabel & { key: string }>
  /** null = Off. */
  selectedKey: string | null
  /** More tracks are still being prepared. */
  pending: boolean
  picturesUnavailable?: boolean
  onSelect: (key: string | null) => void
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
  const [listed, setListed] = useState<{ grant: PlaybackGrant; tracks: PlaybackSubtitleTrack[]; pending: boolean } | null>(null)
  const [audio, setAudio] = useState<{ grant: PlaybackGrant; language: string | null } | null>(null)
  const [picked, setPicked] = useState<{ titleKey: string; pick: SubtitlePick | null } | null>(null)
  const [ownTracks, setOwnTracks] = useState<PlaybackSubtitleTrack[]>([])

  useEffect(() => {
    const url = grant?.subtitlesUrl
    if (!grant || !url) return undefined
    let known = grant.subtitles ?? []
    return pollSubtitleTracks({
      fetchList: (signal) => mediaApi.subtitleTracks(url, { signal }),
      onList: ({ tracks, pending }) => {
        known = mergeSubtitleTracks(known, tracks)
        setListed({ grant, tracks: known, pending })
      },
    })
  }, [grant])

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

  return {
    menu: {
      options, selectedKey, pending: current?.pending ?? false, onSelect,
      picturesUnavailable: (grant?.pictureSubtitleCount ?? 0) > offered.filter((track) => track.source === 'ocr').length,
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
