package exchange.emerald.core

import exchange.emerald.fake.FakeServer
import exchange.emerald.fake.json
import exchange.emerald.fake.str
import java.util.concurrent.AbstractExecutorService
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.cancel
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import okhttp3.Dispatcher
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.OkHttpClient
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The playback lifecycle on virtual time, against the fake server without sockets. */
@OptIn(ExperimentalCoroutinesApi::class)
class ControllerTest {
    private class FakePort : PlayerPort {
        data class Load(val path: String, val isHls: Boolean, val start: Double, val play: Boolean, val live: Boolean)
        val loads = mutableListOf<Load>()
        val seeks = mutableListOf<Double>()
        override var positionSecs = 0.0
        override var durationSecs: Double? = 60.0
        override var wantsPlay = false
        var stopped = 0
        var text: String? = null
        override fun load(media: ApiRequest, isHls: Boolean, startSecs: Double, play: Boolean, live: Boolean) {
            loads += Load(media.url.encodedPath, isHls, startSecs, play, live)
            positionSecs = startSecs
            wantsPlay = play
        }
        override fun seekTo(secs: Double) { seeks += secs; positionSecs = secs }
        override fun play() { wantsPlay = true }
        override fun pause() { wantsPlay = false }
        override fun stop() { stopped++; positionSecs = 0.0 }
        override fun selectAudio(id: String) = Unit
        override fun selectText(id: String?) { text = id }
    }

    /** Every look at a part first lets the work already queued run. */
    private class Rig(private val s: FakeServer, private val p: FakePort, private val ctl: PlaybackController, val t: TestScope) {
        val server get() = s.also { t.runCurrent() }
        val port get() = p.also { t.runCurrent() }
        val c get() = ctl.also { t.runCurrent() }
        fun starts() = server.bodies("/api/media/playback/movie/1").map { json(it).str("start_secs") }
        fun saves() = server.bodies("/api/media/watch").map(::json)
        fun stops() = server.paths("POST").count { it.endsWith("/stop") }
    }

    private object Direct : AbstractExecutorService() {
        override fun execute(r: Runnable) = r.run()
        override fun shutdown() = Unit
        override fun shutdownNow() = emptyList<Runnable>()
        override fun isShutdown() = false
        override fun isTerminated() = false
        override fun awaitTermination(t: Long, u: TimeUnit) = true
    }

    private fun rig(block: suspend Rig.() -> Unit) = runTest {
        val server = FakeServer(1_770_000_000)
        val http = OkHttpClient.Builder().dispatcher(Dispatcher(Direct).apply { maxRequestsPerHost = 64 }).addInterceptor(server.interceptor).build()
        val api = Api(Requests("https://emerald.example".toHttpUrl()), http, { server.token })
        val port = FakePort()
        val scope = CoroutineScope(coroutineContext + SupervisorJob())
        val c = PlaybackController(api, port, scope, scope) { safe -> if (safe) PlaybackRequest(altAudio = false, forceHls = true) else PlaybackRequest(videoCodecs = listOf("h264", "hevc")) }
        try {
            Rig(server, port, c, this).block()
        } finally {
            scope.cancel()
        }
    }

    private val movie = Playable.Title(TitleKind.MOVIE, 1, "The Quiet Harbour")

    @Test fun `resumes, beats, reports in title time, stops`() = rig {
        c.open(movie)
        assertEquals(listOf<String?>("1200"), starts())
        assertEquals(FakePort.Load("/api/transcode/session/s1/index.m3u8", true, 0.0, true, false), port.loads.single())
        assertEquals("the bar shows the target while preparing", 1200.0, c.progress().positionSecs, 0.0)
        c.onReady()
        port.positionSecs = 30.0
        assertEquals(1230.0, c.progress().positionSecs, 0.0)
        t.advanceTimeBy(20_500)
        assertEquals(2, server.paths("POST").count { it.endsWith("/s1/heartbeat") })
        assertEquals(listOf("1230", "1230"), saves().map { it.str("position_secs") })
        assertEquals("5400", saves()[0].str("duration_secs"))
        c.playPause()
        t.advanceTimeBy(10_000)
        assertEquals("paused: still beating", 3, server.paths("POST").count { it.endsWith("/s1/heartbeat") })
        assertEquals("one save on pause, none while paused", 3, saves().size)
        c.close()
        assertEquals(1, stops())
        t.advanceTimeBy(60_000)
        assertEquals(3, server.paths("POST").count { it.endsWith("/heartbeat") })
    }

    @Test fun `seeks inside the session move the player, outside start a new one`() = rig {
        c.open(movie); c.onReady()
        c.seekTo(1240.0)
        assertEquals(listOf(40.0), port.seeks)
        c.seekTo(600.0)
        assertEquals(listOf<String?>("1200", "600"), starts())
        assertEquals("the old session was stopped", 1, stops())
        c.onReady()
        c.seekTo(3000.9)
        assertEquals("3000", starts().last())
        // Not ready yet: a further tap asks for the newer place.
        c.seekBy(10.0)
        assertEquals("3010", starts().last())
        assertEquals("every superseded session is stopped", 3, stops())
        c.close()
        assertEquals(4, stops())
    }

