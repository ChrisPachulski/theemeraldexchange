/* eslint-disable react-refresh/only-export-components -- the episode label
   formatters are shared with TvTab and the player; fast-refresh is irrelevant
   for pure functions. */
import { useMemo } from 'react'
import { useMediaEpisodes } from '../../lib/hooks/useMediaLibrary'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import { remainingMinutes, seriesPlayback, watchBadge } from '../../lib/watchState'
import type { MediaEpisode, WatchEntry } from '../../lib/api/media'
import { formatPlaybackTime } from './playbackSession'
import './EpisodePicker.css'

export function episodeCode(ep: Pick<MediaEpisode, 'season' | 'episode'>): string {
  return `S${String(ep.season).padStart(2, '0')}E${String(ep.episode).padStart(2, '0')}`
}

/** Format an episode label like "Show — S02E05 · Title". The em dash here is
 *  a SEPARATOR between data fields (show vs episode code), not prose copy —
 *  DESIGN.md's em-dash law governs sentence punctuation; this is the same
 *  glyph-as-delimiter idiom as the stat-table '—' placeholders. */
export function episodeLabel(showTitle: string, ep: MediaEpisode): string {
  const code = episodeCode(ep)
  return ep.title ? `${showTitle} — ${code} · ${ep.title}` : `${showTitle} — ${code}`
}

function episodeWatch(
  ep: MediaEpisode,
  watch: ReadonlyMap<string, WatchEntry> | undefined,
): WatchEntry | undefined {
  const saved = watch?.get(`episode:${ep.id}`)
  if (!saved) return undefined
  const scanned = ep.fileInfo?.duration_secs
  const duration = scanned && scanned > 0 ? scanned : saved.durationSecs
  return duration ? { ...saved, durationSecs: duration } : saved
}

/** The episode rows, shared by this picker and the player's queue popover.
 *  `currentId` marks the playing episode (aria-current). */
export function EpisodeList({
  episodes,
  currentId,
  watch,
  onPick,
}: {
  episodes: ReadonlyArray<MediaEpisode>
  currentId?: number
  watch?: ReadonlyMap<string, WatchEntry>
  onPick: (ep: MediaEpisode) => void
}) {
  return (
    <ul className="media-episode-list">
      {episodes.map((ep) => {
        const row = episodeWatch(ep, watch)
        const badge = row ? watchBadge(row) : null
        const left = remainingMinutes(row)
        const status = badge?.watched
          ? 'Watched'
          : left != null
            ? `${left} min left`
            : row && !row.completed && row.positionSecs > 0
              ? formatPlaybackTime(row.positionSecs)
              : null
        return (
          <li key={ep.id}>
            <button
              type="button"
              className="media-episode-list__item"
              aria-current={ep.id === currentId ? 'true' : undefined}
              onClick={() => onPick(ep)}
            >
              <span className="media-episode-list__code">{episodeCode(ep)}</span>
              <span className="media-episode-list__title">{ep.title ?? 'Untitled'}</span>
              {status && <span className="media-episode-list__status">{status}</span>}
              {badge?.progress != null && (
                <span className="media-episode-list__progress" aria-hidden="true">
                  <span style={{ width: `${Math.round(badge.progress * 100)}%` }} />
                </span>
              )}
            </button>
          </li>
        )
      })}
    </ul>
  )
}

export type EpisodeWatchState = {
  /** Per-member watch entries keyed by `kind:id` (undefined while loading or after failure). */
  data?: ReadonlyMap<string, WatchEntry>
  /** True while the parent's initial watch read is still in flight. */
  isPending?: boolean
}

type Props = {
  /** media-core show id (NOT a TMDB/Sonarr id). */
  showId: number
  showTitle: string
  /** Optional parent-owned watch query state (e.g. LocalLibraryTab's
   *  useMediaWatch). Enables the one-tap Resume/Play action and per-episode
   *  watch status without issuing a duplicate watch request. */
  watch?: EpisodeWatchState
  onClose: () => void
  onPlay: (ep: MediaEpisode, label: string, resumeNow?: boolean) => void
}

/**
 * Episode picker overlay. Reuses the shared .iptv-player-modal chrome; lists a
 * media-core show's episodes and plays the chosen one. Used by LocalLibraryTab
 * (with parent watch state for one-tap resume/play-next) and Live search's
 * library hits (the TV detail plays from its own season browser).
 */
export function EpisodePicker({ showId, showTitle, watch, onClose, onPlay }: Props) {
  const episodes = useMediaEpisodes(showId)
  // Plain-div dialog: useModalA11y supplies the focus trap, Escape-to-close,
  // and focus restoration that aria-modal="true" promises (LiveTab pattern).
  const modalRef = useModalA11y<HTMLDivElement>(onClose)

  const items = episodes.data?.items
  const hasWatch = watch !== undefined
  const watchPending = watch?.isPending === true
  const watchMap = watch?.data

  const primary = useMemo(() => {
    if (!hasWatch || watchPending || !items?.length) return null
    const playback = seriesPlayback(items, watchMap)
    const target = playback.target
    if (!target) return null
    const targetWatch = episodeWatch(target, watchMap)
    const label = `${playback.isResume ? 'Resume' : 'Play'} S${target.season}E${target.episode}`
    let meta: string
    if (playback.isResume) {
      const left = remainingMinutes(targetWatch)
      const progress = left
        ? `${left} min left`
        : targetWatch && targetWatch.positionSecs > 0
          ? formatPlaybackTime(targetWatch.positionSecs)
          : null
      meta = [target.title, progress].filter(Boolean).join(' · ')
    } else if (targetWatch?.completed) {
      meta = ['Watch again', target.title].filter(Boolean).join(' · ')
    } else {
      const hasCompleted =
        !!watchMap && items.some((e) => e.season > 0 && watchMap.get(`episode:${e.id}`)?.completed)
      meta = [hasCompleted ? 'Next episode' : null, target.title].filter(Boolean).join(' · ')
    }
    return { target, label, meta, resumeNow: playback.isResume }
  }, [hasWatch, watchPending, items, watchMap])

  return (
    <div
      ref={modalRef}
      className="iptv-player-modal"
      role="dialog"
      aria-modal="true"
      aria-label={`${showTitle} episodes`}
      tabIndex={-1}
    >
      <div className="iptv-player-modal__header">
        <h2>{showTitle}</h2>
        <button
          className="iptv-player-modal__close"
          type="button"
          onClick={onClose}
          aria-label="Close episode list"
        >
          ×
        </button>
      </div>
      {primary && (
        <div className="media-episode-picker__primary">
          <button
            type="button"
            className="media-episode-picker__play"
            onClick={() => onPlay(primary.target, episodeLabel(showTitle, primary.target), primary.resumeNow)}
          >
            {primary.label}
          </button>
          {primary.meta && <span className="media-episode-picker__meta">{primary.meta}</span>}
        </div>
      )}
      {episodes.isPending && <p className="iptv-tab__status">Loading episodes…</p>}
      {episodes.error && (
        <p className="iptv-tab__status iptv-tab__status--error">Couldn't load episodes.</p>
      )}
      {episodes.data && episodes.data.items.length === 0 && (
        <p className="iptv-tab__status">No episodes scanned for this show.</p>
      )}
      {episodes.data && episodes.data.items.length > 0 && (
        <EpisodeList
          episodes={episodes.data.items}
          watch={watchPending ? undefined : watchMap}
          onPick={(ep) => onPlay(ep, episodeLabel(showTitle, ep))}
        />
      )}
    </div>
  )
}

export default EpisodePicker
