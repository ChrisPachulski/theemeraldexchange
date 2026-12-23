package exchange.emerald.phone

import android.app.Application
import android.os.Build
import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import coil3.ImageLoader
import coil3.network.okhttp.OkHttpNetworkFetcherFactory
import exchange.emerald.core.Access
import exchange.emerald.core.Api
import exchange.emerald.core.ApiException
import exchange.emerald.core.BearerForOrigin
import exchange.emerald.core.Card
import exchange.emerald.core.Library
import exchange.emerald.core.Limits
import exchange.emerald.core.LinkEffect
import exchange.emerald.core.LinkEvent
import exchange.emerald.core.LinkFlow
import exchange.emerald.core.LinkPollBody
import exchange.emerald.core.LinkPolled
import exchange.emerald.core.LinkStartBody
import exchange.emerald.core.LinkStarted
import exchange.emerald.core.LinkState
import exchange.emerald.core.Me
import exchange.emerald.core.Playable
import exchange.emerald.core.PlaybackController
import exchange.emerald.core.Policy
import exchange.emerald.core.RatingGate
import exchange.emerald.core.Requests
import exchange.emerald.core.ServerAddress
import exchange.emerald.core.ServerVersion
import exchange.emerald.core.Shelves
import exchange.emerald.core.Suggestions
import exchange.emerald.core.Target
import exchange.emerald.core.TitleKind
import exchange.emerald.core.WatchList
import exchange.emerald.core.WatchRow
import exchange.emerald.core.emeraldHttp
import exchange.emerald.core.memberMessage
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import okhttp3.HttpUrl
import okhttp3.OkHttpClient

sealed interface Stage {
    data class Server(val busy: Boolean = false, val error: String = "", val typed: String = "") : Stage
    data class Linking(val link: LinkState, val server: String, val notice: String = "") : Stage
    data object Ready : Stage
}

sealed interface Route {
    data object Home : Route
    data object Movies : Route
    data object Shows : Route
    data object Live : Route
    data object Search : Route
    data object Settings : Route
    data class Movie(val id: Long) : Route
    data class Show(val id: Long) : Route
    data object Player : Route
}

sealed interface Load<out T> {
    data object Busy : Load<Nothing>
    data class Failed(val message: String) : Load<Nothing>
    data class Done<T>(val data: T) : Load<T>
}

data class Shelf(val title: String, val cards: List<Card>)

data class HomeData(val access: Access, val gate: RatingGate, val library: Library, val watch: List<WatchRow>, val shelves: List<Shelf>)

/** A signed-in server: its client, its images, and what was loaded from it. */
class Server(app: Application, val origin: HttpUrl, token: () -> String?, onSignedOut: () -> Unit) {
    val requests = Requests(origin)

    /** Carries no credential by itself: used for media too. */
    val http: OkHttpClient = emeraldHttp(origin)
    val api = Api(requests, http, token, onSignedOut)

    val images: ImageLoader = ImageLoader.Builder(app).components {
        val client = http.newBuilder().addInterceptor(BearerForOrigin(origin, token)).build()
        add(OkHttpNetworkFetcherFactory(callFactory = { client }))
    }.build()
}

class Playing(val controller: PlaybackController, val port: VideoPort)

class AppModel(application: Application) : AndroidViewModel(application) {
    private val app = application as EmeraldApp
    private val store = app.store

    /** For calls that must outlive the screen, and the player: stop, final save. */
    private val detached = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

    var stage: Stage by mutableStateOf(Stage.Server())
        private set
    var server: Server? by mutableStateOf(null)
        private set
    var home: Load<HomeData> by mutableStateOf(Load.Busy)
        private set
    var refreshing by mutableStateOf(false)
        private set
    var playing: Playing? by mutableStateOf(null)
        private set

    /** A line shown for a moment at the bottom. */
    var toast by mutableStateOf("")

    val routes = mutableStateListOf<Route>(Route.Home)
    val data get() = (home as? Load.Done)?.data

    private var token: String? = null
    private var linkJob: Job? = null
    private val visible = MutableStateFlow(true)
    private var loadedAt = 0L

    init {
        val origin = store.server
        token = if (origin != null) store.token() else null
        when {
            origin == null -> Unit
            token == null -> link(origin)
            else -> enter(origin)
        }
    }

    // ---- server and sign-in ----

