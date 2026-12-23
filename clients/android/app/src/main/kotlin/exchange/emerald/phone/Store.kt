package exchange.emerald.phone

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.core.content.edit
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.util.UUID
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import okhttp3.HttpUrl
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull

/** Where the key that seals the device token lives. */
fun interface KeySource {
    fun key(): SecretKey
}

/** An AES key made inside the Android Keystore; it never leaves it. */
object KeystoreKey : KeySource {
    private const val ALIAS = "emerald-device-token"

    override fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val spec = KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .build()
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").apply { init(spec) }.generateKey()
    }
}

/** The server, this phone's id, and the sealed device token. */
class Store(context: Context, private val keys: KeySource) {
    private val prefs = context.getSharedPreferences("emerald", Context.MODE_PRIVATE)

    var server: HttpUrl?
        get() = prefs.getString("server", null)?.toHttpUrlOrNull()
        set(v) = prefs.edit { putString("server", v?.toString()) }

    /** Made up on first use; says nothing about the phone or its owner. */
    val deviceId: String
        get() = prefs.getString("device_id", null)
            ?: UUID.randomUUID().toString().also { prefs.edit { putString("device_id", it) } }

    /** Null when there is none, or when the key that sealed it is gone. The
     *  server's address is bound in, so the token cannot be opened for another. */
    fun token(): String? {
        val sealed = prefs.getString("token", null) ?: return null
        return try {
            val raw = Base64.decode(sealed, Base64.NO_WRAP)
            val cipher = Cipher.getInstance(AES_GCM)
            cipher.init(Cipher.DECRYPT_MODE, keys.key(), GCMParameterSpec(128, raw, 0, IV))
            cipher.updateAAD(server.toString().toByteArray())
            cipher.doFinal(raw, IV, raw.size - IV).decodeToString()
        } catch (_: GeneralSecurityException) {
            forgetToken()
            null
        } catch (_: IllegalArgumentException) {
            forgetToken()
            null
        }
    }

    fun saveToken(token: String) {
        val cipher = Cipher.getInstance(AES_GCM)
        cipher.init(Cipher.ENCRYPT_MODE, keys.key())
        cipher.updateAAD(server.toString().toByteArray())
        val sealed = cipher.iv + cipher.doFinal(token.toByteArray())
        prefs.edit { putString("token", Base64.encodeToString(sealed, Base64.NO_WRAP)) }
    }

    fun forgetToken() = prefs.edit { remove("token") }

    private companion object {
        const val AES_GCM = "AES/GCM/NoPadding"
        const val IV = 12
    }
}
