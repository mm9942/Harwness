package dev.harw.mobile

import android.content.Context
import android.content.pm.PackageManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.security.keystore.StrongBoxUnavailableException
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.io.InputStream
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.security.ProviderException
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import uniffi.harw_mobile_ffi.KeystoreException
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileFleetHubCustody
import uniffi.harw_mobile_ffi.MobileFleetHubCustodyException
import uniffi.harw_mobile_ffi.MobileFleetHubKeyMaterialSink
import uniffi.harw_mobile_ffi.MobileFleetHubKeyStore
import uniffi.harw_mobile_ffi.PlatformKeystore

/**
 * Android-Keystore-backed secret slots for the Rust core (provider API keys).
 *
 * Each slot is one file `<slot>.aes` under `noBackupFilesDir/secrets`, encrypted with an
 * AES-256-GCM key-encryption key that never leaves the Keystore (StrongBox when available).
 * The ciphertext is bound to its slot through the AAD, so files cannot be swapped between slots.
 *
 * Why `noBackupFilesDir`: the ciphertext is useless without the device-bound KEK, so it must
 * never be restored onto another device by Auto Backup or device transfer. The manifest already
 * sets `allowBackup=false`; the directory choice keeps that true if the flag ever changes.
 *
 * These secrets live outside the agent-visible `harw-home`, so a tool-using agent cannot read them.
 *
 * Residual risk: UniFFI copies the plaintext returned by [unwrap] into the Rust buffer; the
 * Kotlin copy is only as short-lived as the caller keeps it. [wrap] zeroes its input array.
 *
 * Nothing here logs; exception types carry no plaintext.
 */
internal class AndroidPlatformKeystore(context: Context) : PlatformKeystore {
    private val slots = WrappedAndroidKeystore(context, WrappedKeyDomain.Provider)

    override fun wrap(slot: String, plain: ByteArray) = slots.wrap(slot, plain)
    override fun unwrap(slot: String): ByteArray = slots.unwrap(slot)
    override fun delete(slot: String) = slots.delete(slot)
    override fun contains(slot: String): Boolean = slots.contains(slot)
}

private const val FleetRecordBytes = 2048

/** Use the actual installed mobile device identity already held by the native core. */
internal fun MobileCore.androidFleetHubKeyCustody(context: Context): MobileFleetHubCustody =
    fleetHubKeyCustody(AndroidFleetHubKeyStore(context.applicationContext))

/** The sole platform storage adapter for the fixed local fleet hub role. */
private class AndroidFleetHubKeyStore(context: Context) : MobileFleetHubKeyStore {
    private val domain = WrappedKeyDomain.FleetHub
    private val directory = File(context.noBackupFilesDir, domain.storageDirectory)
    private val record = AtomicFile(File(directory, "candidate-v1.json"))
    private val materialFile = File(directory, "$FleetKeySlot.aes")
    private val slots = WrappedAndroidKeystore(context, domain)

    override fun readRecord(): ByteArray? = underRoleLock {
        try {
            record.readBoundedOrNull(FleetRecordBytes)
        } catch (_: KeystoreException.Corrupt) {
            throw MobileFleetHubCustodyException.Invalid()
        }
    }

    override fun writeRecord(record: ByteArray) = underRoleLock {
        require(record.isNotEmpty() && record.size <= FleetRecordBytes)
        prepareRoleDirectory(directory)
        this.record.writeKeystoreAtomic(record, durable = true)
    }

    override fun recoverMaterial(sink: MobileFleetHubKeyMaterialSink) = underRoleLock {
        val plain = try {
            slots.unwrap(FleetKeySlot)
        } catch (_: KeystoreException.Missing) {
            if (slots.hasWrappingKey()) throw MobileFleetHubCustodyException.KeyLost()
            return@underRoleLock
        }
        try {
            sink.receive(plain)
        } finally {
            plain.fill(0)
        }
    }

    override fun createMaterial(material: ByteArray) {
        try {
            underRoleLock {
                if (slots.contains(FleetKeySlot) || slots.hasWrappingKey()) {
                    throw MobileFleetHubCustodyException.Invalid()
                }
                prepareRoleDirectory(directory)
                slots.wrap(FleetKeySlot, material)
            }
        } finally {
            material.fill(0)
        }
    }

