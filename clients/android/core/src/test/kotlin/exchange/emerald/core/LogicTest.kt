package exchange.emerald.core

import java.net.InetAddress
import java.net.UnknownHostException
import java.time.Instant
import okhttp3.Dns
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class ServerAddressTest {
    private fun parse(s: String) = ServerAddress.parse(s)
    private fun origins(s: String) = (parse(s) as ServerAddress.Candidates).origins.map { it.toString() }

    @Test fun `a public host is https only`() {
        assertEquals(listOf("https://emerald.example/"), origins(" Emerald.Example "))
        assertEquals(listOf("https://emerald.example:8443/"), origins("emerald.example:8443"))
        assertEquals(listOf("https://emerald.example/"), origins("https://emerald.example/#/link/ABCD"))
        assertEquals(ServerAddress.Rejected.PUBLIC_CLEARTEXT, parse("http://emerald.example"))
        assertEquals(ServerAddress.Rejected.PUBLIC_CLEARTEXT, parse("http://8.8.8.8"))
        assertEquals(ServerAddress.Rejected.PUBLIC_CLEARTEXT, parse("http://172.32.0.1"))
        assertEquals(ServerAddress.Rejected.PUBLIC_CLEARTEXT, parse("http://192.168.1.4.evil.example"))
    }

    @Test fun `a private host tries https then http on the typed port`() {
        assertEquals(listOf("https://192.168.1.4:8080/", "http://192.168.1.4:8080/"), origins("192.168.1.4:8080"))
        assertEquals(listOf("https://nas.local/", "http://nas.local/"), origins("nas.local"))
        assertEquals(listOf("http://10.0.0.2:8080/"), origins("http://10.0.0.2:8080/movies?x=1"))
        assertEquals(listOf("http://[fd00::1]:8080/"), origins("http://[fd00::1]:8080"))
    }

    @Test fun `junk is refused`() {
        assertEquals(ServerAddress.Rejected.EMPTY, parse("  "))
        assertEquals(ServerAddress.Rejected.NOT_AN_ADDRESS, parse("ftp://nas.local"))
        assertEquals(ServerAddress.Rejected.NOT_AN_ADDRESS, parse("https://user:pw@emerald.example"))
        assertEquals(ServerAddress.Rejected.NOT_AN_ADDRESS, parse("not a host"))
    }

    @Test fun `a local name that resolves to the internet fails`() {
        val dns = PrivateOnlyDns(object : Dns {
            override fun lookup(hostname: String) = listOf(InetAddress.getByName(if (hostname == "nas") "192.168.1.4" else "93.184.216.34"))
        })
        assertEquals("192.168.1.4", dns.lookup("nas").single().hostAddress)
        assertThrows(UnknownHostException::class.java) { dns.lookup("nas.local") }
    }
}

class LinkFlowTest {
    private val started = LinkStarted("ABCDEFGH", "https://emerald.example/#/link/ABCDEFGH", 600, 2)
    private fun pending() = LinkFlow.reduce(LinkFlow.reduce(LinkState(), LinkEvent.Begin).first, LinkEvent.Started(Result.success(started), 0)).first
    private fun poll(s: LinkState, r: LinkPolled, now: Long = 1000) = LinkFlow.reduce(s, LinkEvent.Polled(Result.success(r), now))
    private fun fail(s: LinkState, status: Int, now: Long = 1000) = LinkFlow.reduce(s, LinkEvent.Polled(Result.failure(ApiException(status, null, "x")), now))

    @Test fun `start, wait, approve`() {
        val s = pending()
        assertEquals("ABCD-EFGH", s.displayCode)
        assertEquals("emerald.example/#/link", s.displayUrl)
        assertEquals(600, s.secondsLeft(0))
        val (waiting, again) = poll(s, LinkPolled("pending"))
        assertEquals(LinkEffect.Poll(2), again)
        val (done, store) = poll(waiting, LinkPolled("authorized", token = "tok", serverId = "srv", user = Member("local:x", "Sam")))
        assertEquals(LinkState.Phase.AUTHORIZED, done.phase)
        assertEquals("tok", (store as LinkEffect.Store).token)
    }

