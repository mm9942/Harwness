package dev.harw.mobile

import android.app.KeyguardManager
import android.content.Context
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.File
import java.security.KeyStore
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicLong
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import uniffi.harw_mobile_ffi.ConnectionPhase

/** No local store, no account grant, no cursor. Only the selected, enrolled Cloud owner may address the cache. */
internal fun cloudDirectoryScope(state: WorkspaceState): String? {
    if (state.local || !state.canSetUp || !state.hasSavedSetup || !state.profileReady ||
        state.forgetting || state.phase == ConnectionPhase.REVOKED
    ) return null
    val selected = state.profileCatalog.activeId ?: return null
    val owner = state.windowOwnerKey() ?: return null
    return MessageDigest.getInstance("SHA-256").digest("harw/cloud-directory/v1\n$selected\n$owner".encodeToByteArray())
        .joinToString("") { "%02x".format(it) }
}

/** Dedicated one-active-profile display cache. No canonical data is stored or removed here. */
internal object CloudDirectoryCache {
    private const val KeyAlias = "harw.cloud-directory.view.v1"
    private const val Preference = "cloud_directory_retention_minutes"
    private const val Retired = "cloud_directory_retired"
    private val lock = Any()
    private val epoch = AtomicLong(0L)
    private var blocked = false
    private val _changes = MutableStateFlow(0L)
    val changes = _changes.asStateFlow()

