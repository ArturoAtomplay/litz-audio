package audio.litz.data

import android.content.Context
import audio.litz.native.Identity
import audio.litz.native.SavedComputer
import audio.litz.native.registryCreate
import audio.litz.native.registryForget
import audio.litz.native.registryPhone
import audio.litz.native.registryRemember
import audio.litz.native.registrySaved
import audio.litz.native.registrySelect
import audio.litz.native.registrySelected
import audio.litz.native.registryUpdateAddress
import java.io.File
import javax.crypto.SecretKey

/**
 * The native engine's registry of the phone's identity and saved computers, sealed and excluded
 * from backup. TLS signing is native software signing; this does NOT claim hardware TLS keys. Only
 * the engine reads and changes the registry.
 */
internal class IdentityStore(context: Context, keyProvider: () -> SecretKey = ::sealingKey) {
    companion object {
        private val monitor = Any()
    }

    private val file = SealedFile(File(context.noBackupFilesDir, "identity.gcm"), keyProvider)

    private fun registry(): ByteArray =
        synchronized(monitor) { file.read() ?: registryCreate().also(file::write) }

    fun remember(name: String, certificate: ByteArray, endpoint: String) =
        synchronized(monitor) {
            file.write(registryRemember(registry(), name, certificate, endpoint))
        }

    fun select(fingerprint: String) =
        synchronized(monitor) { file.write(registrySelect(registry(), fingerprint)) }

    fun saved(): List<SavedComputer> = registrySaved(registry())

    fun phone(): Identity = registryPhone(registry())

    /** The phone, its saved computers and the selected one, from one decryption. */
    fun computers(): StoredComputers =
        registry().let {
            StoredComputers(registryPhone(it), registrySaved(it), registrySelected(it))
        }

    fun readSelected(): Identity? = phone().takeIf { it.desktop.isNotEmpty() }

    fun forget(fingerprint: String) =
        synchronized(monitor) { file.write(registryForget(registry(), fingerprint)) }

    fun updateAddress(fingerprint: String, endpoint: String): Boolean =
        synchronized(monitor) {
            registryUpdateAddress(registry(), fingerprint, endpoint)?.also(file::write) != null
        }
}

internal data class StoredComputers(
    val phone: Identity,
    val saved: List<SavedComputer>,
    val selected: String?,
)
