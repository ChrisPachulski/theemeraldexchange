package exchange.emerald.phone

import android.content.pm.PackageManager
import android.os.Looper
import android.util.Rational
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.test.hasClickAction
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.hasScrollToNodeAction
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onFirst
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performSemanticsAction
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.media3.common.Player
import com.github.takahirom.roborazzi.captureScreenRoboImage
import com.github.takahirom.roborazzi.ExperimentalRoborazziApi
import exchange.emerald.core.ApiRequest
import exchange.emerald.core.PlaybackController
import exchange.emerald.core.PlaybackRequest
import exchange.emerald.core.Track
import exchange.emerald.fake.FakeServer
import exchange.emerald.fake.json
import exchange.emerald.fake.str
import java.io.File
import javax.crypto.KeyGenerator
import kotlinx.coroutines.flow.MutableStateFlow
import okhttp3.OkHttpClient
import okhttp3.mockwebserver.MockWebServer
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

/** The app with a software key (Robolectric has no Keystore) and an engine that decodes nothing. */
class TestApp : EmeraldApp() {
    override val keys = KeySource { KEY }
    val videos = mutableListOf<StandInVideo>()
    override fun video(http: OkHttpClient) = StandInVideo().also { videos += it }
    override fun declare(safe: Boolean) = PlaybackRequest()

    private companion object { val KEY = KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()!! }
}

class StandInVideo : VideoPort {
    override val playing = MutableStateFlow(false)
    override val buffering = MutableStateFlow(false)
    override val aspect = MutableStateFlow(Rational(16, 9))
    override val player: Player? = null
    override var positionSecs = 0.0
    override val durationSecs = 600.0
    override var wantsPlay = false
    var loaded: String? = null
    var released = false
    var audio: String? = null
    private var c: PlaybackController? = null
    override fun attach(controller: PlaybackController, title: () -> Pair<String, String>) { c = controller }
    override fun release() { released = true }
    override fun load(media: ApiRequest, isHls: Boolean, startSecs: Double, play: Boolean, live: Boolean) {
        loaded = media.url.encodedPath; positionSecs = startSecs; wantsPlay = play; playing.value = play
        c?.onReady()
        c?.onTracks(listOf(Track("0", "English", true), Track("1", "Spanish")), emptyList())
    }
    override fun seekTo(secs: Double) { positionSecs = secs }
    override fun play() { wantsPlay = true; playing.value = true }
    override fun pause() { wantsPlay = false; playing.value = false }
    override fun stop() { playing.value = false }
    override fun selectAudio(id: String) { audio = id }
    override fun selectText(id: String?) = Unit
}

/**
 * The member's journeys through the real UI, view model, client and token store,
 * over HTTP to the fake server. Robolectric on the JVM: NOT a device. No video
 * is decoded, no Keystore, no system picture-in-picture window, no TalkBack.
 */
@OptIn(ExperimentalRoborazziApi::class)
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(application = TestApp::class, sdk = [34], qualifiers = "w411dp-h891dp-420dpi")
class Journeys {
    @get:Rule val rule = createAndroidComposeRule<MainActivity>()
    private val fake = FakeServer()
    private val server = MockWebServer().apply { dispatcher = fake.dispatcher }
    private val app get() = RuntimeEnvironment.getApplication() as TestApp
    private val video get() = app.videos.last()

    @Before fun start() = server.start()
    @After fun stop() = server.shutdown()

    // ---- helpers ----