    @Test fun `an expired code is replaced three times, then stops`() {
        var s = pending()
        repeat(LinkFlow.MAX_AUTO_RESTARTS) {
            val (next, effect) = poll(s, LinkPolled("denied", reason = "expired"))
            assertEquals(LinkEffect.Start, effect)
            s = LinkFlow.reduce(next, LinkEvent.Started(Result.success(started), 0)).first
        }
        val (end, effect) = poll(s, LinkPolled("pending"), now = 600_000)
        assertEquals(LinkState.Phase.EXPIRED, end.phase)
        assertNull(effect)
        assertEquals(0, LinkFlow.reduce(end, LinkEvent.Begin).first.restarts)
    }

    @Test fun `a refused code stops, trouble backs off`() {
        assertEquals(LinkState.Phase.DENIED, poll(pending(), LinkPolled("denied", reason = "unknown_code")).first.phase)
        assertEquals(LinkState.Phase.DENIED, fail(pending(), 400).first.phase)
        var s = pending()
        val waits = (1..5).map { fail(s, if (it % 2 == 0) 429 else 0).also { r -> s = r.first }.second as LinkEffect.Poll }.map { it.afterSecs }
        assertEquals(listOf(4L, 8L, 16L, 30L, 30L), waits)
        assertEquals(LinkEffect.Start, fail(s, 0, now = 600_001).second)
    }

    @Test fun `no code to show, and late answers`() {
        val starting = LinkFlow.reduce(LinkState(), LinkEvent.Begin).first
        val refused = LinkFlow.reduce(starting, LinkEvent.Started(Result.failure(ApiException(503, null, "x")), 0)).first
        assertEquals(LinkState.Phase.FAILED, refused.phase)
        assertEquals("This server can't link devices right now.", refused.message)
        // A poll answer after the state moved on changes nothing.
        assertEquals(refused to null, poll(refused, LinkPolled("authorized", token = "tok")))
        // A token that arrives just past the local deadline still counts.
        assertEquals(LinkState.Phase.AUTHORIZED, poll(pending(), LinkPolled("authorized", token = "t"), now = 600_500).first.phase)
    }
}

class PlaybackTest {
    private fun row(pos: Long, dur: Long? = 6000, done: Int = 0) = WatchRow("movie", 1, pos, dur, done)

    @Test fun `resume and completion match the web player`() {
        assertEquals(1200, Playback.resumeStart(row(1200)))
        assertEquals(0, Playback.resumeStart(null))
        assertEquals(0, Playback.resumeStart(row(4)))
        assertEquals(0, Playback.resumeStart(row(1200, done = 1)))
        assertEquals(0, Playback.resumeStart(row(5980)))
        assertEquals(1200, Playback.resumeStart(row(1200, dur = null)))
        assertTrue(Playback.isComplete(570.0, 600.0))
        assertFalse(Playback.isComplete(569.0, 600.0))
        assertFalse("a short clip's tail is a tenth, not 30 s", Playback.isComplete(10.0, 40.0))
        assertTrue(Playback.isComplete(5700.0, 6000.0))
        assertFalse(Playback.isComplete(Double.NaN, 600.0))
        assertFalse(Playback.isComplete(10.0, null))
    }

    @Test fun `an offset session reads in title time`() {
        val p = Playback.progress(true, 6000.0, 1200, 30.0, 45.0)
        assertEquals(1230.0, p.positionSecs, 0.0)
        assertEquals(6000.0, p.durationSecs!!, 0.0)
        val direct = Playback.progress(false, 6000.0, 1200, 30.0, 5999.0)
        assertEquals(30.0, direct.positionSecs, 0.0)
        assertEquals(5999.0, direct.durationSecs!!, 0.0)
        assertEquals(6000.0, Playback.progress(false, 6000.0, 0, 30.0, null).durationSecs!!, 0.0)
    }

    @Test fun `a seek stays in the session only when it holds the target`() {
        fun plan(t: Double, produced: Double? = 100.0, hls: Boolean = true) = Playback.planSeek(hls, t, 1200, produced, 6000.0)
        assertEquals(Playback.Seek.InPlayer(50.0), plan(1250.0))
        assertEquals("within the grace", Playback.Seek.InPlayer(104.0), plan(1304.0))
        assertEquals(Playback.Seek.NewSession(1400), plan(1400.7))
        assertEquals(Playback.Seek.NewSession(1100), plan(1100.0))
        assertEquals(Playback.Seek.NewSession(0), plan(-20.0))
        assertEquals("never past the end", Playback.Seek.NewSession(5998), plan(9999.0))
        assertEquals("unknown edge: let the player try", Playback.Seek.InPlayer(4000.0), plan(5200.0, produced = null))
        assertEquals(Playback.Seek.InPlayer(5000.0), plan(5000.0, hls = false))
    }

