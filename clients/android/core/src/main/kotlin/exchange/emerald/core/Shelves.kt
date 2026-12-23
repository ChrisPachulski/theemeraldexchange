package exchange.emerald.core

/** The parental gate the server applies at grant time, applied here to what is
 *  shown (src/lib/parentalGate.ts). It only hides; the server decides. */
class RatingGate(policy: Policy) {
    private val cap: Int? =
        SEVERITY[(policy.maxContentRating?.trim()?.takeIf(String::isNotEmpty) ?: if (policy.kid) "PG" else "").uppercase()]

    val isOpen get() = cap == null

    /** Under a cap, an unrated title is hidden. */
    fun allows(rating: String?): Boolean =
        cap == null || (SEVERITY[rating.orEmpty().trim().uppercase()] ?: Int.MAX_VALUE) <= cap

    private companion object {
        val SEVERITY = mapOf(
            "G" to 0, "TV-Y" to 0, "TV-G" to 0,
            "PG" to 1, "TV-Y7" to 1, "TV-PG" to 1,
            "PG-13" to 2, "TV-14" to 2,
            "R" to 3, "TV-MA" to 3,
            "NC-17" to 4,
        )
    }
}

/** What this member may see on this server. */
data class Access(val member: Member, val limits: Limits, val policy: Policy) {
    // Under a rating cap the server refuses live streams: channels are unrated.
    val live = limits.iptvEnabled && policy.allowedSections?.live != false && RatingGate(policy).isOpen
    val recordings = live && limits.dvrEnabled

    /** Scheduling and deleting are admin-only on the server. */
    val canRecord = recordings && member.isAdmin
}

/** Movies and shows of the library, already cut to what the member may see. */
data class Library(val movies: List<LibraryRow>, val shows: List<LibraryRow>) {
    private val movieIds = movies.associateBy { it.id }
    private val showIds = shows.associateBy { it.id }
    fun movie(id: Long) = movieIds[id]
    fun show(id: Long) = showIds[id]
}

/** One card: what it shows and what opening it means. */
data class Card(
    val target: Target,
    val title: String,
    val line2: String = "",
    val posterPath: String? = null,
    val overview: String = "",
    val progress: Float? = null,
)

sealed interface Target {
    data class Movie(val id: Long) : Target
    data class Show(val id: Long) : Target

    /** Opens playback of an episode straight away. */
    data class PlayEpisode(val id: Long, val showId: Long?) : Target
    data class PlayMovie(val id: Long) : Target

    /** A suggestion that is not in the library: shown, never played. */
    data object NotInLibrary : Target
}

object Shelves {
    private const val CAP = 20

    fun card(row: LibraryRow, isShow: Boolean) = Card(
        target = if (isShow) Target.Show(row.id) else Target.Movie(row.id),
        title = row.title,
        line2 = listOfNotNull(row.year?.toString(), row.contentRating?.takeIf(String::isNotBlank)).joinToString(" -- "),
        posterPath = row.posterPath,
        overview = row.overview.orEmpty(),
    )

    private fun card(r: WatchRow): Card {
        val episode = r.mediaKind == TitleKind.EPISODE.wire
        val label = if (r.season != null && r.episode != null) "S${r.season} · E${r.episode}" else ""
        return Card(
            target = if (episode) Target.PlayEpisode(r.mediaId, r.showId) else Target.PlayMovie(r.mediaId),
            title = (if (episode) r.showTitle ?: r.title else r.title) ?: if (episode) "Episode" else "Movie",
            line2 = if (episode) label else "",
            posterPath = r.posterPath,
            overview = if (episode) r.title.orEmpty() else "",
            progress = Playback.Progress(r.positionSecs.toDouble(), r.durationSecs?.toDouble()).fraction.takeIf { it > 0 },
        )
    }

    private fun playable(r: WatchRow) = r.mediaKind == TitleKind.MOVIE.wire || r.mediaKind == TitleKind.EPISODE.wire

