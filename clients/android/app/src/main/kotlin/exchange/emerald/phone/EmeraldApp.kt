package exchange.emerald.phone

import android.app.Application
import exchange.emerald.core.Capabilities
import exchange.emerald.core.PlaybackRequest
import okhttp3.OkHttpClient

/** The platform parts the rest of the app is handed. Tests replace them. */
open class EmeraldApp : Application() {
    open val keys: KeySource = KeystoreKey
    val store by lazy { Store(this, keys) }

    open fun video(http: OkHttpClient): VideoPort = ExoPort(this, http)

    // The decoders do not change while the app runs; the screen may.
    private val decoders by lazy { DeviceFacts.decoders() }

    open fun declare(safe: Boolean): PlaybackRequest =
        if (safe) PlaybackRequest(altAudio = false, forceHls = true) else Capabilities.declare(decoders, DeviceFacts.display(this))
}
