import { useEffect, useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { SearchInput } from '../search/SearchInput'
import { ResultGrid } from '../search/ResultGrid'
import { MediaCard } from '../search/MediaCard'
import { MomentResults } from '../search/MomentResults'
import { PlainResults, type PlainHit } from '../search/PlainResults'
import { ProgrammeResults } from '../iptv/ProgrammeResults'
import { MediaPlayer } from '../media/MediaPlayer'
import { mediaApi, type MediaShow } from '../../lib/api/media'
import { useDebounced } from '../../lib/hooks/useDebounced'
import { useLimits } from '../../lib/hooks/useLimits'
import { useRatingGate, useSectionAccess } from '../../lib/hooks/usePolicy'
import { useRadarrLibrary } from '../../lib/hooks/useRadarrLibrary'
import { useSonarrLibrary } from '../../lib/hooks/useSonarrLibrary'
import { useMovieSearch } from '../../lib/hooks/useMovieSearch'
import { useSeriesSearch } from '../../lib/hooks/useSeriesSearch'
import { useMoments } from '../../lib/hooks/useMoments'
import { usePlainSearch } from '../../lib/hooks/usePlainSearch'
import { useIptvLive } from '../../lib/hooks/useIptvLive'
import { EPG_SEARCH_MIN_CHARS } from '../../lib/hooks/useIptvEpg'
import { resumePosition, useMediaWatch } from '../../lib/hooks/useMediaLibrary'
import { pickPoster } from '../../lib/hooks/useRecentlyAdded'
import { openIntent } from '../../lib/router'
import { channelNumber, isAntenna } from '../../lib/channelNumber'
import { momentTitle, readsAsLine } from '../../lib/moments'
import { notUnderstood, ratedUpTo, readsAsRequest, understoodChips } from '../../lib/plainSearch'
import { rankWords } from '../../lib/wordMatch'
import { stripArticle } from '../../lib/title'
import './SearchTab.css'

// Per-section caps, the Apple Search tab's.
const LIBRARY_HITS = 24
const EPISODE_HITS = 24
const CHANNEL_HITS = 24
const DISCOVER_HITS = 8
// The query survives a trip into a title or the Live tab and back.
const SAVED_QUERY = 'eex.search.q'

function savedQuery(): string {
  try {
    return sessionStorage.getItem(SAVED_QUERY) ?? ''
  } catch {
    return ''
  }
}

/** `items` that match `q`, the exact title first, then titles that start with
 *  it, then the rest, A-Z (article-stripped) within each. */
function ranked<T>(items: T[] | undefined, q: string, title: (t: T) => string): T[] {
  const hits: { item: T; rank: number }[] = []
  for (const item of items ?? []) {
    const rank = rankWords(title(item), q)
    if (rank !== null) hits.push({ item, rank })
  }
  return hits
    .sort((a, b) => a.rank - b.rank || stripArticle(title(a.item)).localeCompare(stripArticle(title(b.item))))
    .map((h) => h.item)
}

/** The app-wide search (Apple's Search tab): one query reaches the library's
 *  MOVIES and TV SHOWS, EPISODES by title, live CHANNELS and guide PROGRAMS,
 *  and titles NOT IN THE LIBRARY yet (Sonarr/Radarr lookup, opening the detail
 *  with Add). Matching is by words (lib/wordMatch), so "scooby-doo", "scooby
 *  doo" and "scoobydoo" all find "Scooby-Doo!". Titles open in their own tab's
 *  detail and channels tune in the Live tab; episodes play in place.
 *
 *  Where the server offers it (limits.plainSearchEnabled), the same box also
 *  takes a request in plain words. Its SUGGESTIONS sit on top when the text
 *  reads as a request and no library title matches, else last and only when
 *  something beyond a title was understood. They never hold back or replace the
 *  title matches, and a failed call leaves the page as it is without them.
 *
 *  Where the server has indexed the library's subtitles (limits.momentsEnabled),
 *  a remembered line finds its MOMENTS, and picking one starts the player
 *  there. They sit on top, their space held from the start, when the text could
 *  be a line and no library title matches, else last and only when really found. */
export function SearchTab() {
  const [query, setQuery] = useState(savedQuery)
  const q = useDebounced(query.trim())
  useEffect(() => {
    try {
      sessionStorage.setItem(SAVED_QUERY, q)
    } catch {
      // Private mode: the query just doesn't survive the round trip.
    }
  }, [q])

  const limits = useLimits()
  const sections = useSectionAccess()
  const ratingGate = useRatingGate()
  const active = q.length >= EPG_SEARCH_MIN_CHARS
  const radarrOn = limits.data?.radarrEnabled !== false
  const sonarrOn = limits.data?.sonarrEnabled !== false
  const mediaOn = limits.data?.mediaEnabled !== false
  const liveOn = limits.data?.iptvEnabled !== false && sections.live
  // Members whose policy denies library management can't add (it 403s).
  const discoverOn = sections.arr

  const movieLibrary = useRadarrLibrary(radarrOn)
  const showLibrary = useSonarrLibrary(sonarrOn)
  // Without Radarr / Sonarr, the titles in the media folder itself.
  const localMovies = useQuery({
    queryKey: ['media', 'movies', 'index'],
    queryFn: ({ signal }) => mediaApi.allMovies({ signal }),
    staleTime: 60_000,
    enabled: mediaOn && active && !radarrOn,
  })
  const movies = useMemo(
    () =>
      active
        ? ranked(movieLibrary.data, q, (m) => m.title)
            .filter((m) => ratingGate.allows(m.certification))
            .slice(0, LIBRARY_HITS)
        : [],
    [active, movieLibrary.data, q, ratingGate],
  )
  const shows = useMemo(
    () =>
      active
        ? ranked(showLibrary.data, q, (s) => s.title)
            .filter((s) => ratingGate.allows(s.certification))
            .slice(0, LIBRARY_HITS)
        : [],
    [active, showLibrary.data, q, ratingGate],
  )

  // Episode rows carry only a show id; the shows index names them and carries
  // the rating the cap is checked against.
  const showIndex = useQuery({
    queryKey: ['media', 'shows', 'index'],
    queryFn: ({ signal }) => mediaApi.allShows({ signal }),
    staleTime: 60_000,
    enabled: mediaOn && active,
    select: (data): Map<number, MediaShow> => new Map(data.map((s) => [s.id, s])),
  })
  const episodeSearch = useQuery({
    queryKey: ['media', 'episodes', 'search', q],
    queryFn: ({ signal }) => mediaApi.searchEpisodes(q, EPISODE_HITS, { signal }),
    staleTime: 60_000,
    enabled: mediaOn && active,
  })
  const episodes = useMemo(
    () =>
      (episodeSearch.data?.items ?? []).flatMap((ep) => {
        const show = showIndex.data?.get(ep.showId)
        return show && ratingGate.allows(show.contentRating) ? [{ ep, show }] : []
      }),
    [episodeSearch.data, showIndex.data, ratingGate],
  )
  const local = useMemo(() => {
    const pick = <T extends { title: string; contentRating: string | null }>(rows: Iterable<T> | undefined) =>
      ranked([...(rows ?? [])], q, (t) => t.title)
        .filter((t) => ratingGate.allows(t.contentRating))
        .slice(0, LIBRARY_HITS)
    return {
      movies: active && !radarrOn ? pick(localMovies.data) : [],
      shows: active && !sonarrOn ? pick(showIndex.data?.values()) : [],
    }
  }, [active, radarrOn, sonarrOn, localMovies.data, showIndex.data, q, ratingGate])
  const watch = useMediaWatch(mediaOn && active)
  const [playing, setPlaying] = useState<{
    kind: 'movie' | 'episode'
    id: number
    title: string
    startPositionSecs?: number
    autoResume?: boolean
  } | null>(null)

  const channelSearch = useIptvLive({ q, limit: CHANNEL_HITS }, liveOn && active)
  const channels = active ? (channelSearch.data?.items ?? []) : []

  const movieLookup = useMovieSearch(q, discoverOn && radarrOn && active)
  const showLookup = useSeriesSearch(q, discoverOn && sonarrOn && active)
  const discover = useMemo(() => {
    if (!active) return []
    const haveMovie = new Set(movieLibrary.data?.map((m) => m.tmdbId))
    const haveShow = new Set(showLibrary.data?.map((s) => s.tvdbId))
    const movieHits = (movieLookup.data ?? [])
      .filter((m) => !haveMovie.has(m.tmdbId) && ratingGate.allows(m.certification))
      .slice(0, DISCOVER_HITS)
      .map((m) => ({
        key: `movie:${m.tmdbId}`,
        title: m.title,
        year: m.year,
        kind: 'Movie',
        poster: m.remotePoster || pickPoster(m.images),
        open: () => openIntent('movies', `tmdb:${m.tmdbId}`),
      }))
    const showHits = (showLookup.data ?? [])
      .filter((s) => !haveShow.has(s.tvdbId) && ratingGate.allows(s.certification))
      .slice(0, DISCOVER_HITS)
      .map((s) => ({
        key: `show:${s.tvdbId}`,
        title: s.title,
        year: s.year,
        kind: 'TV show',
        poster: s.remotePoster || pickPoster(s.images),
        open: () => openIntent('tv', `tvdb:${s.tvdbId}`),
      }))
    return [...movieHits, ...showHits]
  }, [active, movieLibrary.data, showLibrary.data, movieLookup.data, showLookup.data, ratingGate])

  // Suggestions for a request in plain words.
  const plainOn = limits.data?.plainSearchEnabled === true
  const plain = usePlainSearch(q, plainOn && active)
  const librariesIn = (!radarrOn || !movieLibrary.isLoading) && (!sonarrOn || !showLibrary.isLoading)
  const plainLeads = plainOn && active && librariesIn && movies.length + shows.length === 0 && readsAsRequest(q)
  const plainChips = plain.data ? understoodChips(plain.data.parsed, plain.data.scope) : []
  const plainHits = useMemo((): PlainHit[] | null => {
    if (!plain.data) return null
    const listed = new Set([...movies.map((m) => `movie:${m.id}`), ...shows.map((s) => `tv:${s.id}`)])
    return plain.data.results.flatMap((t): PlainHit[] => {
      const isMovie = t.kind === 'movie'
      const owned = isMovie
        ? movieLibrary.data?.find((m) => m.tmdbId === t.tmdbId)
        : showLibrary.data?.find((s) => s.tmdbId === t.tmdbId)
      if (owned && listed.has(`${t.kind}:${owned.id}`)) return []
      // A title not in the library opens to Add, so it needs that section.
      if (!owned && !(discoverOn && (isMovie ? radarrOn : sonarrOn))) return []
      if (!ratingGate.allows(owned ? owned.certification : t.certification)) return []
      return [
        {
          key: `${t.kind}:${t.tmdbId}`,
          title: t.title,
          year: t.year ?? undefined,
          kind: isMovie ? 'Movie' : 'TV show',
          poster: (owned && pickPoster(owned.images)) ?? t.posterPath ?? undefined,
          why: t.why,
          inLibrary: !!owned,
          open: () => openIntent(isMovie ? 'movies' : 'tv', owned ? owned.id : `tmdb:${t.tmdbId}`),
        },
      ]
    })
  }, [plain.data, movies, shows, movieLibrary.data, showLibrary.data, discoverOn, radarrOn, sonarrOn, ratingGate])
  const plainShown =
    plainOn &&
    active &&
    !plain.isError &&
    (plainLeads
      ? plainHits !== null || (plain.isFetching && !plain.down)
      : !plain.isPlaceholderData && plainChips.length > 0 && !!plainHits?.length)
  const cap = plain.data?.parsed.rating_cap
  const suggestions = plainShown && (
    <PlainResults
      q={q}
      chips={[...new Set(cap ? [...plainChips, ratedUpTo(cap)] : plainChips)]}
      unsure={plain.data ? notUnderstood(plain.data.parsed) : null}
      hits={plainHits}
      busy={plain.isPlaceholderData}
    />
  )

  // Where a remembered line is said.
  const momentsOn = limits.data?.momentsEnabled === true && mediaOn
  const moments = useMoments(q, momentsOn && active)
  const momentsLead =
    momentsOn && active && librariesIn && movies.length + shows.length === 0 && readsAsLine(q)
  const momentsShown =
    momentsOn &&
    active &&
    !moments.isError &&
    (momentsLead
      ? !moments.down || (moments.data !== undefined && !moments.isPlaceholderData)
      : !moments.isPlaceholderData && !!moments.data?.some((m) => m.fidelity !== 'guess'))
  const momentGroup = momentsShown && (
    <MomentResults
      moments={moments.data ?? null}
      busy={moments.isPlaceholderData}
      onPlay={(m) =>
        setPlaying({ kind: m.kind, id: m.id, title: momentTitle(m), startPositionSecs: m.startSecs, autoResume: true })
      }
    />
  )

  // Programs run inside ProgrammeResults, which reports back for the empty state.
  const [programmes, setProgrammes] = useState<number | null>(0)
  const searching =
    (liveOn && programmes === null) ||
    [movieLibrary, showLibrary, localMovies, showIndex, episodeSearch, channelSearch, movieLookup, showLookup].some((r) => r.isFetching)
  const found =
    local.movies.length + local.shows.length + movies.length + shows.length + episodes.length + channels.length + (programmes ?? 0) + discover.length > 0

  return (
    <section className="search-tab" aria-label="Search">
      <SearchInput
        value={query}
        onChange={setQuery}
        placeholder={liveOn ? 'Movies, shows, episodes & channels' : 'Movies, shows & episodes'}
        ariaLabel="Search everything"
        autoFocus
      />
      <div className={'search-tab__results' + (plainOn || momentsOn ? ' search-tab__results--plain' : '')} aria-busy={searching || undefined}>
        {!active && (
          <p className="search-tab__hint">
            {liveOn
              ? 'Search your library’s movies, TV shows and episodes, live channels and programs, and titles to add.'
              : 'Search your library’s movies, TV shows and episodes, and titles to add.'}
            {plainOn && ' Or say what you feel like: “something funny under 90 minutes”.'}
            {momentsOn && ' Or type a line you remember to jump to where it is said.'}
          </p>
        )}

        {momentsLead && momentGroup}

        {plainLeads && suggestions}

        {movies.length > 0 && (
          <SearchSection label="Movies" count={movies.length}>
            <ResultGrid>
              {movies.map((m) => (
                <MediaCard
                  key={m.id}
                  poster={pickPoster(m.images)}
                  title={m.title}
                  year={m.year}
                  meta={m.certification}
                  onClick={() => openIntent('movies', m.id)}
                />
              ))}
            </ResultGrid>
          </SearchSection>
        )}

        {shows.length > 0 && (
          <SearchSection label="TV Shows" count={shows.length}>
            <ResultGrid>
              {shows.map((s) => (
                <MediaCard
                  key={s.id}
                  poster={pickPoster(s.images)}
                  title={s.title}
                  year={s.year}
                  meta={s.network}
                  onClick={() => openIntent('tv', s.id)}
                />
              ))}
            </ResultGrid>
          </SearchSection>
        )}

        {(['movies', 'shows'] as const).map(
          (kind) =>
            local[kind].length > 0 && (
              <SearchSection key={kind} label={kind === 'movies' ? 'Movies' : 'TV Shows'} count={local[kind].length}>
                <ResultGrid>
                  {local[kind].map((t) => (
                    <MediaCard
                      key={t.id}
                      poster={t.posterPath ?? undefined}
                      title={t.title}
                      year={t.year ?? undefined}
                      onClick={() => openIntent(kind === 'movies' ? 'movies' : 'tv', t.id)}
                    />
                  ))}
                </ResultGrid>
              </SearchSection>
            ),
        )}

        {episodes.length > 0 && (
          <SearchSection label="Episodes" count={episodes.length}>
            <ul className="iptv-prog-results__list">
              {episodes.map(({ ep, show }) => {
                const where = `S${ep.season} E${ep.episode}`
                const title = ep.title ?? where
                return (
                  <li key={ep.id}>
                    <button
                      type="button"
                      className="iptv-prog-card iptv-prog-card--link"
                      onClick={() =>
                        setPlaying({
                          kind: 'episode',
                          id: ep.id,
                          title: `${show.title}: ${title}`,
                          startPositionSecs: resumePosition(watch.data?.get(`episode:${ep.id}`)),
                        })
                      }
                    >
                      <span className="iptv-prog-card__when">
                        {show.title} <span className="iptv-prog-card__sep" aria-hidden="true">--</span> {where}
                      </span>
                      <span className="iptv-prog-card__title">{title}</span>
                    </button>
                  </li>
                )
              })}
            </ul>
          </SearchSection>
        )}

        {channels.length > 0 && (
          <SearchSection
            label="Channels"
            count={channels.length}
            of={channelSearch.data?.total}
          >
            <ul className="iptv-prog-results__list">
              {channels.map((c) => (
                <li key={c.stream_id}>
                  <button
                    type="button"
                    className="iptv-prog-card iptv-prog-card--link"
                    onClick={() => openIntent('live', c.stream_id)}
                    aria-label={`Watch ${c.name} live`}
                  >
                    <span className="iptv-prog-card__when">
                      {isAntenna(c) ? 'Antenna' : 'Channel'} {channelNumber(c)}
                      {c.tv_archive === 1 && (
                        <>
                          {' '}
                          <span className="iptv-prog-card__sep" aria-hidden="true">--</span> Catch-up
                        </>
                      )}
                    </span>
                    <span className="iptv-prog-card__title">{c.name}</span>
                  </button>
                </li>
              ))}
            </ul>
          </SearchSection>
        )}

        {liveOn && active && (
          <ProgrammeResults
            q={q}
            onPlayLive={(hit) => openIntent('live', hit.streamId)}
            onShowInGuide={(hit) =>
              openIntent('live', `guide:${hit.streamId}:${Date.parse(hit.programme.start_utc) / 1000}`)
            }
            onHits={setProgrammes}
          />
        )}

        {discover.length > 0 && (
          <SearchSection label="Not in your library" count={discover.length}>
            <ResultGrid>
              {discover.map((d) => (
                <MediaCard
                  key={d.key}
                  poster={d.poster}
                  title={d.title}
                  year={d.year}
                  meta={d.kind}
                  onClick={d.open}
                />
              ))}
            </ResultGrid>
          </SearchSection>
        )}

        {!plainLeads && suggestions}

        {!momentsLead && momentGroup}

        {active && !searching && !found && !plainShown && !momentsShown && (
          <p className="search-tab__hint">No results for “{q}”.</p>
        )}
      </div>

      {playing && (
        <MediaPlayer
          key={`${playing.kind}:${playing.id}`}
          kind={playing.kind}
          id={playing.id}
          title={playing.title}
          startPositionSecs={playing.startPositionSecs}
          autoResume={playing.autoResume}
          onClose={() => setPlaying(null)}
        />
      )}
    </section>
  )
}

function SearchSection({
  label,
  count,
  of,
  children,
}: {
  label: string
  count: number
  of?: number
  children: React.ReactNode
}) {
  return (
    <section className="search-tab__section" aria-label={label}>
      <h2 className="iptv-prog-results__head">
        {label}{' '}
        <span className="iptv-prog-results__count">
          {count}
          {of != null && of > count ? ` of ${of}` : ''}
        </span>
      </h2>
      {children}
    </section>
  )
}