    fun connect(typed: String) {
        val origins = when (val a = ServerAddress.parse(typed)) {
            is ServerAddress.Candidates -> a.origins
            ServerAddress.Rejected.EMPTY -> return fail(typed, "Enter your server's address.")
            ServerAddress.Rejected.NOT_AN_ADDRESS -> return fail(typed, "That doesn't look like a server address.")
            ServerAddress.Rejected.PUBLIC_CLEARTEXT -> return fail(typed, "Use https for a server outside your home network.")
        }
        stage = Stage.Server(busy = true, typed = typed)
        viewModelScope.launch {
            var last = ""
            for (origin in origins) {
                try {
                    // A plain-http server may leave a TLS greeting unanswered: do not wait long for https.
                    val api = Api(Requests(origin), emeraldHttp(origin).newBuilder().callTimeout(6, TimeUnit.SECONDS).build())
                    if (!api.call<ServerVersion>(api.requests.version()).acceptingDevicePairs) {
                        return@launch fail(typed, "This server can't link devices right now.")
                    }
                    if (origin != store.server) store.forgetToken()
                    store.server = origin
                    return@launch link(origin)
                } catch (e: ApiException) {
                    last = if (e.code == "unreadable_response" || e.status == 404) "Something answered there, but it isn't an Emerald Exchange server." else memberMessage(e)
                }
            }
            fail(typed, last)
        }
    }

    private fun fail(typed: String, message: String) {
        stage = Stage.Server(error = message, typed = typed)
    }

    fun changeServer() {
        linkJob?.cancel()
        stage = Stage.Server(typed = store.server?.toString().orEmpty().removeSuffix("/"))
    }

    fun newCode() = store.server?.let { link(it) }

    private fun link(origin: HttpUrl, notice: String = "") {
        linkJob?.cancel()
        val api = Api(Requests(origin))
        linkJob = viewModelScope.launch {
            var (state, effect) = LinkFlow.reduce(LinkState(), LinkEvent.Begin)
            while (true) {
                stage = Stage.Linking(state, origin.host, notice)
                val event = when (val e = effect) {
                    LinkEffect.Start -> LinkEvent.Started(
                        attempt { api.call<LinkStarted>(api.requests.linkStart(LinkStartBody(store.deviceId, deviceName(), "android"))) },
                        System.currentTimeMillis(),
                    )
                    is LinkEffect.Poll -> {
                        delay(e.afterSecs * 1000)
                        // Nobody is looking at the code: ask again when they are.
                        visible.first { it }
                        LinkEvent.Polled(attempt { api.call<LinkPolled>(api.requests.linkPoll(LinkPollBody(state.code, store.deviceId))) }, System.currentTimeMillis())
                    }
                    is LinkEffect.Store -> {
                        store.saveToken(e.token)
                        token = e.token
                        return@launch enter(origin)
                    }
                    null -> return@launch
                }
                val next = LinkFlow.reduce(state, event)
                state = next.first
                effect = next.second
            }
        }
    }

    /** Only the call's own failures; cancellation goes on through. */
    private suspend fun <T> attempt(block: suspend () -> T): Result<T> = try {
        Result.success(block())
    } catch (e: ApiException) {
        Result.failure(e)
    }

    /** What the approval page calls this phone. The model, not the owner's name for it. */
    private fun deviceName() = Build.MODEL?.takeIf(String::isNotBlank) ?: "Android phone"

    private fun enter(origin: HttpUrl) {
        server = Server(app, origin, { token }, ::signedOut)
        routes.clear()
        routes += Route.Home
        home = Load.Busy
        stage = Stage.Ready
        refresh()
    }

    /** The server no longer knows this phone's token. */
    private fun signedOut() {
        detached.launch {
            if (stage != Stage.Ready) return@launch
            leave()
            link(server?.origin ?: return@launch, "This phone was signed out. Link it again.")
        }
    }

    private fun leave() {
        closePlayer()
        store.forgetToken()
        token = null
        home = Load.Busy
        server?.images?.let { it.memoryCache?.clear(); it.diskCache?.clear() }
    }

    /** Revokes the token on the server first, so it is worthless even if copied. */
    fun signOut() {
        val s = server ?: return
        viewModelScope.launch {
            closePlayer()
            val revoked = s.api.revokeSelf()
            if (stage != Stage.Ready) return@launch
            leave()
            link(s.origin, if (revoked) "Signed out." else "Signed out here, but the server couldn't be told. Remove this phone in your devices on the web.")
        }
    }

