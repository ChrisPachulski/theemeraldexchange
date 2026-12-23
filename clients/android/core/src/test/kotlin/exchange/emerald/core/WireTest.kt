package exchange.emerald.core

import exchange.emerald.fake.FakeServer
import java.io.File
import java.lang.reflect.Modifier
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

private val ROOT = File(System.getProperty("repo.root"))

/** Statically: every request the app can issue exists in the contract. */
class RequestCatalogTest {
    private val paths = WireJson.parseToJsonElement(ROOT.resolve("contract/openapi.json").readText()).jsonObject.getValue("paths").jsonObject
    private val requests = Requests("https://emerald.example".toHttpUrl())

    @Test fun `each request is an operation of the contract, sent with the credential it asks for`() {
        val classes = mapOf(
            Auth.NONE to setOf("public"),
            Auth.BEARER to setOf("session", "admin"),
            Auth.STREAM to setOf("stream-token", "stream-token-or-session"),
        )
        requests.samples().forEach { r ->
            assertTrue("$r: path ${r.url.encodedPath}", Requests.matches(r.template, r.url.encodedPath))
            val op = paths[r.template]?.jsonObject?.get(r.method.lowercase())?.jsonObject ?: return@forEach fail("$r is not in contract/openapi.json")
            val auth = op.getValue("x-eex-auth").jsonPrimitive.content
            assertTrue("$r: sends ${r.auth}, the contract says $auth", auth in classes.getValue(r.auth))
            val declared = op["parameters"]?.jsonArray?.map { it.jsonObject }?.filter { it.getValue("in").jsonPrimitive.content == "query" }.orEmpty()
            val names = declared.map { it.getValue("name").jsonPrimitive.content }.toSet()
            declared.filter { it["required"]?.jsonPrimitive?.content == "true" }.forEach {
                assertTrue("$r: missing required ${it["name"]}", it.getValue("name").jsonPrimitive.content in r.url.queryParameterNames)
            }
            // `t` is the stream token; `client` is read by the grant handler (crates/iptv/src/streams.rs) but not declared.
            val extra = r.url.queryParameterNames - names - "t" - "client"
            assertTrue("$r: undeclared query $extra", extra.isEmpty())
        }
    }

    @Test fun `every builder is sampled`() {
        val builders = Requests::class.java.declaredMethods
            .filter { it.returnType == ApiRequest::class.java && Modifier.isPublic(it.modifiers) && '$' !in it.name }.map { it.name }.toSet()
        val body = ROOT.resolve(SOURCE).readText().substringAfter("fun samples()").substringBefore("companion object")
        assertTrue(builders.size > 25)
        assertEquals(emptyList<String>(), builders.filter { !body.contains("$it(") })
    }

    @Test fun `no other file writes a route`() {
        val stray = ROOT.resolve("clients/android").walk().onEnter { it.name != "build" }
            .filter { it.extension == "kt" && "/src/main/" in it.path && !it.path.endsWith(SOURCE.substringAfterLast('/')) }
            .flatMap { f -> f.readLines().filter { "\"/api/" in it && "PLAYBACK = " !in it }.map { "${f.name}: ${it.trim()}" } }.toList()
        assertEquals(emptyList<String>(), stray)
    }

    @Test fun `art comes through the server, and only real art names`() {
        assertEquals("/api/media/images/tmdb/abc.jpg?w=342", requests.poster("/abc.jpg", 342)!!.url.let { it.encodedPath + "?" + it.encodedQuery })
        assertEquals("/api/media/images/tmdb/abc.png", requests.poster("https://image.tmdb.org/t/p/w500/abc.png", 342)!!.url.encodedPath)
        listOf(null, "", "//evil.example/a.jpg", "https://evil.example/a.jpg", "/../a.jpg", "/a.svg").forEach { assertNull(it, requests.poster(it, 342)) }
    }

    private companion object { const val SOURCE = "clients/android/core/src/main/kotlin/exchange/emerald/core/Requests.kt" }
}

