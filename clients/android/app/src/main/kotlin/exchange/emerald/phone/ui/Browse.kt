package exchange.emerald.phone.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import exchange.emerald.core.Api
import exchange.emerald.core.ApiException
import exchange.emerald.core.Card
import exchange.emerald.core.Channel
import exchange.emerald.core.Epg
import exchange.emerald.core.Episode
import exchange.emerald.core.EpisodeList
import exchange.emerald.core.Episodes
import exchange.emerald.core.LibraryPage
import exchange.emerald.core.LibraryRow
import exchange.emerald.core.Playable
import exchange.emerald.core.Playback
import exchange.emerald.core.Requests
import exchange.emerald.core.Shelves
import exchange.emerald.core.Target
import exchange.emerald.core.TitleKind
import exchange.emerald.core.WatchRow
import exchange.emerald.core.memberMessage
import exchange.emerald.phone.AppModel
import exchange.emerald.phone.HomeData
import exchange.emerald.phone.Load
import exchange.emerald.phone.Route
import kotlinx.coroutines.delay

/** Load once per [key] and per retry; keeps the outcome while composed. */
@Composable
fun <T> load(model: AppModel, key: Any?, block: suspend Api.(Requests) -> T): Pair<Load<T>, () -> Unit> {
    var attempt by remember { mutableIntStateOf(0) }
    var state by remember(key) { mutableStateOf<Load<T>>(Load.Busy) }
    LaunchedEffect(key, attempt) {
        val s = model.server ?: return@LaunchedEffect
        state = try {
            Load.Done(s.api.block(s.requests))
        } catch (e: ApiException) {
            Load.Failed(memberMessage(e))
        }
    }
    return state to { state = Load.Busy; attempt++ }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HomeScreen(model: AppModel) = Loaded(model.home, model::refresh) { home ->
    val cardWidth = minOf(with(LocalDensity.current) { LocalWindowInfo.current.containerSize.width.toDp() } - 56.dp, 340.dp)
    PullToRefreshBox(model.refreshing, model::refresh, Modifier.fillMaxSize()) {
        LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(vertical = 16.dp), verticalArrangement = Arrangement.spacedBy(28.dp)) {
            item {
                Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp), Arrangement.SpaceBetween, Alignment.CenterVertically) {
                    Heading("Emerald Exchange", Modifier.weight(1f))
                    IconButton({ model.go(Route.Settings) }, Modifier.defaultMinSize(48.dp, 48.dp)) { Icon(Icons.Filled.Settings, "Settings", tint = Emerald.text) }
                }
            }
            if (home.shelves.isEmpty()) item { Text("Nothing here yet.", Modifier.padding(16.dp), style = Type.body) }
            items(home.shelves, { it.title }) { shelf ->
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Heading(shelf.title, Modifier.padding(horizontal = 16.dp), Type.title)
                    LazyRow(contentPadding = PaddingValues(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                        items(shelf.cards) { MediaCard(it, { model.open(it) }, Modifier.width(cardWidth)) }
                    }
                }
            }
        }
    }
}

@Composable
fun LibraryScreen(model: AppModel, shows: Boolean) = Loaded(model.home, model::refresh) { home ->
    var newest by rememberSaveable { mutableStateOf(false) }
    val rows = if (shows) home.library.shows else home.library.movies
    val cards = remember(rows, newest) {
        (if (newest) rows.sortedByDescending { it.addedAt } else rows.sortedBy { sortTitle(it.title) }).map { Shelves.card(it, shows) }
    }
    CardGrid(cards, model::open) {
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Heading(if (shows) "Shows" else "Movies")
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Chip("A to Z", !newest) { newest = false }
                Chip("Newest", newest) { newest = true }
            }
            if (cards.isEmpty()) Text("Nothing here yet.", style = Type.body)
        }
    }
}

private fun sortTitle(t: String) = t.lowercase().replace(Regex("^(the|a|an) "), "")

@Composable
fun Chip(text: String, selected: Boolean, onClick: () -> Unit) = FilterChip(
    selected, onClick, { Text(text, style = Type.small.copy(color = if (selected) Emerald.emerald else Emerald.muted)) }, Modifier.heightIn(min = 48.dp), shape = Pill,
    colors = FilterChipDefaults.filterChipColors(containerColor = Emerald.surface, selectedContainerColor = Emerald.emeraldBg),
    border = FilterChipDefaults.filterChipBorder(true, selected, Emerald.border, Emerald.hairline),
)