    @Test fun `direct play has no session`() = rig {
        server.progressive = true
        c.open(movie)
        assertEquals(FakePort.Load("/api/media/stream/movie/1", false, 1200.0, true, false), port.loads.single())
        port.durationSecs = 5400.0
        c.onReady()
        c.seekTo(4000.0)
        assertEquals(listOf(4000.0), port.seeks)
        t.advanceTimeBy(10_500)
        assertEquals("4000", saves().last().str("position_secs"))
        assertEquals(0, server.paths().count { it.contains("transcode") })
    }

    @Test fun `a reaped session is replaced where it was, paused if it was paused`() = rig {
        c.open(movie); c.onReady()
        port.positionSecs = 50.0
        c.playPause()
        server.script("POST /api/transcode/session/s1/heartbeat", 502)
        t.advanceTimeBy(10_500)
        assertEquals("a 502 is not a lost session", 1, port.loads.size)
        server.script("POST /api/transcode/session/s1/heartbeat", 404)
        t.advanceTimeBy(10_000)
        assertEquals("1250", starts().last())
        assertFalse(port.loads.last().play)
        assertEquals("nothing to stop: it is gone", 0, stops())
        c.close()
    }

    @Test fun `an error before the first frame falls back to the plain profile, then gives up`() = rig {
        c.open(movie)
        c.onError()
        val second = json(server.bodies("/api/media/playback/movie/1").last())
        assertEquals("true", second.str("force_hls"))
        assertEquals("false", second.str("alt_audio"))
        c.onError()
        c.onError()
        assertEquals(PlayState.Phase.FAILED, c.state.value.phase)
        assertEquals(3, port.loads.size)
        assertEquals(3, stops())
        c.retry()
        assertEquals("1200", starts().last())
    }

    @Test fun `an error mid-title resumes there with the same profile`() = rig {
        c.open(movie); c.onReady()
        port.positionSecs = 100.0
        c.onError()
        val again = json(server.bodies("/api/media/playback/movie/1").last())
        assertEquals("1300", again.str("start_secs"))
        assertNull(again.str("force_hls"))
    }

    @Test fun `leaving frees the session, coming back waits paused`() = rig {
        c.open(movie); c.onReady()
        port.positionSecs = 60.0
        c.suspend()
        assertEquals(PlayState.Phase.SUSPENDED, c.state.value.phase)
        assertEquals(1, stops())
        assertEquals("1260", saves().last().str("position_secs"))
        c.suspend()
        assertEquals("once", 1, saves().size)
        c.resume()
        assertEquals("1260", starts().last())
        assertFalse(port.loads.last().play)
    }

    @Test fun `episodes run on, then ask`() = rig {
        c.open(Playable.Title(TitleKind.EPISODE, 11, "Salt and Signal"))
        assertEquals("S1 · E1 -- Dead Air", c.state.value.line2)
        assertEquals(12L, c.state.value.next?.id)
        c.onReady(); port.positionSecs = 2399.0
        c.onEnded()
        val done = saves().last()
        assertEquals(listOf("11", "2400", "true"), listOf("media_id", "position_secs", "completed").map { done.str(it) })
        assertEquals("one final save", 1, saves().size)
        assertEquals("S1 · E2 -- Carrier Wave", c.state.value.line2)
        c.onReady(); c.onEnded()
        assertEquals("S2 · E1 -- Static", c.state.value.line2)
        assertNull(c.state.value.next)
        c.onReady(); c.onEnded()
        assertEquals("the last episode ends", PlayState.Phase.ENDED, c.state.value.phase)
        assertEquals(3, stops())
    }

    @Test fun `the third unattended advance asks`() = rig {
        val eps = (1..5).joinToString(",") { """{"id":$it,"show_id":1,"season":1,"episode":$it,"title":"e","file_id":1}""" }
        repeat(5) {
            server.script("GET /api/media/shows/1/episodes", 200, """{"items":[$eps]}""")
            server.script("GET /api/media/episodes/${it + 1}", 200, """{"id":${it + 1},"show_id":1,"season":1,"episode":${it + 1},"title":"e","file_id":1}""")
        }
        c.open(Playable.Title(TitleKind.EPISODE, 1, "S"))
        c.onReady(); c.onEnded()
        c.onReady(); c.onEnded()
        c.onReady(); c.onEnded()
        assertEquals(PlayState.Phase.STILL_WATCHING, c.state.value.phase)
        assertEquals(3, stops())
        c.next()
        assertEquals("S1 · E4 -- e", c.state.value.line2)
    }

