package exchange.emerald.phone

import android.content.Context
import android.util.Rational
import androidx.annotation.OptIn
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.ForwardingPlayer
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.Tracks
import androidx.media3.common.VideoSize
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.HttpDataSource
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.hls.HlsMediaSource
import androidx.media3.exoplayer.hls.playlist.DefaultHlsPlaylistTracker
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.session.MediaSession
import exchange.emerald.core.ApiRequest
import exchange.emerald.core.CHANNEL_OFF_AIR
import exchange.emerald.core.PlaybackController
import exchange.emerald.core.PlayerPort
import exchange.emerald.core.Track
import exchange.emerald.core.languageName
import java.util.UUID
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import okhttp3.OkHttpClient

/** The engine reports a refused playlist as an HTTP status; the reason is in the body. */
@OptIn(UnstableApi::class)
private fun PlaybackException.isOffAir(): Boolean = generateSequence<Throwable>(this) { it.cause }
    .filterIsInstance<HttpDataSource.InvalidResponseCodeException>()
    .any { it.responseCode == 503 && CHANNEL_OFF_AIR in it.responseBody.decodeToString() }

/** The engine plus what the screen needs from it. */
interface VideoPort : PlayerPort {
    val playing: StateFlow<Boolean>
    val buffering: StateFlow<Boolean>
    val aspect: StateFlow<Rational>

    /** Null for a stand-in that draws nothing. */
    val player: Player?
    fun attach(controller: PlaybackController, title: () -> Pair<String, String>)
    fun release()
}

@OptIn(UnstableApi::class)
class ExoPort(private val context: Context, http: OkHttpClient) : VideoPort {
    override val playing = MutableStateFlow(false)
    override val buffering = MutableStateFlow(false)
    override val aspect = MutableStateFlow(Rational(16, 9))

    // The app's own HTTP client: no redirects, cleartext only to the typed
    // origin, and no bearer (stream URLs carry their token).
    private val data = OkHttpDataSource.Factory(http)
    private val exo = ExoPlayer.Builder(context)
        .setMediaSourceFactory(DefaultMediaSourceFactory(data))
        .setAudioAttributes(AudioAttributes.Builder().setUsage(C.USAGE_MEDIA).setContentType(C.AUDIO_CONTENT_TYPE_MOVIE).build(), true)
        .setHandleAudioBecomingNoisy(true)
        .build()
    override val player: Player get() = exo

    /** For transcode sessions. ExoPlayer calls a playlist stuck after 3.5 target
     *  durations without news, 7 s here; a busy server can take longer over a
     *  segment, so wait 30 s. (Channels keep the default: 7 s of nothing is
     *  a lost channel.) */
    private val sessions = HlsMediaSource.Factory(data).setPlaylistTrackerFactory { source, errors, parsers, cmcd ->
        DefaultHlsPlaylistTracker(source, errors, parsers, cmcd, 15.0)
    }

    private var controller: PlaybackController? = null
    private var title: () -> Pair<String, String> = { "" to "" }
    private var session: MediaSession? = null