@Composable
private fun CardGrid(cards: List<Card>, open: (Card) -> Unit, header: @Composable () -> Unit) = LazyVerticalGrid(
    GridCells.Adaptive(300.dp), Modifier.fillMaxSize(), contentPadding = PaddingValues(16.dp),
    horizontalArrangement = Arrangement.spacedBy(12.dp), verticalArrangement = Arrangement.spacedBy(12.dp),
) {
    item(span = { androidx.compose.foundation.lazy.grid.GridItemSpan(maxLineSpan) }) { header() }
    items(cards) { MediaCard(it, { open(it) }) }
}

// ---- one title ----

/** The row from the loaded library, or from the server when opened before it. */
@Composable
private fun Title(model: AppModel, id: Long, isShow: Boolean, content: @Composable (LibraryRow) -> Unit) {
    val known = model.data?.library?.let { if (isShow) it.show(id) else it.movie(id) }
    if (known != null) return content(known)
    val (row, retry) = load(model, id) { r -> call<LibraryRow>(if (isShow) r.show(id) else r.movie(id)) }
    Loaded(row, retry, content)
}

@Composable
private fun Hero(row: LibraryRow, onBack: () -> Unit, actions: @Composable () -> Unit) = Column(Modifier.padding(horizontal = 16.dp), Arrangement.spacedBy(16.dp)) {
    BackButton(Modifier.offset(x = (-12).dp), onBack)
    Row(horizontalArrangement = Arrangement.spacedBy(16.dp)) {
        Poster(row.posterPath, row.title, Modifier.width(116.dp))
        Column(Modifier.weight(1f), Arrangement.spacedBy(8.dp)) {
            Heading(row.title)
            val facts = listOfNotNull(row.year?.toString(), row.contentRating?.takeIf(String::isNotBlank)).joinToString(" -- ")
            if (facts.isNotEmpty()) Text(facts, style = Type.mono)
        }
    }
    actions()
    if (!row.overview.isNullOrBlank()) Text(row.overview!!, style = Type.body)
}

private fun saved(watch: List<WatchRow>?, kind: TitleKind, id: Long) = watch?.firstOrNull { it.mediaKind == kind.wire && it.mediaId == id }

@Composable
fun MovieScreen(model: AppModel, id: Long) = Title(model, id, isShow = false) { row ->
    val at = Playback.resumeStart(saved(model.data?.watch, TitleKind.MOVIE, id))
    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(vertical = 8.dp)) {
        item {
            Hero(row, { model.back() }) {
                Buttons {
                    if (at > 0) {
                        PillButton("Resume at ${Playback.clock(at.toDouble())}", { model.play(Playable.Title(TitleKind.MOVIE, id, row.title)) }, primary = true)
                        PillButton("Start over", { model.play(Playable.Title(TitleKind.MOVIE, id, row.title, 0)) })
                    } else {
                        PillButton("Play", { model.play(Playable.Title(TitleKind.MOVIE, id, row.title)) }, primary = true)
                    }
                }
            }
        }
    }
}

@Composable
fun ShowScreen(model: AppModel, id: Long) = Title(model, id, isShow = true) { row ->
    val (load, retry) = load(model, id) { r -> call<EpisodeList>(r.showEpisodes(id)).items }
    val watch = model.data?.watch.orEmpty()
    fun play(e: Episode) = model.play(Playable.Title(TitleKind.EPISODE, e.id, row.title))
    val episodes = (load as? Load.Done)?.data.orEmpty()
    val seasons = remember(episodes) { Episodes.seasons(episodes) }
    val next = remember(episodes, watch) { Episodes.toContinue(episodes, watch) }
    var picked by rememberSaveable { mutableStateOf<Int?>(null) }
    val season = seasons.firstOrNull { it.number == (picked ?: next?.season) } ?: seasons.firstOrNull()
    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item {
            Hero(row, { model.back() }) {
                if (next != null) Buttons { PillButton("Play S${next.season} E${next.episode}", { play(next) }, primary = true) }
            }
        }
        when (load) {
            Load.Busy -> item { Text("Loading episodes", Modifier.padding(16.dp), style = Type.small) }
            is Load.Failed -> item {
                Column(Modifier.padding(16.dp), Arrangement.spacedBy(12.dp)) { Text(load.message, style = Type.body); PillButton("Try again", retry) }
            }
            is Load.Done -> {
                if (seasons.isEmpty()) item { Text("No episodes yet.", Modifier.padding(16.dp), style = Type.body) }
                if (seasons.size > 1) item {
                    LazyRow(contentPadding = PaddingValues(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        items(seasons) { s -> Chip(s.label, s == season) { picked = s.number } }
                    }
                }
                items(season?.episodes.orEmpty(), { it.id }) { e -> EpisodeRow(e, saved(watch, TitleKind.EPISODE, e.id)) { play(e) } }
            }
        }
    }
}