/** Where credentials go. */
class CredentialTest {
    private val server = MockWebServer()
    private val other = MockWebServer()
    @After fun stop() { server.shutdown(); other.shutdown() }
    private var signedOut = 0
    private fun api(token: String? = "secret") = Requests(server.url("/")).let { Api(it, token = { token }, onSignedOut = { signedOut++ }) }

    @Test fun `the bearer goes to session routes and nowhere else`(): Unit = runBlocking {
        val api = api()
        repeat(3) { server.enqueue(MockResponse().setBody("{}")) }
        api.text(api.requests.me()); api.text(api.requests.version())
        api.text(api.requests.heartbeat("/api/transcode/session/s/heartbeat?t=x")!!)
        assertEquals(listOf("Bearer secret", null, null), List(3) { server.takeRequest().getHeader("Authorization") })
    }

    @Test fun `a redirect is not followed`(): Unit = runBlocking {
        val api = api()
        server.enqueue(MockResponse().setResponseCode(302).setHeader("Location", other.url("/api/me")))
        val e = runCatching { api.text(api.requests.me()) }.exceptionOrNull() as ApiException
        assertEquals(302, e.status)
        assertEquals(0, other.requestCount)
    }

    @Test fun `another origin gets neither call nor token`(): Unit = runBlocking {
        val api = api()
        assertNull(api.requests.stop(other.url("/api/transcode/session/s/stop?t=x").toString()))
        assertNull(api.requests.stop("/api/admin/members"))
        assertNull(api.requests.media("//evil.example/api/media/stream/movie/1?t=x"))
        assertEquals("foreign_origin", (runCatching { api.text(ApiRequest("GET", "/x", other.url("/x"))) }.exceptionOrNull() as ApiException).code)
        // The image client carries the interceptor: same rule.
        val images = emeraldHttp(server.url("/")).newBuilder().addInterceptor(BearerForOrigin(server.url("/")) { "secret" }).build()
        server.enqueue(MockResponse()); other.enqueue(MockResponse())
        images.newCall(okhttp3.Request.Builder().url(server.url("/a")).build()).execute().close()
        assertEquals("Bearer secret", server.takeRequest().getHeader("Authorization"))
        // `other` is plain http on another port: cleartext to it is refused outright.
        assertTrue(runCatching { images.newCall(okhttp3.Request.Builder().url(other.url("/a")).build()).execute() }.isFailure)
        assertEquals(0, other.requestCount)
    }

    @Test fun `only the gateway's own 401 signs out`(): Unit = runBlocking {
        val api = api()
        server.enqueue(MockResponse().setResponseCode(401).setBody("""{"error":"upstream_said_no"}"""))
        runCatching { api.text(api.requests.movies()) }
        assertEquals(0, signedOut)
        server.enqueue(MockResponse().setResponseCode(401).setBody("""{"error":"unauthenticated"}"""))
        runCatching { api.text(api.requests.me()) }
        assertEquals(1, signedOut)
        runCatching { api(token = null).let { it.text(it.requests.me()) } }
        assertEquals("no token: not even sent", 2, server.requestCount)
    }

    @Test fun `a request never prints its token`() {
        val r = Requests(server.url("/")).media("/api/media/stream/movie/1?t=SECRET")!!
        assertFalse(r.toString().contains("SECRET"))
    }
}

/**
 * tests/vectors/api-*.json, the steps this client can make. The vector's status
 * and body are served by MockWebServer; the client has to send exactly the
 * vector's request, and to read the answer the way the vector means it.
 * GatewayTest runs the pairing flow against the real server.
 */
class VectorReplayTest {
    private val server = MockWebServer()
    @After fun stop() = server.shutdown()

