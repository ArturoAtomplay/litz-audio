package audio.litz.data

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * An app-private file holding AES-GCM ciphertext under a Keystore key that never leaves Keystore:
 * the nonce, then the sealed bytes. Writes replace it atomically.
 */
internal class SealedFile(file: File, private val keyProvider: () -> SecretKey = ::sealingKey) {
    private val file = AtomicFile(file)

    fun exists(): Boolean = file.baseFile.exists()

    fun read(): ByteArray? {
        if (!exists()) return null
        val bytes =
            file.openRead().use {
                require(it.channel.size() <= MAX_STORED) { "Invalid sealed file size" }
                it.readBytes()
            }
        require(bytes.size in IV_BYTES + TAG_BITS / 8 + 1..MAX_STORED) { "Invalid sealed file" }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(
            Cipher.DECRYPT_MODE,
            keyProvider(),
            GCMParameterSpec(TAG_BITS, bytes.copyOfRange(0, IV_BYTES)),
        )
        return cipher.doFinal(bytes.copyOfRange(IV_BYTES, bytes.size))
    }

    fun write(plain: ByteArray) {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, keyProvider())
        val stream = file.startWrite()
        try {
            stream.write(cipher.iv)
            stream.write(cipher.doFinal(plain))
            file.finishWrite(stream)
        } catch (e: Exception) {
            file.failWrite(stream)
            throw e
        }
    }

    fun delete() = file.delete()
}

private const val MAX_STORED = 32768
/** The GCM nonce Keystore generates, stored before the ciphertext. */
private const val IV_BYTES = 12
private const val TAG_BITS = 128

internal fun sealingKey(): SecretKey {
    val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
    (store.getKey("litz.identity", null) as? SecretKey)?.let {
        return it
    }
    return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").run {
        init(
            KeyGenParameterSpec.Builder(
                    "litz.identity",
                    KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
                )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setRandomizedEncryptionRequired(true)
                .build()
        )
        generateKey()
    }
}
