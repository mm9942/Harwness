package dev.harw.mobile

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import android.util.Size
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.StringRes
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.multi.qrcode.QRCodeMultiReader
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.InputStream
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.security.KeyStore
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileOnionRecoveryEndpoint
import uniffi.harw_mobile_ffi.MobileOnionRecoveryProgress
import uniffi.harw_mobile_ffi.MobileOnionRecoveryScan
import uniffi.harw_mobile_ffi.MobileOnionRolloverCheckpointStore
import uniffi.harw_mobile_ffi.MobileOnionRolloverPhase
import uniffi.harw_mobile_ffi.MobileOnionRolloverReview
import uniffi.harw_mobile_ffi.MobileOnionRolloverStatus
import uniffi.harw_mobile_ffi.MobileOnionRolloverStorageException
import uniffi.harw_mobile_ffi.ServerProfile

private const val MaxRoleBytes = 16 * 1024
private const val MaxRecoveryBundleBytes = 2 * 1024 * 1024
private const val RolePrefix = "harw.onion.role.v1."
private const val FloorPrefix = "harw.onion.floor.v1."
private const val AndroidKeyStore = "AndroidKeyStore"
private const val RotationChannel = "onion-rotation"
private const val RotationTagPrefix = "onion-rotation:"
private const val RotationNoticeId = 1043
private const val RotationNoticePrefs = "harw_onion_rotation_notice"
private val Digest = Regex("[0-9a-f]{64}")
private val Checkpoint = Regex("[0-9a-f]{128}")
private val Counter = Regex("[0-9a-f]{16}")
private val RolloverLock = Any()
/** One rotation read at a time: a concurrent status read can be busy, which would look unknown. */
private val RotationReads = Mutex()

/** Outlives the screen that started a recovery, which may still read its file. */
private val RecoveryCleanup by lazy { CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate) }

/** A failure whose visible text is a resource; the message stays English. */
internal interface LocalizedFailure {
    val textRes: Int
}

internal class LocalizedStateFailure(@StringRes override val textRes: Int, message: String) :
    IllegalStateException(message), LocalizedFailure

internal class LocalizedArgumentFailure(@StringRes override val textRes: Int, message: String) :
    IllegalArgumentException(message), LocalizedFailure

internal data class OnionRolloverProfileVisit(
    val profile: ServerProfile,
    val deviceNodeId: String,
    val source: SessionProfileVisit,
    val lifecycle: Long,
)

internal data class ReviewedOnionRollover(
    val visit: OnionRolloverProfileVisit,
    val publicRole: String,
    val review: MobileOnionRolloverReview,
)

internal data class OnionRolloverRecoveryTarget(
    val visit: OnionRolloverProfileVisit,
    val profile: ServerProfile,
    val roleKey: String,
)

internal enum class OnionRotationPhase { NotManaged, Current, Pending, Expired, Committed, RecoveryNeeded }

/** [generation] is null when no generation could be verified. */
internal data class OnionRotation(
    val profileKey: String,
    val phase: OnionRotationPhase,
    val generation: ULong? = null,
    val offerExpiresAtMs: ULong? = null,
)

internal fun onionRotation(profileKey: String, status: MobileOnionRolloverStatus) = OnionRotation(
    profileKey = profileKey,
    phase = when (status.phase) {
        MobileOnionRolloverPhase.CURRENT -> OnionRotationPhase.Current
        MobileOnionRolloverPhase.PENDING ->
            if (status.offerExpired) OnionRotationPhase.Expired else OnionRotationPhase.Pending
        MobileOnionRolloverPhase.COMMITTED -> OnionRotationPhase.Committed
        MobileOnionRolloverPhase.RECOVERY_NEEDED -> OnionRotationPhase.RecoveryNeeded
    },
    generation = status.activeGeneration,
    offerExpiresAtMs = status.offerExpiresAtMs,
)

