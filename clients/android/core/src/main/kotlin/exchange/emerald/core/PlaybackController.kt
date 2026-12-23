package exchange.emerald.core

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** What can be played. */
sealed interface Playable {
    /** [startSecs] null resumes from the server's saved position. */
    data class Title(val kind: TitleKind, val id: Long, val name: String, val startSecs: Long? = null) : Playable
    data class Live(val channel: Channel, val channels: List<Channel>) : Playable
    data class Recorded(val recording: Recording) : Playable
}

data class Track(val id: String, val label: String, val selected: Boolean = false)

/** The media engine, as the controller needs it. The app implements it with
 *  ExoPlayer. Positions are on the engine's own clock. */
interface PlayerPort {
    val positionSecs: Double

    /** What the engine can reach now; null when unknown. */
    val durationSecs: Double?

    /** The member wants it playing, whether or not it is buffering. */
    val wantsPlay: Boolean
    fun load(media: ApiRequest, isHls: Boolean, startSecs: Double, play: Boolean, live: Boolean)
    fun seekTo(secs: Double)
    fun play()
    fun pause()
    fun stop()
    fun selectAudio(id: String)

    /** A text track inside the media, or null for none. */
    fun selectText(id: String?)
}

data class PlayState(
    val phase: Phase = Phase.PREPARING,
    val item: Playable? = null,
    val title: String = "",
    val line2: String = "",
    val message: String = "",
    val next: Episode? = null,
    val audio: List<Track> = emptyList(),
    val subtitles: List<Track> = emptyList(),
    /** This session offers one language although the title may have more: the
     *  server adds the others only to a session that starts at the beginning. */
    val audioLimited: Boolean = false,
) {
    enum class Phase { PREPARING, READY, STILL_WATCHING, FAILED, ENDED, SUSPENDED }

    val isLive get() = item is Playable.Live
    val canSeek get() = !isLive
}

/**
 * One player's worth of server-side lifecycle: grant, heartbeat, progress,
 * offset seeks, next episode, retry and stop, for library titles, live channels
 * and recordings. Runs on one thread ([scope]'s dispatcher). [detached] outlives
 * the player screen, for the calls that end a session.
 */
