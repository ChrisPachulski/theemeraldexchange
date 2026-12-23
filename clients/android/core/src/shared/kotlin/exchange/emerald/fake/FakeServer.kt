package exchange.emerald.fake

import java.io.File
import java.time.Instant
import okhttp3.Interceptor
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.Protocol
import okhttp3.Response
import okhttp3.ResponseBody.Companion.toResponseBody
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.RecordedRequest
import okio.Buffer
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

/**
 * An Emerald server for tests: the routes this app calls, with invented titles.
 * Its answers are held against contract/openapi.json by the conformance run, so
 * a fixture that drifts from the server fails there. Used three ways: behind
 * MockWebServer ([dispatcher]), without sockets on virtual time ([interceptor]),
 * and by the app's Robolectric journeys. Shared by both modules' tests.
 */
class FakeServer(private val nowSecs: Long = Instant.now().epochSecond) {
    data class Hit(val method: String, val path: String, val query: String?, val auth: String?, val body: String?, val status: Int, val type: String, val answer: ByteArray)

    val hits = java.util.Collections.synchronizedList(mutableListOf<Hit>())
    val token = "device-token-for-tests"

    // Knobs.
    @Volatile var approved = false
    @Volatile var denyReason: String? = null
    @Volatile var revoked = false
    @Volatile var role = "user"
    @Volatile var dvr = true
    @Volatile var policy = """{"maxContentRating":null,"allowedSections":null,"kid":false}"""
    @Volatile var progressive = false
    @Volatile var sessionAlive = true
    @Volatile var subtitleReady = true
    /** Next answers, by "METHOD path": status and body. Used up one by one. */
    val scripted = java.util.concurrent.ConcurrentHashMap<String, ArrayDeque<Pair<Int, String>>>()

    /** A directory with a real HLS stream (index.m3u8), served as every session. */
    var hlsDir: File? = null

    private val saved = java.util.concurrent.ConcurrentHashMap<String, JsonObject>()
    private val recordings = java.util.Collections.synchronizedList(mutableListOf<String>())
    private var sessions = 0

    init {
        save("""{"media_kind":"movie","media_id":1,"position_secs":1200,"duration_secs":5400,"completed":false}""")
        save("""{"media_kind":"episode","media_id":11,"position_secs":2400,"duration_secs":2400,"completed":true}""")
        save("""{"media_kind":"episode","media_id":21,"position_secs":300,"duration_secs":1500,"completed":false}""")
    }

    fun script(call: String, status: Int, body: String = "{}") {
        scripted.getOrPut(call) { ArrayDeque() }.add(status to body)
    }

    fun paths(method: String? = null) = synchronized(hits) { hits.filter { method == null || it.method == method }.map { it.path } }
    fun bodies(path: String) = synchronized(hits) { hits.filter { it.path == path }.mapNotNull { it.body } }

    /** One JSON object per call, as contract/tools/conformance.ts reads them. */
    fun writeRecording(file: File) {
        file.absoluteFile.parentFile!!.mkdirs()
        file.writeText(synchronized(hits) { hits.toList() }.joinToString("") { h ->
            buildJsonObject {
                put("method", JsonPrimitive(h.method))
                put("path", JsonPrimitive(h.path + (h.query?.let { "?$it" } ?: "")))
                put("status", JsonPrimitive(h.status))
                put("contentType", JsonPrimitive(h.type))
                h.body?.let { put("requestBody", Json.parseToJsonElement(it)) }
                if (h.type.contains("json") && h.answer.isNotEmpty()) put("responseBody", Json.parseToJsonElement(h.answer.decodeToString()))
            }.toString() + "\n"
        })
    }

    // ---- the two transports ----

    val dispatcher = object : Dispatcher() {
        override fun dispatch(request: RecordedRequest): MockResponse {
            val url = request.requestUrl!!
            val h = answer(request.method!!, url.encodedPath, url.encodedQuery, request.getHeader("Authorization"), request.body.readUtf8())
            return MockResponse().setResponseCode(h.status).setHeader("Content-Type", h.type).setBody(Buffer().write(h.answer))
        }
    }