    @Test fun `the saved row and the clock`() {
        val b = Playback.watchBody(TitleKind.EPISODE, 7, Playback.Progress(5990.4, 6000.0))
        assertEquals(WatchUpsert("episode", 7, 5990, 6000, true), b)
        assertNull(Playback.watchBody(TitleKind.MOVIE, 7, Playback.Progress(-1.0, 0.0)).durationSecs)
        assertEquals(listOf("1:02:05", "13:24", "0:42", "0:00"), listOf(3725.0, 804.9, 42.0, -3.0).map(Playback::clock))
        assertEquals(0.5f, Playback.Progress(50.0, 100.0).fraction)
        assertEquals(0f, Playback.Progress(50.0, null).fraction)
    }

    @Test fun `next episode and seasons`() {
        fun e(id: Long, s: Int, n: Int) = Episode(id, 1, s, n)
        val all = listOf(e(3, 2, 1), e(1, 1, 1), e(9, 0, 1), e(2, 1, 2), e(10, 0, 2))
        assertEquals(2L, Episodes.next(all, 1)?.id)
        assertEquals("across seasons", 3L, Episodes.next(all, 2)?.id)
        assertNull(Episodes.next(all, 3))
        assertEquals(10L, Episodes.next(all, 9)?.id)
        assertNull("specials do not lead into season 1", Episodes.next(all, 10))
        assertNull(Episodes.next(all, 77))
        assertEquals(listOf("Season 1", "Season 2", "Specials"), Episodes.seasons(all).map { it.label })
        fun w(id: Long, pos: Long, done: Int, at: String) = WatchRow("episode", id, pos, 100, done, at)
        assertEquals(1L, Episodes.toContinue(all, emptyList())?.id)
        assertEquals(2L, Episodes.toContinue(all, listOf(w(1, 100, 1, "a")))?.id)
        assertEquals(3L, Episodes.toContinue(all, listOf(w(2, 5, 0, "a"), w(3, 5, 0, "b")))?.id)
    }
}

class CapabilitiesTest {
    private val avc4k = Decoder("video/avc", true, 2160)
    private val hevc4k = Decoder("video/hevc", true, 2160, tenBit = true)
    private val aac = Decoder("audio/mp4a-latm", false, maxChannels = 8)

    @Test fun `a current phone`() {
        val c = Capabilities.declare(listOf(avc4k, hevc4k, aac, Decoder("video/av01", true, 2160), Decoder("audio/eac3", false)), DisplayHdr(hdr10 = true), startSecs = 90)
        assertEquals(listOf("h264", "hevc", "av1"), c.videoCodecs)
        assertEquals(listOf("aac", "eac3"), c.audioCodecs)
        assertEquals(2160, c.maxHeight)
        assertEquals(6, c.aacMaxChannels)
        assertTrue(c.hdr && c.hlsFmp4Hevc && c.altAudio)
        assertFalse(c.dolbyVision)
        assertEquals(90L, c.startSecs)
        assertNull(c.forceHls)
    }

    @Test fun `nothing is claimed that would not play`() {
        val nothing = Capabilities.declare(emptyList(), DisplayHdr())
        assertEquals(PlaybackRequest(), nothing)
        fun codecs(vararg d: Decoder) = Capabilities.declare(d.toList(), DisplayHdr(true, true)).videoCodecs
        assertEquals("8-bit only", listOf("h264"), codecs(avc4k, hevc4k.copy(tenBit = false)))
        assertEquals("software", listOf("h264"), codecs(avc4k, hevc4k.copy(hardware = false)))
        assertEquals("shorter than H.264", listOf("h264"), codecs(avc4k, hevc4k.copy(maxHeight = 1080)))
        assertFalse("SDR screen", Capabilities.declare(listOf(avc4k, hevc4k), DisplayHdr()).hdr)
        val dv = Decoder("video/dolby-vision", true, 2160, dolbyVisionSingleLayer = true)
        assertTrue(Capabilities.declare(listOf(avc4k, dv), DisplayHdr(dolbyVision = true)).dolbyVision)
        assertFalse(Capabilities.declare(listOf(avc4k, dv.copy(dolbyVisionSingleLayer = false)), DisplayHdr(dolbyVision = true)).dolbyVision)
        assertEquals(true, Capabilities.declare(emptyList(), DisplayHdr(), forceHls = true).forceHls)
    }
}

