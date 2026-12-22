package app.archdesk

import android.content.Context
import android.util.Base64
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject

/** Small secrets (remembered passwords): base64 of a [KeystoreBox] blob. */
object SecretBox {
    private val box = KeystoreBox("archdesk.secrets.v1")

    fun seal(plain: String): String? = try {
        Base64.encodeToString(box.seal(plain.toByteArray(Charsets.UTF_8)), Base64.NO_WRAP)
    } catch (e: Exception) {
        Log.w("ArchDesk", "secret not sealed", e)
        null
    }

    fun open(sealed: String): String? = try {
        String(box.open(Base64.decode(sealed, Base64.NO_WRAP)), Charsets.UTF_8)
    } catch (e: Exception) {
        Log.w("ArchDesk", "secret unreadable", e)
        null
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
