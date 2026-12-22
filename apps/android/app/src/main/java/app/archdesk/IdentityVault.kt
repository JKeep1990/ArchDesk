package app.archdesk

import android.content.Context
import android.util.Log
import app.archdesk.core.IdentityStore
import java.io.File
import javax.crypto.AEADBadTagException

/**
 * The device identity (Ed25519 + X25519 keys, issued ID) as an opaque blob
 * from the Rust core, in app-private storage and sealed by a [KeystoreBox].
 */
class IdentityVault(context: Context) : IdentityStore {
    private val file = File(context.noBackupFilesDir, "identity.bin")
    private val box = KeystoreBox("archdesk.identity.v1")

    /**
     * A file that cannot be opened (Keystore key gone after a restore, damage)
     * is moved aside to `identity.bin.bad`; the core then creates a new
     * identity (this phone gets a new ID). The Keystore service can also fail
     * for a moment, so anything but clear damage is tried again first.
     */
    override fun load(): ByteArray? {
        if (!file.exists()) return null
        for (attempt in 1..ATTEMPTS) {
            try {
                return box.open(file.readBytes())
            } catch (e: Exception) {
                Log.e(TAG, "identity unreadable (attempt $attempt)", e)
                if (e is AEADBadTagException || e is IllegalArgumentException) break
                if (attempt < ATTEMPTS) Thread.sleep(RETRY_MS)
            }
        }
        file.renameTo(File(file.parentFile, "identity.bin.bad"))
        return null
    }

    override fun save(blob: ByteArray): Boolean = try {
        val tmp = File(file.parentFile, "identity.bin.tmp")
        tmp.writeBytes(box.seal(blob))
        check(tmp.renameTo(file))
        true
    } catch (e: Exception) {
        Log.e(TAG, "identity not saved", e)
        false
    }

    private companion object {
        const val TAG = "ArchDesk"
        const val ATTEMPTS = 4
        const val RETRY_MS = 300L
    }
}