    override fun eraseMaterial() = underRoleLock {
        // Either deletion independently fences the encrypted material. The
        // native exact-pin retirement has already been saved before this call.
        val removedFile = runCatching { slots.delete(FleetKeySlot) }
        val removedKey = runCatching { slots.removeRoleWrappingKey() }
        removedFile.getOrThrow()
        removedKey.getOrThrow()
        syncPrivateDirectory(directory)
    }

    private fun <T> underRoleLock(operation: () -> T): T = synchronized(domain.lock) {
        try {
            val path = directory.toPath()
            if (!Files.notExists(path, NOFOLLOW_LINKS)) require(Files.isDirectory(path, NOFOLLOW_LINKS))
            requireRoleAtomicPaths(record.baseFile)
            requireRoleAtomicPaths(materialFile)
            operation()
        } catch (error: MobileFleetHubCustodyException) {
            throw error
        } catch (_: KeystoreException.Corrupt) {
            throw MobileFleetHubCustodyException.KeyLost()
        } catch (_: Exception) {
            throw MobileFleetHubCustodyException.Storage()
        }
    }
}

private class WrappedAndroidKeystore(
    private val context: Context,
    private val domain: WrappedKeyDomain,
) {
    private val slotDir = File(context.noBackupFilesDir, domain.storageDirectory)
    private val maxBlobBytes = 1 + IvBytes + domain.maxPlainBytes + TagBytes

    fun wrap(slot: String, plain: ByteArray) {
        try {
            val file = slotFile(slot)
            if (plain.isEmpty() || plain.size > domain.maxPlainBytes) throw KeystoreException.Unavailable()
            synchronized(domain.lock) {
                try {
                    if (!slotDir.isDirectory && !slotDir.mkdirs() && !slotDir.isDirectory) {
                        throw KeystoreException.Unavailable()
                    }
                    val encryptor = Cipher.getInstance(Transformation)
                    encryptor.init(Cipher.ENCRYPT_MODE, existingKey() ?: createKey())
                    if (encryptor.iv.size != IvBytes) throw KeystoreException.Unavailable()
                    encryptor.updateAAD(domain.aad(slot))
                    val blob = byteArrayOf(FormatVersion) + encryptor.iv + encryptor.doFinal(plain)
                    file.writeKeystoreAtomic(blob, durable = domain == WrappedKeyDomain.FleetHub)
                } catch (_: GeneralSecurityException) {
                    throw KeystoreException.Unavailable()
                } catch (_: ProviderException) {
                    throw KeystoreException.Unavailable()
                } catch (_: IOException) {
                    throw KeystoreException.Unavailable()
                }
            }
        } finally {
            plain.fill(0)
        }
    }

    fun unwrap(slot: String): ByteArray {
        val file = slotFile(slot)
        synchronized(domain.lock) {
            if (!atomicFileExists(file.baseFile)) throw KeystoreException.Missing()
            try {
                val blob = file.readBoundedOrNull(maxBlobBytes) ?: throw KeystoreException.Missing()
                if (blob.size <= 1 + IvBytes + TagBytes || blob[0] != FormatVersion) throw KeystoreException.Corrupt()
                val key = existingKey() ?: if (domain == WrappedKeyDomain.FleetHub) {
                    throw KeystoreException.Corrupt()
                } else throw KeystoreException.Unavailable()
                val decryptor = Cipher.getInstance(Transformation)
                decryptor.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TagBytes * 8, blob, 1, IvBytes))
                decryptor.updateAAD(domain.aad(slot))
                return decryptor.doFinal(blob, 1 + IvBytes, blob.size - 1 - IvBytes)
            } catch (_: AEADBadTagException) {
                throw KeystoreException.Corrupt()
            } catch (_: KeyPermanentlyInvalidatedException) {
                if (domain == WrappedKeyDomain.FleetHub) throw KeystoreException.Corrupt()
                throw KeystoreException.Unavailable()
            } catch (_: GeneralSecurityException) {
                throw KeystoreException.Unavailable()
            } catch (_: ProviderException) {
                throw KeystoreException.Unavailable()
            } catch (_: IOException) {
                throw KeystoreException.Unavailable()
            }
        }
    }

    fun delete(slot: String) {
        val file = slotFile(slot)
        synchronized(domain.lock) {
            file.delete()
            if (atomicFileExists(file.baseFile)) throw KeystoreException.Unavailable()
        }
    }

    fun contains(slot: String): Boolean {
        val file = slotFile(slot)
        synchronized(domain.lock) {
            try {
                return atomicFileExists(file.baseFile)
            } catch (_: IOException) {
                throw KeystoreException.Unavailable()
            }
        }
    }

    private fun slotFile(slot: String): AtomicFile {
        if (!domain.accepts(slot)) throw KeystoreException.InvalidSlot()
        return AtomicFile(File(slotDir, "$slot.aes"))
    }

    private fun existingKey(): SecretKey? = androidKeystore().getKey(domain.keyAlias, null) as? SecretKey

    fun hasWrappingKey(): Boolean = androidKeystore().containsAlias(domain.keyAlias)

    fun removeRoleWrappingKey() {
        check(domain == WrappedKeyDomain.FleetHub)
        val store = androidKeystore()
        if (store.containsAlias(domain.keyAlias)) store.deleteEntry(domain.keyAlias)
        if (store.containsAlias(domain.keyAlias)) throw KeystoreException.Unavailable()
    }

    private fun androidKeystore(): KeyStore = KeyStore.getInstance(KeyStoreName).apply { load(null) }
    private fun createKey(): SecretKey {
        if (context.packageManager.hasSystemFeature(PackageManager.FEATURE_STRONGBOX_KEYSTORE)) {
            try {
                return generateKey(strongBox = true)
            } catch (_: StrongBoxUnavailableException) {
                // Devices can advertise StrongBox while temporarily running out of key slots.
            }
        }
        return generateKey(strongBox = false)
    }

    private fun generateKey(strongBox: Boolean): SecretKey {
        val parameters = KeyGenParameterSpec.Builder(
            domain.keyAlias,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
            .setKeySize(256)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setRandomizedEncryptionRequired(true)
            .setIsStrongBoxBacked(strongBox)
            .build()
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KeyStoreName)
            .apply { init(parameters) }
            .generateKey()
    }

    private companion object {
        const val KeyStoreName = "AndroidKeyStore"
        const val Transformation = "AES/GCM/NoPadding"
        const val FormatVersion: Byte = 1
        const val IvBytes = 12
        const val TagBytes = 16
    }
}


