package exchange.emerald.core

import kotlinx.serialization.encodeToString
import okhttp3.HttpUrl
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull

enum class Auth {
    /** Public route: no credential. */
    NONE,

    /** `Authorization: Bearer <device token>`. */
    BEARER,

    /** The URL the server handed out carries `?t=`; send it as it is. */
    STREAM,
}

/** One HTTP request. [template] is its key in contract/openapi.json. */
data class ApiRequest(
    val method: String,
    val template: String,
    val url: HttpUrl,
    val auth: Auth = Auth.BEARER,
    val body: String? = null,
) {
    // The URL may carry a stream token: never let one reach a log line.
    override fun toString() = "$method $template"
}

/**
 * Every HTTP request this app can make, built here and nowhere else.
 * RequestCatalogTest holds [samples] against the contract, checks that every
 * builder is sampled, and checks that no other source file writes an "/api/"
 * literal.
 */
class Requests(val origin: HttpUrl) {
    private fun url(vararg path: Any, query: List<Pair<String, Any?>> = emptyList()): HttpUrl =
        origin.newBuilder().apply {
            path.forEach { addPathSegment(it.toString()) }
            query.forEach { (k, v) -> if (v != null && v.toString().isNotEmpty()) addQueryParameter(k, v.toString()) }
        }.build()

    private fun req(method: String, template: String, vararg params: Any, query: List<Pair<String, Any?>> = emptyList(), auth: Auth = Auth.BEARER, body: String? = null): ApiRequest {
        val left = params.toMutableList()
        val path = template.removePrefix("/").split('/').map { if (it.startsWith("{")) left.removeAt(0) else it }
        check(left.isEmpty()) { "$template: too many path parameters" }
        return ApiRequest(method, template, url(*path.toTypedArray(), query = query), auth, body)
    }

    // ---- bootstrap, auth ----
    fun version() = req("GET", "/api/version", auth = Auth.NONE)
    fun limits() = req("GET", "/api/limits", auth = Auth.NONE)
    fun linkStart(body: LinkStartBody) =
        req("POST", "/api/auth/device/link/start", auth = Auth.NONE, body = WireJson.encodeToString(body))
    fun linkPoll(body: LinkPollBody) =
        req("POST", "/api/auth/device/link/poll", auth = Auth.NONE, body = WireJson.encodeToString(body))
    fun me() = req("GET", "/api/me")
    fun policy() = req("GET", "/api/policy")
    fun devices() = req("GET", "/api/devices/self")
    fun revokeDevice(jti: String) = req("DELETE", "/api/devices/self/{jti}", jti)

    // ---- library ----
    private fun page(q: String?, limit: Int, offset: Int) = listOf("q" to q, "limit" to limit, "offset" to offset)
    fun movies(q: String? = null, limit: Int = PAGE, offset: Int = 0) = req("GET", "/api/media/movies", query = page(q, limit, offset))
    fun shows(q: String? = null, limit: Int = PAGE, offset: Int = 0) = req("GET", "/api/media/shows", query = page(q, limit, offset))
    fun movie(id: Long) = req("GET", "/api/media/movies/{id}", id)
    fun show(id: Long) = req("GET", "/api/media/shows/{id}", id)
    fun showEpisodes(showId: Long) = req("GET", "/api/media/shows/{id}/episodes", showId)
    fun episode(id: Long) = req("GET", "/api/media/episodes/{id}", id)
    fun searchEpisodes(q: String, limit: Int = 30) = req("GET", "/api/media/episodes", query = listOf("q" to q, "limit" to limit))
    fun watch() = req("GET", "/api/media/watch")
    fun nextUp() = req("GET", "/api/media/watch/next-up")
    fun saveWatch(body: WatchUpsert) = req("POST", "/api/media/watch", body = WireJson.encodeToString(body))
    fun suggestions(tv: Boolean) = req("GET", "/api/suggestions/{kind}", if (tv) "tv" else "movie")

    /** TMDB art through the member's own server, never from the CDN. */
    fun poster(pathOrUrl: String?, width: Int): ApiRequest? {
        val name = pathOrUrl?.let {
            if (it.startsWith(TMDB_CDN)) it.removePrefix(TMDB_CDN).substringAfter('/', "")
            else if (it.startsWith("/") && !it.startsWith("//")) it.drop(1) else null
        }
        if (name == null || !TMDB_NAME.matches(name)) return null
        return req("GET", "/api/media/images/{kind}/{id}", "tmdb", name, query = listOf("w" to width))
    }

    // ---- playback ----
    fun playback(kind: TitleKind, id: Long, body: PlaybackRequest) =
        req("POST", "/api/media/playback/{kind}/{id}", kind.wire, id, body = WireJson.encodeToString(body))
    fun sidecars(kind: TitleKind, id: Long) = req("GET", "/api/media/subtitles/{kind}/{id}", kind.wire, id)

    /** [url] is root-relative, from [sidecars]. */
    fun sidecarFile(url: String) = served(url, "/api/media/subtitles/{kind}/{id}/file", Auth.BEARER)