internal fun readOnionRolloverRole(input: InputStream): String {
    val bytes = try {
        readBounded(input, MaxRoleBytes, "Invalid public Onion rollover role.")
    } catch (_: IllegalArgumentException) {
        throw LocalizedArgumentFailure(
            R.string.l10n_connection_onion_invalid_role,
            "Invalid public Onion rollover role.",
        )
    }
    return bytes.decodeToString(throwOnInvalidSequence = true)
}

internal fun readOnionRolloverRecovery(input: InputStream, invalid: String): ByteArray =
    readBounded(input, MaxRecoveryBundleBytes, invalid)

private fun readBounded(input: InputStream, maxBytes: Int, invalid: String): ByteArray {
    val output = ByteArrayOutputStream()
    val buffer = ByteArray(4096)
    while (true) {
        val count = input.read(buffer, 0, minOf(buffer.size, maxBytes + 1 - output.size()))
        if (count < 0) break
        require(count > 0 && output.size() + count <= maxBytes) { invalid }
        output.write(buffer, 0, count)
    }
    require(output.size() > 0) { invalid }
    return output.toByteArray()
}

/** The local role record and journal are private no-backup app data. The
 * independently retained floor and opt-in marker are held by Android Keystore.
 */
internal class AndroidOnionRollover(context: Context) {
    private val directory = File(context.noBackupFilesDir, "onion-rollover-v1")

    fun mount(core: MobileCore, profile: ServerProfile): Boolean = mountRoleKey(core, profile) != null

    fun mountRoleKey(core: MobileCore, profile: ServerProfile): String? = synchronized(RolloverLock) {
        val profileKey = core.onionRolloverProfileKey(profile) ?: return@synchronized null
        require(Digest.matches(profileKey))
        val store = keyStore()
        val rolePrefix = "$RolePrefix$profileKey."
        val marker = aliases(store, rolePrefix, limit = 2).singleOrNullOrThrow()
        val location = File(directory, profileKey)
        val record = File(location, "role.json")
        if (marker == null) {
            if (!Files.notExists(location.toPath(), NOFOLLOW_LINKS)) {
                throw LocalizedStateFailure(
                    R.string.l10n_connection_onion_role_unverifiable,
                    "The saved Onion rollover role cannot be verified.",
                )
            }
            return@synchronized null
        }
        requireMarker(store, marker)
        check(Files.isDirectory(directory.toPath(), NOFOLLOW_LINKS))
        val roleKey = marker.removePrefix(rolePrefix)
        require(Digest.matches(roleKey))
        val role = readRole(record)
        core.mountOnionRollover(profile, role, roleKey, File(location, "journal").path, humanCheckpoints(roleKey, rolePrefix, marker, record, role), false)
        roleKey
    }

    /** Read the local rotation state without dialing. Null means it could not be checked, which is not a verdict. */
    suspend fun rotation(core: MobileCore, profile: ServerProfile, current: () -> Boolean): OnionRotation? =
        withContext(Dispatchers.IO) {
            val profileKey = core.onionRolloverProfileKey(profile) ?: return@withContext null
            val roleKey = try {
                SharedStorageLock.withLock {
                    if (!current()) return@withContext null
                    mountRoleKey(core, profile)
                }
            } catch (error: CancellationException) {
                throw error
            } catch (_: MobileException.Busy) {
                return@withContext null
            } catch (_: Exception) {
                // A saved opt-in that no longer verifies must never look like a static profile.
                return@withContext OnionRotation(profileKey, OnionRotationPhase.RecoveryNeeded)
            }
            if (roleKey == null) return@withContext OnionRotation(profileKey, OnionRotationPhase.NotManaged)
            // The native read calls back into the checkpoint owner, so hold no lock here.
            val status = try {
                core.onionRolloverStatus(profile, roleKey)
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                return@withContext null
            }
            onionRotation(profileKey, status)
        }