class PlaybackController(
    private val api: Api,
    private val port: PlayerPort,
    private val scope: CoroutineScope,
    private val detached: CoroutineScope,
    /** This device's capabilities; `safe` asks for the H.264/AAC baseline. */
    private val declare: (safe: Boolean) -> PlaybackRequest,
) {
    private val _state = MutableStateFlow(PlayState())
    val state: StateFlow<PlayState> = _state.asStateFlow()

    private var grant: PlaybackGrant? = null
    private var liveSession: String? = null
    private var offset = 0L
    private var pendingStart = 0L
    private var ready = false
    private var failures = 0
    private var safe = false
    private var advances = 0
    private var resumePlaying = true

    private var work: Job? = null
    private var meta: Job? = null
    private var beat: Job? = null
    private var steady: Job? = null

    private var episodes: List<Episode> = emptyList()
    private var sidecars: List<SidecarRow> = emptyList()
    private var textTracks: List<Track> = emptyList()
    private var subtitleId = OFF
    private var subtitleLabel: String? = null
    private var subtitleJob: Job? = null
    private var subtitle: SubtitleTrack? = null
    private var duration: Double? = null

    // ---- opening ----

    fun open(item: Playable) = open(item, wantSubtitle = null)

    private fun open(item: Playable, wantSubtitle: String?) {
        endSession()
        pendingStart = 0
        safe = false
        meta?.cancel()
        episodes = emptyList()
        sidecars = emptyList()
        duration = null
        failures = 0
        clearSubtitle()
        subtitleLabel = wantSubtitle
        _state.value = when (item) {
            is Playable.Title -> PlayState(item = item, title = item.name)
            is Playable.Live -> PlayState(item = item, title = item.channel.name)
            is Playable.Recorded -> PlayState(item = item, title = item.recording.title, line2 = item.recording.channelName)
        }
        when (item) {
            is Playable.Title -> {
                meta = scope.launch { describe(item) }
                work = scope.launch {
                    val start = item.startSecs ?: savedPosition(item)
                    begin(start, play = true)
                }
            }
            is Playable.Live -> tune(play = true, settle = 0)
            is Playable.Recorded -> work = scope.launch { begin(0, play = true) }
        }
    }

    private suspend fun savedPosition(t: Playable.Title): Long = try {
        val rows = api.call<WatchList>(api.requests.watch()).items
        Playback.resumeStart(rows.firstOrNull { it.mediaKind == t.kind.wire && it.mediaId == t.id })
    } catch (_: ApiException) {
        0
    }

    /** Name, next episode and stored subtitles. Playback does not wait for it. */
    private suspend fun describe(t: Playable.Title) {
        try {
            if (t.kind == TitleKind.EPISODE) {
                val e = api.call<Episode>(api.requests.episode(t.id))
                _state.update { it.copy(line2 = "${e.label} -- ${e.name}") }
                episodes = api.call<EpisodeList>(api.requests.showEpisodes(e.showId)).items
                _state.update { it.copy(next = Episodes.next(episodes, t.id)) }
            }
        } catch (_: ApiException) {
            // The title still plays; it just has no "next".
        }
        try {
            sidecars = api.call<SidecarList>(api.requests.sidecars(t.kind, t.id)).items
            publishSubtitles()
        } catch (_: ApiException) {
        }
    }

    // ---- a session ----

    private suspend fun begin(startSecs: Long, play: Boolean) {
        pendingStart = startSecs
        ready = false
        _state.update { it.copy(phase = PlayState.Phase.PREPARING, message = "", audio = emptyList(), audioLimited = false) }
        try {
            when (val item = _state.value.item) {
                is Playable.Title -> beginTitle(item, startSecs, play)
                is Playable.Live -> {
                    val g = claim({ api.call<StreamGrant>(api.requests.liveGrant(item.channel.streamId)) }) { it.sessionId?.let(::releaseLive) }
                    liveSession = g.sessionId
                    load(g.url, isHls = g.delivery == "hls", 0.0, play, live = true)
                }
                is Playable.Recorded -> {
                    val g = api.call<StreamGrant>(api.requests.recordingGrant(item.recording.id))
                    load(g.url, isHls = g.delivery == "hls", startSecs.toDouble(), play, live = false)
                }
                null -> return
            }
        } catch (e: ApiException) {
            failed(memberMessage(e))
        }
    }

    private suspend fun beginTitle(item: Playable.Title, startSecs: Long, play: Boolean) {
        val body = declare(safe).copy(startSecs = startSecs.takeIf { it > 0 })
        val g = claim({ api.call<PlaybackGrant>(api.requests.playback(item.kind, item.id, body)) }) { it.stopUrl?.let(::stopSession) }
        grant = g
        offset = if (g.isHls) startSecs else 0
        duration = g.durationSecs ?: duration
        publishSubtitles()
        val sub = g.subtitle
        if (sub != null && sub.forced && subtitleId == OFF && subtitleLabel == null) selectSubtitle(SESSION)
        load(g.url, g.isHls, if (g.isHls) 0.0 else startSecs.toDouble(), play, live = false)
        beat = scope.launch { beats(g) }
    }

    private fun load(url: String, isHls: Boolean, startSecs: Double, play: Boolean, live: Boolean) {
        val media = api.requests.media(url) ?: return failed(memberMessage(ApiException(200, "unreadable_response", "media")))
        port.load(media, isHls, startSecs, play, live)
    }

    /** Run [call]; if this session is abandoned meanwhile, still wait for the
     *  answer and [undo] it, so the transcoder slot or tuner is not left taken. */
    private suspend fun <T> claim(call: suspend () -> T, undo: (T) -> Unit): T {
        val running = detached.async { runCatching { call() } }
        try {
            return running.await().getOrThrow()
        } catch (e: CancellationException) {
            detached.launch { running.await().onSuccess(undo) }
            throw e
        }
    }

    private suspend fun beats(g: PlaybackGrant) {
        while (true) {
            delay(Playback.HEARTBEAT_MS)
            if (port.wantsPlay) report()
            val beatRequest = g.heartbeatUrl?.let(api.requests::heartbeat) ?: continue
            try {
                api.text(beatRequest)
            } catch (e: ApiException) {
                // Only a definite 404 means the session was reaped. Anything else
                // may be the network, and the next beat will tell.
                if (e.status == 404) {
                    val at = progress().positionSecs.toLong()
                    val play = port.wantsPlay
                    grant = grant?.copy(stopUrl = null)
                    scope.launch { restart(at, play) }
                    return
                }
            }
        }
    }

    private fun restart(atSecs: Long, play: Boolean) {
        endSession(save = false)
        work = scope.launch { begin(atSecs, play) }
    }

    /** Free the server's side of what is playing. Safe to call twice. */
    private fun endSession(save: Boolean = true) {
        work?.cancel()
        beat?.cancel()
        steady?.cancel()
        if (ready) pendingStart = progress().positionSecs.toLong()
        if (save) report()
        port.stop()
        grant?.stopUrl?.let(::stopSession)
        liveSession?.let(::releaseLive)
        grant = null
        liveSession = null
        ready = false
    }

    private fun stopSession(url: String) {
        api.requests.stop(url)?.let { detached.launch { api.quiet(it) } }
    }

    private fun releaseLive(id: String) {
        detached.launch { api.quiet(api.requests.releaseLive(id)) }
    }

    // ---- progress ----

    fun progress(): Playback.Progress {
        val g = grant
        return when {
            !ready -> Playback.Progress(pendingStart.toDouble(), duration)
            g == null -> Playback.Progress(port.positionSecs, port.durationSecs)
            else -> Playback.progress(g.isHls, g.durationSecs, offset, port.positionSecs, port.durationSecs)
        }
    }

    private fun report(completed: Boolean? = null) {
        val item = _state.value.item as? Playable.Title ?: return
        if (!ready || grant == null) return
        val p = progress()
        if (p.positionSecs < 1) return
        val done = completed ?: p.completed
        val body = Playback.watchBody(item.kind, item.id, if (completed == true) p.copy(positionSecs = p.durationSecs ?: p.positionSecs) else p, done)
        detached.launch { api.quiet(api.requests.saveWatch(body)) }
    }

    // ---- what the engine tells us ----

    fun onReady() {
        if (ready) return
        ready = true
        // A minute of playing well forgives earlier trouble.
        steady = scope.launch { delay(STEADY_MS); failures = 0 }
        val limited = grant?.isHls == true && offset > 0
        _state.update { it.copy(phase = PlayState.Phase.READY, audioLimited = limited) }
    }

    fun onTracks(audio: List<Track>, text: List<Track>) {
        textTracks = text
        _state.update { it.copy(audio = audio) }
        publishSubtitles()
    }

    fun onEnded() {
        when (_state.value.item) {
            is Playable.Live -> onError()
            is Playable.Title -> {
                report(completed = true)
                ready = false // the final save is done; do not repeat it with a later position
                val next = _state.value.next
                when {
                    next == null -> finish()
                    ++advances >= STILL_WATCHING_AFTER -> {
                        endSession(save = false)
                        _state.update { it.copy(phase = PlayState.Phase.STILL_WATCHING) }
                    }
                    else -> playNext()
                }
            }
            else -> finish()
        }
    }

    private fun finish() {
        endSession(save = false)
        _state.update { it.copy(phase = PlayState.Phase.ENDED) }
    }

    /** Try again where we were: at once for a title, with a growing pause for a
     *  channel. A title that never started, or failed twice, is asked for in the
     *  plain H.264/AAC profile in case a decoder claimed too much. Then give up
     *  and say so. [offAir]: the server said the channel is off the air, which
     *  trying again now will not change. */
    fun onError(offAir: Boolean = false) {
        val live = _state.value.isLive
        if (live && offAir) {
            endSession()
            return failed(memberMessage(ApiException(503, CHANNEL_OFF_AIR, "live")))
        }
        val play = port.wantsPlay
        safe = safe || !ready || failures > 0
        endSession()
        if (failures >= (if (live) 3 else 2)) {
            return failed(if (live) "The channel stopped sending video." else "This phone couldn't play the title.")
        }
        failures++
        if (live) tune(play = true, settle = 1000L shl (failures - 1)) else work = scope.launch { begin(pendingStart, play) }
    }

    private fun failed(message: String) {
        beat?.cancel()
        _state.update { it.copy(phase = PlayState.Phase.FAILED, message = message) }
    }

    // ---- what the member does ----

    fun retry() {
        touched()
        failures = 0
        restart(progress().positionSecs.toLong(), play = true)
    }

    fun playPause() {
        touched()
        if (port.wantsPlay) { port.pause(); report() } else port.play()
    }

    /** Any deliberate act restarts the "still watching" count. */
    fun touched() {
        advances = 0
    }

    fun seekBy(secs: Double) = seekTo(progress().positionSecs + secs)

    fun seekTo(titleSecs: Double) {
        touched()
        if (!_state.value.canSeek) return
        if (!ready) {
            // Still preparing: ask for the new place instead.
            if (_state.value.phase == PlayState.Phase.PREPARING) restart(titleSecs.coerceAtLeast(0.0).toLong(), play = true)
            return
        }
        val g = grant
        when (val s = Playback.planSeek(g?.isHls == true, titleSecs, offset, port.durationSecs, progress().durationSecs)) {
            is Playback.Seek.InPlayer -> port.seekTo(s.secs)
            is Playback.Seek.NewSession -> restart(s.secs, port.wantsPlay)
        }
    }

    /** The Next button, and Continue on "still watching". */
    fun next() {
        touched()
        playNext()
    }

    private fun playNext() {
        val next = _state.value.next ?: return
        val show = (_state.value.item as? Playable.Title)?.name.orEmpty()
        open(Playable.Title(TitleKind.EPISODE, next.id, show, startSecs = 0), subtitleLabel)
    }

    /** Channel up (+1) and down (-1). */
    fun zap(step: Int) {
        val live = _state.value.item as? Playable.Live ?: return
        val to = Epg.step(live.channels, live.channel.streamId, step) ?: return
        endSession()
        failures = 0
        _state.value = PlayState(item = live.copy(channel = to), title = to.name)
        // Let a run of taps land on one channel instead of opening each.
        tune(play = true, settle = ZAP_SETTLE_MS)
    }

    private fun tune(play: Boolean, settle: Long) {
        _state.update { it.copy(phase = PlayState.Phase.PREPARING, message = "") }
        work = scope.launch {
            delay(settle)
            begin(0, play)
        }
    }

    // ---- audio and subtitles ----

    fun selectAudio(id: String) {
        touched()
        port.selectAudio(id)
    }

    private fun subtitleChoices(): List<Track> = buildList {
        add(Track(OFF, "Off"))
        grant?.subtitle?.let { add(Track(SESSION, languageName(it.language) + if (it.forced) " (forced)" else "")) }
        sidecars.forEachIndexed { i, s -> add(Track("$FILE$i", languageName(s.language) + " (downloaded)")) }
        textTracks.forEach { add(it.copy(id = TEXT + it.id)) }
    }.map { it.copy(selected = it.id == subtitleId) }

    private fun publishSubtitles() {
        var choices = subtitleChoices()
        // Carry the last pick over to the next episode when it has it too.
        val want = subtitleLabel
        if (subtitleId == OFF && want != null) {
            choices.firstOrNull { it.label == want && it.id != OFF }?.let {
                selectSubtitle(it.id)
                choices = subtitleChoices()
            }
        }
        _state.update { it.copy(subtitles = choices) }
    }

    private fun clearSubtitle() {
        subtitleJob?.cancel()
        subtitleId = OFF
        subtitleLabel = null
        subtitle = null
        textTracks = emptyList()
    }

    fun selectSubtitle(id: String) {
        val choice = subtitleChoices().firstOrNull { it.id == id } ?: return
        subtitleJob?.cancel()
        subtitle = null
        subtitleId = id
        subtitleLabel = choice.label.takeIf { id != OFF }
        port.selectText(if (id.startsWith(TEXT)) id.removePrefix(TEXT) else null)
        val file = when {
            id == SESSION -> grant?.subtitle?.url?.let(api.requests::sessionSubtitle)
            id.startsWith(FILE) -> sidecars.getOrNull(id.removePrefix(FILE).toInt())?.url?.let(api.requests::sidecarFile)
            else -> null
        }
        if (file != null) subtitleJob = scope.launch { fetchSubtitle(file) }
        _state.update { it.copy(subtitles = subtitleChoices(), message = "") }
    }

    /** The transcoder extracts a session's sidecar while it plays: 404 for a while. */
    private suspend fun fetchSubtitle(file: ApiRequest) {
        repeat(SUBTITLE_TRIES) {
            try {
                subtitle = SubtitleTrack.parse(api.text(file))
                return
            } catch (e: ApiException) {
                if (e.status != 404 && e.status != 0) return subtitleFailed()
            }
            delay(SUBTITLE_RETRY_MS)
        }
        subtitleFailed()
    }

    private fun subtitleFailed() {
        subtitleId = OFF
        subtitleLabel = null
        _state.update { it.copy(subtitles = subtitleChoices(), message = "Those subtitles couldn't be loaded.") }
    }

    /** The sidecar line to show now, or "". */
    fun caption(): String = if (ready) subtitle?.at(progress().positionSecs).orEmpty() else ""

    // ---- leaving and coming back ----

    /** The app left the screen and is not in picture-in-picture: save the place
     *  and give the transcoder slot or tuner back. */
    fun suspend() {
        val phase = _state.value.phase
        if (phase != PlayState.Phase.READY && phase != PlayState.Phase.PREPARING) return
        resumePlaying = _state.value.isLive
        endSession()
        _state.update { it.copy(phase = PlayState.Phase.SUSPENDED) }
    }

    /** Back on screen: a title waits paused where it was, a channel plays. */
    fun resume() {
        if (_state.value.phase != PlayState.Phase.SUSPENDED) return
        failures = 0
        restart(pendingStart, resumePlaying)
    }

    fun close() {
        meta?.cancel()
        subtitleJob?.cancel()
        endSession()
    }

    private companion object {
        const val OFF = "off"
        const val SESSION = "session"
        const val FILE = "file:"
        const val TEXT = "text:"
        const val STILL_WATCHING_AFTER = 3
        const val STEADY_MS = 60_000L
        const val ZAP_SETTLE_MS = 350L
        const val SUBTITLE_TRIES = 20
        const val SUBTITLE_RETRY_MS = 3000L
    }
}