    /** Network runs on real threads and the looper on Robolectric's clock: move both. */
    private fun until(what: String, seconds: Int = 5, done: () -> Boolean) {
        val end = System.nanoTime() + seconds * 1_000_000_000L
        while (System.nanoTime() < end) {
            shadowOf(Looper.getMainLooper()).idleFor(java.time.Duration.ofMillis(100))
            rule.waitForIdle()
            if (done()) return
            Thread.sleep(10)
        }
        shot("failure")
        throw AssertionError("never: $what")
    }
    private fun has(m: SemanticsMatcher) = rule.onAllNodes(m).fetchSemanticsNodes().isNotEmpty()
    private fun see(text: String) = until("see '$text'") { has(hasText(text, substring = true)) || has(hasContentDescription(text, substring = true)) }
    private fun tap(described: String) {
        val m = (hasContentDescription(described, substring = true) or hasText(described)) and hasClickAction()
        until("tap '$described'") { has(m) }
        rule.onAllNodes(m).onFirst().performClick()
    }
    private fun shot(name: String) = captureScreenRoboImage(File(System.getProperty("shots.dir"), "$name.png").path)
    private fun scrollTo(text: String) = rule.onAllNodes(hasScrollToNodeAction()).onFirst().performScrollToNode(hasText(text) or hasContentDescription(text, substring = true))

    private fun signIn(role: String = "user") {
        fake.role = role
        rule.onNode(hasSetTextAction()).performTextInput("http://127.0.0.1:${server.port}")
        tap("Connect")
        see("ABCD-EFGH")
        fake.approved = true
        see("Continue watching")
    }

    /** Every control is 48dp and says what it is. */
    private fun assertReachable(where: String) {
        val min = with(rule.density) { 48.dp.toPx() } - 1
        rule.onAllNodes(hasClickAction()).fetchSemanticsNodes().forEach { n ->
            val c = n.config
            val name = c.getOrNull(SemanticsProperties.ContentDescription)?.joinToString() ?: c.getOrNull(SemanticsProperties.Text)?.joinToString()
                ?: c.getOrNull(SemanticsActions.OnClick)?.label
            assertFalse("$where: a control without a name at ${n.boundsInRoot}", name.isNullOrBlank())
            val touch = n.touchBoundsInRoot
            // A row half scrolled off is clipped, not small.
            val clipped = n.boundsInRoot.height < n.size.height - 1 || n.boundsInRoot.width < n.size.width - 1
            assertTrue("$where: '$name' is ${touch.width}x${touch.height}px, under 48dp", clipped || touch.width >= min && touch.height >= min)
        }
    }

    // ---- journeys ----

    @Test fun `1 pair, and stay paired`() {
        see("Where is your server?")
        shot("01-server")
        rule.onNode(hasSetTextAction()).performTextInput("http://emerald.example")
        tap("Connect")
        see("Use https for a server outside your home network.")
        rule.onNode(hasSetTextAction()).performSemanticsAction(SemanticsActions.SetText) { it(androidx.compose.ui.text.AnnotatedString("http://127.0.0.1:${server.port}")) }
        tap("Connect")
        see("ABCD-EFGH")
        see("waiting for approval")
        shot("02-link-code")
        assertReachable("link")
        val start = json(fake.bodies("/api/auth/device/link/start").single())
        assertEquals("android", start.str("device_platform"))
        fake.approved = true
        see("Continue watching")
        // The token is on disk sealed, not as itself, and opens again.
        val prefs = app.getSharedPreferences("emerald", 0)
        assertFalse(prefs.getString("token", "")!!.contains(fake.token))
        assertEquals(fake.token, app.store.token())
        rule.activityRule.scenario.recreate()
        see("Continue watching")
    }

    @Test fun `an address without a scheme finds a plain server at home`() {
        rule.onNode(hasSetTextAction()).performTextInput("127.0.0.1:${server.port}")
        tap("Connect")
        until("code", seconds = 15) { has(hasText("ABCD-EFGH")) }
        assertEquals("http", app.store.server!!.scheme)
    }

