package exchange.emerald.core

import exchange.emerald.fake.FakeServer
import java.io.File
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import okio.Buffer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test

/**
 * The same evening against the REAL gateway binary: real pairing, tokens,
 * policy, revocation, proxying and playback grants. Only what sits behind the
 * gateway (media-core, transcoder, IPTV) is a stand-in, served from here.
 * Skipped unless gateway-check.ts started a gateway.
 */
class GatewayTest {
    private val url = System.getProperty("gateway.url").orEmpty()

    @Test fun `pair, browse, play, record, revoke`(): Unit = runBlocking {
        assumeTrue("no gateway: run clients/android/check.sh gateway", url.isNotEmpty())
        val upstream = Upstreams().apply { start(System.getProperty("gateway.upstream").toInt()) }
        try {
            val origin = url.toHttpUrl()
            val lines = java.util.Collections.synchronizedList(mutableListOf<String>())
            val http = emeraldHttp(origin).newBuilder().addInterceptor { chain ->
                val r = chain.request()
                val res = chain.proceed(r)
                val type = res.header("Content-Type").orEmpty()
                val sent = r.body?.takeIf { it.contentLength() > 0 }?.let { b -> Buffer().also(b::writeTo).readUtf8() }
                lines += buildJsonObject {
                    put("method", JsonPrimitive(r.method)); put("path", JsonPrimitive(r.url.encodedPath + (r.url.encodedQuery?.let { "?" + it.replace(Regex("t=[^&]+"), "t=x") } ?: "")))
                    put("status", JsonPrimitive(res.code)); put("contentType", JsonPrimitive(type))
                    sent?.let { put("requestBody", WireJson.parseToJsonElement(it)) }
                    if ("json" in type) put("responseBody", WireJson.parseToJsonElement(res.peekBody(4_000_000).string()))
                }.toString()
                res
            }.build()
            val evening = Evening(origin, http, real = true) { code -> claim(code) }
            evening.run()

            // The token the server just revoked is worth nothing.
            var signedOut = false
            val after = Api(Requests(origin), http, { evening.token }, { signedOut = true })
            assertEquals(401, (runCatching { after.text(after.requests.me()) }.exceptionOrNull() as ApiException).status)
            assertTrue(signedOut)
            // A code nobody issued, and one that is spent.
            val denied = after.call<LinkPolled>(after.requests.linkPoll(LinkPollBody("ABCDEFGH", "phone-1")))
            assertEquals("denied", denied.status)

            val capsSeen = upstream.queries.first { "video_codecs" in it }
            assertTrue("the declared capabilities reached media-core: $capsSeen", "alt_audio=true" in capsSeen && "start_secs=60" in capsSeen)
            assertTrue("the gateway never passes the device token on", upstream.auths.none { it.orEmpty().contains(evening.token!!) })
            File(System.getProperty("conformance.recording")).resolveSibling("android-phone-gateway.jsonl").apply { parentFile.mkdirs() }.writeText(lines.joinToString("\n", postfix = "\n"))
            println("gateway: ${lines.size} exchanges")
        } finally {
            upstream.stop()
        }
    }

    /** What a signed-in member's browser does with the code on the phone. */
    private fun claim(code: String) {
        val body = """{"code":"${LinkState(code = code).displayCode}","typed":true,"allow_admin":true}""".toRequestBody("application/json".toMediaType())
        val r = Request.Builder().url("$url/api/auth/device/link/claim").header("Cookie", System.getProperty("gateway.cookie")).header("Origin", url).post(body).build()
        OkHttpClient().newCall(r).execute().use { assertEquals(it.body!!.string(), 200, it.code) }
    }

    private class Upstreams {
        private val fake = FakeServer().apply { role = "admin" }
        private val server = MockWebServer()
        val queries = java.util.Collections.synchronizedList(mutableListOf<String>())
        val auths = java.util.Collections.synchronizedList(mutableListOf<String?>())

        fun start(port: Int) {
            server.dispatcher = object : Dispatcher() {
                override fun dispatch(request: RecordedRequest): MockResponse {
                    val u = request.requestUrl!!
                    val path = u.encodedPath
                    auths += request.getHeader("Authorization")
                    u.query?.let(queries::add)
                    fun json(s: String) = MockResponse().setHeader("Content-Type", "application/json").setBody(s)
                    return when {
                        path.startsWith("/api/media/play/") -> json("""{"directPlay":false,"file":{"duration_secs":5400}}""")
                        path.startsWith("/api/media/stream/") -> json(
                            """{"sessionId":"s1","manifestUrl":"/api/transcode/session/s1/index.m3u8","heartbeatUrl":"/api/transcode/session/s1/heartbeat","masterUrl":null,"subtitle":{"url":"/api/transcode/session/s1/subtitles.vtt","language":"en","forced":false}}""",
                        )
                        path.endsWith("/index.m3u8") -> MockResponse().setHeader("Content-Type", "application/vnd.apple.mpegurl").setBody("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg_00000.ts\n")
                        path.endsWith("/iframe.m3u8") -> MockResponse().setResponseCode(404)
                        else -> {
                            // The gateway speaks for the member here; the fake's own bearer check is not what is tested.
                            val streaming = path.startsWith("/api/transcode/")
                            val h = fake.answer(request.method!!, path, if (streaming) "t=stream" else u.encodedQuery, if (streaming) null else "Bearer ${fake.token}", request.body.readUtf8())
                            MockResponse().setResponseCode(h.status).setHeader("Content-Type", h.type).setBody(Buffer().write(h.answer))
                        }
                    }
                }
            }
            server.start(port)
        }

        fun stop() = server.shutdown()
    }
}
