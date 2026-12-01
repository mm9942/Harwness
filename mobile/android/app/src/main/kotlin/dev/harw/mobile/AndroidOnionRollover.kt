package dev.harw.mobile

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.InputStream
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileOnionRolloverCheckpointStore
import uniffi.harw_mobile_ffi.MobileOnionRolloverReview
import uniffi.harw_mobile_ffi.MobileOnionRolloverStorageException
import uniffi.harw_mobile_ffi.ServerProfile

private const val MaxRoleBytes = 16 * 1024
private const val RolePrefix = "harw.onion.role.v1."
private const val FloorPrefix = "harw.onion.floor.v1."
private const val AndroidKeyStore = "AndroidKeyStore"
private val Digest = Regex("[0-9a-f]{64}")
private val Checkpoint = Regex("[0-9a-f]{128}")
private val Counter = Regex("[0-9a-f]{16}")
private val RolloverLock = Any()

internal data class ReviewedOnionRollover(
    val visit: SessionProfileVisit,
    val publicRole: String,
    val review: MobileOnionRolloverReview,
)

internal fun readOnionRolloverRole(input: InputStream): String {
    val output = ByteArrayOutputStream()
    val buffer = ByteArray(4096)
    while (true) {
        val count = input.read(buffer, 0, minOf(buffer.size, MaxRoleBytes + 1 - output.size()))
        if (count < 0) break
        require(count > 0 && output.size() + count <= MaxRoleBytes) { "Invalid public Onion rollover role." }
        output.write(buffer, 0, count)
    }
    require(output.size() > 0) { "Invalid public Onion rollover role." }
    return output.toByteArray().decodeToString(throwOnInvalidSequence = true)
}

/** The local role record and journal are private no-backup app data. The
 * independently retained floor and opt-in marker are held by Android Keystore.
 */
internal class AndroidOnionRollover(context: Context) {
    private val directory = File(context.noBackupFilesDir, "onion-rollover-v1")

    fun mount(core: MobileCore, profile: ServerProfile): Boolean = synchronized(RolloverLock) {
        val profileKey = core.onionRolloverProfileKey(profile) ?: return@synchronized false
        require(Digest.matches(profileKey))
        val store = keyStore()
        val rolePrefix = "$RolePrefix$profileKey."
        val marker = aliases(store, rolePrefix, limit = 2).singleOrNullOrThrow()
        val location = File(directory, profileKey)
        val record = File(location, "role.json")
        if (marker == null) {
            check(Files.notExists(location.toPath(), NOFOLLOW_LINKS)) { "The saved Onion rollover role cannot be verified." }
            return@synchronized false
        }
        requireMarker(store, marker)
        check(Files.isDirectory(directory.toPath(), NOFOLLOW_LINKS))
        val roleKey = marker.removePrefix(rolePrefix)
        require(Digest.matches(roleKey))
        val role = readRole(record)
        core.mountOnionRollover(profile, role, roleKey, File(location, "journal").path, AndroidCheckpoints(roleKey, rolePrefix, marker, record, role), false)
        true
    }

    fun install(core: MobileCore, profile: ServerProfile, consent: ReviewedOnionRollover) = synchronized(RolloverLock) {
        val checked = core.reviewOnionRollover(profile, consent.publicRole)
        check(checked == consent.review) { "The selected server or device enrollment changed." }
        require(Digest.matches(checked.profileKey) && Digest.matches(checked.roleKey))
        val rolePrefix = "$RolePrefix${checked.profileKey}."
        val marker = rolePrefix + checked.roleKey
        val store = keyStore()
        val previous = aliases(store, rolePrefix, limit = 2).singleOrNullOrThrow()
        check(previous == null || previous == marker) { "This profile already has a different enrolled Onion rollover role." }

        val location = File(directory, checked.profileKey)
        val record = File(location, "role.json")
        val journal = File(location, "journal")
        ensureDirectory(directory)
        ensureDirectory(location)
        if (previous == null) {
            check(Files.notExists(record.toPath(), NOFOLLOW_LINKS) && Files.notExists(journal.toPath(), NOFOLLOW_LINKS)) {
                "An earlier Onion rollover enrollment requires recovery."
            }
            // Persist opt-in first. A lost role file may never restore v1 routing.
            createMarker(store, marker)
        }
        requireMarker(store, marker)
        if (Files.notExists(record.toPath(), NOFOLLOW_LINKS)) {
            writeRole(record, consent.publicRole)
        } else {
            check(core.reviewOnionRollover(profile, readRole(record)) == checked) {
                "This profile already has a different enrolled Onion rollover role."
            }
        }
        val stored = readRole(record)
        val checkpoint = AndroidCheckpoints(checked.roleKey, rolePrefix, marker, record, stored)
        val fresh = checkpoint.current(checked.roleKey) == null
        core.mountOnionRollover(profile, stored, checked.roleKey, journal.path, checkpoint, fresh)
    }
}

private data class FloorMarker(val alias: String, val order: ULong, val commitment: ByteArray)