    init {
        // Text inside the media stays off until it is picked.
        exo.trackSelectionParameters = exo.trackSelectionParameters.buildUpon().setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true).build()
        exo.addListener(object : Player.Listener {
            override fun onIsPlayingChanged(isPlaying: Boolean) { playing.value = isPlaying }
            override fun onPlaybackStateChanged(state: Int) {
                buffering.value = state == Player.STATE_BUFFERING
                if (state == Player.STATE_READY) controller?.onReady()
                if (state == Player.STATE_ENDED) controller?.onEnded()
            }
            override fun onPlayerError(error: PlaybackException) {
                if (error.errorCode == PlaybackException.ERROR_CODE_BEHIND_LIVE_WINDOW) {
                    exo.seekToDefaultPosition()
                    exo.prepare()
                } else {
                    controller?.onError(offAir = error.isOffAir())
                }
            }
            override fun onTracksChanged(tracks: Tracks) { controller?.onTracks(options(tracks, C.TRACK_TYPE_AUDIO), options(tracks, C.TRACK_TYPE_TEXT)) }
            override fun onVideoSizeChanged(size: VideoSize) {
                // Picture-in-picture accepts 1:2.39 to 2.39:1.
                if (size.width > 0 && size.height > 0) {
                    val r = (size.width * size.pixelWidthHeightRatio / size.height).coerceIn(0.42f, 2.38f)
                    aspect.value = Rational((r * 1000).toInt(), 1000)
                }
            }
        })
    }

    override fun attach(controller: PlaybackController, title: () -> Pair<String, String>) {
        this.controller = controller
        this.title = title
        session = MediaSession.Builder(context, TitleTimePlayer(exo, controller)).setId(UUID.randomUUID().toString()).build()
    }

    override val positionSecs get() = exo.currentPosition / 1000.0
    override val durationSecs get() = exo.duration.takeIf { it != C.TIME_UNSET && it > 0 }?.div(1000.0)
    override val wantsPlay get() = exo.playWhenReady

    override fun load(media: ApiRequest, isHls: Boolean, startSecs: Double, play: Boolean, live: Boolean) {
        val (name, line2) = title()
        val item = MediaItem.Builder()
            .setUri(media.url.toString())
            .setMediaMetadata(MediaMetadata.Builder().setTitle(name).setSubtitle(line2).build())
            .apply { if (isHls) setMimeType(MimeTypes.APPLICATION_M3U8) }
            .apply {
                // A transcode session's playlist has no end yet, so the player
                // takes it for live: keep it from adjusting speed to an edge.
                if (!live) setLiveConfiguration(MediaItem.LiveConfiguration.Builder().setMinPlaybackSpeed(1f).setMaxPlaybackSpeed(1f).build())
            }
            .build()
        // And start it where asked, not at that "live" edge.
        val startMs = (startSecs * 1000).toLong()
        when {
            live -> exo.setMediaItem(item)
            isHls -> exo.setMediaSource(sessions.createMediaSource(item), startMs)
            else -> exo.setMediaItem(item, startMs)
        }
        exo.playWhenReady = play
        exo.prepare()
    }

    override fun seekTo(secs: Double) = exo.seekTo((secs * 1000).toLong())
    override fun play() {
        // A paused channel has moved on: rejoin it at the edge.
        if (exo.isCurrentMediaItemLive && controller?.state?.value?.isLive == true) exo.seekToDefaultPosition()
        exo.play()
    }
    override fun pause() = exo.pause()
    override fun stop() {
        exo.stop()
        exo.clearMediaItems()
    }

    override fun release() {
        session?.release()
        session = null
        controller = null
        exo.release()
    }

    // ---- tracks ----

    private fun options(tracks: Tracks, type: Int): List<Track> {
        val all = tracks.groups.withIndex().filter { (_, g) -> g.type == type && (0 until g.length).any(g::isTrackSupported) }
            // A placeholder the HLS extractor adds when a playlist does not rule captions out.
            .filter { (_, g) -> g.getTrackFormat(0).let { it.sampleMimeType != MimeTypes.APPLICATION_CEA608 || it.label != null || it.language != null } }
        return all.mapIndexed { n, (i, g) ->
            val f = g.getTrackFormat(0)
            val language = languageName(f.language)
            val name = f.label?.takeIf { it.isNotBlank() && it != f.language } ?: language.takeIf { f.language != null } ?: "Track ${n + 1}"
            val channels = when (f.channelCount) { 6 -> "5.1"; 8 -> "7.1"; else -> null }
            Track("$i", listOfNotNull(name, channels).joinToString(" -- "), g.isSelected)
        }
    }

    private fun group(id: String): Tracks.Group? = id.toIntOrNull()?.let(exo.currentTracks.groups::getOrNull)

    override fun selectAudio(id: String) {
        val g = group(id) ?: return
        exo.trackSelectionParameters = exo.trackSelectionParameters.buildUpon()
            .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, 0))
            // For the next session or episode, whose tracks are other objects.
            .setPreferredAudioLanguage(g.getTrackFormat(0).language)
            .build()
    }

    override fun selectText(id: String?) {
        val g = id?.let(::group)
        exo.trackSelectionParameters = exo.trackSelectionParameters.buildUpon()
            .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, g == null)
            .clearOverridesOfType(C.TRACK_TYPE_TEXT)
            .apply { if (g != null) setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, 0)) }
            .build()
    }
}

/** What headset buttons, the lock screen and picture-in-picture talk to: title
 *  time instead of session time, and every move through the controller. */
@OptIn(UnstableApi::class)
private class TitleTimePlayer(player: Player, private val c: PlaybackController) : ForwardingPlayer(player) {
    private val live get() = c.state.value.isLive

    override fun getAvailableCommands(): Player.Commands = super.getAvailableCommands().buildUpon()
        .addAll(COMMAND_SEEK_TO_NEXT, COMMAND_SEEK_TO_PREVIOUS)
        .removeIf(COMMAND_SEEK_IN_CURRENT_MEDIA_ITEM, live)
        .build()
    override fun isCommandAvailable(command: Int) = availableCommands.contains(command)
    override fun getCurrentPosition() = if (live) super.getCurrentPosition() else (c.progress().positionSecs * 1000).toLong()
    override fun getContentPosition() = currentPosition
    override fun getDuration() = if (live) C.TIME_UNSET else c.progress().durationSecs?.let { (it * 1000).toLong() } ?: C.TIME_UNSET
    override fun getContentDuration() = duration
    override fun seekTo(positionMs: Long) = c.seekTo(positionMs / 1000.0)
    override fun seekTo(mediaItemIndex: Int, positionMs: Long) = c.seekTo(positionMs / 1000.0)
    override fun seekBack() = c.seekBy(-10.0)
    override fun seekForward() = c.seekBy(10.0)
    override fun seekToNext() = if (live) c.zap(1) else c.next()
    override fun seekToPrevious() = if (live) c.zap(-1) else c.seekTo(0.0)
}