    val interceptor = Interceptor { chain ->
        val r = chain.request()
        val body = r.body?.let { b -> Buffer().also(b::writeTo).readUtf8() }.orEmpty()
        val h = answer(r.method, r.url.encodedPath, r.url.encodedQuery, r.header("Authorization"), body)
        Response.Builder().request(r).protocol(Protocol.HTTP_1_1).code(h.status).message("")
            .header("Content-Type", h.type).body(h.answer.toResponseBody(h.type.toMediaType())).build()
    }

    private class Reply(val status: Int, val type: String, val bytes: ByteArray) {
        constructor(status: Int, json: String) : this(status, "application/json", json.toByteArray())
    }

    fun answer(method: String, path: String, query: String?, auth: String?, body: String): Hit {
        val reply = scripted["$method $path"]?.let { synchronized(it) { it.removeFirstOrNull() } }?.let { Reply(it.first, it.second) }
            ?: runCatching { route(method, path, query.orEmpty(), auth, body) }.getOrElse { Reply(500, """{"error":"fake: $it"}""") }
        return Hit(method, path, query, auth, body.ifEmpty { null }, reply.status, reply.type, reply.bytes).also { hits += it }
    }

    // ---- routes ----

    private fun route(method: String, path: String, query: String, auth: String?, body: String): Reply {
        val p = path.removePrefix("/api/").split('/')
        val q = query.split('&').filter { '=' in it }.associate { it.substringBefore('=') to java.net.URLDecoder.decode(it.substringAfter('='), "UTF-8") }
        val json = body.ifEmpty { null }?.let { Json.parseToJsonElement(it).jsonObject }
        when {
            path == "/api/version" -> return Reply(200, """{"server_id":"srv-test","release":"0.9.0","auth_modes":[],"accepting_device_pairs":true,"schemas":{"exchange":{"present":true},"media":{"present":true}}}""")
            path == "/api/limits" -> return Reply(200, """{"minFreeGb":100,"maxMovieGb":10,"maxTvGbPerEpisode":4,"useLocalRecommender":false,"defaultProfileName":"HD","defaultSonarrRootFolderPath":null,"defaultRadarrRootFolderPath":null,"iptvEnabled":true,"mediaEnabled":true,"dvrEnabled":$dvr,"sonarrEnabled":true,"radarrEnabled":true,"sabEnabled":true,"musicEnabled":false,"youtubeEnabled":false,"themeMusicEnabled":false,"accountDeletionEnabled":true}""")
            path == "/api/auth/device/link/start" -> return if (json?.get("device_name") == null) Reply(400, """{"error":"missing_device_fields"}""")
                else Reply(200, """{"code":"ABCDEFGH","verify_url":"https://emerald.example/#/link/ABCDEFGH","expires_in":600,"interval":2}""")
            path == "/api/auth/device/link/poll" -> return when {
                denyReason != null -> Reply(200, """{"status":"denied","reason":"$denyReason"}""")
                approved -> Reply(200, """{"status":"authorized","token":"$token","server_id":"srv-test","user":{"sub":"local:test","username":"Sam","role":"$role"}}""")
                else -> Reply(200, """{"status":"pending"}""")
            }
        }
        // Stream-token routes: the token is in the URL and no bearer may come along.
        val streaming = path.startsWith("/api/transcode/") || path.startsWith("/api/media/stream/") ||
            path.startsWith("/api/iptv/stream/live/") && method == "GET" || path.endsWith("/play")
        if (streaming) return if (q["t"] != "stream" || auth != null) Reply(401, """{"error":"unauthenticated"}""") else stream(method, p)
        if (revoked || auth != "Bearer $token") return Reply(401, """{"error":"unauthenticated"}""")
        return when {
            path == "/api/me" -> Reply(200, """{"user":{"sub":"local:test","username":"Sam","role":"$role","auth_mode":"local"}}""")
            path == "/api/policy" -> Reply(200, policy)
            path == "/api/devices/self" -> Reply(200, """{"devices":[${device("other", false)},${device("this-phone", true)}]}""")
            method == "DELETE" && path.startsWith("/api/devices/self/") -> { revoked = true; Reply(200, """{"ok":true,"revoked":"${p[2]}"}""") }
            p[0] == "media" -> media(method, p.drop(1), q, json)
            p[0] == "suggestions" -> Reply(200, """{"source":"tmdb","items":[{"id":900${if (p[1] == "tv") 2 else 1},"title":"Undertow","overview":"A lighthouse keeper hears the tide answer back.","posterPath":null},{"id":${if (p[1] == "tv") 502 else 502},"title":"x"}]}""")
            p[0] == "iptv" -> iptv(method, p.drop(1), q)
            p[0] == "dvr" -> recorder(method, p.drop(2), json)
            else -> Reply(404, """{"error":"not_found"}""")
        }
    }

