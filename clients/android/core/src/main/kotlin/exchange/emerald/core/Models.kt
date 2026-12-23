package exchange.emerald.core

import kotlinx.serialization.EncodeDefault
import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

// Wire types, named and nulled as contract/openapi.json has them. Fields this
// client does not read are left out; unknown keys are ignored.

val WireJson = Json {
    ignoreUnknownKeys = true
    explicitNulls = false
    coerceInputValues = true
}

@Serializable data class ErrorBody(val error: String? = null, val reason: String? = null)

@Serializable data class Ok(val ok: Boolean = false)

// ---- bootstrap, auth ----

@Serializable
data class ServerVersion(
    @SerialName("server_id") val serverId: String,
    val release: String = "",
    @SerialName("accepting_device_pairs") val acceptingDevicePairs: Boolean = true,
)

@Serializable
data class Limits(
    val iptvEnabled: Boolean = false,
    val mediaEnabled: Boolean = false,
    val dvrEnabled: Boolean = false,
)

@Serializable data class LinkStartBody(
    @SerialName("device_id") val deviceId: String,
    @SerialName("device_name") val deviceName: String,
    @SerialName("device_platform") val devicePlatform: String,
)

@Serializable
data class LinkStarted(
    val code: String,
    @SerialName("verify_url") val verifyUrl: String = "",
    @SerialName("expires_in") val expiresIn: Long = 600,
    val interval: Long = 2,
)

@Serializable data class LinkPollBody(val code: String, @SerialName("device_id") val deviceId: String)

/** `pending`, `denied` with a reason, or `authorized` with the token. */
@Serializable
data class LinkPolled(
    val status: String,
    val reason: String? = null,
    val token: String? = null,
    @SerialName("server_id") val serverId: String? = null,
    val user: Member? = null,
)

@Serializable
data class Member(val sub: String, val username: String = "", val role: String = "user") {
    val isAdmin get() = role == "admin"
}

@Serializable data class Me(val user: Member)

@Serializable data class Sections(val live: Boolean = true, val downloads: Boolean = true, val arr: Boolean = true)

@Serializable
data class Policy(
    val maxContentRating: String? = null,
    val allowedSections: Sections? = null,
    val kid: Boolean = false,
)

@Serializable
data class Device(
    val jti: String,
    @SerialName("device_id") val deviceId: String = "",
    @SerialName("device_name") val deviceName: String = "",
    @SerialName("is_current") val isCurrent: Boolean? = null,
)

@Serializable data class DeviceList(val devices: List<Device>)

// ---- library ----

@Serializable
data class LibraryRow(
    val id: Long,
    val title: String,
    val year: Int? = null,
    val overview: String? = null,
    @SerialName("tmdb_id") val tmdbId: Long? = null,
    @SerialName("poster_path") val posterPath: String? = null,
    @SerialName("content_rating") val contentRating: String? = null,
    @SerialName("added_at") val addedAt: String = "",
)

@Serializable data class LibraryPage(val items: List<LibraryRow>, val total: Int = items.size)

@Serializable
data class Episode(
    val id: Long,
    @SerialName("show_id") val showId: Long,
    val season: Int,
    val episode: Int,
    val title: String? = null,
    @SerialName("air_date") val airDate: String? = null,
    @SerialName("file_info") val fileInfo: FileInfo? = null,
) {
    val label get() = "S$season · E$episode"
    val name get() = title?.takeIf(String::isNotBlank) ?: "Episode $episode"
}

@Serializable
data class FileInfo(
    @SerialName("duration_secs") val durationSecs: Long? = null,
    @SerialName("video_height") val videoHeight: Int? = null,
    val audio: List<FileAudio> = emptyList(),
)

@Serializable data class FileAudio(val language: String? = null, val codec: String? = null, val channels: Int? = null)

@Serializable data class EpisodeList(val items: List<Episode>)

@Serializable
data class WatchRow(
    @SerialName("media_kind") val mediaKind: String,
    @SerialName("media_id") val mediaId: Long,
    @SerialName("position_secs") val positionSecs: Long = 0,
    @SerialName("duration_secs") val durationSecs: Long? = null,
    /** 0 or 1 on the wire. */
    val completed: Int = 0,
    @SerialName("watched_at") val watchedAt: String = "",
    val title: String? = null,
    @SerialName("show_id") val showId: Long? = null,
    @SerialName("show_title") val showTitle: String? = null,
    @SerialName("show_tmdb_id") val showTmdbId: Long? = null,
    @SerialName("movie_tmdb_id") val movieTmdbId: Long? = null,
    @SerialName("poster_path") val posterPath: String? = null,
    val season: Int? = null,
    val episode: Int? = null,
) {
    val isCompleted get() = completed != 0
}

