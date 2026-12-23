package exchange.emerald.core

// Resume, progress and seek maths: the rules of the web player
// (src/components/media/playbackSession.ts), so a title started on one client
// resumes at the same place on another.

object Playback {
    const val HEARTBEAT_MS = 10_000L
    private const val COMPLETE_TAIL_SECS = 30.0
    private const val SEEK_GRACE_SECS = 5.0

    /** Inside the last 30 s (or the last tenth of a short title), or past 95%. */
    fun isComplete(positionSecs: Double, durationSecs: Double?): Boolean {
        val dur = durationSecs ?: return false
        if (!positionSecs.isFinite() || !dur.isFinite() || dur <= 0) return false
        return positionSecs >= dur - minOf(COMPLETE_TAIL_SECS, dur * 0.1) || positionSecs / dur >= 0.95
    }

    /** Where Play starts: the saved position, or 0 when there is none, the title
     *  is finished, or it was barely started. */
    fun resumeStart(row: WatchRow?): Long {
        if (row == null || row.isCompleted || row.positionSecs < 5) return 0
        return if (isComplete(row.positionSecs.toDouble(), row.durationSecs?.toDouble())) 0 else row.positionSecs
    }

    /** Position and duration in title time. */
    data class Progress(val positionSecs: Double, val durationSecs: Double?) {
        val completed get() = isComplete(positionSecs, durationSecs)
        val fraction: Float get() {
            val d = durationSecs ?: return 0f
            return if (d > 0) (positionSecs / d).coerceIn(0.0, 1.0).toFloat() else 0f
        }
    }

    /**
     * A transcode session starts at the offset the grant asked for, so its clock
     * reads 0 there, and its playlist only knows what has been produced so far:
     * the title's length is the grant's. A direct-play file is 1:1.
     */
    fun progress(isHls: Boolean, grantDuration: Double?, offsetSecs: Long, playerPos: Double, playerDur: Double?): Progress =
        if (isHls) Progress(offsetSecs + playerPos, grantDuration)
        else Progress(playerPos, playerDur?.takeIf { it > 0 } ?: grantDuration)

    sealed interface Seek {
        /** Inside what the player holds: [secs] on the player's own clock. */
        data class InPlayer(val secs: Double) : Seek

        /** Outside it: a new grant starting at [secs] of the title. */
        data class NewSession(val secs: Long) : Seek
    }

    /** [producedSecs]: the session-relative end of the playlist so far, null when unknown. */
    fun planSeek(isHls: Boolean, targetSecs: Double, offsetSecs: Long, producedSecs: Double?, durationSecs: Double?): Seek {
        val end = durationSecs?.takeIf { it > 0 }?.let { (it - 2).coerceAtLeast(0.0) } ?: Double.MAX_VALUE
        val t = targetSecs.coerceIn(0.0, end)
        if (!isHls) return Seek.InPlayer(t)
        val inSession = t - offsetSecs
        val beyond = producedSecs != null && inSession > producedSecs + SEEK_GRACE_SECS
        return if (inSession < 0 || beyond) Seek.NewSession(t.toLong()) else Seek.InPlayer(inSession)
    }

    fun watchBody(kind: TitleKind, id: Long, p: Progress, completed: Boolean = p.completed) = WatchUpsert(
        mediaKind = kind.wire,
        mediaId = id,
        positionSecs = p.positionSecs.coerceAtLeast(0.0).toLong(),
        durationSecs = p.durationSecs?.takeIf { it > 0 }?.toLong(),
        completed = completed,
    )

    /** `1:02:05`, `13:24`, `0:42`. */
    fun clock(secs: Double): String {
        val total = if (secs.isFinite() && secs > 0) secs.toLong() else 0
        val h = total / 3600
        val m = total % 3600 / 60
        val s = (total % 60).toString().padStart(2, '0')
        return if (h > 0) "$h:${m.toString().padStart(2, '0')}:$s" else "$m:$s"
    }
}