    private fun device(jti: String, current: Boolean) =
        """{"jti":"$jti","device_id":"d-$jti","device_name":"$jti","platform":"android","server_id":"srv-test","issued_at":"2026-01-01T00:00:00Z","expires_at":"2027-01-01T00:00:00Z","revoked":false,"is_current":$current}"""

    private fun stream(method: String, p: List<String>): Reply {
        if (p[0] == "transcode") {
            if (!sessionAlive) return Reply(404, """{"error":"no such session"}""")
            if (method == "POST") return Reply(200, """{"ok":true}""")
            if (p.last() == "subtitles.vtt") return if (subtitleReady) Reply(200, "text/vtt", VTT.toByteArray()) else Reply(404, """{"error":"no such session or segment"}""")
        }
        val name = if (p.last() == "seg") "index.m3u8" else p.last()
        val file = hlsDir?.resolve(name)
        if (file != null && file.isFile) return Reply(200, if (name.endsWith("m3u8")) HLS else "video/mp2t", file.readBytes())
        if (hlsDir != null) return Reply(404, """{"error":"segment not available"}""")
        return if (name.endsWith(".m3u8")) Reply(200, HLS, "#EXTM3U\n#EXT-X-TARGETDURATION:2\n".toByteArray()) else Reply(200, "video/mp4", ByteArray(8))
    }

    private fun media(method: String, p: List<String>, q: Map<String, String>, json: JsonObject?): Reply {
        val id = p.getOrNull(1)?.toLongOrNull()
        fun rows(all: List<Pair<Long, String>>): Reply {
            val hit = all.filter { q["q"].isNullOrEmpty() || it.second.contains("\"title\":\"[^\"]*${Regex.escape(q["q"]!!)}".toRegex(RegexOption.IGNORE_CASE)) }
            val page = hit.drop(q["offset"]?.toInt() ?: 0).take(q["limit"]?.toInt() ?: 50)
            return Reply(200, """{"items":[${page.joinToString(",") { it.second }}],"total":${hit.size}}""")
        }
        fun one(all: List<Pair<Long, String>>) = all.firstOrNull { it.first == id }?.let { Reply(200, it.second) } ?: Reply(404, """{"error":"not_found"}""")
        return when {
            p[0] == "movies" -> if (id == null) rows(MOVIES) else one(MOVIES)
            p[0] == "shows" && p.size == 3 -> Reply(200, """{"items":[${EPISODES.filter { it.show == id }.joinToString(",") { it.json(true) }}]}""")
            p[0] == "shows" -> if (id == null) rows(SHOWS) else one(SHOWS)
            p[0] == "episodes" -> EPISODES.map { it.id to it.json(false) }.let { if (id == null) rows(it) else one(it) }
            p[0] == "watch" && method == "POST" -> { save(json.toString()); Reply(200, """{"ok":true,"watched_at":"2026-12-01T20:00:00Z"}""") }
            p[0] == "watch" && p.size == 1 -> Reply(200, """{"items":[${saved.values.joinToString(",")}]}""")
            p[0] == "watch" -> Reply(200, """{"items":[${watchRow("episode", 12, 0, 2400, false)}]}""")
            p[0] == "playback" -> grant(p[1], p[2].toLong())
            p[0] == "images" -> Reply(200, "image/png", PNG)
            p[0] == "subtitles" && p.size == 3 -> Reply(200, """{"items":[{"language":"es","source":"opensubtitles","url":"/api/media/subtitles/${p[1]}/${p[2]}/file?language=es&source=opensubtitles"}],"can_download":false}""")
            p[0] == "subtitles" -> Reply(200, "text/vtt", VTT.replace("The tide", "La marea").toByteArray())
            else -> Reply(404, """{"error":"not_found"}""")
        }
    }

