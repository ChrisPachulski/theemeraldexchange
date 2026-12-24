import { Suspense, lazy, useMemo, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { PosterArtwork } from '../PosterArtwork'
import { errorStatus } from '../../lib/api/errors'
import { posterImg } from '../../lib/api/images'
import { postTonightPlay, type TonightItem } from '../../lib/api/tonight'
import { useAuth } from '../../lib/auth'
import { pickPoster } from '../../lib/hooks/useRecentlyAdded'
import { useTonight } from '../../lib/hooks/useTonight'
import { TONIGHT_LEAD, isResuming, loadRoom, saveRoom, toggleMember, tonightPlayerTitle, tonightProgress } from './tonight'
import './TonightShelf.css'

// The player only loads once something is played.
const MediaPlayer = lazy(() =>
  import('../media/MediaPlayer').then((m) => ({ default: m.MediaPlayer })),
)

// A lead card is 1.3 times a shelf card, so 218 CSS px at its widest.
const LEAD_SIZES = '218px'

type Library = {
  tmdbId?: number | null
  images?: Array<{ coverType: string; remoteUrl?: string; url?: string }>
}

function posters(items: Library[] | undefined): Map<number, string> {
  const map = new Map<number, string>()
  for (const item of items ?? []) {
    const poster = pickPoster(item.images)
    if (item.tmdbId && poster) map.set(item.tmdbId, poster)
  }
  return map
}

// Owned titles nobody in the room has finished, best pick first. A click
// plays straight away (the movie, or the room's next episode) and tells the
// gateway the evening started here, with the room the picker showed.
// A title already under Continue watching is left to that row, right below.
export function TonightShelf({ movies, shows, resuming, resumingPending }: {
  movies?: Library[]
  shows?: Library[]
  /** The Continue watching titles (resumeKeys). */
  resuming?: ReadonlySet<string>
  /** Still unknown: wait, so no card is drawn and then pulled away. */
  resumingPending?: boolean
}) {
  const sub = useAuth().user?.sub ?? ''
  const qc = useQueryClient()
  const [picked, setPicked] = useState<string[] | null>(null)
  const asked = useMemo(() => picked ?? loadRoom(sub), [picked, sub])
  const row = useTonight(asked, !!sub)
  const [playing, setPlaying] = useState<TonightItem | null>(null)
  const moviePosters = useMemo(() => posters(movies), [movies])
  const showPosters = useMemo(() => posters(shows), [shows])

  if (!sub) return null
  if (row.isPending || (resumingPending && !row.isError)) return <p className="home-shelf__notice" role="status">Loading Tonight…</p>
  if (row.isError) {
    // The web app ships before the server does: one without the route yet has
    // no row, which is not a failure to report.
    if (errorStatus(row.error) === 404) return null
    return (
      <div className="home-shelf__notice" role="alert">
        Couldn’t load Tonight.{' '}
        <button type="button" className="home-shelf__more" onClick={() => void row.refetch()}>Retry</button>
      </div>
    )
  }
  const { source, household } = row.data
  // `rank` stays the server's own position: that is what a play reports.
  const items = row.data.items
    .map((item, rank) => ({ item, rank }))
    .filter(({ item }) => !resuming || !isResuming(item, resuming))
  // The server's room wins: it drops anyone who has left the household. The
  // signed-in member is its first.
  const { room } = row.data
  const me = room[0]
  if (source === 'none' && row.data.items.length === 0) return null

  const toggle = (id: string) => {
    const next = toggleMember(room, me, id)
    saveRoom(sub, next)
    setPicked(next)
  }
  const open = (item: TonightItem, rank: number) => {
    postTonightPlay({ item, room, rank, source })
    setPlaying(item)
  }

  return (
    <>
      <section className="trending tonight" aria-label="Tonight">
        <div className="trending__header tonight__header">
          <h3 className="trending__label">Tonight</h3>
          {household.length > 1 && (
            <div className="tonight__who" role="group" aria-label="Who’s watching?">
              <span className="tonight__who-label" aria-hidden="true">Who’s watching?</span>
              <div className="tonight__who-list">
                {household.map((p) => (
                  <button
                    key={p.id}
                    type="button"
                    className="tonight__person"
                    aria-pressed={room.includes(p.id)}
                    disabled={p.id === me}
                    onClick={() => toggle(p.id)}
                  >
                    {p.id === me ? 'You' : p.name}
                  </button>
                ))}
              </div>
            </div>
          )}
        </div>
        {items.length === 0 ? (
          <p className="trending__empty-hint">
            {row.data.items.length > 0
              ? 'Tonight’s picks are all under Continue watching'
              : room.length > 1 ? 'Nothing left that this room hasn’t seen' : 'Nothing unwatched in the library yet'}
          </p>
        ) : (
          <div className="trending__row">
            {items.map(({ item, rank }, i) => {
              const lead = i < TONIGHT_LEAD
              const arr = (item.kind === 'movie' ? moviePosters : showPosters).get(item.tmdbId)
              const progress = tonightProgress(item)
              const art = posterImg(arr ?? item.posterPath)
              return (
                <div
                  key={`${item.kind}:${item.tmdbId}`}
                  className={lead ? 'trending__card-wrap tonight__lead' : 'trending__card-wrap'}
                >
                  <button type="button" className="trending__card" onClick={() => open(item, rank)}>
                    <PosterArtwork image={art && lead ? { ...art, sizes: art.srcSet && LEAD_SIZES } : art} title={item.title}
                      className="trending__poster" fallbackClass="trending__poster trending__poster--fallback" />
                    {progress != null && (
                      <span className="home-shelf__progress" aria-hidden="true">
                        <span style={{ width: `${Math.round(progress * 100)}%` }} />
                      </span>
                    )}
                    <div className="trending__caption">
                      {lead && <span className="tonight__rank" aria-hidden="true">{String(i + 1).padStart(2, '0')}</span>}
                      <span className="trending__title">{item.title}</span>
                      <span className="tonight__reason">{item.reason}</span>
                    </div>
                  </button>
                </div>
              )
            })}
          </div>
        )}
      </section>
      {playing && (
        <Suspense fallback={null}>
          <MediaPlayer
            key={`${playing.play.mediaKind}:${playing.play.mediaId}`}
            kind={playing.play.mediaKind}
            id={playing.play.mediaId}
            title={tonightPlayerTitle(playing)}
            startPositionSecs={playing.play.positionSecs > 0 ? playing.play.positionSecs : undefined}
            autoResume
            onClose={() => {
              setPlaying(null)
              // What was just watched should leave, or move to "resume".
              void qc.invalidateQueries({ queryKey: ['tonight'] })
            }}
          />
        </Suspense>
      )}
    </>
  )
}