    @Test fun `applicable steps`(): Unit = runBlocking {
        val requests = Requests(server.url("/"))
        val fake = FakeServer(1_770_000_000).apply { approved = true; role = "admin" }
        var replayed = 0
        val skipped = mutableListOf<String>()
        ROOT.resolve("tests/vectors").listFiles { f -> f.name.startsWith("api-") }!!.sorted().forEach { file ->
            val flows = WireJson.parseToJsonElement(file.readText()).jsonObject.getValue("flows").jsonArray
            flows.map { it.jsonObject }.forEach { flow ->
                val vars = mutableMapOf<String, String>()
                flow.getValue("steps").jsonArray.map { it.jsonObject }.forEach { step ->
                    val where = "${file.name}: ${step["method"]!!.jsonPrimitive.content} ${step["path"]!!.jsonPrimitive.content}"
                    val path = fill(step.getValue("path").jsonPrimitive.content, vars)
                    val body = step["body"]?.let { WireJson.parseToJsonElement(fill(it.toString(), vars)) }
                    val status = step.getValue("status").jsonPrimitive.int
                    val expected = step["body_contains"]?.let { WireJson.parseToJsonElement(fill(it.toString(), vars)) }
                    step["capture"]?.jsonObject?.keys?.forEach { vars[it] = "ABCDEFGH" }
                    val request = build(requests, step.getValue("method").jsonPrimitive.content, path, body?.jsonObject)
                    if (request == null) { skipped += "${step["method"]!!.jsonPrimitive.content} $path"; return@forEach }

                    // The fake's full answer with the vector's part laid over it.
                    val base = fake.answer(request.method, request.url.encodedPath.replace(Regex("episodes/\\d+$"), "episodes/11"), request.url.encodedQuery, "Bearer ${fake.token}", request.body.orEmpty())
                    fake.revoked = false
                    val full = if (status in 200..299 && base.type.contains("json") && base.answer.isNotEmpty())
                        overlay(WireJson.parseToJsonElement(base.answer.decodeToString()), expected) else expected
                    server.enqueue(MockResponse().setResponseCode(status).setHeader("Content-Type", "application/json").setBody(full?.toString().orEmpty()))
                    val anonymous = step.getValue("as").jsonPrimitive.content == "anonymous"
                    var signedOut = false
                    val api = Api(requests, token = { "tok" }, onSignedOut = { signedOut = true })
                    val result = runCatching { read(api, request) }

                    val sent = server.takeRequest()
                    // Paging the vector leaves to the default may be spelled out.
                    val (want, got) = requests.origin.resolve(path)!! to sent.requestUrl!!
                    assertEquals(where, want.encodedPath, got.encodedPath)
                    want.queryParameterNames.forEach { assertEquals(where, want.queryParameter(it), got.queryParameter(it)) }
                    if (body != null) contains(where, WireJson.parseToJsonElement(sent.body.readUtf8()), body)
                    if (status in 200..299) {
                        val value = result.getOrElse { throw AssertionError("$where: not readable (${it.cause}) from $full", it) }
                        if (value is LinkPolled) {
                            val end = LinkFlow.reduce(LinkState(LinkState.Phase.PENDING, "ABCDEFGH", expiresAtMs = 600_000), LinkEvent.Polled(Result.success(value), 0)).first.phase
                            val phase = when (value.status) { "pending" -> LinkState.Phase.PENDING; "denied" -> LinkState.Phase.DENIED; else -> LinkState.Phase.AUTHORIZED }
                            assertEquals(where, phase, end)
                        }
                    } else {
                        val e = result.exceptionOrNull() as? ApiException ?: throw AssertionError("$where: $status was not an error")
                        assertEquals(where, status, e.status)
                        expected?.jsonObject?.get("error")?.jsonPrimitive?.content?.let { assertEquals(where, it, e.code) }
                        assertEquals(where, status == 401 && e.code == "unauthenticated" && !anonymous || e.isSignedOut, signedOut)
                    }
                    replayed++
                }
            }
        }
        println("vectors: $replayed steps replayed, ${skipped.size} not this client's")
        assertTrue("only $replayed replayed", replayed >= 45)
    }

