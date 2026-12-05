package app.archdesk

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Small secrets (remembered passwords) wrapped with an AES-256-GCM key that
 * never leaves the Android Keystore: `base64([1 version][12 IV][ciphertext + tag])`.
 */
object SecretBox {
    private const val ALIAS = "archdesk.secrets.v1"
    private const val TRANSFORM = "AES/GCM/NoPadding"
    private const val IV_LEN = 12
    private const val VERSION: Byte = 1

    fun seal(plain: String): String? = try {
        val c = Cipher.getInstance(TRANSFORM)
        c.init(Cipher.ENCRYPT_MODE, key())
        val out = byteArrayOf(VERSION) + c.iv + c.doFinal(plain.toByteArray(Charsets.UTF_8))
        Base64.encodeToString(out, Base64.NO_WRAP)
    } catch (e: Exception) {
        Log.w("ArchDesk", "secret not sealed", e)
        null
    }

    fun open(sealed: String): String? = try {
        val b = Base64.decode(sealed, Base64.NO_WRAP)
        require(b.size > 1 + IV_LEN && b[0] == VERSION)
        val c = Cipher.getInstance(TRANSFORM)
        c.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, b, 1, IV_LEN))
        String(c.doFinal(b, 1 + IV_LEN, b.size - 1 - IV_LEN), Charsets.UTF_8)
    } catch (e: Exception) {
        Log.w("ArchDesk", "secret unreadable", e)
        null
    }

    private fun key(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val g = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        g.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .setRandomizedEncryptionRequired(true)
                .build(),
        )
        return g.generateKey()
    }
}

/** One remote PC in the local address book. */
data class Entry(
    val id: String,
    val lastMs: Long,
    val favourite: Boolean,
    /** Keystore-sealed password, `null` = not remembered. */
    val sealedPassword: String?,
)

/** Recent connections and favourites, local only (app-private preferences, no backup). */
class Book(context: Context) {
    private val prefs = context.getSharedPreferences("book", Context.MODE_PRIVATE)

    fun all(): List<Entry> = try {
        val a = JSONArray(prefs.getString(KEY, "[]"))
        (0 until a.length()).map { i ->
            val o = a.getJSONObject(i)
            Entry(
                id = o.getString("id"),
                lastMs = o.optLong("last", 0),
                favourite = o.optBoolean("fav", false),
                sealedPassword = o.optString("pw", "").ifEmpty { null },
            )
        }.sortedByDescending { it.lastMs }
    } catch (e: Exception) {
        emptyList()
    }

    fun get(id: String): Entry? = all().firstOrNull { it.id == id }

    /** A successful connection: bump it to the top; remember or forget its password. */
    fun used(id: String, password: String?, remember: Boolean) {
        val old = get(id)
        val pw = when {
            remember && password != null -> SecretBox.seal(password)
            remember -> old?.sealedPassword
            else -> null
        }
        put(Entry(id, System.currentTimeMillis(), old?.favourite ?: false, pw))
    }

    fun setFavourite(id: String, on: Boolean) {
        val e = get(id) ?: Entry(id, 0, false, null)
        put(e.copy(favourite = on))
    }

    fun remove(id: String) = save(all().filter { it.id != id })

    fun password(id: String): String? = get(id)?.sealedPassword?.let { SecretBox.open(it) }

    private fun put(e: Entry) = save(listOf(e) + all().filter { it.id != e.id })

    private fun save(list: List<Entry>) {
        val a = JSONArray()
        // Keep every favourite and the 20 newest others.
        val keep = list.filter { it.favourite } + list.filter { !it.favourite }.sortedByDescending { it.lastMs }.take(MAX_RECENT)
        for (e in keep) {
            a.put(
                JSONObject().put("id", e.id).put("last", e.lastMs).put("fav", e.favourite)
                    .apply { e.sealedPassword?.let { put("pw", it) } },
            )
        }
        prefs.edit().putString(KEY, a.toString()).apply()
    }

    private companion object {
        const val KEY = "entries"
        const val MAX_RECENT = 20
    }
}