    @Test fun `2 a refused code, then sign out revokes`() {
        rule.onNode(hasSetTextAction()).performTextInput("http://127.0.0.1:${server.port}")
        tap("Connect")
        see("ABCD-EFGH")
        fake.denyReason = "unknown_code"
        see("The server refused this code.")
        fake.denyReason = null
        fake.approved = true
        tap("Get a new code")
        see("Continue watching")
        tap("Settings")
        see("Sam")
        shot("12-settings")
        tap("Sign out")
        see("Sign out of this phone?")
        fake.approved = false
        rule.onAllNodes(hasContentDescription("Sign out") and hasClickAction()).fetchSemanticsNodes().size.let { n -> rule.onAllNodes(hasContentDescription("Sign out") and hasClickAction())[n - 1].performClick() }
        see("Signed out.")
        assertTrue(fake.revoked)
        assertNull(app.store.token())
        assertEquals("this phone, not another device", listOf("/api/devices/self/this-phone"), fake.paths("DELETE"))
    }

    @Test fun `3 a revoked phone lands on the code screen`() {
        signIn()
        fake.approved = false
        fake.revoked = true
        tap("Movies"); tap("The Quiet Harbour")
        tap("Start over")
        see("This phone was signed out. Link it again.")
        assertNull(app.store.token())
        assertTrue(app.videos.last().released)
    }

    @Test fun `4 browse, open, play, pick, leave`() {
        signIn()
        assertReachable("home")
        shot("03-home")
        scrollTo("Movies picked for you")
        tap("Undertow")
        see("Undertow isn't in the library")
        tap("Movies")
        see("Paper Lanterns")
        shot("04-movies")
        assertReachable("movies")
        tap("The Quiet Harbour")
        see("Resume at 20:00")
        shot("05-movie")
        tap("Resume at 20:00")
        see("Pause")
        until("loaded") { video.loaded?.endsWith("/index.m3u8") == true }
        assertEquals("1200", json(fake.bodies("/api/media/playback/movie/1").single()).str("start_secs"))
        tap("Subtitles")
        see("Spanish (downloaded)")
        shot("07-subtitles")
        tap("English")
        video.positionSecs = 5.0
        until("caption") { rule.mainClock.advanceTimeBy(300); has(hasText("The tide is late, again.")) }
        shot("06-player")
        assertReachable("player")
        tap("Audio")
        see("Other languages are offered when the title starts from the beginning.")
        tap("Spanish")
        assertEquals("1", video.audio)
        tap("Forward 10 seconds")
        assertEquals(15.0, video.positionSecs, 0.0)
        tap("Pause")
        see("Play")
        until("saved in title time") { fake.bodies("/api/media/watch").any { json(it).str("position_secs") == "1215" } }
        tap("Back")
        see("Resume at 20:15")
        until("session stopped") { fake.paths("POST").any { it.endsWith("/stop") } }
        assertTrue(video.released)
    }

    @Test fun `5 a show, its seasons, the next episode`() {
        signIn()
        tap("Shows"); tap("Salt and Signal")
        see("Play S1 E2")
        see("Carrier Wave")
        shot("08-show")
        assertReachable("show")
        tap("Season 2")
        see("Static")
        tap("Season 1"); tap("Dead Air")
        tap("Next episode")
        see("Carrier Wave")
        until("second session") { fake.bodies("/api/media/playback/episode/12").isNotEmpty() }
    }

    @Test fun `6 search`() {
        signIn()
        tap("Search")
        rule.onNode(hasSetTextAction()).performTextInput("harbour")
        // Titles and channels, asked of the server once the typing pauses.
        until("results") { rule.mainClock.advanceTimeBy(400); has(hasContentDescription("Harbour News", substring = true)) && has(hasContentDescription("The Quiet Harbour", substring = true)) }
        shot("09-search")
        assertReachable("search")
    }