    /** The step as this client would send it, or null when it never does. */
    private fun build(r: Requests, method: String, path: String, body: JsonObject?): ApiRequest? {
        val url = r.origin.resolve(path)!!
        val seg = url.pathSegments
        val q = url::queryParameter
        fun long(i: Int) = seg.getOrNull(i)?.toLongOrNull()
        fun <T> parsed(s: kotlinx.serialization.KSerializer<T>): T? = runCatching { WireJson.decodeFromJsonElement(s, body!!) }.getOrNull()
        val built = when ("$method ${seg.drop(1).joinToString("/")}") {
            "GET version" -> r.version()
            "GET limits" -> r.limits()
            "POST auth/device/link/start" -> parsed(LinkStartBody.serializer())?.let(r::linkStart)
            "POST auth/device/link/poll" -> parsed(LinkPollBody.serializer())?.let(r::linkPoll)
            "GET me" -> r.me()
            "GET policy" -> r.policy()
            "GET devices/self" -> r.devices()
            "GET media/movies" -> r.movies(q("q"), q("limit")?.toInt() ?: Requests.PAGE)
            "GET media/shows" -> r.shows(q("q"))
            "GET media/episodes" -> r.searchEpisodes(q("q")!!)
            "GET media/watch" -> r.watch()
            "GET media/watch/next-up" -> r.nextUp()
            "POST media/watch" -> parsed(WatchUpsert.serializer())?.let(r::saveWatch)
            "GET iptv/categories" -> r.categories().takeIf { q("kind") == "live" }
            "GET iptv/epg/grid" -> r.guide("2026-01-01T00:00:00Z", "2026-01-01T03:00:00Z", null)
            "GET dvr/recordings" -> r.recordings()
            "POST dvr/recordings" -> parsed(RecordingInput.serializer())?.let(r::schedule)
            else -> when {
                method == "DELETE" && seg.size == 4 && seg[1] == "devices" -> r.revokeDevice(seg[3])
                method == "DELETE" && path.startsWith("/api/dvr/recordings/") -> r.removeRecording(seg[3])
                method == "DELETE" && path.startsWith("/api/iptv/sessions/") -> r.releaseLive(seg[3])
                path.endsWith("/grant") && path.startsWith("/api/dvr/") -> r.recordingGrant(seg[3])
                path.startsWith("/api/transcode/session/") && method == "POST" -> r.heartbeat(path) ?: r.stop(path)
                path.startsWith("/api/transcode/session/") -> r.media(path)
                path.startsWith("/api/media/playback/") -> TitleKind.entries.firstOrNull { it.wire == seg[3] }?.let { r.playback(it, long(4)!!, parsed(PlaybackRequest.serializer())!!) }
                method != "GET" || long(3) == null && long(4) == null -> null
                path.startsWith("/api/media/movies/") -> r.movie(long(3)!!)
                path.startsWith("/api/media/episodes/") -> r.episode(long(3)!!)
                path.startsWith("/api/media/shows/") -> if (seg.size == 5) r.showEpisodes(long(3)!!) else r.show(long(3)!!)
                path.startsWith("/api/media/subtitles/") && seg.size == 5 -> TitleKind.entries.firstOrNull { it.wire == seg[3] }?.let { r.sidecars(it, long(4)!!) }
                else -> null
            }
        } ?: return null
        // The vectors name the caller in ?sub= because they talk to the sidecar directly; the gateway adds it.
        return if (q("sub") != null) built.copy(url = url) else built
    }