    fun install(core: MobileCore, profile: ServerProfile, consent: ReviewedOnionRollover) = synchronized(RolloverLock) {
        val checked = core.reviewOnionRollover(profile, consent.publicRole)
        if (checked != consent.review) {
            throw LocalizedStateFailure(
                R.string.l10n_connection_onion_selection_changed,
                "The selected server or device enrollment changed.",
            )
        }
        require(Digest.matches(checked.profileKey) && Digest.matches(checked.roleKey))
        val rolePrefix = "$RolePrefix${checked.profileKey}."
        val marker = rolePrefix + checked.roleKey
        val store = keyStore()
        val previous = aliases(store, rolePrefix, limit = 2).singleOrNullOrThrow()
        if (previous != null && previous != marker) {
            throw LocalizedStateFailure(
                R.string.l10n_connection_onion_other_role,
                "This profile already has a different enrolled Onion rollover role.",
            )
        }

        val location = File(directory, checked.profileKey)
        val record = File(location, "role.json")
        val journal = File(location, "journal")
        ensureDirectory(directory)
        ensureDirectory(location)
        if (previous == null) {
            if (!Files.notExists(record.toPath(), NOFOLLOW_LINKS) || !Files.notExists(journal.toPath(), NOFOLLOW_LINKS)) {
                throw LocalizedStateFailure(
                    R.string.l10n_connection_onion_needs_recovery,
                    "An earlier Onion rollover enrollment requires recovery.",
                )
            }
            // Persist opt-in first. A lost role file may never restore v1 routing.
            createMarker(store, marker)
        }
        requireMarker(store, marker)
        if (Files.notExists(record.toPath(), NOFOLLOW_LINKS)) {
            writeRole(record, consent.publicRole)
        } else {
            if (core.reviewOnionRollover(profile, readRole(record)) != checked) {
                throw LocalizedStateFailure(
                    R.string.l10n_connection_onion_other_role,
                    "This profile already has a different enrolled Onion rollover role.",
                )
            }
        }
        val stored = readRole(record)
        val checkpoint = humanCheckpoints(checked.roleKey, rolePrefix, marker, record, stored)
        val provision = shouldProvisionOnionRollover(
            newRoleMarker = previous == null,
            hasFloor = checkpoint.current(checked.roleKey) != null,
        )
        core.mountOnionRollover(profile, stored, checked.roleKey, journal.path, checkpoint, provision)
    }

    /** The recovery service reviewed for this enrollment with its document. Null when none was added.
     * A damaged record throws and is never treated as absent. Call with [SharedStorageLock]. */
    fun recoveryEndpoint(
        core: MobileCore, profile: ServerProfile, roleKey: String,
    ): Pair<String, MobileOnionRecoveryEndpoint>? = synchronized(RolloverLock) {
        val record = recoveryRecord(core, profile, roleKey)
        if (Files.notExists(record.toPath(), NOFOLLOW_LINKS)) return@synchronized null
        val document = readRole(record)
        document to core.reviewOnionRecoveryEndpoint(profile, roleKey, document)
    }

    /** Save only the document a person reviewed, and only over the service named in that review. */
    fun installRecoveryEndpoint(
        core: MobileCore, profile: ServerProfile, roleKey: String,
        document: String, reviewed: MobileOnionRecoveryEndpoint, replaces: String?,
    ) = synchronized(RolloverLock) {
        if (recoveryEndpoint(core, profile, roleKey)?.second?.endpointKey != replaces) {
            throw LocalizedStateFailure(
                R.string.l10n_connection_onion_recovery_service_changed,
                "The saved recovery service changed.",
            )
        }
        if (core.reviewOnionRecoveryEndpoint(profile, roleKey, document) != reviewed) {
            throw LocalizedStateFailure(
                R.string.l10n_connection_onion_reviewed_service_changed,
                "The reviewed recovery service changed.",
            )
        }
        writeRole(recoveryRecord(core, profile, roleKey), document)
    }

    private fun recoveryRecord(core: MobileCore, profile: ServerProfile, roleKey: String): File {
        // Also proves the marker, so this never creates a directory for an unenrolled profile.
        if (mountRoleKey(core, profile) != roleKey) {
            throw LocalizedStateFailure(
                R.string.l10n_connection_onion_role_changed,
                "The enrolled Onion rollover role changed.",
            )
        }
        val profileKey = checkNotNull(core.onionRolloverProfileKey(profile))
        require(Digest.matches(profileKey))
        return File(File(directory, profileKey), "recovery-endpoint.json")
    }
}

