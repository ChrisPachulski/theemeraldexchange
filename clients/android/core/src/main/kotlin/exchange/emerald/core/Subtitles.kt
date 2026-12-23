package exchange.emerald.core

import java.util.Locale

/**
 * WebVTT sidecars, parsed and shown by the app itself in title time. The server
 * times them against the whole title while a transcode session's clock starts at
 * its offset, so handing them to the player would mean re-timing the file for
 * every session; this way a pick also needs no re-prepare and survives a seek
 * that starts a new session.
 */
class SubtitleTrack(cues: List<Cue>) {
    data class Cue(val startSecs: Double, val endSecs: Double, val text: String)

    private val cues = cues.sortedBy { it.startSecs }
    // The longest cue bounds how far back a cue still showing can have started.
    private val longest = cues.maxOfOrNull { it.endSecs - it.startSecs } ?: 0.0
    val size get() = cues.size

    /** What is on screen at [titleSecs]; simultaneous cues are stacked. */
    fun at(titleSecs: Double): String {
        var i = cues.binarySearchBy(titleSecs) { it.startSecs }.let { if (it < 0) -it - 2 else it }
        while (i + 1 < cues.size && cues[i + 1].startSecs <= titleSecs) i++
        val on = ArrayDeque<String>()
        while (i >= 0 && cues[i].startSecs >= titleSecs - longest) {
            if (titleSecs < cues[i].endSecs) on.addFirst(cues[i].text)
            i--
        }
        return on.joinToString("\n")
    }

    companion object {
        private val TIMING = Regex("^((?:\\d+:)?\\d{1,2}:\\d{2}[.,]\\d{1,3})\\s+-->\\s+((?:\\d+:)?\\d{1,2}:\\d{2}[.,]\\d{1,3})")
        private val TAG = Regex("<[^>]*>")

        fun parse(vtt: String): SubtitleTrack {
            val cues = mutableListOf<Cue>()
            var timing: MatchResult? = null
            val text = StringBuilder()
            fun flush() {
                val t = timing ?: return
                timing = null
                val from = secs(t.groupValues[1])
                val to = secs(t.groupValues[2])
                val body = text.toString().trim()
                if (to > from && body.isNotEmpty()) cues += Cue(from, to, body)
            }
            (vtt.removePrefix("\uFEFF").lineSequence() + "").forEach { raw ->
                val line = raw.trimEnd('\r')
                val m = TIMING.find(line.trimStart())
                when {
                    m != null -> { flush(); timing = m; text.clear() }
                    line.isBlank() -> flush()
                    timing != null -> text.append(unescape(line.replace(TAG, ""))).append('\n')
                }
            }
            return SubtitleTrack(cues)
        }

        private fun secs(stamp: String): Double =
            stamp.replace(',', '.').split(':').fold(0.0) { acc, part -> acc * 60 + part.toDouble() }

        private fun unescape(s: String) = s.replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ")
            .replace("&lrm;", "").replace("&rlm;", "").replace("&amp;", "&")
    }
}

private val ISO3 by lazy { Locale.getISOLanguages().associateBy { Locale.forLanguageTag(it).isO3Language } + mapOf("fre" to "fr", "ger" to "de", "dut" to "nl", "chi" to "zh", "gre" to "el", "cze" to "cs", "rum" to "ro", "ice" to "is", "per" to "fa") }

/** "eng", "en", "en-GB", "fre" -> "English", "French"; unknown tags read as themselves. */
fun languageName(tag: String?): String {
    val t = tag?.trim()?.replace('_', '-').orEmpty()
    if (t.isEmpty() || t.equals("und", true)) return "Unknown language"
    val primary = t.substringBefore('-').lowercase(Locale.ROOT)
    val name = Locale.forLanguageTag(ISO3[primary] ?: primary).getDisplayLanguage(Locale.ENGLISH)
    return if (name.isEmpty() || name.equals(primary, true)) t.uppercase(Locale.ROOT) else name
}
