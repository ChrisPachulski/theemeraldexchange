package exchange.emerald.core

import java.net.InetAddress
import java.net.UnknownHostException
import okhttp3.Dns
import okhttp3.HttpUrl
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull

/** What the member typed, turned into an origin. */
sealed interface ServerAddress {
    /** Origins to try, in order. */
    data class Candidates(val origins: List<HttpUrl>) : ServerAddress

    enum class Rejected : ServerAddress { EMPTY, NOT_AN_ADDRESS, PUBLIC_CLEARTEXT }

    companion object {
        private val SCHEME = Regex("^([a-zA-Z][a-zA-Z0-9+.-]*)://.*")

        /**
         * `host`, `host:port` or a pasted page URL to `scheme://host[:port]/`.
         * No scheme means https, and for a private-network host http as a second
         * try. Plain http is refused anywhere else: the device token would cross
         * the internet in the clear.
         */
        fun parse(raw: String): ServerAddress {
            val s = raw.trim()
            if (s.isEmpty()) return Rejected.EMPTY
            val scheme = SCHEME.find(s)?.groupValues?.get(1)?.lowercase()
            if (scheme != null && scheme != "http" && scheme != "https") return Rejected.NOT_AN_ADDRESS
            val url = (if (scheme == null) "https://$s" else s).toHttpUrlOrNull() ?: return Rejected.NOT_AN_ADDRESS
            if (url.username.isNotEmpty() || url.password.isNotEmpty()) return Rejected.NOT_AN_ADDRESS
            val origin = url.origin()
            val private = isPrivateHost(origin.host)
            return when {
                scheme == "https" -> Candidates(listOf(origin))
                scheme == "http" -> if (private) Candidates(listOf(origin)) else Rejected.PUBLIC_CLEARTEXT
                private -> {
                    // "https://host" lost the port when it was 443; http then means 80.
                    val typedPort = Regex("^[^/?#]*[^/?#:\\[]:(\\d+)").find(s)?.groupValues?.get(1)?.toIntOrNull()
                    val plain = origin.newBuilder().scheme("http").port(typedPort ?: 80).build()
                    Candidates(listOf(origin, plain))
                }
                else -> Candidates(listOf(origin))
            }
        }

        /**
         * A literal private address, or a name that can only mean this network.
         * A name is checked again when it resolves: see [PrivateOnlyDns].
         */
        fun isPrivateHost(host: String): Boolean {
            val h = host.lowercase().trimEnd('.')
            if (h == "localhost" || LOCAL_SUFFIXES.any { h.endsWith(it) }) return true
            val literal = h.contains(':') || Regex("\\d{1,3}(\\.\\d{1,3}){3}").matches(h)
            if (literal) return runCatching { isPrivate(InetAddress.getByName(h)) }.getOrDefault(false)
            return !h.contains('.')
        }

        private val LOCAL_SUFFIXES = listOf(".local", ".lan", ".home.arpa", ".internal")

        fun isPrivate(a: InetAddress): Boolean =
            a.isLoopbackAddress || a.isSiteLocalAddress || a.isLinkLocalAddress ||
                // fc00::/7, unique local IPv6: the JDK has no predicate for it.
                (a.address.size == 16 && (a.address[0].toInt() and 0xfe) == 0xfc)
    }
}

/** `scheme://host[:port]/`: path, query, fragment and credentials dropped. */
fun HttpUrl.origin(): HttpUrl =
    HttpUrl.Builder().scheme(scheme).host(host).port(port).build()

fun HttpUrl.sameOrigin(other: HttpUrl): Boolean =
    scheme == other.scheme && host == other.host && port == other.port

/** Resolution for a cleartext origin: public answers are dropped, so a local
 *  name that starts resolving to the internet fails instead of leaking. */
class PrivateOnlyDns(private val next: Dns = Dns.SYSTEM) : Dns {
    override fun lookup(hostname: String): List<InetAddress> =
        next.lookup(hostname).filter(ServerAddress::isPrivate).ifEmpty {
            throw UnknownHostException("$hostname is not on a private network")
        }
}
