package exchange.emerald.core

import java.io.IOException
import java.util.concurrent.TimeUnit
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.serialization.KSerializer
import kotlinx.serialization.SerializationException
import kotlinx.serialization.serializer
import okhttp3.Call
import okhttp3.Callback
import okhttp3.HttpUrl
import okhttp3.Interceptor
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response

/** A failed call. [status] 0 means no answer; [code] is the server's `error`/`reason`. */
class ApiException(val status: Int, val code: String?, val route: String, cause: Throwable? = null) :
    IOException("$route -> $status ${code.orEmpty()}", cause) {
    /** The gateway's own refusal, not an upstream's 401 passed through. */
    val isSignedOut get() = status == 401 && code == "unauthenticated"
}

/** Refuses cleartext to anything but the origin the member typed. */
class CleartextGuard(private val origin: HttpUrl) : Interceptor {
    override fun intercept(chain: Interceptor.Chain): Response {
        val url = chain.request().url
        if (!url.isHttps && !url.sameOrigin(origin)) throw IOException("cleartext refused for another host")
        return chain.proceed(chain.request())
    }
}

/**
 * The HTTP client for one server. The base client (API calls, images, media)
 * follows no redirects and speaks cleartext only to [origin], so neither the
 * device token nor a stream token can be bounced to another host.
 */
fun emeraldHttp(origin: HttpUrl): OkHttpClient = OkHttpClient.Builder()
    .followRedirects(false)
    .followSslRedirects(false)
    .connectTimeout(10, TimeUnit.SECONDS)
    .readTimeout(30, TimeUnit.SECONDS)
    .addInterceptor(CleartextGuard(origin))
    .apply { if (!origin.isHttps) dns(PrivateOnlyDns()) }
    .build()

/** Adds the bearer to requests for [origin] and to nothing else. */
class BearerForOrigin(private val origin: HttpUrl, private val token: () -> String?) : Interceptor {
    override fun intercept(chain: Interceptor.Chain): Response {
        val request = chain.request()
        val t = token()
        if (t == null || !request.url.sameOrigin(origin)) return chain.proceed(request)
        return chain.proceed(request.newBuilder().header("Authorization", "Bearer $t").build())
    }
}

class Api(
    val requests: Requests,
    val http: OkHttpClient = emeraldHttp(requests.origin),
    private val token: () -> String? = { null },
    private val onSignedOut: () -> Unit = {},
) {
    // The grant waits for the transcoder's first segment.
    private val slow = http.newBuilder().readTimeout(75, TimeUnit.SECONDS).build()

    /** Send and return the body text of a 2xx; anything else throws [ApiException]. */
    suspend fun text(req: ApiRequest): String {
        if (!req.url.sameOrigin(requests.origin)) throw ApiException(0, "foreign_origin", req.toString())
        val builder = Request.Builder().url(req.url).header("Accept", "application/json")
        when (req.auth) {
            Auth.BEARER -> token()?.let { builder.header("Authorization", "Bearer $it") }
                ?: run { onSignedOut(); throw ApiException(401, "unauthenticated", req.toString()) }
            Auth.NONE, Auth.STREAM -> Unit
        }
        val payload = req.body?.toRequestBody(JSON) ?: if (req.method == "POST") ByteArray(0).toRequestBody() else null
        builder.method(req.method, payload)
        val client = if (req.template == PLAYBACK) slow else http
        val (status, body) = try {
            client.newCall(builder.build()).await()
        } catch (e: CancellationException) {
            throw e
        } catch (e: IOException) {
            throw ApiException(0, null, req.toString(), e)
        }
        if (status in 200..299) return body
        val error = runCatching { WireJson.decodeFromString<ErrorBody>(body) }.getOrNull()
        val failure = ApiException(status, error?.error ?: error?.reason, req.toString())
        if (failure.isSignedOut && req.auth == Auth.BEARER) onSignedOut()
        throw failure
    }

    suspend inline fun <reified T> call(req: ApiRequest): T = decode(serializer<T>(), text(req), req)

    fun <T> decode(s: KSerializer<T>, body: String, req: ApiRequest): T = try {
        WireJson.decodeFromString(s, body)
    } catch (e: SerializationException) {
        throw ApiException(200, "unreadable_response", req.toString(), e)
    }

    /** For calls whose answer nobody waits for (stop, final progress). */
    suspend fun quiet(req: ApiRequest) {
        try {
            text(req)
        } catch (_: ApiException) {
            // Best effort: the server reaps idle sessions by itself.
        }
    }

    // ---- composed reads ----

    /** Every row, following `total` in pages. */
    suspend fun all(page: (Int) -> ApiRequest): List<LibraryRow> {
        val out = mutableListOf<LibraryRow>()
        while (true) {
            val p = call<LibraryPage>(page(out.size))
            out += p.items
            if (p.items.isEmpty() || out.size >= p.total) return out
        }
    }

    /** Revoke this device's token. False when the server could not be told. */
    suspend fun revokeSelf(): Boolean = try {
        val me = call<DeviceList>(requests.devices()).devices.firstOrNull { it.isCurrent == true }
        if (me != null) text(requests.revokeDevice(me.jti))
        me != null
    } catch (e: ApiException) {
        e.isSignedOut
    }

    private companion object {
        val JSON = "application/json".toMediaType()
        const val PLAYBACK = "/api/media/playback/{kind}/{id}"
    }
}

// The callback, body read included, runs on OkHttp's own thread.
private suspend fun Call.await(): Pair<Int, String> = suspendCancellableCoroutine { cont ->
    cont.invokeOnCancellation { cancel() }
    enqueue(object : Callback {
        override fun onFailure(call: Call, e: IOException) {
            if (cont.isActive) cont.resumeWithException(e)
        }

        override fun onResponse(call: Call, response: Response) {
            val r = runCatching { response.use { Pair(it.code, it.body?.string().orEmpty()) } }
            if (cont.isActive) r.fold(cont::resume, cont::resumeWithException)
        }
    })
}