    /** Watch rows carry no rating: under a cap they are matched to the library,
     *  and one that cannot be matched is hidden. */
    private fun visible(r: WatchRow, lib: Library, gate: RatingGate): Boolean = gate.isOpen ||
        if (r.mediaKind == TitleKind.MOVIE.wire) lib.movie(r.mediaId) != null else r.showId != null && lib.show(r.showId) != null

    /** In progress, newest first, one card per show (src/components/home/shelves.ts). */
    fun continueWatching(rows: List<WatchRow>, lib: Library, gate: RatingGate): List<Card> {
        val seen = mutableSetOf<Long>()
        return rows.filter { playable(it) && !it.isCompleted && it.positionSecs > 0 && visible(it, lib, gate) }
            .sortedWith(
                compareByDescending<WatchRow> { it.watchedAt }.thenByDescending { it.season ?: 0 }
                    .thenByDescending { it.episode ?: 0 }.thenByDescending { it.mediaId },
            )
            .filter { it.mediaKind == TitleKind.MOVIE.wire || it.showId == null || seen.add(it.showId) }
            .take(CAP).map(::card)
    }

    fun nextUp(rows: List<WatchRow>, lib: Library, gate: RatingGate): List<Card> =
        rows.filter { playable(it) && visible(it, lib, gate) }.take(CAP).map(::card)

    fun recentlyAdded(rows: List<LibraryRow>, isShow: Boolean): List<Card> =
        rows.sortedByDescending { it.addedAt }.take(CAP).map { card(it, isShow) }

    /** Picks are mostly titles the household lacks. Under a cap those are dropped:
     *  they carry no certification to judge. */
    fun suggestions(picks: List<Suggestion>, library: List<LibraryRow>, isShow: Boolean, gate: RatingGate): List<Card> {
        val byTmdb = library.filter { it.tmdbId != null }.associateBy { it.tmdbId }
        return picks.mapNotNull { s ->
            byTmdb[s.id]?.let { card(it, isShow) }
                ?: if (gate.isOpen && s.title.isNotBlank()) Card(Target.NotInLibrary, s.title, "Not in the library", s.posterPath, s.overview.orEmpty()) else null
        }.take(CAP)
    }
}

data class Season(val number: Int, val episodes: List<Episode>) {
    val label get() = if (number == 0) "Specials" else "Season $number"
}

object Episodes {
    private val ORDER = compareBy<Episode>({ it.season }, { it.episode }, { it.id })

    /** In order, specials last. */
    fun seasons(all: List<Episode>): List<Season> =
        all.sortedWith(ORDER).groupBy { it.season }.map { Season(it.key, it.value) }.sortedBy { if (it.number == 0) Int.MAX_VALUE else it.number }

    /** The episode after [currentId]. Specials are only followed by specials, and
     *  a regular run never falls into them. */
    fun next(all: List<Episode>, currentId: Long): Episode? {
        val sorted = all.sortedWith(ORDER)
        val at = sorted.indexOfFirst { it.id == currentId }
        if (at < 0) return null
        return sorted.drop(at + 1).firstOrNull { (it.season == 0) == (sorted[at].season == 0) }
    }

    /** What Play on a show starts: the newest episode in progress, else the first
     *  unfinished regular one, else the first. */
    fun toContinue(all: List<Episode>, watch: List<WatchRow>): Episode? {
        val rows = watch.filter { it.mediaKind == TitleKind.EPISODE.wire }.associateBy { it.mediaId }
        val sorted = all.sortedWith(ORDER)
        val regular = sorted.filter { it.season > 0 }
        return sorted.filter { rows[it.id]?.let { r -> !r.isCompleted && r.positionSecs > 0 } == true }.maxByOrNull { rows.getValue(it.id).watchedAt }
            ?: regular.firstOrNull { rows[it.id]?.isCompleted != true } ?: regular.firstOrNull() ?: sorted.firstOrNull()
    }
}