    // The next ones come out of a grant.
    fun sessionSubtitle(url: String) = served(url, "/api/transcode/session/{id}/{segment}", Auth.STREAM)
    fun heartbeat(url: String) = served(url, "/api/transcode/session/{id}/heartbeat", Auth.STREAM, "POST")
    fun stop(url: String) = served(url, "/api/transcode/session/{id}/stop", Auth.STREAM, "POST")

    /** What ExoPlayer opens. It then follows the playlist by itself, on the same
     *  origin and with the same client. */
    fun media(url: String): ApiRequest? =
        MEDIA_TEMPLATES.firstNotNullOfOrNull { served(url, it, Auth.STREAM) }

    // ---- live TV, recordings ----
    fun categories() = req("GET", "/api/iptv/categories", query = listOf("kind" to "live"))
    fun guide(fromIso: String, toIso: String, categoryId: Long?, q: String? = null, limit: Int = 200) =
        req("GET", "/api/iptv/epg/grid", query = listOf("from" to fromIso, "to" to toIso, "categoryId" to categoryId, "q" to q, "limit" to limit))

    /** `client=avplayer` asks for the HLS remux instead of an endless raw
     *  MPEG-TS response; the name is the server's, the output is plain HLS. */
    fun liveGrant(streamId: Long) = req("POST", "/api/iptv/stream/live/{id}/grant", streamId, query = listOf("client" to "avplayer"))
    fun releaseLive(sessionId: String) = req("DELETE", "/api/iptv/sessions/{id}", sessionId)
    fun recordings() = req("GET", "/api/dvr/recordings")
    fun schedule(body: RecordingInput) = req("POST", "/api/dvr/recordings", body = WireJson.encodeToString(body))
    fun removeRecording(id: String) = req("DELETE", "/api/dvr/recordings/{id}", id)
    fun recordingGrant(id: String) = req("POST", "/api/dvr/recordings/{id}/grant", id)

    /** A URL the server handed out, kept only if it is on the configured origin
     *  and is the route it is supposed to be. */
    private fun served(url: String, template: String, auth: Auth, method: String = "GET"): ApiRequest? {
        val resolved = origin.resolve(url) ?: return null
        if (!resolved.sameOrigin(origin) || !matches(template, resolved.encodedPath)) return null
        return ApiRequest(method, template, resolved, auth)
    }

    /** One of each, for the static contract check. Not used by the app. */
    fun samples(): List<ApiRequest> = listOfNotNull(
        version(), limits(), linkStart(LinkStartBody("id", "Phone", "android")), linkPoll(LinkPollBody("ABCDEFGH", "id")),
        me(), policy(), devices(), revokeDevice("j"),
        movies(), shows(), movie(1), show(1), showEpisodes(1), episode(1), searchEpisodes("a"),
        watch(), nextUp(), saveWatch(WatchUpsert("movie", 1, 5)), suggestions(true), suggestions(false), poster("/a.jpg", 342),
        playback(TitleKind.MOVIE, 1, PlaybackRequest()), playback(TitleKind.EPISODE, 1, PlaybackRequest(startSecs = 9)),
        sidecars(TitleKind.MOVIE, 1), sidecarFile("/api/media/subtitles/movie/1/file?language=en&source=x"),
        sessionSubtitle("/api/transcode/session/s/subtitles.vtt?t=x"),
        heartbeat("/api/transcode/session/s/heartbeat?t=x"), stop("/api/transcode/session/s/stop?t=x"),
        media("/api/media/stream/movie/1?t=x"), media("/api/transcode/session/s/index.m3u8?t=x"),
        media("/api/transcode/session/s/master.m3u8?t=x"),
        media("/api/iptv/stream/live/1/remux/index.m3u8?t=x"), media("/api/dvr/recordings/r/play?t=x"),
        categories(), guide("a", "b", 1), liveGrant(1), releaseLive("s"),
        recordings(), schedule(RecordingInput(1, "c", "t", "a", "b")), removeRecording("r"), recordingGrant("r"),
    )

    companion object {
        const val PAGE = 200
        private const val TMDB_CDN = "https://image.tmdb.org/t/p/"
        private val TMDB_NAME = Regex("[A-Za-z0-9]{1,64}\\.(jpg|png)")
        private val MEDIA_TEMPLATES = listOf(
            "/api/media/stream/{kind}/{id}",
            "/api/transcode/session/{id}/index.m3u8",
            "/api/transcode/session/{id}/{segment}",
            "/api/iptv/stream/live/{id}/remux/index.m3u8",
            "/api/dvr/recordings/{id}/play",
        )

        fun matches(template: String, path: String): Boolean {
            val t = template.split('/')
            val p = path.split('/')
            return t.size == p.size && t.indices.all { if (t[it].startsWith("{")) p[it].isNotEmpty() else t[it] == p[it] }
        }

        fun originOf(s: String): HttpUrl? = s.toHttpUrlOrNull()?.origin()
    }
}
