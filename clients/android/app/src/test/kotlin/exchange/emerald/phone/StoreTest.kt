package exchange.emerald.phone

import java.security.KeyStoreException
import javax.crypto.KeyGenerator
import okhttp3.HttpUrl.Companion.toHttpUrl
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** Sealing the token. The Keystore itself needs a device: here the key is a software one. */
@RunWith(RobolectricTestRunner::class)
@Config(application = android.app.Application::class, sdk = [34])
class StoreTest {
    private fun aes() = KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()!!
    private val context = RuntimeEnvironment.getApplication()
    private val prefs = context.getSharedPreferences("emerald", 0)

    @Test fun `seals, opens, and forgets what it cannot open`() {
        val key = aes()
        val store = Store(context) { key }
        store.server = "https://emerald.example".toHttpUrl()
        store.saveToken("secret-token")
        val first = prefs.getString("token", null)!!
        assertFalse(first.contains("secret"))
        assertEquals("secret-token", store.token())
        store.saveToken("secret-token")
        assertFalse("a fresh nonce every time", first == prefs.getString("token", null))

        // Bound to the server it was given for.
        store.server = "https://other.example".toHttpUrl()
        assertNull(store.token())

        // A key that is gone or different: signed out, not a crash.
        store.saveToken("secret-token")
        assertNull(Store(context) { aes() }.token())
        assertFalse(prefs.contains("token"))
        store.saveToken("secret-token")
        assertNull(Store(context) { throw KeyStoreException("gone") }.token())
        assertEquals("the id stays", store.deviceId, Store(context) { key }.deviceId)
    }
}