    // Android documents known unlocked-device-required key defects through API 34.
    // Fail closed on those versions until a separately verified key policy is available.
    fun supported(): Boolean = Build.VERSION.SDK_INT >= 35
    fun retention(context: Context): Int = try {
        context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).getInt(Preference, CloudDirectoryDefaultMinutes)
            .takeIf { it in CloudDirectoryRetentionChoices } ?: 0
    } catch (_: RuntimeException) { 0 }
    fun setRetention(context: Context, minutes: Int): Boolean = synchronized(lock) {
        if (minutes !in CloudDirectoryRetentionChoices) return@synchronized false
        val stored = try {
            context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).edit().putInt(Preference, minutes).commit()
        } catch (_: Exception) { false }
        if (!stored) return@synchronized false
        if (minutes == 0) clearLocked(context) else _changes.value++
        true
    }
    fun ticket(): Long = epoch.get()
    fun stamp(context: Context): CloudDirectoryStamp? = try {
        val time = AndroidVaultPinClock(context).read()
        CloudDirectoryStamp(time.boot, time.elapsedMillis, System.currentTimeMillis())
    } catch (_: Exception) { null }
    private fun unlocked(context: Context): Boolean = supported() &&
        (context.getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager)?.isDeviceLocked == false
    private fun retired(context: Context): Boolean = try {
        context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).getBoolean(Retired, false)
    } catch (_: Exception) { true }
    private fun target(context: Context) = AtomicFile(File(context.noBackupFilesDir, "cloud-directory-view-v1/snapshot.aes"))
    private fun keyStore() = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
    private fun key(create: Boolean): SecretKey? {
        val store = keyStore()
        val existing = store.getKey(KeyAlias, null) as? SecretKey
        if (existing != null || !create) return existing
        val spec = KeyGenParameterSpec.Builder(KeyAlias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setKeySize(256)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setRandomizedEncryptionRequired(true)
            .setUnlockedDeviceRequired(true)
            .build()
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").apply { init(spec) }.generateKey()
    }

    private fun readLocked(context: Context, scope: String): CloudDirectoryProjection? {
        return try {
            val bytes = target(context).openRead().use { stream ->
                val buffer = ByteArray(CloudDirectoryEnvelope.MaxBytes + 1)
                var size = 0
                while (size < buffer.size) {
                    val read = stream.read(buffer, size, buffer.size - size)
                    if (read <= 0) break
                    size += read
                }
                buffer.copyOf(size)
            }
            val secret = key(false) ?: return null
            CloudDirectoryEnvelope.open(bytes, scope, secret)
        } catch (_: Exception) { null }
    }

    private fun writeLocked(context: Context, projection: CloudDirectoryProjection, stillCurrent: () -> Boolean): Boolean {
        val path = target(context)
        val directory = path.baseFile.parentFile ?: return false
        if (!directory.exists() && !directory.mkdirs()) return false
        val secret = key(true) ?: return false
        val bytes = CloudDirectoryEnvelope.seal(projection, secret)
        if (!stillCurrent()) return false
        val output = path.startWrite()
        return try {
            output.write(bytes)
            if (!stillCurrent()) { path.failWrite(output); false }
            else { path.finishWrite(output); true }
        } catch (_: Exception) { path.failWrite(output); false }
    }

    /** Call on IO after the foreground app gate. Check the same scope again before publishing. */
    fun read(context: Context, scope: String, ticket: Long, current: () -> Boolean): CloudDirectoryProjection? = synchronized(lock) {
        val minutes = retention(context)
        fun valid() = !blocked && !retired(context) && ticket == epoch.get() && minutes > 0 && unlocked(context) && current()
        if (!valid()) return@synchronized null
        val now = stamp(context) ?: return@synchronized null
        val projection = readLocked(context, scope) ?: return@synchronized null
        val visible = projection.visibleAt(now, minutes)
        if (!valid()) return@synchronized null
        if (visible == null) {
            clearLocked(context)
            return@synchronized null
        }
        // If only one slice expired, physically replace the record without extending the other timestamp.
        if (visible != projection) try {
            if (writeLocked(context, visible, ::valid)) _changes.value++ else clearLocked(context)
        } catch (_: Exception) { clearLocked(context) }
        visible.takeIf { valid() }
    }

    /** Only an already authorized successful page may call this, never transport/error state. */
    fun capture(
        context: Context, scope: String, ticket: Long, section: CloudDirectorySection,
        slice: CloudDirectorySlice, current: () -> Boolean,
    ): Boolean = synchronized(lock) {
        val minutes = retention(context)
        fun valid() = !blocked && !retired(context) && ticket == epoch.get() && minutes > 0 && unlocked(context) && current()
        if (!valid()) return@synchronized false
        val now = stamp(context) ?: return@synchronized false
        if (!slice.isFreshAt(now, minutes)) return@synchronized false
        try {
            val previous = readLocked(context, scope)?.visibleAt(now, minutes) ?: CloudDirectoryProjection(scope)
            // A late successful read must not replace a more recent observation of the same slice.
            val old = if (section == CloudDirectorySection.Sessions) previous.sessions else previous.projects
            if (old != null && old.observed.elapsedMs >= slice.observed.elapsedMs) return@synchronized false
            val saved = writeLocked(context, previous.replace(section, slice.copy(retentionMinutes = minOf(minutes, slice.retentionMinutes))), ::valid)
            if (saved) _changes.value++
            saved
        } catch (_: Exception) { false }
    }

    /** Rare authority/setting change, serialized with any in-flight write. Erase only the derived cloud cache. */
    fun clear(context: Context) = synchronized(lock) { clearLocked(context) }
    private fun clearLocked(context: Context) {
        epoch.incrementAndGet()
        blocked = true
        val preferences = runCatching { context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE) }.getOrNull()
        runCatching { preferences?.edit()?.putBoolean(Retired, true)?.commit() }
        val file = target(context)
        // Destroying either the file or its independent key makes the old data unavailable.
        val fileGone = runCatching { file.delete(); !file.baseFile.exists() && !File(file.baseFile.path + ".bak").exists() && !File(file.baseFile.path + ".new").exists() }.getOrDefault(false)
        val keyGone = runCatching { val store = keyStore(); store.deleteEntry(KeyAlias); !store.containsAlias(KeyAlias) }.getOrDefault(false)
        blocked = !fileGone && !keyGone
        if (!blocked) blocked = runCatching { preferences?.edit()?.putBoolean(Retired, false)?.commit() != true }.getOrDefault(true)
        _changes.value++
    }
}