/** Call on Main. Null when this profile is no longer selected or its state could not be checked. */
internal suspend fun readOnionRotation(app: HarwApplication, profile: ServerProfile): OnionRotation? {
    val connection = app.connection
    fun current(): Boolean {
        val now = connection.state.value
        return now.profile == profile && now.profileReady && now.canSetUp && !now.stopping && !now.forgetting
    }
    if (!current()) return null
    return RotationReads.withLock {
        try {
            AndroidOnionRollover(app).rotation(connection.fleetCore(), profile, ::current).takeIf { current() }
        } catch (error: CancellationException) {
            throw error
        } catch (_: Exception) {
            null
        }
    }
}

/** One finished connection attempt whose rotation state is worth a look. */
internal data class OnionRotationCheck(val profile: ServerProfile, val phase: ConnectionPhase, val attempt: UInt)

internal fun onionRotationCheck(state: WorkspaceState): OnionRotationCheck? {
    val profile = state.profile ?: return null
    val ended = state.phase == ConnectionPhase.CONNECTED || state.phase == ConnectionPhase.FAILED ||
        state.phase == ConnectionPhase.RECONNECTING
    if (!ended || state.workerProfile || !state.profileReady || !state.canSetUp || state.stopping || state.forgetting) return null
    return OnionRotationCheck(profile, state.phase, state.attempt)
}

/** Identity of the problem worth a notice. Routine rotations have none. */
internal fun onionRotationNotice(rotation: OnionRotation): String? = when (rotation.phase) {
    OnionRotationPhase.RecoveryNeeded -> "recovery"
    OnionRotationPhase.Expired -> "expired:${rotation.generation}:${rotation.offerExpiresAtMs}"
    OnionRotationPhase.NotManaged, OnionRotationPhase.Current,
    OnionRotationPhase.Pending, OnionRotationPhase.Committed -> null
}