private fun AtomicFile.readBoundedOrNull(limit: Int): ByteArray? {
    val input = try {
        openRead()
    } catch (error: FileNotFoundException) {
        if (atomicFileExists(baseFile)) throw error
        return null
    }
    return input.use { stream ->
        val bytes = ByteArray(limit + 1)
        val size = stream.readInto(bytes)
        if (size > limit) throw KeystoreException.Corrupt()
        bytes.copyOf(size)
    }
}

private fun InputStream.readInto(bytes: ByteArray): Int {
    var size = 0
    while (size < bytes.size) {
        val count = read(bytes, size, bytes.size - size)
        if (count < 0) break
        size += count
    }
    return size
}

private fun AtomicFile.writeKeystoreAtomic(bytes: ByteArray, durable: Boolean) {
    val output = startWrite()
    try {
        output.write(bytes)
        if (durable) output.fd.sync()
        finishWrite(output)
    } catch (error: Exception) {
        failWrite(output)
        throw error
    }
    if (durable) syncPrivateDirectory(requireNotNull(baseFile.parentFile))
    if (readBoundedOrNull(bytes.size)?.contentEquals(bytes) != true) throw KeystoreException.Unavailable()
}

private fun requireRoleAtomicPaths(file: File) {
    for (name in listOf(file.path, file.path + ".new", file.path + ".bak")) {
        val path = File(name).toPath()
        require(Files.notExists(path, NOFOLLOW_LINKS) || Files.isRegularFile(path, NOFOLLOW_LINKS))
    }
}

private fun prepareRoleDirectory(directory: File) {
    if (directory.isDirectory) return
    if (!directory.mkdir()) throw IOException("Fleet custody directory unavailable")
    syncPrivateDirectory(requireNotNull(directory.parentFile))
}

private fun syncPrivateDirectory(directory: File) {
    val fd = Os.open(directory.path,
        OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC or OsConstants.O_NONBLOCK, 0)
    try {
        check(OsConstants.S_ISDIR(Os.fstat(fd).st_mode))
        Os.fsync(fd)
    } finally {
        Os.close(fd)
    }
}