    @Test fun `subtitles follow title time and survive a new session`() = rig {
        c.open(movie); c.onReady()
        assertEquals(listOf("Off", "English", "Spanish (downloaded)"), c.state.value.subtitles.map { it.label })
        assertEquals("", c.caption())
        server.subtitleReady = false
        c.selectSubtitle("session")
        assertEquals("not extracted yet", "", c.caption())
        server.subtitleReady = true
        t.advanceTimeBy(3_500)
        port.positionSecs = 2.0
        assertEquals("The tide is late, again.", c.caption())
        c.seekTo(1.0); c.onReady(); port.positionSecs = 2.0
        assertEquals("The tide is early.", c.caption())
        c.selectSubtitle("file:0"); assertEquals("La marea is early.", c.caption())
        assertEquals("Spanish (downloaded)", c.state.value.subtitles.single { it.selected }.label)
        c.onTracks(emptyList(), listOf(Track("0:1", "French")))
        c.selectSubtitle("text:0:1")
        assertEquals("0:1", port.text)
        assertEquals("the player draws its own", "", c.caption())
        c.selectSubtitle("off"); assertNull(port.text)
        server.script("GET /api/media/subtitles/movie/1/file", 500)
        c.selectSubtitle("file:0")
        assertEquals("Off", c.state.value.subtitles.single { it.selected }.label)
        assertTrue(c.state.value.message.isNotEmpty())
    }

    @Test fun `the next episode keeps the chosen language`() = rig {
        c.open(Playable.Title(TitleKind.EPISODE, 11, "Salt and Signal")); c.onReady()
        c.selectSubtitle("session")
        c.next()
        c.onReady(); port.positionSecs = 2.0
        assertEquals("The tide is early.", c.caption())
    }

    @Test fun `a channel the server calls off the air says so at once and gives its tuner back`() = rig {
        c.open(Playable.Live(Channel(101, "One"), emptyList()))
        c.onError(offAir = true)
        t.advanceTimeBy(30_000)
        assertEquals(PlayState.Phase.FAILED, c.state.value.phase)
        assertEquals("Channel offline. Try another channel.", c.state.value.message)
        assertEquals("not dialed again by itself", 1, port.loads.size)
        assertEquals(1, server.paths("DELETE").size)
        c.retry()
        assertEquals("but the member may ask", 2, port.loads.size)
    }

    @Test fun `channels tune, zap once per burst, retry, release`() = rig {
        val chans = listOf(Channel(101, "One"), Channel(102, "Two"), Channel(103, "Three"))
        c.open(Playable.Live(chans[0], chans))
        assertEquals(FakePort.Load("/api/iptv/stream/live/101/remux/index.m3u8", true, 0.0, true, true), port.loads.single())
        c.onReady()
        c.zap(1); c.zap(1)
        assertEquals("the name changes at once", "Three", c.state.value.title)
        t.advanceTimeBy(400)
        val grants = server.paths("POST").filter { it.endsWith("/grant") }
        assertEquals(listOf("/api/iptv/stream/live/101/grant", "/api/iptv/stream/live/103/grant"), grants)
        assertEquals(1, server.paths("DELETE").size)
        c.onReady()
        c.onError(); assertEquals(2, port.loads.size)
        t.advanceTimeBy(1_100); assertEquals("after a pause", 3, port.loads.size)
        c.onError(); t.advanceTimeBy(2_100)
        c.onError(); t.advanceTimeBy(4_100)
        c.onError()
        assertEquals("The channel stopped sending video.", c.state.value.message)
        assertEquals("no tuner is left held", 5, server.paths("DELETE").size)
        assertEquals("live is not progress", 0, saves().size)
        assertFalse(c.state.value.canSeek)
    }

    @Test fun `refusals are said plainly`() = rig {
        server.script("POST /api/iptv/stream/live/1/grant", 429, """{"ok":false,"reason":"iptv_concurrency_limit","limit":1,"current":1,"sessions":[]}""")
        c.open(Playable.Live(Channel(1, "One"), emptyList()))
        assertEquals("All live streams are in use. Stop one and try again.", c.state.value.message)
        server.script("POST /api/media/playback/movie/1", 403, """{"error":"rating_blocked"}""")
        c.open(movie)
        assertEquals(PlayState.Phase.FAILED, c.state.value.phase)
        assertEquals("Your profile's rating limit blocks this title.", c.state.value.message)
    }

    @Test fun `a grant pointing at another host is not played`() = rig {
        server.script("POST /api/media/playback/movie/1", 200, """{"delivery":"hls","url":"https://evil.example/api/transcode/session/s/index.m3u8?t=x","stopUrl":"https://evil.example/api/transcode/session/s/stop?t=x"}""")
        c.open(movie)
        assertEquals(0, port.loads.size)
        assertEquals(PlayState.Phase.FAILED, c.state.value.phase)
    }

    @Test fun `a recording plays as a file`() = rig {
        c.open(Playable.Recorded(Recording("rec-1", 1, "Deep Docs", "Glass Eels", "a", "b", "completed", "x")))
        assertEquals("/api/dvr/recordings/rec-1/play", port.loads.single().path)
        c.onReady(); c.seekTo(20.0)
        assertEquals(listOf(20.0), port.seeks)
        c.close()
        assertEquals(0, saves().size)
    }
}