@Serializable data class WatchList(val items: List<WatchRow>)

@OptIn(ExperimentalSerializationApi::class)
@Serializable
data class WatchUpsert(
    @SerialName("media_kind") val mediaKind: String,
    @SerialName("media_id") val mediaId: Long,
    @SerialName("position_secs") val positionSecs: Long,
    @SerialName("duration_secs") val durationSecs: Long? = null,
    @EncodeDefault val completed: Boolean = false,
)

@Serializable
data class Suggestion(
    /** A TMDB id: suggestions are mostly titles the household does not have. */
    val id: Long,
    val title: String = "",
    val overview: String? = null,
    val posterPath: String? = null,
)

@Serializable data class Suggestions(val source: String = "", val items: List<Suggestion> = emptyList())

// ---- playback ----

@OptIn(ExperimentalSerializationApi::class)
@Serializable
data class PlaybackRequest(
    @EncodeDefault val containers: List<String> = listOf("mp4"),
    @EncodeDefault @SerialName("video_codecs") val videoCodecs: List<String> = listOf("h264"),
    @EncodeDefault @SerialName("max_height") val maxHeight: Int = 1080,
    @EncodeDefault val hdr: Boolean = false,
    @EncodeDefault @SerialName("dolby_vision") val dolbyVision: Boolean = false,
    @EncodeDefault @SerialName("audio_codecs") val audioCodecs: List<String> = listOf("aac"),
    @EncodeDefault @SerialName("aac_max_channels") val aacMaxChannels: Int = 2,
    @EncodeDefault @SerialName("hls_fmp4_hevc") val hlsFmp4Hevc: Boolean = false,
    @EncodeDefault @SerialName("alt_audio") val altAudio: Boolean = true,
    @SerialName("start_secs") val startSecs: Long? = null,
    @SerialName("force_hls") val forceHls: Boolean? = null,
)

@Serializable data class GrantSubtitle(val url: String, val language: String? = null, val forced: Boolean = false)

@Serializable
data class PlaybackGrant(
    /** `progressive` (the file itself) or `hls` (a transcode session). */
    val delivery: String,
    val url: String,
    val durationSecs: Double? = null,
    val heartbeatUrl: String? = null,
    val stopUrl: String? = null,
    val sessionId: String? = null,
    val subtitle: GrantSubtitle? = null,
) {
    val isHls get() = delivery == "hls"
}

@Serializable data class SidecarRow(val language: String, val source: String, val url: String)

@Serializable data class SidecarList(val items: List<SidecarRow>)

// ---- live TV ----

@Serializable data class IptvCategory(@SerialName("category_id") val categoryId: Long, val name: String)

@Serializable
data class Programme(
    @SerialName("channel_id") val channelId: String = "",
    @SerialName("start_utc") val startUtc: String,
    @SerialName("stop_utc") val stopUtc: String,
    val title: String? = null,
    val description: String? = null,
)

/** One guide row: a channel and its programmes in the asked window. */
@Serializable
data class Channel(
    @SerialName("stream_id") val streamId: Long,
    val name: String,
    val num: Int? = null,
    @SerialName("stream_icon") val icon: String? = null,
    val programmes: List<Programme> = emptyList(),
)

@Serializable data class StreamGrant(val url: String, val delivery: String, val sessionId: String? = null)

@Serializable
data class Recording(
    val id: String,
    @SerialName("channel_stream_id") val channelStreamId: Long,
    @SerialName("channel_name") val channelName: String = "",
    val title: String = "",
    @SerialName("start_utc") val startUtc: String,
    @SerialName("stop_utc") val stopUtc: String,
    val status: String,
    @SerialName("file_path") val filePath: String? = null,
) {
    val isPlayable get() = status == "completed" && !filePath.isNullOrEmpty()
}

@Serializable data class RecordingList(val recordings: List<Recording>)

@Serializable data class RecordingOne(val recording: Recording)

@Serializable
data class RecordingInput(
    @SerialName("channel_stream_id") val channelStreamId: Long,
    @SerialName("channel_name") val channelName: String,
    val title: String,
    @SerialName("start_utc") val startUtc: String,
    @SerialName("stop_utc") val stopUtc: String,
)

/** Movie or episode: the kinds this client plays from the library. */
enum class TitleKind(val wire: String) { MOVIE("movie"), EPISODE("episode") }