    private suspend fun read(api: Api, r: ApiRequest): Any? = when (r.template) {
        "/api/version" -> api.call<ServerVersion>(r)
        "/api/limits" -> api.call<Limits>(r)
        "/api/auth/device/link/start" -> api.call<LinkStarted>(r)
        "/api/auth/device/link/poll" -> api.call<LinkPolled>(r)
        "/api/me" -> api.call<Me>(r)
        "/api/policy" -> api.call<Policy>(r)
        "/api/devices/self" -> api.call<DeviceList>(r)
        "/api/media/movies", "/api/media/shows" -> api.call<LibraryPage>(r)
        "/api/media/movies/{id}", "/api/media/shows/{id}" -> api.call<LibraryRow>(r)
        "/api/media/episodes/{id}" -> api.call<Episode>(r)
        "/api/media/shows/{id}/episodes", "/api/media/episodes" -> api.call<EpisodeList>(r)
        "/api/media/watch/next-up" -> api.call<WatchList>(r)
        "/api/media/watch" -> if (r.method == "GET") api.call<WatchList>(r) else api.call<Ok>(r)
        "/api/media/subtitles/{kind}/{id}" -> api.call<SidecarList>(r)
        "/api/media/playback/{kind}/{id}" -> api.call<PlaybackGrant>(r)
        "/api/iptv/epg/grid" -> api.call<List<Channel>>(r)
        "/api/iptv/categories" -> api.call<List<IptvCategory>>(r)
        "/api/dvr/recordings" -> if (r.method == "GET") api.call<RecordingList>(r) else api.call<RecordingOne>(r)
        else -> api.text(r)
    }

    private fun fill(s: String, vars: Map<String, String>) = Regex("\\{\\{(\\w+)}}").replace(s) { vars[it.groupValues[1]] ?: it.value }

    private fun overlay(base: JsonElement, top: JsonElement?): JsonElement = when {
        top == null -> base
        base is JsonObject && top is JsonObject -> JsonObject(base + top.mapValues { (k, v) -> overlay(base[k] ?: return@mapValues v, v) })
        base is JsonArray && top is JsonArray -> JsonArray(top.mapIndexed { i, v -> overlay(base.getOrNull(i) ?: base.firstOrNull() ?: v, v) })
        else -> top
    }

    private fun contains(where: String, got: JsonElement, want: JsonElement) {
        when (want) {
            is JsonObject -> want.forEach { (k, v) -> contains("$where .$k", (got as JsonObject)[k] ?: JsonPrimitive("(absent)"), v) }
            is JsonPrimitive -> assertEquals(where, want.contentOrNull, got.jsonPrimitive.contentOrNull)
            else -> assertEquals(where, want, got)
        }
    }
}

/**
 * Everything the app does, once, over HTTP against the fake server; what went
 * over the wire is written for contract/tools/conformance.ts `client` mode,
 * which holds both sides against the contract (see ../../check.sh).
 */
class ConformanceRecordingTest {
    @Test fun `record a whole evening`(): Unit = runBlocking {
        val fake = FakeServer().apply { role = "admin" }
        val server = MockWebServer().apply { dispatcher = fake.dispatcher }
        try {
            Evening(server.url("/")) { fake.approved = true }.run()
            // The answers a member runs into.
            val r = Requests(server.url("/"))
            val api = Api(r, token = { fake.token })
            runCatching { api.text(r.movie(999)) }
            runCatching { api.text(r.playback(TitleKind.MOVIE, 999, PlaybackRequest())) }
            fake.sessionAlive = false
            runCatching { api.text(r.heartbeat("/api/transcode/session/gone/heartbeat?t=stream")!!) }
            fake.denyReason = "expired"
            api.call<LinkPolled>(r.linkPoll(LinkPollBody("ABCDEFGH", "d")))
            assertTrue("revoked at the end", fake.revoked)
            assertEquals(401, (runCatching { api.text(r.me()) }.exceptionOrNull() as ApiException).status)
        } finally {
            server.shutdown()
        }
        val out = File(System.getProperty("conformance.recording"))
        fake.writeRecording(out)
        val issued = fake.hits.map { h -> h.method to h.path }
        val missing = Requests(server.url("/")).samples().filter { s -> issued.none { it.first == s.method && Requests.matches(s.template, it.second) } }
        assertEquals("every request the client can make was recorded", emptyList<ApiRequest>(), missing)
        println("conformance: ${fake.hits.size} exchanges -> $out")
    }
}