    // ---- home ----

    fun refresh() {
        val s = server ?: return
        if (refreshing) return
        refreshing = true
        viewModelScope.launch {
            try {
                home = Load.Done(loadHome(s))
                loadedAt = SystemClock.elapsedRealtime()
            } catch (e: ApiException) {
                // Keep what is on screen: a failed refresh is not an empty library.
                if (home is Load.Done) toast = memberMessage(e) else home = Load.Failed(memberMessage(e))
            } finally {
                refreshing = false
            }
        }
    }

    private suspend fun loadHome(s: Server): HomeData = coroutineScope {
        val r = s.requests
        val me = async { s.api.call<Me>(r.me()).user }
        val limits = async { s.api.call<Limits>(r.limits()) }
        val policy = async { s.api.call<Policy>(r.policy()) }
        val movies = async { s.api.all { r.movies(offset = it) } }
        val shows = async { s.api.all { r.shows(offset = it) } }
        val watch = async { s.api.call<WatchList>(r.watch()).items }
        val next = async { s.api.call<WatchList>(r.nextUp()).items }
        suspend fun picks(tv: Boolean) = attempt { s.api.call<Suggestions>(r.suggestions(tv)).items }.getOrDefault(emptyList())
        val tvPicks = async { picks(true) }
        val moviePicks = async { picks(false) }

        val gate = RatingGate(policy.await())
        val lib = Library(movies.await().filter { gate.allows(it.contentRating) }, shows.await().filter { gate.allows(it.contentRating) })
        HomeData(
            Access(me.await(), limits.await(), policy.await()), gate, lib, watch.await(),
            listOf(
                Shelf("Continue watching", Shelves.continueWatching(watch.await(), lib, gate)),
                Shelf("Next up", Shelves.nextUp(next.await(), lib, gate)),
                Shelf("Recently added movies", Shelves.recentlyAdded(lib.movies, false)),
                Shelf("Recently added shows", Shelves.recentlyAdded(lib.shows, true)),
                Shelf("Shows picked for you", Shelves.suggestions(tvPicks.await(), lib.shows, true, gate)),
                Shelf("Movies picked for you", Shelves.suggestions(moviePicks.await(), lib.movies, false, gate)),
            ).filter { it.cards.isNotEmpty() },
        )
    }

    // ---- moving about ----

    fun go(route: Route) {
        if (routes.last() != route) routes += route
    }

    /** A tab starts a fresh stack, with Home under it for Back. */
    fun tab(route: Route) {
        routes.clear()
        routes += Route.Home
        if (route != Route.Home) routes += route
    }

    /** False when there is nowhere left to go back to. */
    fun back(): Boolean {
        if (routes.size <= 1) return false
        if (routes.last() == Route.Player) {
            closePlayer()
            refresh()
        }
        routes.removeAt(routes.lastIndex)
        return true
    }

    fun open(card: Card) {
        when (val t = card.target) {
            is Target.Movie -> go(Route.Movie(t.id))
            is Target.Show -> go(Route.Show(t.id))
            is Target.PlayMovie -> play(Playable.Title(TitleKind.MOVIE, t.id, card.title))
            is Target.PlayEpisode -> play(Playable.Title(TitleKind.EPISODE, t.id, card.title))
            Target.NotInLibrary -> toast = "${card.title} isn't in the library. Request it on the web."
        }
    }

    // ---- playing ----

    fun play(item: Playable) {
        val s = server ?: return
        closePlayer()
        val port = app.video(s.http)
        val controller = PlaybackController(s.api, port, viewModelScope, detached, app::declare)
        port.attach(controller) { controller.state.value.let { it.title to it.line2 } }
        playing = Playing(controller, port)
        controller.open(item)
        go(Route.Player)
    }

    private fun closePlayer() {
        val p = playing ?: return
        playing = null
        p.controller.close()
        p.port.release()
    }

    fun background() {
        visible.value = false
        playing?.controller?.suspend()
    }

    fun foreground() {
        visible.value = true
        if (stage == Stage.Ready && home is Load.Done && SystemClock.elapsedRealtime() - loadedAt > STALE_MS) refresh()
        playing?.controller?.resume()
    }

    override fun onCleared() = closePlayer()

    private companion object { const val STALE_MS = 10 * 60_000L }
}