class EpgTest {
    private val now = Instant.parse("2026-03-01T20:10:00Z").epochSecond
    private fun p(a: String, b: String, t: String?) = Programme("c", "2026-03-01T${a}:00Z", "2026-03-01T${b}:00Z", t)

    @Test fun `times`() {
        assertEquals(now, Epg.parse("2026-03-01T20:10:00Z"))
        assertEquals(now, Epg.parse("2026-03-01T21:10:00+01:00"))
        assertEquals(now, Epg.parse("2026-03-01 20:10:00"))
        assertEquals(now, Epg.parse("2026-03-01T20:10:00.250Z"))
        assertNull(Epg.parse("tomorrow"))
        assertNull(Epg.parse(null))
        assertEquals("2026-03-01T20:10:00Z", Epg.iso(now))
    }

    @Test fun `a row always spans the window`() {
        val w = Epg.window(now)
        assertEquals("2026-03-01T20:00:00Z", w.fromIso)
        assertEquals("2026-03-01T23:00:00Z", w.toIso)
        assertEquals(6, w.halfHours.size)
        // Out of order, starting before the window, overlapping, running past it, one unreadable.
        val cells = Epg.cells(listOf(p("22:00", "23:30", "Late"), p("19:30", "20:30", "Now"), p("20:20", "21:00", null), Programme("c", "?", "?")), w)
        assertEquals(listOf("Now", "Untitled", "No information", "Late"), cells.map { it.title })
        assertEquals(180f, cells.map { it.minutes }.sum())
        cells.zipWithNext().forEach { (a, b) -> assertEquals(a.stopSecs, b.startSecs) }
        assertTrue(cells[0].isOn(now))
        assertEquals(1, Epg.cells(emptyList(), w).size)
        assertEquals(w.fromSecs + 7200, Epg.window(now, shiftHours = 2).fromSecs)
    }

    @Test fun `now, next, channel steps, recording`() {
        val ps = listOf(p("19:30", "20:30", "Now"), p("20:30", "21:00", "Next"))
        assertEquals("Now", Epg.onNow(ps, now)?.title)
        assertEquals("Next", Epg.nextAfter(ps, now)?.title)
        val chans = listOf(Channel(1, "a"), Channel(2, "b"), Channel(3, "c"))
        assertEquals(2L, Epg.step(chans, 1, 1)?.streamId)
        assertEquals("wraps", 3L, Epg.step(chans, 1, -1)?.streamId)
        assertEquals("a channel no longer listed", 1L, Epg.step(chans, 9, 1)?.streamId)
        assertNull(Epg.step(emptyList(), 1, 1))
        assertTrue(Epg.canRecord(ps[0], now))
        assertFalse(Epg.canRecord(p("18:00", "19:00", "Over"), now))
        assertFalse(Epg.canRecord(null, now))
        val input = Epg.recordingInput(chans[0], ps[0])
        assertEquals("2026-03-01T19:30:00Z", input.startUtc)
        val row = Recording("r", 1, startUtc = input.startUtc, stopUtc = input.stopUtc, status = "scheduled")
        assertTrue(Epg.isScheduled(listOf(row), input))
        assertFalse(Epg.isScheduled(listOf(row.copy(status = "cancelled")), input))
    }
}

class SubtitlesTest {
    @Test fun `cues, markup, overlap`() {
        val t = SubtitleTrack.parse(
            "\uFEFFWEBVTT\r\nKind: captions\r\n\r\nNOTE a --> b\r\nignored\r\n\r\n1\r\n00:01.000 --> 00:04.000 line:80%\r\n<v Ann>Hello &amp; <i>welcome</i>\r\nsecond line\r\n\r\n" +
                "01:00:00,500 --> 01:00:02,000\r\nLate\r\n\r\n00:00:03.000 --> 00:00:03.500\r\nOver\r\n\r\n00:00:09.000 --> 00:00:08.000\r\nbackwards",
        )
        assertEquals(3, t.size)
        assertEquals("", t.at(0.5))
        assertEquals("Hello & welcome\nsecond line", t.at(1.0))
        assertEquals("Hello & welcome\nsecond line\nOver", t.at(3.2))
        assertEquals("Hello & welcome\nsecond line", t.at(3.7))
        assertEquals("", t.at(4.0))
        assertEquals("Late", t.at(3601.0))
        assertEquals("", SubtitleTrack.parse("nonsense").at(1.0))
    }

    @Test fun `a long file finds its cue`() {
        val t = SubtitleTrack((0 until 5000).map { SubtitleTrack.Cue(it * 2.0, it * 2.0 + 1, "c$it") })
        assertEquals("c4321", t.at(8642.5))
        assertEquals("", t.at(8643.5))
    }

