import { languageMatches, languageName } from './playbackPrefs'
import type { EpisodeFileInfo, MediaEpisode, WatchEntry } from './api/media'
import { formatPlaybackTime } from '../components/media/playbackSession'

// Watch-state selectors for the library posters and detail screens (Apple
// MediaLibraryStore.watchProgress + SeriesPlaybackSummary parity).

/** Watched fraction 0..1; 0 when the duration is unknown. */
export function watchFraction(row: WatchEntry | undefined): number {
  return row?.durationSecs ? Math.min(1, row.positionSecs / row.durationSecs) : 0
}

/** Poster/row overlay: a Watched mark once completed, else a resume bar while
 *  in progress (Apple hides bars under 1%). */
export function watchBadge(row: WatchEntry | undefined): { watched: boolean; progress: number | null } {
  const fraction = watchFraction(row)
  return {
    watched: row?.completed === true,
    progress: row && !row.completed && fraction > 0.01 ? fraction : null,
  }
}

export function remainingMinutes(row: WatchEntry | undefined): number | null {
  if (!row || row.completed || row.positionSecs <= 0 || !row.durationSecs || row.durationSecs <= row.positionSecs) return null
  return Math.max(1, Math.round((row.durationSecs - row.positionSecs) / 60))
}

export function episodeFileLabels(file?: EpisodeFileInfo): string[] {
  if (!file) return []
  const labels: string[] = []
  const height = file.video_height
  const resolution = height && height > 0 ? (height >= 1600 ? '4K' : `${height}p`) : ''
  const codec = file.video_codec?.toUpperCase()
  const video = [resolution, file.hdr_format, codec === 'H264' ? 'H.264' : codec].filter(Boolean).join(' ')
  if (video) labels.push(video)
  const tagged = (s: string | null) => !!s && !['und', 'zxx'].includes(s.toLowerCase())
  const tracks = Array.isArray(file.audio) ? file.audio : []
  const track = tracks.find(t => languageMatches(t.language, 'en')) ?? tracks.find(t => tagged(t.language)) ?? tracks[0]
  if (track) {
    const name = track.language && tagged(track.language) ? languageName(track.language) : ''
    const c = track.channels
    const channels = c === 1 ? 'Mono' : c === 2 ? 'Stereo' : c === 6 ? '5.1' : c === 8 ? '7.1' : c ? `${c} ch` : ''
    const format = [track.codec?.toUpperCase(), channels].filter(Boolean).join(' ')
    if (name || format) labels.push(name && format ? `${name} (${format})` : name || format)
  }
  const subs = Array.isArray(file.subtitles) ? file.subtitles : []
  const languages = new Set(subs.flatMap(t => t.language && tagged(t.language) ? [languageName(t.language)] : []))
  if (languages.size) labels.push(`CC ${[...languages][0]}${languages.size > 1 ? ' +' + (languages.size - 1) : ''}`)
  return labels
}

/** Movie Play label: "Resume · 42 min left" when the duration is known (Plex
 *  captions time remaining), "Resume 12:34" when it isn't, else undefined (the
 *  caller's default). */
export function resumeLabel(row: WatchEntry | undefined): string | undefined {
  if (!row || row.completed || row.positionSecs <= 0) return undefined
  const left = remainingMinutes(row)
  if (left) return `Resume · ${left} min left`
  return `Resume ${formatPlaybackTime(row.positionSecs)}`
}

export type SeriesPlayback = {
  /** Latest partial, first unwatched regular episode, or first on a rewatch. */
  target: MediaEpisode | null
  isResume: boolean
  /** Season the browser opens on: the resume target's, else the last-watched
   *  one, else the first downloaded. null when nothing is downloaded. */
  defaultSeason: number | null
}

/** One-tap series play target + default season from the show's local
 *  episodes and the watch map (keyed `kind:id`). Specials (season 0) are
 *  never the target, as on Apple. */
export function seriesPlayback(
  episodes: ReadonlyArray<MediaEpisode>,
  watch: ReadonlyMap<string, WatchEntry> | undefined,
): SeriesPlayback {
  const ordered = episodes
    .filter((e) => e.season > 0)
    .sort((a, b) => a.season - b.season || a.episode - b.episode || a.id - b.id)
  const rowFor = (e: MediaEpisode) => watch?.get(`episode:${e.id}`)
  let unfinished: MediaEpisode | null = null
  let lastWatched: MediaEpisode | null = null
  for (const e of ordered) {
    const r = rowFor(e)
    if (!r || (!r.completed && r.positionSecs <= 0)) continue
    // A rewatch can be earlier in the series than another partial episode.
    // Break equal timestamps by episode order as on older servers.
    if (!lastWatched || r.watchedAt >= (rowFor(lastWatched)?.watchedAt ?? '')) lastWatched = e
    if (!r.completed && (!unfinished || r.watchedAt >= (rowFor(unfinished)?.watchedAt ?? ''))) unfinished = e
  }
  const target = unfinished ?? ordered.find(e => !rowFor(e)?.completed) ?? ordered[0] ?? null
  const isResume = unfinished != null
  return {
    target,
    isResume,
    defaultSeason: isResume && target ? target.season : (lastWatched?.season ?? target?.season ?? null),
  }
}