    private fun grant(kind: String, id: Long): Reply {
        if (id > 400) return Reply(404, """{"error":"not_found"}""")
        val secs = if (kind == "movie") 5400 else 2400
        if (progressive) return Reply(200, """{"delivery":"progressive","url":"/api/media/stream/$kind/$id?t=stream","durationSecs":$secs}""")
        val s = "/api/transcode/session/s${synchronized(this) { ++sessions }}"
        sessionAlive = true
        return Reply(200, """{"delivery":"hls","url":"$s/index.m3u8?t=stream","heartbeatUrl":"$s/heartbeat?t=stream","stopUrl":"$s/stop?t=stream","sessionId":"s$sessions","durationSecs":$secs,"subtitle":{"url":"$s/subtitles.vtt?t=stream","language":"en","forced":false},"trickplayUrl":null}""")
    }

    private fun iptv(method: String, p: List<String>, q: Map<String, String>): Reply = when {
        p[0] == "categories" -> Reply(200, """[{"category_id":1,"name":"News","parent_id":0},{"category_id":2,"name":"Sport","parent_id":0}]""")
        p[0] == "epg" -> {
            val from = Instant.parse(q.getValue("from")).epochSecond
            val hit = CHANNELS.filter { (q["categoryId"] == null || it.category == q["categoryId"]!!.toInt()) && (q["q"] == null || it.name.contains(q["q"]!!, true)) }
            Reply(200, hit.joinToString(",", "[", "]") { it.json(from) })
        }
        p[0] == "stream" && method == "POST" -> Reply(200, """{"url":"/api/iptv/stream/live/${p[2]}/remux/index.m3u8?t=stream","delivery":"hls","sessionId":"live:${p[2]}:local:test:x"}""")
        p[0] == "sessions" -> Reply(200, """{"ok":true,"released":"${p[1]}"}""")
        else -> Reply(404, """{"error":"not_found"}""")
    }

    private fun recorder(method: String, p: List<String>, json: JsonObject?): Reply = when {
        !dvr -> Reply(404, """{"error":"not_found"}""")
        method == "POST" && p.isEmpty() -> if (role != "admin") Reply(403, """{"error":"forbidden","reason":"admin_only"}""") else {
            val row = JsonObject(json!! + mapOf("id" to JsonPrimitive("rec-new"), "status" to JsonPrimitive("scheduled"), "created_at" to JsonPrimitive("2026-12-01T00:00:00Z"), "updated_at" to JsonPrimitive("2026-12-01T00:00:00Z")))
            recordings += row.toString()
            Reply(201, """{"recording":$row}""")
        }
        method == "POST" -> Reply(200, """{"url":"/api/dvr/recordings/${p[0]}/play?t=stream","delivery":"progressive","mime":"video/mp2t"}""")
        method == "DELETE" -> if (role != "admin") Reply(403, """{"error":"forbidden","reason":"admin_only"}""") else Reply(200, """{"status":"cancelled"}""")
        else -> Reply(200, """{"recordings":[${(listOf(RECORDING) + recordings).joinToString(",")}]}""")
    }

    private fun save(body: String) {
        val b = Json.parseToJsonElement(body).jsonObject
        fun n(k: String) = b[k]?.takeIf { it !is JsonNull }?.jsonPrimitive?.contentOrNull
        val kind = n("media_kind")!!
        val id = n("media_id")!!.toLong()
        saved["$kind:$id"] = Json.parseToJsonElement(watchRow(kind, id, n("position_secs")!!.toLong(), n("duration_secs")?.toLong(), n("completed") == "true")).jsonObject
    }

    private fun watchRow(kind: String, id: Long, pos: Long, dur: Long?, done: Boolean): String {
        val e = EPISODES.firstOrNull { it.id == id }.takeIf { kind == "episode" }
        val title = e?.title ?: MOVIES.firstOrNull { it.first == id }?.let { Json.parseToJsonElement(it.second).jsonObject["title"]!!.jsonPrimitive.content }
        val show = e?.let { ""","show_id":${it.show},"show_title":"${SHOW_NAMES[it.show]}","season":${it.season},"episode":${it.number}""" }.orEmpty()
        return """{"sub":"local:test","media_kind":"$kind","media_id":$id,"position_secs":$pos,"duration_secs":$dur,"watched_at":"2026-12-0${id % 9 + 1}T20:00:00Z","completed":${if (done) 1 else 0},"title":"$title"$show}"""
    }