@Composable
private fun EpisodeRow(e: Episode, w: WatchRow?, onClick: () -> Unit) {
    val state = when {
        w == null -> null
        w.isCompleted -> "Watched"
        w.positionSecs > 0 -> "Resume at ${Playback.clock(w.positionSecs.toDouble())}"
        else -> null
    }
    val minutes = e.fileInfo?.durationSecs?.let { "${it / 60} min" }
    val facts = listOfNotNull(e.label, minutes, state)
    Column(
        Modifier.padding(horizontal = 16.dp).fillMaxWidth().iceBlock().clickable(role = Role.Button, onClickLabel = "Play", onClick = onClick)
            .heightIn(min = 56.dp).padding(14.dp).semantics(mergeDescendants = true) { contentDescription = "Episode ${e.episode}, ${e.name}. " + facts.drop(1).joinToString(", ") },
        Arrangement.spacedBy(4.dp),
    ) {
        Column(Modifier.clearAndSetSemantics {}, Arrangement.spacedBy(4.dp)) {
            Text(e.name, style = Type.title, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text(facts.joinToString(" -- "), style = Type.mono)
            if (w != null && !w.isCompleted && w.positionSecs > 0) {
                ProgressLine(Playback.Progress(w.positionSecs.toDouble(), w.durationSecs?.toDouble()).fraction)
            }
        }
    }
}

// ---- search ----

private class Found(val titles: List<Card>, val channels: List<Channel>)

private suspend fun Api.search(r: Requests, q: String, home: HomeData): Found {
    val movies = call<LibraryPage>(r.movies(q, limit = 30)).items.filter { home.gate.allows(it.contentRating) }
    val shows = call<LibraryPage>(r.shows(q, limit = 30)).items.filter { home.gate.allows(it.contentRating) }
    // Episodes carry no rating: under a cap they show only if their show does.
    val episodes = call<EpisodeList>(r.searchEpisodes(q)).items.filter { home.gate.isOpen || home.library.show(it.showId) != null }
    val channels = if (home.access.live) {
        val w = Epg.window(System.currentTimeMillis() / 1000)
        call<List<Channel>>(r.guide(w.fromIso, w.toIso, null, q, limit = 20))
    } else emptyList()
    return Found(
        movies.map { Shelves.card(it, false) } + shows.map { Shelves.card(it, true) } + episodes.map { e ->
            val show = home.library.show(e.showId)
            Card(Target.PlayEpisode(e.id, e.showId), show?.title ?: e.name, e.label, show?.posterPath, e.name)
        },
        channels,
    )
}

@Composable
fun SearchScreen(model: AppModel) {
    var typed by rememberSaveable { mutableStateOf("") }
    var asked by rememberSaveable { mutableStateOf("") }
    LaunchedEffect(typed) { delay(300); asked = typed.trim() }
    Column(Modifier.fillMaxSize()) {
        OutlinedTextField(
            typed, { typed = it }, Modifier.fillMaxWidth().padding(16.dp), singleLine = true, textStyle = Type.title,
            label = { Text("Search titles, episodes and channels") }, shape = CardShape, colors = fieldColors(),
            keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
        )
        val home = model.data ?: return@Column
        if (asked.length < 2) return@Column
        val (found, retry) = load(model, asked) { r -> search(r, asked, home) }
        Loaded(found, retry) { f ->
            if (f.titles.isEmpty() && f.channels.isEmpty()) Text("Nothing found for \"$asked\".", Modifier.padding(16.dp), style = Type.body)
            else CardGrid(f.titles, model::open) {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    f.channels.forEach { c -> ChannelRow(c, System.currentTimeMillis() / 1000) { model.play(Playable.Live(c, f.channels)) } }
                }
            }
        }
    }
}
