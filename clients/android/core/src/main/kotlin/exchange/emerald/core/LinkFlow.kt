package exchange.emerald.core

/**
 * Link-code sign-in as a pure state machine. The caller carries out the
 * returned effect; there are no timers and no network in here.
 */
data class LinkState(
    val phase: Phase = Phase.IDLE,
    val code: String = "",
    val verifyUrl: String = "",
    val expiresAtMs: Long = 0,
    val intervalSecs: Long = 2,
    val restarts: Int = 0,
    val failures: Int = 0,
    val message: String = "",
) {
    enum class Phase {
        IDLE, STARTING, PENDING, AUTHORIZED,

        /** Codes kept running out with nobody approving. */
        EXPIRED,

        /** The server no longer accepts this code (used, or not ours). */
        DENIED,

        /** No code to show: the server refused, or could not be reached. */
        FAILED,
    }

    /** `ABCD-EFGH`; the approval page drops the dash. */
    val displayCode get() = if (code.length == 8) "${code.take(4)}-${code.drop(4)}" else code

    /** `host/#/link`, short enough to type somewhere else. */
    val displayUrl get() = verifyUrl.substringAfter("://").substringBefore("/#/link/").let { if (it.isEmpty()) "" else "$it/#/link" }

    fun secondsLeft(nowMs: Long) = ((expiresAtMs - nowMs + 999) / 1000).coerceAtLeast(0)
}

sealed interface LinkEvent {
    /** First run, or the member asked for a new code. */
    data object Begin : LinkEvent
    data class Started(val result: Result<LinkStarted>, val nowMs: Long) : LinkEvent
    data class Polled(val result: Result<LinkPolled>, val nowMs: Long) : LinkEvent
}

sealed interface LinkEffect {
    data object Start : LinkEffect
    data class Poll(val afterSecs: Long) : LinkEffect
    data class Store(val token: String, val serverId: String, val user: Member?) : LinkEffect
}

object LinkFlow {
    const val MAX_AUTO_RESTARTS = 3
    private const val MAX_WAIT = 30L

    fun reduce(s: LinkState, e: LinkEvent): Pair<LinkState, LinkEffect?> = when (e) {
        LinkEvent.Begin -> LinkState(phase = LinkState.Phase.STARTING) to LinkEffect.Start
        is LinkEvent.Started -> if (s.phase == LinkState.Phase.STARTING) started(s, e) else s to null
        is LinkEvent.Polled -> if (s.phase == LinkState.Phase.PENDING) polled(s, e) else s to null
    }

    private fun started(s: LinkState, e: LinkEvent.Started): Pair<LinkState, LinkEffect?> {
        val r = e.result.getOrElse {
            return s.copy(phase = LinkState.Phase.FAILED, message = failure(it)) to null
        }
        if (r.code.isEmpty()) return s.copy(phase = LinkState.Phase.FAILED, message = PAIRING_OFF) to null
        val interval = r.interval.coerceIn(1, MAX_WAIT)
        return s.copy(
            phase = LinkState.Phase.PENDING,
            code = r.code,
            verifyUrl = r.verifyUrl,
            intervalSecs = interval,
            expiresAtMs = e.nowMs + r.expiresIn * 1000,
            failures = 0,
            message = "",
        ) to LinkEffect.Poll(interval)
    }

    private fun polled(s: LinkState, e: LinkEvent.Polled): Pair<LinkState, LinkEffect?> {
        val r = e.result.getOrElse { err ->
            // An answer may still come for this code until it expires. A 400 will
            // never turn into one.
            if ((err as? ApiException)?.status == 400) return s.copy(phase = LinkState.Phase.DENIED, code = "", message = REFUSED) to null
            if (e.nowMs >= s.expiresAtMs) return expired(s)
            val failures = s.failures + 1
            val wait = (s.intervalSecs shl failures.coerceAtMost(5)).coerceAtMost(MAX_WAIT)
            return s.copy(failures = failures) to LinkEffect.Poll(wait)
        }
        val token = r.token
        return when {
            // Even past the local deadline: the server decides, and it minted one.
            r.status == "authorized" && !token.isNullOrEmpty() ->
                s.copy(phase = LinkState.Phase.AUTHORIZED, code = "", message = "") to LinkEffect.Store(token, r.serverId.orEmpty(), r.user)
            r.status == "denied" && r.reason == "expired" -> expired(s)
            r.status == "denied" -> s.copy(phase = LinkState.Phase.DENIED, code = "", message = REFUSED) to null
            e.nowMs >= s.expiresAtMs -> expired(s)
            else -> s.copy(failures = 0) to LinkEffect.Poll(s.intervalSecs)
        }
    }

    private fun expired(s: LinkState): Pair<LinkState, LinkEffect?> =
        if (s.restarts < MAX_AUTO_RESTARTS) {
            s.copy(phase = LinkState.Phase.STARTING, code = "", restarts = s.restarts + 1) to LinkEffect.Start
        } else {
            s.copy(phase = LinkState.Phase.EXPIRED, code = "", message = "The code expired before it was approved.") to null
        }

    private fun failure(e: Throwable): String = when ((e as? ApiException)?.status) {
        500, 503 -> PAIRING_OFF
        else -> memberMessage(e)
    }

    private const val PAIRING_OFF = "This server can't link devices right now."
    private const val REFUSED = "The server refused this code. Get a new one."
}