    @Test fun `language names`() {
        assertEquals(listOf("English", "English", "French", "French", "Unknown language", "Unknown language"), listOf("en", "eng", "fra", "fre", null, "und").map(::languageName))
        assertEquals("QQZ", languageName("qqz"))
    }
}

class ShelvesTest {
    private val movie = LibraryRow(1, "A", 2020, tmdbId = 5, contentRating = "PG", addedAt = "2026-01-01")
    private val show = LibraryRow(9, "S", tmdbId = 6, contentRating = "TV-MA", addedAt = "2026-01-02")
    private val lib = Library(listOf(movie), listOf(show))
    private val open = RatingGate(Policy())
    private fun w(kind: String, id: Long, at: String, show: Long? = null, pos: Long = 10, done: Int = 0) = WatchRow(kind, id, pos, 100, done, at, "t$id", show, "S")

    @Test fun `continue watching`() {
        val rows = listOf(w("movie", 1, "b"), w("episode", 2, "a", 9), w("episode", 3, "c", 9), w("episode", 4, "d", 9, done = 1), w("video", 5, "e"), w("movie", 6, "f", pos = 0))
        val cards = Shelves.continueWatching(rows, lib, open)
        assertEquals(listOf(Target.PlayEpisode(3, 9), Target.PlayMovie(1)), cards.map { it.target })
        assertEquals(0.1f, cards[0].progress)
        assertEquals("S", cards[0].title)
    }

    @Test fun `a capped profile sees only what it may play`() {
        val gate = RatingGate(Policy(kid = true))
        assertTrue(gate.allows("pg") && gate.allows("TV-Y7"))
        assertFalse(gate.allows("PG-13") || gate.allows(null) || gate.allows("NR"))
        assertTrue(RatingGate(Policy(maxContentRating = "R", kid = true)).allows("PG-13"))
        assertTrue("a cap off the ladder cannot be applied", RatingGate(Policy(maxContentRating = "18")).isOpen)
        val rows = listOf(w("movie", 1, "b"), w("movie", 99, "c"), w("episode", 3, "d", 9))
        val visible = Library(lib.movies.filter { gate.allows(it.contentRating) }, lib.shows.filter { gate.allows(it.contentRating) })
        assertEquals(listOf(Target.PlayMovie(1)), Shelves.continueWatching(rows, visible, gate).map { it.target })
        assertEquals(1, Shelves.suggestions(listOf(Suggestion(5, "A"), Suggestion(77, "Not here")), visible.movies, false, gate).size)
    }

    @Test fun `suggestions and recently added`() {
        val cards = Shelves.suggestions(listOf(Suggestion(5, "A"), Suggestion(77, "Not here")), lib.movies, false, open)
        assertEquals(listOf(Target.Movie(1), Target.NotInLibrary), cards.map { it.target })
        assertEquals(listOf("2020 -- PG"), Shelves.recentlyAdded(lib.movies, false).map { it.line2 })
    }

    @Test fun `live and recording rights`() {
        fun access(role: String = "user", iptv: Boolean = true, dvr: Boolean = true, policy: Policy = Policy()) =
            Access(Member("s", role = role), Limits(iptv, true, dvr), policy)
        assertTrue(access().live && access().recordings && !access().canRecord)
        assertTrue(access("admin").canRecord)
        assertFalse(access("admin", dvr = false).canRecord)
        assertFalse(access(iptv = false).live)
        assertFalse(access(policy = Policy(allowedSections = Sections(live = false))).live)
        assertFalse(access(policy = Policy(maxContentRating = "PG")).live)
    }
}

class ErrorsTest {
    @Test fun `a member never sees a code or a URL`() {
        val all = listOf(0, 400, 401, 403, 404, 409, 429, 500, 502, 503).map { memberMessage(ApiException(it, "some_code", "GET /api/x")) } +
            listOf("rating_blocked", "iptv_concurrency_limit", "source_unavailable", "transcoder_unavailable", "channel_offline_upstream").map { memberMessage(ApiException(403, it, "x")) } +
            memberMessage(IllegalStateException("boom"))
        all.forEach { assertFalse(it, it.contains("some_code") || it.contains("/api") || it.contains("boom") || it.contains("_")) }
        assertEquals("All live streams are in use. Stop one and try again.", memberMessage(ApiException(429, "iptv_concurrency_limit", "x")))
    }
}