internal fun updateOnionRotationNotice(context: Context, rotation: OnionRotation) {
    val manager = context.getSystemService(NotificationManager::class.java) ?: return
    val prefs = context.getSharedPreferences(RotationNoticePrefs, Context.MODE_PRIVATE)
    val tag = RotationTagPrefix + rotation.profileKey
    val token = onionRotationNotice(rotation)
    if (token == null) {
        manager.cancel(tag, RotationNoticeId)
        prefs.edit().remove(rotation.profileKey).apply()
        return
    }
    // A dismissed notice must not return each time the screen opens.
    if (prefs.getString(rotation.profileKey, null) == token) return
    val display = context.harwDisplayContext()
    manager.createNotificationChannel(
        NotificationChannel(
            RotationChannel, display.getString(R.string.harw_onion_rotation_channel), NotificationManager.IMPORTANCE_DEFAULT,
        ),
    )
    if (!manager.areNotificationsEnabled() ||
        manager.getNotificationChannel(RotationChannel)?.importance == NotificationManager.IMPORTANCE_NONE
    ) return
    val open = PendingIntent.getActivity(
        context, RotationNoticeId,
        Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
    val text = if (rotation.phase == OnionRotationPhase.Expired) R.string.harw_onion_rotation_notice_expired
    else R.string.harw_onion_rotation_notice_recovery
    val notice = Notification.Builder(context, RotationChannel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(display.getString(R.string.harw_onion_rotation_notice_title))
        .setContentText(display.getString(text))
        .setContentIntent(open)
        .setAutoCancel(true)
        .setVisibility(Notification.VISIBILITY_SECRET)
        .build()
    try {
        manager.notify(tag, RotationNoticeId, notice)
        prefs.edit().putString(rotation.profileKey, token).apply()
    } catch (_: SecurityException) {
    }
}

internal fun clearOnionRotationNotices(context: Context) {
    context.getSystemService(NotificationManager::class.java)?.let { manager ->
        manager.activeNotifications.filter { it.tag?.startsWith(RotationTagPrefix) == true }
            .forEach { manager.cancel(it.tag, it.id) }
    }
    context.getSharedPreferences(RotationNoticePrefs, Context.MODE_PRIVATE).edit().clear().apply()
}

internal fun shouldProvisionOnionRollover(newRoleMarker: Boolean, hasFloor: Boolean): Boolean {
    // An existing opt-in can outlive the journal and the checkpoint. Their
    // absence cannot authorize a return to the original locator generation.
    if (!newRoleMarker && !hasFloor) {
        throw LocalizedStateFailure(
            R.string.l10n_connection_onion_checkpoint_unavailable,
            "The saved Onion rollover checkpoint is unavailable.",
        )
    }
    return !hasFloor
}

private fun humanCheckpoints(
    scope: String,
    rolePrefix: String,
    marker: String,
    record: File,
    exactRole: String,
) = AndroidRolloverCheckpoints(scope, FloorPrefix, RolloverLock) {
    val store = keyStore()
    check(aliases(store, rolePrefix, limit = 2).singleOrNullOrThrow() == marker)
    requireMarker(store, marker)
    check(readRole(record) == exactRole)
    store
}

private data class FloorMarker(val alias: String, val order: ULong, val commitment: ByteArray)

internal class AndroidRolloverCheckpoints(
    private val scope: String,
    private val floorPrefix: String,
    private val lock: Any,
    private val currentRole: () -> KeyStore,
) : MobileOnionRolloverCheckpointStore {
    override fun current(roleKey: String): ByteArray? = underKeystore(lock) {
        check(scope == roleKey)
        floors(currentRole()).lastOrNull()?.commitment
    }

    override fun compareAndSet(roleKey: String, expected: ByteArray?, next: ByteArray) = underKeystore(lock) {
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

    private fun prefix() = "$floorPrefix$scope."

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

private inline fun <T> underKeystore(lock: Any, action: () -> T): T = synchronized(lock) {
    try {
        action()
    } catch (_: Exception) {
        throw MobileOnionRolloverStorageException.Unavailable()
    }
}

internal object AndroidRolloverMarkers {
    fun load(): KeyStore = keyStore()

    fun withPrefix(store: KeyStore, prefix: String, limit: Int): List<String> =
        aliases(store, prefix, limit)

    fun verify(store: KeyStore, alias: String) = requireMarker(store, alias)

    fun retain(store: KeyStore, alias: String) = createMarker(store, alias)
}

private fun keyStore(): KeyStore = KeyStore.getInstance(AndroidKeyStore).apply { load(null) }

private fun aliases(store: KeyStore, prefix: String, limit: Int): List<String> =
    store.aliases().asSequence().filter { it.startsWith(prefix) }.take(limit).toList()

private fun List<String>.singleOrNullOrThrow(): String? {
    if (size > 1) {
        throw LocalizedStateFailure(
            R.string.l10n_connection_onion_role_ambiguous,
            "The saved Onion rollover role is ambiguous.",
        )
    }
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
    val key = store.getKey(alias, null) as? SecretKey ?: throw LocalizedStateFailure(
        R.string.l10n_connection_onion_key_unavailable,
        "The device checkpoint key is unavailable.",
    )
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

private data class RecoveryEndpointReview(
    val target: OnionRolloverRecoveryTarget,
    val document: String,
    val endpoint: MobileOnionRecoveryEndpoint,
    val previous: MobileOnionRecoveryEndpoint?,
)

/** Further sources for the signed history: codes shown in person and one separately reviewed service.
 * Both only deliver bytes to the same recovery that a chosen file goes through. */
@Composable
internal fun OnionRecoveryActions(state: WorkspaceState, profile: ServerProfile) {
    val context = LocalContext.current
    val connection = (context.applicationContext as? HarwApplication)?.connection ?: return
    val rollover = remember { AndroidOnionRollover(context.applicationContext) }
    val scope = rememberCoroutineScope()
    var target by remember(profile) { mutableStateOf<OnionRolloverRecoveryTarget?>(null) }
    var scanning by remember(profile) { mutableStateOf(false) }
    var review by remember(profile) { mutableStateOf<RecoveryEndpointReview?>(null) }
    var known by remember(profile) { mutableStateOf<MobileOnionRecoveryEndpoint?>(null) }
    var notice by remember(profile) { mutableStateOf<Int?>(null) }
    var busy by remember(profile) { mutableStateOf(false) }
    var revision by remember { mutableIntStateOf(0) }

    LaunchedEffect(profile, state.canSetUp, revision) {
        if (!state.canSetUp) return@LaunchedEffect
        known = try {
            val core = connection.fleetCore()
            withContext(Dispatchers.IO) {
                SharedStorageLock.withLock {
                    rollover.mountRoleKey(core, profile)?.let { rollover.recoveryEndpoint(core, profile, it) }?.second
                }
            }
        } catch (error: CancellationException) {
            throw error
        } catch (_: Exception) {
            // Unknown is not absent. Every action reads the record again before it acts.
            null
        }
    }

    fun work(failure: Int, action: suspend () -> Unit) {
        if (busy) return
        busy = true
        notice = null
        scope.launch {
            try {
                action()
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                notice = failure
            } finally {
                busy = false
            }
        }
    }

    suspend fun recover(selected: OnionRolloverRecoveryTarget, bundle: ByteArray) {
        val file = File(context.noBackupFilesDir, "onion-recovery-import.json")
        try {
            withContext(Dispatchers.IO) {
                Files.deleteIfExists(file.toPath())
                file.writeBytes(bundle)
            }
            connection.state.first { !it.setupPending }
            connection.recoverOnionRollover(selected, Uri.fromFile(file))
            // Nothing starts when the selected profile or its connection changed meanwhile.
            if (!connection.state.value.setupPending) notice = R.string.harw_onion_recovery_service_failed
        } finally {
            RecoveryCleanup.launch {
                connection.state.first { !it.setupPending }
                withContext(Dispatchers.IO) { Files.deleteIfExists(file.toPath()) }
            }
        }
    }

    fun fetch(selected: OnionRolloverRecoveryTarget) = work(R.string.harw_onion_recovery_service_failed) {
        connection.state.first { !it.setupPending }
        notice = R.string.harw_onion_recovery_service_fetching
        val core = connection.fleetCore()
        val bundle = try {
            withContext(Dispatchers.IO) {
                val saved = SharedStorageLock.withLock {
                    rollover.recoveryEndpoint(core, selected.profile, selected.roleKey)
                }
                core.fetchOnionRecovery(selected.profile, selected.roleKey, checkNotNull(saved).first)
            }
        } catch (_: MobileException.Session) {
            notice = R.string.harw_onion_recovery_service_empty
            return@work
        } catch (_: MobileException.Connect) {
            notice = R.string.harw_onion_recovery_service_unusable
            return@work
        }
        notice = null
        recover(selected, bundle)
    }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val selected = target
        if (uri != null && selected != null) work(R.string.harw_onion_recovery_service_invalid) {
            val core = connection.fleetCore()
            review = withContext(Dispatchers.IO) {
                val document = checkNotNull(context.contentResolver.openInputStream(uri)).use(::readOnionRolloverRole)
                SharedStorageLock.withLock {
                    val previous = rollover.recoveryEndpoint(core, selected.profile, selected.roleKey)?.second
                    val endpoint = core.reviewOnionRecoveryEndpoint(selected.profile, selected.roleKey, document)
                    RecoveryEndpointReview(selected, document, endpoint, previous)
                }
            }
        }
    }

    val enabled = state.canSetUp && !busy
    OutlinedButton(enabled = enabled, onClick = {
        notice = null
        connection.prepareOnionRolloverRecovery {
            target = it
            scanning = true
        }
    }) { Text(stringResource(R.string.harw_onion_recovery_scan)) }
    if (known != null) OutlinedButton(enabled = enabled, onClick = {
        connection.prepareOnionRolloverRecovery(::fetch)
    }) { Text(stringResource(R.string.harw_onion_recovery_service_fetch)) }
    OutlinedButton(enabled = enabled, onClick = {
        notice = null
        connection.prepareOnionRolloverRecovery {
            target = it
            picker.launch(arrayOf("application/json", "text/plain", "application/octet-stream"))
        }
    }) {
        Text(stringResource(
            if (known == null) R.string.harw_onion_recovery_service_add else R.string.harw_onion_recovery_service_replace,
        ))
    }
    notice?.let { Text(stringResource(it), Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodySmall) }

    val scanTarget = target
    if (scanning && scanTarget != null) OnionRecoveryScanner(
        onDone = { bundle ->
            scanning = false
            work(R.string.harw_onion_recovery_service_failed) { recover(scanTarget, bundle) }
        },
        onDismiss = { scanning = false },
    )
    review?.let { shown ->
        RecoveryEndpointDialog(
            shown,
            onConfirm = {
                review = null
                work(R.string.harw_onion_recovery_service_invalid) {
                    val core = connection.fleetCore()
                    withContext(Dispatchers.IO) {
                        SharedStorageLock.withLock {
                            check(connection.state.value.profile == shown.target.profile)
                            rollover.installRecoveryEndpoint(
                                core, shown.target.profile, shown.target.roleKey,
                                shown.document, shown.endpoint, shown.previous?.endpointKey,
                            )
                        }
                    }
                    revision++
                    notice = R.string.harw_onion_recovery_service_saved
                }
            },
            onDismiss = { review = null },
        )
    }
}

@Composable
private fun RecoveryEndpointDialog(review: RecoveryEndpointReview, onConfirm: () -> Unit, onDismiss: () -> Unit) {
    val endpoint = review.endpoint
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.harw_onion_recovery_service_review)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(stringResource(R.string.harw_onion_recovery_service_compare))
                Text(stringResource(R.string.harw_onion_recovery_service_address, endpoint.onion))
                Text(stringResource(R.string.harw_onion_recovery_service_node, endpoint.node))
                Text(stringResource(R.string.harw_onion_recovery_service_fingerprint, endpoint.fingerprint))
                review.previous?.let {
                    Text(
                        stringResource(R.string.harw_onion_recovery_service_previous, it.fingerprint),
                        color = MaterialTheme.colorScheme.error,
                    )
                }
            }
        },
        confirmButton = {
            Button(onClick = onConfirm) {
                Text(stringResource(
                    if (review.previous == null) R.string.harw_onion_recovery_service_save
                    else R.string.harw_onion_recovery_service_replace,
                ))
            }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.common_cancel)) } },
    )
}

