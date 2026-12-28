package dev.harw.mobile

import android.content.Context
import android.util.AtomicFile
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import uniffi.harw_mobile_ffi.KeystoreException
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileFleetHubCustody
import uniffi.harw_mobile_ffi.MobileFleetHubCustodyException
import uniffi.harw_mobile_ffi.MobileFleetHubKeyMaterialSink
import uniffi.harw_mobile_ffi.MobileFleetHubKeyStore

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