private class AndroidCheckpoints(
    private val scope: String,
    private val rolePrefix: String,
    private val marker: String,
    private val record: File,
    private val exactRole: String,
) : MobileOnionRolloverCheckpointStore {
    override fun current(roleKey: String): ByteArray? = underKeystore {
        check(scope == roleKey)
        floors(currentRole()).lastOrNull()?.commitment
    }

    override fun compareAndSet(roleKey: String, expected: ByteArray?, next: ByteArray) = underKeystore {
        check(scope == roleKey && next.size == 64 && (expected == null || expected.size == 64))
        val store = currentRole()
        val markers = floors(store)
        val prior = markers.lastOrNull()
        check(if (expected == null) prior == null else prior?.commitment?.contentEquals(expected) == true)
        markers.dropLast(1).forEach { deleteMarker(store, it.alias) }
        val order = prior?.order ?: 0uL
        check(order < ULong.MAX_VALUE)
        val marker = prefix() + (order + 1uL).toString(16).padStart(16, '0') + "." + next.lowerHex()
        // The journal write is already durable. Retain the new OS watermark
        // before removing the old one. A crash can leave these two consecutive
        // markers. The highest marker is then checked against the signed journal.
        createMarker(store, marker)
        if (prior != null) deleteMarker(store, prior.alias)
        Unit
    }

    private fun currentRole(): KeyStore {
        val store = keyStore()
        check(aliases(store, rolePrefix, limit = 2).singleOrNullOrThrow() == marker)
        requireMarker(store, marker)
        check(readRole(record) == exactRole)
        return store
    }

    private fun prefix() = "$FloorPrefix$scope."

    private fun floors(store: KeyStore): List<FloorMarker> {
        val prefix = prefix()
        val names = aliases(store, prefix, limit = 3)
        check(names.size <= 2)
        val found = names.map { name ->
            requireMarker(store, name)
            val (order, commitment) = name.removePrefix(prefix).split('.').also { check(it.size == 2) }
            check(Counter.matches(order) && Checkpoint.matches(commitment))
            val serial = order.toULong(16)
            check(serial > 0uL)
            FloorMarker(name, serial, commitment.chunked(2).map { it.toInt(16).toByte() }.toByteArray())
        }.sortedBy(FloorMarker::order)
        requireConsecutiveRolloverMarkers(found.map(FloorMarker::order))
        return found
    }
}

internal fun requireConsecutiveRolloverMarkers(orders: List<ULong>) {
    check(orders.size <= 2 && orders.all { it > 0uL })
    if (orders.size == 2) {
        check(orders[1] > orders[0] && orders[1] - orders[0] == 1uL)
    }
}

private inline fun <T> underKeystore(action: () -> T): T = synchronized(RolloverLock) {
    try {
        action()
    } catch (_: Exception) {
        throw MobileOnionRolloverStorageException.Unavailable()
    }
}

private fun keyStore(): KeyStore = KeyStore.getInstance(AndroidKeyStore).apply { load(null) }

private fun aliases(store: KeyStore, prefix: String, limit: Int): List<String> =
    store.aliases().asSequence().filter { it.startsWith(prefix) }.take(limit).toList()

private fun List<String>.singleOrNullOrThrow(): String? {
    check(size <= 1) { "The saved Onion rollover role is ambiguous." }
    return singleOrNull()
}

private fun createMarker(store: KeyStore, alias: String) {
    check(!store.containsAlias(alias))
    val spec = KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT)
        .setKeySize(256)
        .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
        .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
        .setUnlockedDeviceRequired(true)
    KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, AndroidKeyStore).apply { init(spec.build()) }.generateKey()
    requireMarker(keyStore(), alias)
}

private fun requireMarker(store: KeyStore, alias: String) {
    val key = store.getKey(alias, null) as? SecretKey ?: error("The device checkpoint key is unavailable.")
    // A listed key may still be locked or invalidated. Exercise the local key
    // without exporting it or signing anything.
    Cipher.getInstance("AES/GCM/NoPadding").init(Cipher.ENCRYPT_MODE, key)
}

private fun deleteMarker(store: KeyStore, alias: String) {
    store.deleteEntry(alias)
    check(!keyStore().containsAlias(alias))
}

private fun ByteArray.lowerHex(): String = joinToString("") { "%02x".format(it.toInt() and 0xff) }

private fun ensureDirectory(directory: File) {
    if (Files.notExists(directory.toPath(), NOFOLLOW_LINKS)) Os.mkdir(directory.path, 0x1c0)
    check(Files.isDirectory(directory.toPath(), NOFOLLOW_LINKS))
}

private fun readRole(path: File): String {
    val parent = requireNotNull(path.parentFile)
    check(Files.isDirectory(parent.toPath(), NOFOLLOW_LINKS))
    val descriptor = Os.open(
        path.path,
        OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC or OsConstants.O_NONBLOCK,
        0,
    )
    try {
        check(OsConstants.S_ISREG(Os.fstat(descriptor).st_mode))
        return FileInputStream(descriptor).use(::readOnionRolloverRole)
    } finally {
        if (descriptor.valid()) Os.close(descriptor)
    }
}

private fun writeRole(path: File, role: String) {
    val bytes = role.encodeToByteArray()
    require(bytes.isNotEmpty() && bytes.size <= MaxRoleBytes)
    val file = AtomicFile(path)
    val output = file.startWrite()
    try {
        output.write(bytes)
        output.fd.sync()
        file.finishWrite(output)
    } catch (error: Exception) {
        file.failWrite(output)
        throw error
    }
    val parent = Os.open(
        requireNotNull(path.parent), OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC, 0,
    )
    try {
        check(OsConstants.S_ISDIR(Os.fstat(parent).st_mode))
        Os.fsync(parent)
    } finally {
        Os.close(parent)
    }
    check(readRole(path) == role)
}