    @Test fun `7 tune, zap, guide, and no recording for a plain member`() {
        signIn()
        tap("Live")
        see("Reef Sport")
        shot("10-live")
        assertReachable("live")
        tap("Guide")
        see("The Long Bulletin")
        shot("11-guide")
        assertReachable("guide")
        tap("The Long Bulletin")
        see("About The Long Bulletin.")
        assertFalse(has(hasContentDescription("Record")))
        tap("Watch channel")
        until("tuned") { video.loaded == "/api/iptv/stream/live/101/remux/index.m3u8" }
        see("Previous channel")
        tap("Next channel")
        see("Reef Sport")
        until("zapped") { video.loaded == "/api/iptv/stream/live/102/remux/index.m3u8" }
        tap("Back")
        until("tuner released") { fake.paths("DELETE").count { it.startsWith("/api/iptv/sessions/") } == 2 }
    }

    @Test fun `8 an admin records and plays a recording`() {
        signIn("admin")
        tap("Live"); tap("Guide"); tap("The Long Bulletin")
        tap("Record")
        see("Recording set.")
        assertEquals("101", json(fake.bodies("/api/dvr/recordings").single()).str("channel_stream_id"))
        tap("Close"); tap("Recordings")
        see("Glass Eels")
        shot("13-recordings")
        tap("Play Glass Eels")
        until("recording") { video.loaded == "/api/dvr/recordings/rec-1/play" }
    }

    @Test fun `9 no live TV, no tab, and a capped profile hides titles`() {
        fake.policy = """{"maxContentRating":"PG","allowedSections":null,"kid":true}"""
        rule.onNode(hasSetTextAction()).performTextInput("http://127.0.0.1:${server.port}")
        tap("Connect"); see("ABCD-EFGH"); fake.approved = true
        see("Continue watching")
        assertFalse(has(hasText("Live") and hasClickAction()))
        tap("Movies"); see("Paper Lanterns")
        assertFalse(has(hasContentDescription("Low Water", substring = true)))
    }

    @Test fun `background gives the session back, foreground resumes paused`() {
        signIn()
        tap("The Quiet Harbour")
        until("loaded") { video.loaded != null && video.wantsPlay }
        video.positionSecs = 40.0
        rule.activityRule.scenario.moveToState(Lifecycle.State.CREATED)
        until("stopped") { fake.paths("POST").count { it.endsWith("/stop") } == 1 }
        rule.activityRule.scenario.moveToState(Lifecycle.State.RESUMED)
        until("again") { fake.bodies("/api/media/playback/movie/1").size == 2 && !video.wantsPlay }
        assertEquals("1240", json(fake.bodies("/api/media/playback/movie/1")[1]).str("start_secs"))
    }

    @Test fun `picture in picture is offered only while playing`() {
        shadowOf(app.packageManager).setSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE, true)
        signIn()
        tap("The Quiet Harbour")
        until("playing") { video.playing.value }
        see("Pause")
        rule.runOnUiThread { rule.activity.onPictureInPictureModeChanged(true, rule.activity.resources.configuration) }
        rule.waitForIdle()
        assertFalse("no controls in the small window", has(hasContentDescription("Pause")))
    }

    @Test @Config(qualifiers = "w891dp-h411dp-land-420dpi")
    fun `landscape`() {
        signIn()
        see("The Quiet Harbour")
        shot("14-home-landscape")
        assertReachable("landscape home")
        tap("Live"); tap("Guide"); see("Morning Tide")
        shot("15-guide-landscape")
        tap("Home"); tap("The Quiet Harbour")
        see("Pause")
        shot("16-player-landscape")
        assertReachable("landscape player")
    }

    @Test @Config(qualifiers = "w360dp-h640dp-xhdpi", fontScale = 2f)
    fun `a small phone at twice the text size`() {
        signIn()
        shot("17-home-large-text")
        assertReachable("large text home")
        tap("Live"); see("Harbour News"); tap("Guide"); see("Morning Tide")
        shot("18-guide-large-text")
        tap("Movies"); tap("The Quiet Harbour")
        until("play") { has(hasContentDescription("Resume at 20:00")) }
        rule.onNodeWithContentDescription("Resume at 20:00").performScrollTo().performClick()
        see("Pause")
        shot("19-player-large-text")
        assertReachable("large text player")
    }
}
