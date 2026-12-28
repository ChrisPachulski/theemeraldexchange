import { isTvMode } from '../../tv/mode'
import { useMemo, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { SearchInput } from '../search/SearchInput'
import { ResultGrid } from '../search/ResultGrid'
import { MediaCard } from '../search/MediaCard'
import { ModeToggle, type Mode } from '../search/ModeToggle'
import { LibraryAlphabet, libraryBucket, type LibraryLetter } from '../library/LibraryAlphabet'
import { LibraryFilters, type FilterOption } from '../library/LibraryFilters'
import { LibraryBrowse, type BrowseRow } from '../library/LibraryBrowse'
import type { Card } from '../home/HomeShelves'
import { continueWatching } from '../home/shelves'
import { DetailModal, type DetailMeta } from '../detail/DetailModal'
import { RequestStatus } from '../detail/RequestStatus'
import { ArrAdvancedPanel } from '../detail/ArrAdvancedPanel'
import { AddMovieModal } from '../add/AddMovieModal'
import { Toast } from '../toast/Toast'
import { LoadingPulse } from '../feedback/LoadingPulse'
import { EmeraldMark } from '../atmosphere/EmeraldMark'
import { useAuth } from '../../lib/auth'
import { useDebounced } from '../../lib/hooks/useDebounced'
import { pickPoster } from '../../lib/hooks/useRecentlyAdded'
import { useRatings } from '../../lib/hooks/useRatings'
import { ratingPieces, type RatingPiece, type RatingsMap } from '../../lib/api/ratings'
import { useMovieSearch } from '../../lib/hooks/useMovieSearch'
import { useRadarrLibrary, useRadarrProfiles, useRadarrRootFolders } from '../../lib/hooks/useRadarrLibrary'
import { useSuggestionStrip } from '../../lib/hooks/useSuggestionStrip'
import { useLimits } from '../../lib/hooks/useLimits'
import { useRatingGate, useSectionAccess } from '../../lib/hooks/usePolicy'
import { usePlexLinks } from '../../lib/hooks/usePlexLinks'
import { resumePosition, useLocalMovieIndex, useMediaWatch } from '../../lib/hooks/useMediaLibrary'
import { MediaPlayer } from '../media/MediaPlayer'
import { TrendingRow } from '../search/TrendingRow'
import { useCast } from '../../lib/hooks/useCast'
import { useConfirm } from '../confirm/useConfirm'
import { movieAvailability, radarr, type Movie, type MovieSearchResult } from '../../lib/api/radarr'
import { postClickEvent } from '../../lib/api/recommenderEvents'
import type { WatchEntry } from '../../lib/api/media'
import { resumeLabel, watchBadge, watchFraction } from '../../lib/watchState'
import type { RelatedItem } from '../../lib/api/tmdb'
import {
  libraryGrid,
  byTitleAsc,
  byTitleDesc,
  byYearAsc,
  byYearDesc,
  byAddedDesc,
  byRatingDesc,
  browseShelves,
  distinctGenres,
  movieRating,
  criticRating,
  releaseDay,
} from '../../lib/librarySort'
import { withViewTransition } from '../../lib/viewTransition'
import { reviewHref, useIntent } from '../../lib/router'
import { pickDefaultProfileId } from '../../lib/pickDefaultProfileId'
import { pickDefaultRootFolder } from '../../lib/pickDefaultRootFolder'
import './TvTab.css'

function pickSearchPoster(item: MovieSearchResult): string | undefined {
  return item.remotePoster || pickPoster(item.images)
}

function fmtRuntime(min?: number) {
  if (!min) return undefined
  const h = Math.floor(min / 60)
  const m = min % 60
  return h > 0 ? `${h}h ${m}m` : `${m}m`
}

function pickFanart(item: MovieSearchResult | Movie): string | undefined {
  const img = item.images?.find((i) => i.coverType === 'fanart')
  return img?.remoteUrl ?? img?.url
}

function buildMovieMeta(item: MovieSearchResult | Movie): DetailMeta[] {
  const rows: DetailMeta[] = []
  if (item.studio) rows.push({ label: 'Studio', value: item.studio })
  if (item.status) rows.push({ label: 'Status', value: item.status })
  if (item.runtime) rows.push({ label: 'Runtime', value: fmtRuntime(item.runtime) ?? `${item.runtime}m` })
  if (item.certification) rows.push({ label: 'Rated', value: item.certification })
  if (item.originalTitle && item.originalTitle !== item.title) {
    rows.push({ label: 'Original title', value: item.originalTitle })
  }
  for (const [label, raw] of [
    ['In cinemas', item.inCinemas],
    ['Digital release', item.digitalRelease],
    ['Physical release', item.physicalRelease],
  ] as const) {
    if (raw) {
      const d = new Date(raw)
      if (!isNaN(d.getTime())) {
        rows.push({ label, value: d.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' }) })
      }
    }
  }
  if (item.collection?.title) rows.push({ label: 'Collection', value: item.collection.title })
  return rows
}

// OMDb/RT scores when we have them; else whatever Radarr carries (IMDb +
// TMDB, RT only occasionally).
function movieRatingPieces(item: MovieSearchResult, ratings: RatingsMap): RatingPiece[] {
  const pieces = item.imdbId ? ratingPieces(ratings[item.imdbId]) : []
  if (pieces.length) return pieces
  const r = item.ratings
  const out: RatingPiece[] = []
  if (r?.imdb?.value) out.push({ kind: 'imdb', value: r.imdb.value.toFixed(1), score: r.imdb.value, label: `IMDb ${r.imdb.value.toFixed(1)}` })
  if (r?.tmdb?.value) out.push({ kind: 'tmdb', value: r.tmdb.value.toFixed(1), score: r.tmdb.value, label: `TMDB ${r.tmdb.value.toFixed(1)}` })
  const critic = criticRating(item)
  if (critic != null) out.push({ kind: 'rt', value: `${critic}%`, score: critic, label: `Rotten Tomatoes Tomatometer ${critic}%` })
  return out
}

type MovieSort =
  | 'title-asc'
  | 'title-desc'
  | 'added-desc'
  | 'rating-desc'
  | 'critic-desc'
  | 'year-desc'
  | 'year-asc'
  | 'runtime-desc'
  | 'runtime-asc'
  | 'studio'
type MovieStatus = 'all' | 'released' | 'announced' | 'inCinemas' | 'tba'

const MOVIE_COMPARATORS: Record<MovieSort, (a: Movie, b: Movie) => number> = {
  'title-asc': byTitleAsc,
  'title-desc': byTitleDesc,
  'added-desc': byAddedDesc,
  'rating-desc': byRatingDesc<Movie>(movieRating),
  'critic-desc': byRatingDesc<Movie>(m => criticRating(m) ?? -1),
  'year-desc': byYearDesc,
  'year-asc': byYearAsc,
  'runtime-desc': (a, b) => (b.runtime ?? 0) - (a.runtime ?? 0) || byTitleAsc(a, b),
  'runtime-asc': (a, b) => (a.runtime ?? 0) - (b.runtime ?? 0) || byTitleAsc(a, b),
  studio: (a, b) =>
    (a.studio ?? '~').localeCompare(b.studio ?? '~') || byTitleAsc(a, b),
}

const MOVIE_SORT_OPTIONS: ReadonlyArray<FilterOption<MovieSort>> = [
  { value: 'title-asc',    label: 'Title (A–Z)' },
  { value: 'title-desc',   label: 'Title (Z–A)' },
  { value: 'added-desc',   label: 'Recently added' },
  { value: 'rating-desc',  label: 'Rating' },
  { value: 'critic-desc', label: 'Critic Rating' },
  { value: 'year-desc',    label: 'Year (newest)' },
  { value: 'year-asc',     label: 'Year (oldest)' },
  { value: 'runtime-desc', label: 'Runtime (longest)' },
  { value: 'runtime-asc',  label: 'Runtime (shortest)' },
  { value: 'studio',       label: 'Studio' },
]

const MOVIE_STATUS_OPTIONS: ReadonlyArray<FilterOption<MovieStatus>> = [
  { value: 'all',       label: 'All status' },
  { value: 'released',  label: 'Released' },
  { value: 'inCinemas', label: 'In cinemas' },
  { value: 'announced', label: 'Announced' },
  { value: 'tba',       label: 'TBA' },
]

export function MoviesTab() {
  const [mode, setMode] = useState<Mode>('discover')
  const [query, setQuery] = useState('')
  const [letter, setLetter] = useState<LibraryLetter>('all')
  const [sort, setSort] = useState<MovieSort>('title-asc')
  const [status, setStatus] = useState<MovieStatus>('all')
  const [genre, setGenre] = useState('all')
  const debouncedQuery = useDebounced(query, 300)
  const search = useMovieSearch(mode === 'discover' ? debouncedQuery : '')
  const library = useRadarrLibrary()
  const confirm = useConfirm()
  const qc = useQueryClient()
  const { isAdmin } = useAuth()
  const { linkFor: plexLinkFor } = usePlexLinks()

  const [adding, setAdding] = useState<MovieSearchResult | null>(null)
  const [pickedViewing, setViewing] = useState<MovieSearchResult | Movie | null>(null)
  // The policy can arrive after a title opened (default-open while it loads),
  // so the detail always re-passes the gate rather than trusting the pick.
  const ratingGate = useRatingGate()
  let viewing = pickedViewing
  if (viewing && !ratingGate.allows(viewing.certification)) viewing = null
  const viewingRatings = useRatings([viewing?.imdbId])
  const [toast, setToast] = useState<string | null>(null)
  // Find-release flow: a title added transiently (monitored, auto-grab off)
  // purely so the interactive release browser can open on it. If the admin
  // closes the modal without grabbing, we remove it again so nothing is left
  // behind. `transient` holds the just-added movie id; `grabbed` commits it.
  const [transient, setTransient] = useState<{ id: number } | null>(null)
  const grabbedRef = useRef(false)
  // Profile + root folder for the transient add body (same source the Add
  // modal uses). They load for every member; only an admin's find-release
  // reads them here.
  const radarrProfiles = useRadarrProfiles()
  const radarrFolders = useRadarrRootFolders()
  // In-browser playback of a locally-available title (media-core).
  const returnToRef = useRef<typeof viewing>(null)
  const [playingLocal, setPlayingLocal] = useState<{
    id: number
    title: string
    startPositionSecs?: number
    /** For the end card's More like this. */
    tmdbId: number
  } | null>(null)

  const cast = useCast({
    type: 'movie',
    tmdbId: viewing?.tmdbId ?? 0,
    enabled: viewing !== null,
  })

  const libraryByTmdb = useMemo(() => {
    const map = new Map<number, Movie>()
    library.data?.forEach((m) => map.set(m.tmdbId, m))
    return map
  }, [library.data])

  const limits = useLimits()
  // Match the viewed title to a locally-available file so the detail modal can
  // offer in-browser playback. Gated on mediaEnabled (no media-core → no fetch).
  const mediaEnabled = limits.data?.mediaEnabled !== false
  const localMovieIdx = useLocalMovieIndex(mediaEnabled)
  const mediaWatch = useMediaWatch(mediaEnabled)
  const localMovieId =
    viewing && typeof viewing.tmdbId === 'number'
      ? localMovieIdx.data?.get(viewing.tmdbId)
      : undefined
  // A Radarr title's local watch row (posters' watched badge / resume bar).
  const movieWatch = (tmdbId: number) => {
    const id = localMovieIdx.data?.get(tmdbId)
    return id == null ? undefined : mediaWatch.data?.get(`movie:${id}`)
  }
  // Whether the viewed IN-LIBRARY movie has anything to play at all. An
  // announced/unreleased title is tracked by Radarr with no file — every
  // play affordance must give way to an availability note for it.
  const viewingAvailability =
    viewing && 'id' in viewing ? movieAvailability(viewing) : 'playable'
  const [trendingPending, setTrendingPending] = useState<number | null>(null)
  // All strip orchestration (personalization gating, mode toggle, library
  // filtering, feedback dots, refresh, labels — and the owner-mandated
  // never-auto-refresh-on-like rule) lives in useSuggestionStrip, shared
  // with TvTab. Only the pick flow below stays tab-specific.
  const libraryTmdbIds = useMemo(
    () => new Set(libraryByTmdb.keys()),
    [libraryByTmdb],
  )
  const strip = useSuggestionStrip('movie', libraryTmdbIds)
  const suggested = strip.suggested
  // Trending shows TMDB items; clicking one resolves through Radarr's
  // lookup (it accepts tmdb:NNN) so the same DetailModal flow handles
  // it as a regular search result.
  const handleTrendingPick = (tmdbId: number) => {
    // Mirror the click to the recommender as a conversion signal.
    // Outcome attribution in the sidecar ties it back to the most
    // recent rec_log row for the same (sub, kind, tmdb_id) — so for
    // suggestion-strip clicks the ranker sees real engagement
    // (not just dot feedback). For pure-trending strips the rec_log
    // lookup misses and the event is silently dropped sidecar-side,
    // which is the correct behavior (we don't want to attribute a
    // click to a recommendation that was never made).
    postClickEvent('movie', tmdbId)
    void openTmdb(tmdbId)
  }
  // Titles opened from elsewhere (links, Home, the strip) pass the same gate.
  const openIfAllowed = (m: Movie | MovieSearchResult) => {
    if (ratingGate.allows(m.certification)) setViewing(m)
    else setToast('That title isn’t available on this profile.')
  }
  // Library entry first, else the Radarr lookup (Discover detail with Add).
  // Shared by the strip and the `#/movies/tmdb:N` intent.
  const openTmdb = async (tmdbId: number) => {
    setTrendingPending(tmdbId)
    try {
      const inLib = libraryByTmdb.get(tmdbId)
      if (inLib) {
        openIfAllowed(inLib)
        return
      }
      const results = await radarr.lookup(`tmdb:${tmdbId}`)
      if (results[0]) openIfAllowed(results[0])
    } catch (e) {
      setToast(e instanceof Error ? e.message : String(e))
    } finally {
      setTrendingPending(null)
    }
  }
  // End-card pick (Apple playPick): a local movie plays in place, anything
  // else opens its detail.
  const playRelated = (item: RelatedItem) => {
    const id = localMovieIdx.data?.get(item.id)
    if (id == null) {
      setPlayingLocal(null)
      void openTmdb(item.id)
      return
    }
    const startPositionSecs = resumePosition(mediaWatch.data?.get(`movie:${id}`))
    setPlayingLocal({ id, title: item.title, startPositionSecs, tmdbId: item.id })
  }
  // Open-a-title intent from another surface (Home shelves, Downloads).
  useIntent('movies', !library.isPending, (ref) => {
    if (ref.startsWith('tmdb:')) return void openTmdb(Number(ref.slice(5)))
    const movie = library.data?.find((m) => m.id === Number(ref))
    if (movie) openIfAllowed(movie)
  })

  // A rating-capped profile never sees a title above its cap (unrated fails
  // closed), so filter before search, sort, A-Z and counts all inherit it.
  const visibleLibrary = useMemo(
    () => library.data?.filter((x) => ratingGate.allows(x.certification)),
    [library.data, ratingGate],
  )
  const visibleResults = useMemo(
    () => (search.data ?? []).filter((x) => ratingGate.allows(x.certification)),
    [search.data, ratingGate],
  )
  // Members whose policy denies library management get no Add (it 403s).
  const sections = useSectionAccess()
  const libraryGenres = useMemo(() => distinctGenres(visibleLibrary), [visibleLibrary])
  // Show the library grid narrowed to one genre, clearing the other filters so
  // they can't AND-strand it (Apple's genre route).
  const showGenre = (g: string) =>
    withViewTransition(() => {
      setQuery('')
      setLetter('all')
      setStatus('all')
      setGenre(g)
      setMode('library')
    })

  // Browse mode (Apple's Recommended): shelves over the rating-capped titles
  // that have a file to play.
  const browseRows = useMemo((): BrowseRow[] => {
    if (mode !== 'browse') return []
    const available = (visibleLibrary ?? []).filter((m) => movieAvailability(m) === 'playable')
    const card = (m: Movie, progress?: number): Card => ({
      key: String(m.id),
      title: m.title,
      meta: m.year ? String(m.year) : null,
      poster: pickPoster(m.images),
      progress,
      onOpen: () => setViewing(m),
    })
    const byTmdb = new Map(available.map((m) => [m.tmdbId, m]))
    const tmdbOf = new Map([...(localMovieIdx.data ?? [])].map(([tmdb, id]) => [id, tmdb]))
    const resume = continueWatching(mediaWatch.data?.values() ?? []).flatMap((r) => {
      const m = r.mediaKind === 'movie' ? byTmdb.get(tmdbOf.get(r.mediaId) ?? -1) : undefined
      return m ? [card(m, watchFraction(r) || undefined)] : []
    })
    const today = new Date().toISOString().slice(0, 10)
    const shelves = browseShelves(available, {
      noun: 'movies',
      rating: movieRating,
      released: (m) => releaseDay([m.digitalRelease, m.physicalRelease, m.inCinemas], today),
    })
    return [
      ...(resume.length ? [{ key: 'resume', label: 'Continue watching', cards: resume }] : []),
      ...shelves.map((sh) => ({ key: sh.key, label: sh.label, cards: sh.items.map((m) => card(m)) })),
    ]
  }, [mode, visibleLibrary, localMovieIdx.data, mediaWatch.data])

  const { items: textFilteredLibrary, genres: filterGenres } = useMemo(
    () => libraryGrid(visibleLibrary, { query, status, genre, comparator: MOVIE_COMPARATORS[sort] }),
    [visibleLibrary, query, status, genre, sort],
  )

  const availableLetters = useMemo(
    () => new Set(textFilteredLibrary.map((m) => libraryBucket(m.title))),
    [textFilteredLibrary],
  )

  const filteredLibrary = useMemo(() => {
    if (letter === 'all') return textFilteredLibrary
    return textFilteredLibrary.filter((m) => libraryBucket(m.title) === letter)
  }, [textFilteredLibrary, letter])

  const removeMutation = useMutation({
    mutationFn: ({ id, deleteFiles }: { id: number; deleteFiles: boolean }) =>
      radarr.removeMovie(id, deleteFiles),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['radarr', 'movie'] }),
  })

  // Find-release: add the title monitored with auto-grab OFF so the release
  // endpoint (which requires the movie to exist) has a real movieId to query,
  // then view the returned Movie so the Advanced panel renders with the
  // release browser auto-opened. Closing without a grab removes it again.
  const findReleaseMutation = useMutation({
    mutationFn: (item: MovieSearchResult) => {
      const profileId = pickDefaultProfileId(
        radarrProfiles.data,
        (limits.data?.defaultProfileName ?? 'choose me').toLowerCase(),
      )
      const rootFolder = pickDefaultRootFolder(radarrFolders.data, limits.data?.defaultRadarrRootFolderPath)
      const body = {
        tmdbId: item.tmdbId,
        title: item.title,
        year: item.year,
        qualityProfileId: profileId,
        rootFolderPath: rootFolder,
        monitored: true,
        addOptions: { searchForMovie: false },
      }
      return radarr.addMovie(body)
    },
    onSuccess: (movie) => {
      qc.invalidateQueries({ queryKey: ['radarr', 'movie'] })
      grabbedRef.current = false
      setTransient({ id: movie.id })
      setViewing(movie)
    },
    onError: (e) => {
      setViewing(null)
      setToast(e instanceof Error ? e.message : String(e))
    },
  })

  // Tear down the transient add when the modal closes without a grab. Errors
  // are swallowed (best-effort cleanup) so a failed remove never surfaces.
  const handleDetailClose = () => {
    const t = transient
    if (t && !grabbedRef.current) {
      radarr
        .removeMovie(t.id, false)
        .catch(() => {})
        .finally(() => qc.invalidateQueries({ queryKey: ['radarr', 'movie'] }))
    }
    setTransient(null)
    setViewing(null)
  }

  const upgradeMutation = useMutation({
    mutationFn: (id: number) => radarr.upgrade(id),
    onSuccess: (result) => {
      qc.invalidateQueries({ queryKey: ['radarr', 'movie'] })
      if (result.status === 'grabbing') {
        setToast(
          `Upgrade grabbed: ${result.title} (${result.sizeGb.toFixed(2)} GB)`,
        )
      } else if (result.status === 'no_upgrade_available') {
        setToast(`No better release found under ${result.capGb} GB cap`)
      } else {
        setToast('Indexer returned no releases')
      }
    },
    onError: (e) => setToast(e instanceof Error ? e.message : String(e)),
  })

  const handleSearchClick = (item: MovieSearchResult) => {
    const inLib = libraryByTmdb.get(item.tmdbId)
    setViewing(inLib ?? item)
  }
  const handleLibraryClick = (m: Movie) => {
    setViewing(m)
  }

  const confirmRemove = (m: Movie) => {
    confirm({
      title: `Remove ${m.title}?`,
      body: 'This removes the movie from your library. The downloaded file stays on disk.',
      confirmLabel: 'Remove from library',
      onConfirm: async () => {
        await removeMutation.mutateAsync({ id: m.id, deleteFiles: false })
        setToast(`${m.title} removed from library`)
      },
    })
  }

  const placeholder =
    mode === 'discover'
      ? 'Dune, The Substance, Past Lives'
      : 'Start typing to find one'

  return (
    <section className="tv-tab">
      {mode === 'discover' ? (
        <>
          <DiscoverResults
            query={debouncedQuery}
            loading={search.isPending && debouncedQuery.length >= 2}
            error={search.error}
            results={visibleResults}
            libraryByTmdb={libraryByTmdb}
            onCardClick={handleSearchClick}
          />
          {/* Suggestions carry no certification: withheld under a cap. */}
          {debouncedQuery.length < 2 && !ratingGate.capped && (
            <div className="tv-tab__trending-below-fold">
              <TrendingRow
                items={strip.items}
                loading={suggested.isPending}
                error={suggested.error}
                source={suggested.data?.source ?? null}
                diag={suggested.data?.diag ?? null}
                onPick={handleTrendingPick}
                pendingId={trendingPending}
                label={strip.label}
                onRefresh={strip.refresh}
                refreshing={suggested.isFetching}
                feedback={strip.feedback}
                mode={strip.mode}
              />
            </div>
          )}
        </>
      ) : mode === 'browse' ? (
        <LibraryBrowse
          loading={library.isPending}
          rows={browseRows}
          genres={libraryGenres}
          onGenre={showGenre}
          emptyHint={library.error ? "Couldn't load your movie library." : 'Your library is empty. Add something from Discover.'}
        />
      ) : (
        <>
          {!library.isPending && !library.error && (visibleLibrary?.length ?? 0) > 0 && (
            <>
              <LibraryFilters
                sortOptions={MOVIE_SORT_OPTIONS.filter(o => o.value !== 'critic-desc' || sort === o.value ||
                  visibleLibrary?.some(m => criticRating(m) != null))}
                sortValue={sort}
                onSortChange={setSort}
                statusLabel="Status"
                statusOptions={MOVIE_STATUS_OPTIONS}
                statusValue={status}
                onStatusChange={(next) => {
                  setStatus(next)
                  setLetter('all')
                }}
                genreOptions={filterGenres}
                letterActive={letter !== 'all'}
                onClear={() => {
                  setGenre('all')
                  setStatus('all')
                  setLetter('all')
                }}
                genreValue={genre}
                onGenreChange={(next) => {
                  setGenre(next)
                  setLetter('all')
                }}
              />
              {textFilteredLibrary.length > 0 && (
                <LibraryAlphabet
                  available={availableLetters}
                  value={letter}
                  onChange={setLetter}
                  totalCount={textFilteredLibrary.length}
                />
              )}
            </>
          )}
          <LibraryResults
            query={query}
            letter={letter}
            genre={genre}
            status={status}
            loading={library.isPending}
            error={library.error}
            items={filteredLibrary}
            watchOf={(m) => movieWatch(m.tmdbId)}
            onCardClick={handleLibraryClick}
          />
        </>
      )}

      <div className="tv-tab__dock">
        <SearchInput
          value={query}
          onChange={(next) => {
            setQuery(next)
            setLetter('all')
            // Shelves can't be searched: typing searches the library grid.
            if (mode === 'browse') setMode('library')
          }}
          placeholder={placeholder}
          ariaLabel="Search movies"
          autoFocus
        />
      </div>

      <div className="tv-tab__mode-anchor">
        <ModeToggle
          mode={mode}
          onChange={(next) => {
            withViewTransition(() => {
              setMode(next)
              if (next === 'discover') setLetter('all')
            })
          }}
          libraryCount={visibleLibrary?.length}
        />
      </div>

      <AddMovieModal
        movie={adding}
        onClose={() => setAdding(null)}
        onAdded={(title) => setToast(`${title} added to library`)}
        onError={(msg) => setToast(msg)}
      />

      <DetailModal
        open={viewing !== null}
        onClose={handleDetailClose}
        kind="Movie"
        title={viewing?.title ?? ''}
        year={viewing?.year}
        poster={viewing ? (
          ('id' in viewing ? pickPoster(viewing.images) : pickSearchPoster(viewing))
        ) : undefined}
        backdrop={viewing ? pickFanart(viewing) : undefined}
        metaStrip={viewing ? [
          viewing.studio,
          viewing.status,
          fmtRuntime(viewing.runtime),
          viewing.certification,
        ].filter((x): x is string => Boolean(x)) : []}
        genres={viewing?.genres}
        onGenreClick={(g) => {
          // Genres can come from a Discover result that no local title carries;
          // an empty grid would strand the user, so say so instead.
          const match = libraryGenres.find((x) => x.toLowerCase() === g.toLowerCase())
          handleDetailClose()
          if (match) showGenre(match)
          else setToast(`No ${g} movies in your library`)
        }}
        rating={viewing ? movieRatingPieces(viewing, viewingRatings) : undefined}
        overview={viewing?.overview}
        meta={viewing ? buildMovieMeta(viewing) : []}
        cast={cast.data}
        castLoading={cast.isLoading}
        inLibrary={viewing !== null && 'id' in viewing}
        canRemove={isAdmin}
        playUrl={
          // No play affordance for an in-library title with no file on
          // disk — Plex can't have it either, and the title-search
          // fallback link would render a dead "Play in Plex" button.
          viewing && viewingAvailability === 'playable'
            ? plexLinkFor('movie', {
                tmdbId: viewing.tmdbId,
                imdbId: viewing.imdbId ?? null,
                title: viewing.title,
              })
            : null
        }
        requestStatus={sections.arr && viewing && 'id' in viewing
          ? <RequestStatus app="radarr" itemId={viewing.id} />
          : undefined}
        unavailableNote={
          viewingAvailability === 'not_released'
            ? 'Not released yet'
            : viewingAvailability === 'missing'
              ? 'Awaiting download'
              : null
        }
        playCheck={
          !mediaEnabled || localMovieId != null ? undefined : localMovieIdx.isError ? 'failed' : localMovieIdx.isPending ? 'pending' : undefined
        }
        onPlayDirect={
          viewing && localMovieId != null
            ? () => {
                const t = viewing.title
                const startPositionSecs = resumePosition(mediaWatch.data?.get(`movie:${localMovieId}`))
                // TV: closing the player (Back, also while it is still
                // loading) returns to this sheet, on its play action.
                returnToRef.current = isTvMode() ? viewing : null
                setViewing(null)
                setPlayingLocal({ id: localMovieId, title: t, startPositionSecs, tmdbId: viewing.tmdbId })
              }
            : undefined
        }
        playDirectLabel={viewing ? resumeLabel(movieWatch(viewing.tmdbId)) : undefined}
        onAdd={sections.arr && viewing && !('id' in viewing) ? () => {
          const item = viewing as MovieSearchResult
          setViewing(null)
          setAdding(item)
        } : undefined}
        onFindRelease={isAdmin && viewing && !('id' in viewing) ? () => {
          findReleaseMutation.mutate(viewing as MovieSearchResult)
        } : undefined}
        onUpgrade={isAdmin && viewing && 'id' in viewing && viewingAvailability === 'playable' ? () => {
          // "Better version" implies a version exists — suppressed alongside
          // the play buttons when there is no file yet.
          const m = viewing as Movie
          upgradeMutation.mutate(m.id)
        } : undefined}
        upgrading={upgradeMutation.isPending}
        onRemove={viewing && 'id' in viewing ? () => {
          const m = viewing as Movie
          setViewing(null)
          confirmRemove(m)
        } : undefined}
        advanced={isAdmin && viewing && 'id' in viewing ? (
          <ArrAdvancedPanel
            kind="movie"
            itemId={(viewing as Movie).id}
            monitored={(viewing as Movie).monitored}
            qualityProfileId={(viewing as Movie).qualityProfileId}
            rootFolderPath={(viewing as Movie).rootFolderPath}
            onToast={setToast}
            autoOpenSearch={transient?.id === (viewing as Movie).id}
            onGrabbed={() => {
              grabbedRef.current = true
              setTransient(null)
            }}
          />
        ) : undefined}
        autoShowAdvanced={viewing !== null && 'id' in viewing && transient?.id === viewing.id}
        reviewFiltersHref={isAdmin && localMovieId != null ? reviewHref({ kind: 'movie', id: localMovieId }) : undefined}
        extras={viewing ? { kind: 'movie', id: viewing.tmdbId, tmdbId: viewing.tmdbId } : undefined}
        onPickRelated={(item) => void openTmdb(item.id)}
        relatedPendingId={trendingPending}
      />

      {playingLocal && (
        <MediaPlayer
          key={playingLocal.id}
          kind="movie"
          id={playingLocal.id}
          title={playingLocal.title}
          startPositionSecs={playingLocal.startPositionSecs}
          // Related titles carry no certification: withheld under a cap.
          related={ratingGate.capped ? undefined : { kind: 'movie', id: playingLocal.tmdbId }}
          onPickRelated={playRelated}
          onClose={() => {
            setPlayingLocal(null)
            if (returnToRef.current) setViewing(returnToRef.current)
            returnToRef.current = null
          }}
        />
      )}

      <Toast message={toast} onDone={() => setToast(null)} />
    </section>
  )
}

type DiscoverProps = {
  query: string
  loading: boolean
  error: unknown
  results: MovieSearchResult[]
  libraryByTmdb: Map<number, Movie>
  onCardClick: (m: MovieSearchResult) => void
}

function DiscoverResults({ query, loading, error, results, libraryByTmdb, onCardClick }: DiscoverProps) {
  const ratings = useRatings(results.map((r) => r.imdbId))
  if (query.length < 2) return null
  if (loading) return <LoadingPulse>Searching</LoadingPulse>
  if (error) {
    return (
      <div className="tv-tab__error">
        <p>Couldn't reach the movie library; the server may be down or misconfigured.</p>
        <p className="tv-tab__error-detail">{String(error)}</p>
      </div>
    )
  }
  if (results.length === 0) return <p className="tv-tab__hint">Nothing matched. Try a different title.</p>

  return (
    <ResultGrid>
      {results.map((item) => {
        const inLib = libraryByTmdb.has(item.tmdbId)
        const meta = [item.studio, fmtRuntime(item.runtime), item.status]
          .filter((x): x is string => Boolean(x))
          .join(' · ')
        return (
          <MediaCard
            key={item.tmdbId}
            poster={pickSearchPoster(item)}
            title={item.title}
            year={item.year}
            meta={meta || undefined}
            overview={item.overview}
            rating={movieRatingPieces(item, ratings)}
            inLibrary={inLib}
            onClick={() => onCardClick(item)}
          />
        )
      })}
    </ResultGrid>
  )
}

type LibraryProps = {
  query: string
  letter: LibraryLetter
  genre: string
  status: string
  loading: boolean
  error: unknown
  items: Movie[]
  watchOf: (m: Movie) => WatchEntry | undefined
  onCardClick: (m: Movie) => void
}

function LibraryResults({ query, letter, genre, status, loading, error, items, watchOf, onCardClick }: LibraryProps) {
  const ratings = useRatings(items.map((i) => i.imdbId))
  if (loading) return <LoadingPulse>Loading library</LoadingPulse>
  if (error) {
    return (
      <div className="tv-tab__error">
        <p>Couldn't load your movie library.</p>
        <p className="tv-tab__error-detail">{String(error)}</p>
      </div>
    )
  }
  if (items.length === 0) {
    const emptyMsg = status !== 'all'
      ? (genre !== 'all' ? `No ${genre} movies match these filters.` : 'No movies match these filters.')
      : genre !== 'all'
        ? `No ${genre} movies ${query.trim() ? 'match your search' : 'in your library'}.`
        : query.trim()
          ? 'Nothing in your library matches.'
          : letter !== 'all'
            ? `Nothing under ${letter}.`
            : 'Your library is empty. Add something from Discover.'
    return (
      <div className="tv-tab__empty">
        <EmeraldMark width={56} variant="single" />
        <p className="tv-tab__hint">{emptyMsg}</p>
      </div>
    )
  }

  return (
    <ResultGrid>
      {items.map((m) => {
        // "Missing": released and tracked, but no file on disk yet.
        const meta = [m.studio, fmtRuntime(m.runtime), m.status, movieAvailability(m) === 'missing' ? 'Missing' : null]
          .filter((x): x is string => Boolean(x))
          .join(' · ')
        return (
          <MediaCard
            key={m.id}
            poster={pickPoster(m.images)}
            title={m.title}
            year={m.year}
            meta={meta || undefined}
            overview={m.overview}
            rating={movieRatingPieces(m, ratings)}
            {...watchBadge(watchOf(m))}
            onClick={() => onCardClick(m)}
          />
        )
      })}
    </ResultGrid>
  )
}