/** Stays open until every code of one history was seen, in any order. Closing it discards the scan. */
@Composable
private fun OnionRecoveryScanner(onDone: (ByteArray) -> Unit, onDismiss: () -> Unit) {
    val context = LocalContext.current
    val open = remember { AtomicBoolean(true) }
    val close = { if (open.compareAndSet(true, false)) onDismiss() }
    var allowed by remember {
        mutableStateOf(ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED)
    }
    var message by remember { mutableIntStateOf(R.string.harw_onion_recovery_scan_hint) }
    var scan by remember { mutableStateOf(MobileOnionRecoveryScan()) }
    var progress by remember { mutableStateOf<MobileOnionRecoveryProgress?>(null) }
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        allowed = granted
        if (!granted) message = R.string.harw_onion_recovery_scan_unavailable
    }
    LaunchedEffect(Unit) {
        if (!allowed) permission.launch(Manifest.permission.CAMERA)
    }
    DisposableEffect(scan) {
        val current = scan
        onDispose { current.destroy() }
    }

    fun read(text: String) {
        if (!open.get()) return
        val next = try {
            scan.add(text)
        } catch (_: MobileException) {
            message = R.string.harw_onion_recovery_scan_foreign
            return
        }
        progress = next
        message = R.string.harw_onion_recovery_scan_hint
        if (next.received < next.total) return
        val bundle = try {
            scan.bundle()
        } catch (_: MobileException) {
            null
        }
        if (bundle != null) {
            if (open.compareAndSet(true, false)) onDone(bundle)
            return
        }
        // The codes contradict their own digest, so none of them can be kept.
        scan = MobileOnionRecoveryScan()
        progress = null
        message = R.string.harw_onion_recovery_scan_foreign
    }

    Dialog(
        onDismissRequest = close,
        properties = DialogProperties(usePlatformDefaultWidth = false, securePolicy = SecureFlagPolicy.SecureOn),
    ) {
        Surface(Modifier.fillMaxSize()) {
            Column {
                HarwHeader(stringResource(R.string.harw_onion_recovery_scan_title), onBack = close) {}
                Text(stringResource(message), Modifier.padding(16.dp))
                progress?.let {
                    Text(
                        stringResource(
                            R.string.harw_onion_recovery_scan_progress, it.received.toString(), it.total.toString(),
                        ),
                        Modifier.padding(horizontal = 16.dp),
                        style = MaterialTheme.typography.titleMedium,
                    )
                }
                if (allowed) OnionRecoveryCamera(
                    Modifier.fillMaxWidth().weight(1f),
                    onUnavailable = { message = R.string.harw_onion_recovery_scan_unavailable },
                    onRead = ::read,
                )
            }
        }
    }
}

