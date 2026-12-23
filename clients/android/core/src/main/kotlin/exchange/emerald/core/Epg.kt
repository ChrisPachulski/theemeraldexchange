package exchange.emerald.core

import java.time.Instant
import java.time.OffsetDateTime
import java.time.ZoneOffset

/** One block of a guide row, clipped to the window. */
data class GuideCell(
    val startSecs: Long,
    val stopSecs: Long,
    /** Null where the guide knows nothing. */
    val programme: Programme?,
) {
    val title get() = when {
        programme == null -> "No information"
        programme.title.isNullOrBlank() -> "Untitled"
        else -> programme.title
    }
    val minutes get() = (stopSecs - startSecs) / 60f
    fun isOn(nowSecs: Long) = nowSecs in startSecs until stopSecs
}

data class GuideWindow(val fromSecs: Long, val toSecs: Long) {
    val fromIso get() = Epg.iso(fromSecs)
    val toIso get() = Epg.iso(toSecs)
    val halfHours get() = (fromSecs until toSecs step 1800).toList()
}

object Epg {
    /** Z, an offset, fractions, or a bare "2026-01-02 03:04:05" read as UTC. */
    fun parse(s: String?): Long? {
        val t = s?.trim()?.replace(' ', 'T') ?: return null
        return runCatching { OffsetDateTime.parse(t).toEpochSecond() }
            .recoverCatching { java.time.LocalDateTime.parse(t).toEpochSecond(ZoneOffset.UTC) }.getOrNull()
    }

    fun iso(secs: Long): String = Instant.ofEpochSecond(secs).toString()

    /** [hours] from the half hour at or before now, moved by [shiftHours]. */
    fun window(nowSecs: Long, hours: Int = 3, shiftHours: Int = 0): GuideWindow {
        val from = nowSecs - Math.floorMod(nowSecs, 1800L) + shiftHours * 3600L
        return GuideWindow(from, from + hours * 3600L)
    }

    /** Sorted, overlaps trimmed, gaps filled: a row always spans the window. */
    fun cells(programmes: List<Programme>, w: GuideWindow): List<GuideCell> {
        val out = mutableListOf<GuideCell>()
        var cursor = w.fromSecs
        programmes.mapNotNull { p ->
            val a = parse(p.startUtc)
            val b = parse(p.stopUtc)
            if (a != null && b != null && b > a) Triple(a, b, p) else null
        }.sortedBy { it.first }.forEach { (a, b, p) ->
            val from = maxOf(a, cursor)
            val to = minOf(b, w.toSecs)
            if (to > from) {
                if (from > cursor) out += GuideCell(cursor, from, null)
                out += GuideCell(from, to, p)
                cursor = to
            }
        }
        if (cursor < w.toSecs) out += GuideCell(cursor, w.toSecs, null)
        return out
    }

    fun onNow(programmes: List<Programme>, nowSecs: Long): Programme? = programmes.firstOrNull {
        val a = parse(it.startUtc)
        val b = parse(it.stopUtc)
        a != null && b != null && nowSecs in a until b
    }

    fun nextAfter(programmes: List<Programme>, nowSecs: Long): Programme? =
        programmes.filter { (parse(it.startUtc) ?: 0) > nowSecs }.minByOrNull { parse(it.startUtc)!! }

    /** Channel up/down: [step] rows along the list, wrapping round. */
    fun step(channels: List<Channel>, currentId: Long, step: Int): Channel? {
        if (channels.isEmpty()) return null
        val at = channels.indexOfFirst { it.streamId == currentId }
        return if (at < 0) channels.first() else channels[Math.floorMod(at + step, channels.size)]
    }

    /** Real guide data that has not ended yet. */
    fun canRecord(p: Programme?, nowSecs: Long): Boolean = p != null && (parse(p.stopUtc) ?: 0) > nowSecs

    /** The programme's own times, not the clipped cell's. */
    fun recordingInput(c: Channel, p: Programme) =
        RecordingInput(c.streamId, c.name, p.title?.takeIf(String::isNotBlank) ?: "Untitled", p.startUtc, p.stopUtc)

    /** A cancelled row frees its slot. */
    fun isScheduled(rows: List<Recording>, r: RecordingInput) = rows.any {
        it.status != "cancelled" && it.channelStreamId == r.channelStreamId && it.startUtc == r.startUtc && it.stopUtc == r.stopUtc
    }
}
