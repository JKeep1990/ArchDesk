package app.archdesk

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Log
import app.archdesk.core.IdentityStore
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * The device identity (Ed25519 + X25519 keys, issued ID) as an opaque blob
 * from the Rust core, stored in app-private storage and wrapped with an
 * AES-256-GCM key that never leaves the Android Keystore (the counterpart of
 * DPAPI on the PC). File: `[1 version][12 IV][ciphertext + tag]`.
 */
class IdentityVault(context: Context) : IdentityStore {
    private val file = File(context.noBackupFilesDir, "identity.bin")

    /** A file that cannot be unwrapped (Keystore key gone after a restore,
     *  damage) is moved aside to `identity.bin.bad`; the core then creates a
     *  new identity (this phone gets a new ID). */
    override fun load(): ByteArray? {
        if (!file.exists()) return null
        return try {
            val b = file.readBytes()
            require(b.size > 1 + IV_LEN && b[0] == VERSION) { "identity file damaged" }
            val c = Cipher.getInstance(TRANSFORM)
            c.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, b, 1, IV_LEN))
            c.doFinal(b, 1 + IV_LEN, b.size - 1 - IV_LEN)
        } catch (e: Exception) {
            Log.e(TAG, "identity unreadable, moved aside", e)
            file.renameTo(File(file.parentFile, "identity.bin.bad"))
            null
        }
    }

    override fun save(blob: ByteArray): Boolean = try {
        val c = Cipher.getInstance(TRANSFORM)
        c.init(Cipher.ENCRYPT_MODE, key())
        val iv = c.iv
        check(iv.size == IV_LEN)
        val out = byteArrayOf(VERSION) + iv + c.doFinal(blob)
        val tmp = File(file.parentFile, "identity.bin.tmp")
        tmp.writeBytes(out)
        check(tmp.renameTo(file))
        true
    } catch (e: Exception) {
        Log.e(TAG, "identity not saved", e)
        false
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

    private companion object {
        const val TAG = "ArchDesk"
        const val ALIAS = "archdesk.identity.v1"
        const val TRANSFORM = "AES/GCM/NoPadding"
        const val IV_LEN = 12
        const val VERSION: Byte = 1
    }
}