@Composable
private fun OnionRecoveryCamera(modifier: Modifier, onUnavailable: () -> Unit, onRead: (String) -> Unit) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current
    val view = remember { PreviewView(context).apply {
        implementationMode = PreviewView.ImplementationMode.COMPATIBLE
        scaleType = PreviewView.ScaleType.FIT_CENTER
    } }
    DisposableEffect(lifecycle, view) {
        val main = ContextCompat.getMainExecutor(context)
        val worker = Executors.newSingleThreadExecutor()
        val preview = Preview.Builder().build().apply { setSurfaceProvider(view.surfaceProvider) }
        // Dense codes need more pixels than the default VGA analysis.
        val strategy = ResolutionStrategy(Size(1280, 960), ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER)
        val analysis = ImageAnalysis.Builder()
            .setResolutionSelector(ResolutionSelector.Builder().setResolutionStrategy(strategy).build())
            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
            .setOutputImageFormat(ImageAnalysis.OUTPUT_IMAGE_FORMAT_YUV_420_888)
            .build()
        var disposed = false
        var provider: ProcessCameraProvider? = null
        analysis.setAnalyzer(worker) { image ->
            try {
                val plane = image.planes[0]
                if (image.width !in 1..4096 || image.height !in 1..4096 ||
                    plane.pixelStride != 1 || plane.rowStride !in image.width..8192
                ) return@setAnalyzer
                val text = readRecoveryFrame(yPlaneBytes(plane.buffer), image.width, image.height, plane.rowStride)
                if (text != null) main.execute {
                    if (!disposed && lifecycle.lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) onRead(text)
                }
            } catch (_: ReaderException) {
                // No readable QR in this frame.
            } catch (_: RuntimeException) {
                // A malformed frame is never logged or forwarded to another decoder.
            } finally {
                image.close()
            }
        }
        try {
            val camera = ProcessCameraProvider.getInstance(context)
            camera.addListener({
                if (!disposed) try {
                    provider = camera.get().also {
                        it.bindToLifecycle(lifecycle, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
                    }
                } catch (_: Exception) {
                    onUnavailable()
                }
            }, main)
        } catch (_: Exception) {
            onUnavailable()
        }
        onDispose {
            disposed = true
            analysis.clearAnalyzer()
            provider?.unbind(preview, analysis)
            worker.shutdown()
        }
    }
    AndroidView(factory = { view }, modifier = modifier)
}

private fun readRecoveryFrame(data: ByteArray, width: Int, height: Int, stride: Int): String? {
    require(data.size >= (height - 1) * stride + width)
    val pixels = PlanarYUVLuminanceSource(data, stride, height, 0, 0, width, height, false)
    val frame = BinaryBitmap(HybridBinarizer(pixels))
    // Never choose between different codes in the camera view.
    return QRCodeMultiReader().decodeMultiple(frame, mapOf(DecodeHintType.TRY_HARDER to true)).singleOrNull()?.text
}