    private data class Ep(val id: Long, val show: Long, val season: Int, val number: Int, val title: String) {
        fun json(detail: Boolean) = """{"id":$id,"show_id":$show,"season":$season,"episode":$number,"title":"$title","air_date":"2025-03-0$number","file_id":$id""" +
            (if (detail) ""","file_info":{"duration_secs":2400,"video_height":1080,"video_codec":"h264","hdr_format":null,"audio":[{"language":"en","codec":"aac","channels":2},{"language":"es","codec":"aac","channels":2}],"subtitles":[{"language":"en","codec":"subrip","forced":false}]}""" else "") + "}"
    }

    private inner class Ch(val id: Int, val name: String, val category: Int, val shows: List<Pair<String, Int>>) {
        fun json(from: Long): String {
            var t = from
            val programmes = shows.joinToString(",") { (title, mins) ->
                val a = Instant.ofEpochSecond(t)
                t += mins * 60L
                """{"channel_id":"c$id","start_utc":"$a","stop_utc":"${Instant.ofEpochSecond(t)}","title":"$title","description":"About $title."}"""
            }
            return """{"stream_id":$id,"num":$id,"name":"$name","stream_icon":null,"epg_channel_id":"c$id","tv_archive":0,"tv_archive_duration":null,"programmes":[$programmes]}"""
        }
    }

    private val CHANNELS = listOf(
        Ch(101, "Harbour News", 1, listOf("Morning Tide" to 60, "The Long Bulletin" to 90, "Weather at Sea" to 30)),
        Ch(102, "Reef Sport", 2, listOf("Rowing Finals" to 120, "Sailing Tonight" to 60)),
        Ch(103, "Deep Docs", 1, listOf("Life of the Kraken" to 45, "Glass Eels" to 45, "Cold Water" to 90)),
    )

    private val RECORDING = """{"id":"rec-1","channel_stream_id":103,"channel_name":"Deep Docs","title":"Glass Eels","start_utc":"2026-12-01T19:00:00Z","stop_utc":"2026-12-01T20:00:00Z","status":"completed","file_path":"rec-1.ts","created_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-01T20:00:00Z"}"""

    companion object {
        /** One transparent pixel. */
        private val PNG = java.util.Base64.getDecoder().decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
        private const val HLS = "application/vnd.apple.mpegurl"
        const val VTT = "WEBVTT\n\n00:00:01.000 --> 00:00:04.000\nThe tide is early.\n\n00:20:01.000 --> 00:20:30.000\nThe tide is late, <i>again</i>.\n"
        private val SHOW_NAMES = mapOf(1L to "Salt and Signal", 2L to "The Lamplighters")

        private fun row(id: Long, title: String, year: Int, rating: String?, tmdb: Long, overview: String, show: Boolean) = id to
            """{"id":$id,"title":"$title","year":$year,"tmdb_id":$tmdb,"imdb_id":null,"overview":"$overview","poster_path":null,"poster_blurhash":null,"content_rating":${rating?.let { "\"$it\"" }},"added_at":"2026-11-${10 + id}T10:00:00Z",""" +
            (if (show) "\"tvdb_id\":null" else "\"file_id\":$id") + "}"

        val MOVIES = listOf(
            row(1, "The Quiet Harbour", 2021, "PG", 501, "A ferry pilot retires a day too early.", false),
            row(2, "Low Water", 2019, "R", 502, "Two brothers dredge up more than silt.", false),
            row(3, "Paper Lanterns", 2023, "G", 503, "A small town learns to float its worries away.", false),
        )
        val SHOWS = listOf(
            row(1, "Salt and Signal", 2024, "TV-14", 601, "Radio operators on a coast nobody visits.", true),
            row(2, "The Lamplighters", 2022, "TV-G", 502, "Keeping a city lit, one street at a time.", true),
        )
        private val EPISODES = listOf(
            Ep(11, 1, 1, 1, "Dead Air"), Ep(12, 1, 1, 2, "Carrier Wave"), Ep(13, 1, 2, 1, "Static"), Ep(19, 1, 0, 1, "Making of"),
            Ep(21, 2, 1, 1, "First Street"),
        )
    }
}

/** Convenience for assertions on recorded JSON bodies. */
fun json(s: String): JsonObject = Json.parseToJsonElement(s).jsonObject
fun JsonObject.str(k: String): String? = (get(k) as JsonElement?)?.let { (it as? JsonPrimitive)?.contentOrNull }
