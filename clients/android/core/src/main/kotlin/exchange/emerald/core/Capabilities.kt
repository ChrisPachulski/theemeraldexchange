package exchange.emerald.core

/** One decoder of the device, reduced to what the grant asks about. The app
 *  fills these from MediaCodecList; the rules below stay testable off it. */
data class Decoder(
    val mime: String,
    val hardware: Boolean,
    val maxHeight: Int = 0,
    val maxChannels: Int = 0,
    val tenBit: Boolean = false,
    /** Dolby Vision profiles 5 or 8 (single layer), what the server can hand over. */
    val dolbyVisionSingleLayer: Boolean = false,
)

data class DisplayHdr(val hdr10: Boolean = false, val dolbyVision: Boolean = false)

object Capabilities {
    private const val AVC = "video/avc"
    private const val HEVC = "video/hevc"
    private const val AV1 = "video/av01"

    /**
     * What POST /api/media/playback is told. Everything claimed here makes the
     * server send that format untouched, so a claim needs a decoder behind it;
     * what is left out is re-encoded to H.264 and AAC instead.
     *
     * - "hevc" implies Main 10 on the server, so an 8-bit-only decoder is not one.
     * - One `max_height` covers every codec, so HEVC or AV1 decoders that stop
     *   short of the H.264 one are left out rather than over-promised.
     * - `hdr` needs an HDR10 screen: a decoder alone shows washed-out colour.
     * - `alt_audio` asks for further audio tracks as HLS renditions. The other
     *   option, `native_hls`, puts them in one MPEG-TS, where ExoPlayer's HLS
     *   extractor keeps a single track per codec.
     */
    fun declare(decoders: List<Decoder>, display: DisplayHdr, startSecs: Long = 0, forceHls: Boolean = false, altAudio: Boolean = true): PlaybackRequest {
        fun best(mime: String, ok: (Decoder) -> Boolean = { true }) = decoders.filter { it.mime == mime && ok(it) }.maxByOrNull { it.maxHeight }
        val height = (best(AVC)?.maxHeight ?: 0).coerceIn(1080, 2160)
        val hevc = best(HEVC) { it.hardware && it.tenBit && it.maxHeight >= height } != null
        val av1 = best(AV1) { it.hardware && it.maxHeight >= height } != null
        val aacChannels = decoders.filter { it.mime == "audio/mp4a-latm" }.maxOfOrNull { it.maxChannels } ?: 2
        return PlaybackRequest(
            // Matroska is never direct play on this server.
            containers = listOf("mp4"),
            videoCodecs = listOfNotNull("h264", "hevc".takeIf { hevc }, "av1".takeIf { av1 }),
            maxHeight = height,
            hdr = display.hdr10 && hevc,
            dolbyVision = display.dolbyVision && best("video/dolby-vision") { it.hardware && it.dolbyVisionSingleLayer } != null,
            audioCodecs = listOfNotNull("aac", "eac3".takeIf { best("audio/eac3") != null }, "ac3".takeIf { best("audio/ac3") != null }),
            aacMaxChannels = if (aacChannels >= 6) 6 else 2,
            hlsFmp4Hevc = hevc,
            altAudio = altAudio,
            startSecs = startSecs.takeIf { it > 0 },
            forceHls = true.takeIf { forceHls },
        )
    }
}
