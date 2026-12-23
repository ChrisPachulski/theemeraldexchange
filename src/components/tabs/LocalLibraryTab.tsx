import { useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { mediaApi, type MediaMovie, type MediaShow } from '../../lib/api/media'
import { useAuth } from '../../lib/auth'
import { resumePosition, useMediaWatch } from '../../lib/hooks/useMediaLibrary'
import { useRatingGate } from '../../lib/hooks/usePolicy'
import { useIntent } from '../../lib/router'
import { stripArticle } from '../../lib/title'
import { SearchInput } from '../search/SearchInput'
import { ResultGrid } from '../search/ResultGrid'
import { MediaCard } from '../search/MediaCard'
import { EpisodePicker } from '../media/EpisodePicker'
import { MediaPlayer } from '../media/MediaPlayer'
import { LoadingPulse } from '../feedback/LoadingPulse'
import { EmeraldMark } from '../atmosphere/EmeraldMark'
import './TvTab.css'

type Playing = { kind: 'movie' | 'episode'; id: number; title: string }

/**
 * Movies or TV Shows on an install without Radarr or Sonarr (the default one):
 * what the server found in the media folder, a tap away from playing. With
 * those services the richer MoviesTab / TvTab take over (see App.tsx).
 */
export function LocalLibraryTab({ kind }: { kind: 'movies' | 'tv' }) {
  const [filter, setFilter] = useState('')
  const [show, setShow] = useState<MediaShow | null>(null)
  const [playing, setPlaying] = useState<Playing | null>(null)
  const ratingGate = useRatingGate()
  const watch = useMediaWatch(true)
  const library = useQuery<Array<MediaMovie | MediaShow>>({
    queryKey: ['media', kind === 'movies' ? 'movies' : 'shows', 'index'],
    queryFn: ({ signal }) => (kind === 'movies' ? mediaApi.allMovies({ signal }) : mediaApi.allShows({ signal })),
    staleTime: 60_000,
    // A new server is still scanning: titles appear by themselves.
    refetchInterval: (q) => (q.state.data?.length ? false : 3_000),
  })
  const titles = useMemo(() => {
    const words = filter.trim().toLowerCase()
    return (library.data ?? [])
      .filter((t) => ratingGate.allows(t.contentRating) && t.title.toLowerCase().includes(words))
      .sort((a, b) => stripArticle(a.title).localeCompare(stripArticle(b.title)) || (a.year ?? 0) - (b.year ?? 0))
  }, [library.data, filter, ratingGate])

  const open = (t: MediaMovie | MediaShow) => {
    if (kind === 'tv') setShow(t as MediaShow)
    else setPlaying({ kind: 'movie', id: t.id, title: t.title })
  }
  useIntent(kind, !library.isPending, (ref) => {
    const hit = library.data?.find((t) => String(t.id) === ref && ratingGate.allows(t.contentRating))
    if (hit) open(hit)
  })

  const what = kind === 'movies' ? 'movies' : 'shows'
  return (
    <section className="tv-tab" aria-label={kind === 'movies' ? 'Movies' : 'TV Shows'}>
      {library.isPending && <LoadingPulse>Loading library</LoadingPulse>}
      {library.error && !library.data && (
        <div className="tv-tab__error">
          <p>Couldn't load your library.</p>
          <p className="tv-tab__error-detail">{String(library.error)}</p>
        </div>
      )}
      {library.data?.length === 0 && <EmptyLibrary what={what} />}
      {!!library.data?.length && (
        <>
          <SearchInput
            value={filter}
            onChange={setFilter}
            placeholder={`Find in your ${what}`}
            ariaLabel={`Find in your ${what}`}
          />
          {titles.length === 0 && <p className="tv-tab__hint">Nothing in your library matches.</p>}
          <ResultGrid
            items={titles}
            getKey={(t) => t.id}
            renderItem={(t) => {
              const seen = kind === 'movies' ? watch.data?.get(`movie:${t.id}`) : undefined
              return (
                <MediaCard
                  poster={t.posterPath ?? undefined}
                  title={t.title}
                  year={t.year ?? undefined}
                  overview={t.overview ?? undefined}
                  watched={seen?.completed}
                  onClick={() => open(t)}
                />
              )
            }}
          />
        </>
      )}
      {show && !playing && (
        <EpisodePicker
          showId={show.id}
          showTitle={show.title}
          onClose={() => setShow(null)}
          onPlay={(ep, title) => setPlaying({ kind: 'episode', id: ep.id, title })}
        />
      )}
      {playing && (
        <MediaPlayer
          key={`${playing.kind}:${playing.id}`}
          kind={playing.kind}
          id={playing.id}
          title={playing.title}
          startPositionSecs={resumePosition(watch.data?.get(`${playing.kind}:${playing.id}`))}
          onClose={() => setPlaying(null)}
        />
      )}
    </section>
  )
}

/** Why there is nothing here: still looking, not allowed to look, or empty. */
function EmptyLibrary({ what }: { what: string }) {
  const { isAdmin } = useAuth()
  const scan = useQuery({
    queryKey: ['media', 'scan'],
    queryFn: ({ signal }) => mediaApi.scanStatus({ signal }),
    enabled: isAdmin,
    refetchInterval: 3_000,
  })
  const closed = scan.data?.unreadable ?? 0
  return (
    <div className="tv-tab__empty">
      <EmeraldMark width={56} variant="single" />
      <p className="tv-tab__hint" role={closed ? 'alert' : undefined}>
        {closed
          ? `The server is not allowed to read ${closed === 1 ? 'a file or folder' : `${closed} files or folders`} in your media folder. Give every user read access to it, then run the installer again.`
          : scan.data?.scanning
            ? 'Looking through your media folder…'
            : `No ${what} in your media folder yet.`}
      </p>
      {isAdmin && !scan.data?.scanning && (
        <button
          type="button"
          className="iptv-tab__retry"
          onClick={() => void mediaApi.startScan().finally(() => scan.refetch())}
        >
          Look again
        </button>
      )}
      {closed > 0 && scan.data?.unreadableSample && (
        <p className="tv-tab__error-detail">First one: {scan.data.unreadableSample}</p>
      )}
    </div>
  )
}