/** Pair, browse, play, tune, record, sign out: through the client's own code. */
class Evening(
    private val origin: okhttp3.HttpUrl,
    private val http: okhttp3.OkHttpClient = emeraldHttp(origin),
    /** Against a real gateway stream tokens are real: no made-up ones. */
    private val real: Boolean = false,
    private val approve: suspend (String) -> Unit,
) {
    var token: String? = null

    suspend fun pair(): Member? {
        val api = Api(Requests(origin), http)
        api.call<ServerVersion>(api.requests.version())
        val (starting, _) = LinkFlow.reduce(LinkState(), LinkEvent.Begin)
        val started = runCatching { api.call<LinkStarted>(api.requests.linkStart(LinkStartBody("phone-1", "Test phone", "android"))) }
        var state = LinkFlow.reduce(starting, LinkEvent.Started(started, 0)).first
        repeat(2) { i ->
            if (i == 1) approve(state.code)
            val polled = runCatching { api.call<LinkPolled>(api.requests.linkPoll(LinkPollBody(state.code, "phone-1"))) }
            val (next, effect) = LinkFlow.reduce(state, LinkEvent.Polled(polled, 1000))
            state = next
            if (effect is LinkEffect.Store) { token = effect.token; return effect.user }
        }
        return null
    }

    suspend fun run() {
        check(pair() != null)
        val r = Requests(origin)
        val api = Api(r, http, token = { token })
        api.call<Me>(r.me()); api.call<Policy>(r.policy()); api.call<Limits>(r.limits())
        val movies = api.all { r.movies(offset = it) }
        val shows = api.all { r.shows(offset = it) }
        api.call<WatchList>(r.watch()); api.call<WatchList>(r.nextUp())
        // 502 or 503 on a server without Radarr or a TMDB key: the shelf is just left out.
        for (tv in listOf(true, false)) try { api.call<Suggestions>(r.suggestions(tv)) } catch (e: ApiException) { if (e.status !in 502..503) throw e }
        // No art on the stub upstream: a 404 there is an answer, not a failure.
        runCatching { api.text(r.poster("/abc.jpg", 342)!!) }
        api.call<LibraryRow>(r.movie(movies[0].id))
        api.call<LibraryRow>(r.show(shows[0].id))
        val episodes = api.call<EpisodeList>(r.showEpisodes(shows[0].id)).items
        api.call<Episode>(r.episode(episodes[0].id))
        api.call<EpisodeList>(r.searchEpisodes("wave"))
        api.call<LibraryPage>(r.movies("harbour"))
        for ((kind, id) in listOf(TitleKind.MOVIE to movies[0].id, TitleKind.EPISODE to episodes[0].id)) {
            val g = api.call<PlaybackGrant>(r.playback(kind, id, Capabilities.declare(emptyList(), DisplayHdr(), startSecs = 60)))
            api.text(r.media(g.url)!!)
            g.heartbeatUrl?.let { api.text(r.heartbeat(it)!!) }
            g.subtitle?.let { api.text(r.sessionSubtitle(it.url)!!) }
            api.call<SidecarList>(r.sidecars(kind, id)).items.forEach { api.text(r.sidecarFile(it.url)!!) }
            api.text(r.saveWatch(Playback.watchBody(kind, id, Playback.Progress(90.0, g.durationSecs))))
            g.stopUrl?.let { api.text(r.stop(it)!!) }
        }
        if (!real) api.text(r.media("/api/media/stream/movie/1?t=stream")!!)
        val categories = api.call<List<IptvCategory>>(r.categories())
        val w = Epg.window(java.time.Instant.now().epochSecond)
        val channels = api.call<List<Channel>>(r.guide(w.fromIso, w.toIso, categories[0].categoryId))
        val live = api.call<StreamGrant>(r.liveGrant(channels[0].streamId))
        if (!real) api.text(r.media(live.url)!!)
        api.text(r.releaseLive(live.sessionId!!))
        val input = Epg.recordingInput(channels[0], channels[0].programmes[0])
        api.call<RecordingOne>(r.schedule(input))
        val rec = api.call<RecordingList>(r.recordings()).recordings.first { it.isPlayable }
        val recorded = api.call<StreamGrant>(r.recordingGrant(rec.id))
        if (!real) api.text(r.media(recorded.url)!!)
        api.text(r.removeRecording(rec.id))
        check(api.revokeSelf())
    }
}
