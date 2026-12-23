package exchange.emerald.phone

import android.os.Looper
import exchange.emerald.core.Api
import exchange.emerald.core.Channel
import exchange.emerald.core.PlayState
import exchange.emerald.core.Playable
import exchange.emerald.core.PlaybackController
import exchange.emerald.core.PlaybackRequest
import exchange.emerald.core.Requests
import exchange.emerald.core.TitleKind
import exchange.emerald.fake.FakeServer
import java.io.File
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import okhttp3.mockwebserver.MockWebServer
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

/**
 * The real ExoPlayer behind the real controller, fed the repository's H.264/AAC
 * HLS fixture over HTTP, with its playlist cut to look like a transcode session
 * that is still being produced. The JVM has no decoders, so this proves
 * loading, timeline and offsets, not picture or sound.
 */
@RunWith(RobolectricTestRunner::class)
@Config(application = android.app.Application::class, sdk = [34])
class ExoPortTest {
    private val fixture = File(System.getProperty("repo.root")).resolve("tests/fixtures/hls")
    private val dir = File(RuntimeEnvironment.getApplication().cacheDir, "hls").apply { mkdirs() }
    private val fake = FakeServer().apply { hlsDir = dir }
    private val server = MockWebServer().apply { dispatcher = fake.dispatcher; start() }
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val requests = Requests(server.url("/"))
    private val api = Api(requests, token = { fake.token })
    private val port = ExoPort(RuntimeEnvironment.getApplication(), api.http)
    private val c = PlaybackController(api, port, scope, scope) { PlaybackRequest() }.also { port.attach(it) { "Title" to "" } }

    @After fun stop() { c.close(); port.release(); scope.cancel(); server.shutdown() }

    private fun until(what: String, done: () -> Boolean) {
        val end = System.nanoTime() + 15_000_000_000L
        while (System.nanoTime() < end) {
            shadowOf(Looper.getMainLooper()).idleFor(java.time.Duration.ofMillis(20))
            if (done()) return
            Thread.sleep(2)
        }
        throw AssertionError("never: $what; ${c.state.value}, at ${port.positionSecs} of ${port.durationSecs}, hits ${fake.paths().takeLast(6)}")
    }

    private fun playlist(growing: Boolean) {
        fixture.listFiles()!!.forEach { it.copyTo(dir.resolve(it.name), overwrite = true) }
        val index = dir.resolve("index.m3u8")
        // Segment URLs in a real session carry the token; the server writes them so.
        var text = index.readText().replace(".mpegts", ".mpegts?t=stream")
        if (growing) text = text.replace("PLAYLIST-TYPE:VOD", "PLAYLIST-TYPE:EVENT").replace("#EXT-X-ENDLIST", "")
        index.writeText(text)
    }

    @Test fun `an offset session starts at its own beginning, not at the edge it has grown to`() {
        playlist(growing = true)
        c.open(Playable.Title(TitleKind.MOVIE, 1, "The Quiet Harbour"))
        until("ready") { c.state.value.phase == PlayState.Phase.READY }
        assertTrue("began at ${port.positionSecs}", port.positionSecs < 1.0)
        assertEquals("5 s produced so far", 5.0, port.durationSecs!!, 0.2)
        assertEquals("title time", 1200.0, c.progress().positionSecs, 1.0)
        assertEquals("the title's length, not the playlist's", 5400.0, c.progress().durationSecs!!, 0.0)
        c.seekTo(1203.0)
        until("moved inside the session") { port.positionSecs >= 2.9 }
        assertEquals(1, fake.bodies("/api/media/playback/movie/1").size)
        c.seekTo(3000.0)
        until("a new session") { fake.bodies("/api/media/playback/movie/1").size == 2 && c.state.value.phase == PlayState.Phase.READY }
        assertEquals(3000.0, c.progress().positionSecs, 1.5)
        assertTrue("no bearer on stream URLs", fake.hits.filter { it.path.contains("/transcode/") }.all { it.auth == null })
    }

    @Test fun `a finished playlist ends the title`() {
        playlist(growing = false)
        c.open(Playable.Title(TitleKind.MOVIE, 2, "Low Water", startSecs = 0))
        until("ended") { c.state.value.phase == PlayState.Phase.ENDED }
        until("saved as watched") { fake.bodies("/api/media/watch").any { it.contains("\"completed\":true") } }
        until("stopped") { fake.paths("POST").any { it.endsWith("/stop") } }
    }

    @Test fun `a channel that is off the air is told from a server that is not ready`() {
        val manifest = "GET /api/iptv/stream/live/101/remux/index.m3u8"
        repeat(40) { fake.script(manifest, 503, """{"error":"channel_offline_upstream"}""") }
        c.open(Playable.Live(Channel(101, "One"), emptyList()))
        until("said so") { c.state.value.phase == PlayState.Phase.FAILED }
        assertEquals("Channel offline. Try another channel.", c.state.value.message)
        assertEquals("one tune was enough", 1, fake.paths("POST").count { it.endsWith("/live/101/grant") })
    }

    @Test fun `a channel still opening is tuned again, not called off the air`() {
        val manifest = "GET /api/iptv/stream/live/101/remux/index.m3u8"
        repeat(60) { fake.script(manifest, 503, """{"error":"remux_warming"}""") }
        c.open(Playable.Live(Channel(101, "One"), emptyList()))
        until("gave up") { c.state.value.phase == PlayState.Phase.FAILED }
        assertEquals("The channel stopped sending video.", c.state.value.message)
        assertEquals(4, fake.paths("POST").count { it.endsWith("/live/101/grant") })
    }

    @Test fun `media that will not load is tried again, then said`() {
        dir.deleteRecursively()
        c.open(Playable.Title(TitleKind.MOVIE, 1, "The Quiet Harbour"))
        until("gave up") { c.state.value.phase == PlayState.Phase.FAILED }
        assertEquals(3, fake.bodies("/api/media/playback/movie/1").size)
        assertEquals("This phone couldn't play the title.", c.state.value.message)
    }
}
