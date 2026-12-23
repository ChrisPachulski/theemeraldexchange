package exchange.emerald.core

/** The server's answer for a channel with nothing on it: a 503 like any other to
 *  the media engine, so only its body tells. */
const val CHANNEL_OFF_AIR = "channel_offline_upstream"

/** A line a member can act on. Never the raw code, a URL or a stack trace. */
fun memberMessage(e: Throwable): String {
    val api = e as? ApiException ?: return "Something went wrong. Try again."
    return when (api.code) {
        "rating_blocked" -> "Your profile's rating limit blocks this title."
        "iptv_concurrency_limit" -> "All live streams are in use. Stop one and try again."
        "source_unavailable" -> "Live TV is unavailable right now."
        CHANNEL_OFF_AIR -> "Channel offline. Try another channel."
        "transcoder_unavailable" -> "The server is busy preparing other streams. Try again in a moment."
        "channel_overlap" -> "The recorder reported a scheduling conflict."
        "already_ended" -> "This programme has already ended."
        "unreadable_response" -> "The server sent an answer this app doesn't understand. It may need an update."
        else -> when (api.status) {
            0 -> "Can't reach the server. Check the network and try again."
            401 -> "This phone was signed out. Link it again."
            403 -> "Your account doesn't have access to this."
            404 -> "That isn't on the server any more."
            409 -> "The recorder reported a scheduling conflict."
            429 -> "Too many requests. Wait a moment and try again."
            502, 503, 504 -> "The server isn't ready. Try again in a moment."
            else -> "The server couldn't do that (${api.status}). Try again."
        }
    }
}
