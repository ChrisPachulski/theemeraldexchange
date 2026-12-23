package exchange.emerald.phone

import android.content.Context
import android.hardware.display.DisplayManager
import android.media.MediaCodecInfo
import android.media.MediaCodecInfo.CodecProfileLevel
import android.media.MediaCodecList
import android.os.Build
import android.view.Display
import exchange.emerald.core.Decoder
import exchange.emerald.core.DisplayHdr

/** What this phone can decode and show, read from the platform. The rules that
 *  turn it into a playback request are core's Capabilities. */
object DeviceFacts {
    fun decoders(): List<Decoder> = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
        .filter { !it.isEncoder }
        .flatMap { info -> info.supportedTypes.mapNotNull { type -> runCatching { describe(info, type) }.getOrNull() } }

    private fun describe(info: MediaCodecInfo, type: String): Decoder {
        val caps = info.getCapabilitiesForType(type)
        val profiles = caps.profileLevels.map { it.profile }
        val mime = type.lowercase()
        return Decoder(
            mime = mime,
            hardware = hardware(info),
            maxHeight = caps.videoCapabilities?.let { v -> listOf(2160 to 3840, 1440 to 2560, 1080 to 1920, 720 to 1280).firstOrNull { (h, w) -> v.isSizeSupported(w, h) }?.first } ?: 0,
            maxChannels = caps.audioCapabilities?.maxInputChannelCount ?: 0,
            tenBit = mime == "video/hevc" && CodecProfileLevel.HEVCProfileMain10 in profiles,
            // Profile 5 is dvhe.05 (Stn), profile 8 is dvhe.08 (St).
            dolbyVisionSingleLayer = mime == "video/dolby-vision" &&
                CodecProfileLevel.DolbyVisionProfileDvheStn in profiles && CodecProfileLevel.DolbyVisionProfileDvheSt in profiles,
        )
    }

    private fun hardware(info: MediaCodecInfo): Boolean =
        if (Build.VERSION.SDK_INT >= 29) info.isHardwareAccelerated
        else !info.name.startsWith("OMX.google.") && !info.name.startsWith("c2.android.")

    fun display(context: Context): DisplayHdr {
        val display = context.getSystemService(DisplayManager::class.java)?.getDisplay(Display.DEFAULT_DISPLAY)
        val types = if (Build.VERSION.SDK_INT >= 34) {
            display?.mode?.supportedHdrTypes
        } else {
            @Suppress("DEPRECATION")
            display?.hdrCapabilities?.supportedHdrTypes
        } ?: IntArray(0)
        return DisplayHdr(
            hdr10 = Display.HdrCapabilities.HDR_TYPE_HDR10 in types,
            dolbyVision = Display.HdrCapabilities.HDR_TYPE_DOLBY_VISION in types,
        )
    }
}
