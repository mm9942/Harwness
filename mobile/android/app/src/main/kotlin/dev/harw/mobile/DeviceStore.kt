package dev.harw.mobile

import android.content.Context
import android.content.pm.PackageManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.security.keystore.StrongBoxUnavailableException
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import java.io.File
import java.io.FileNotFoundException
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.security.KeyStore
import java.security.SecureRandom
import java.util.UUID
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import uniffi.harw_mobile_ffi.KeystoreException

internal class DeviceStore(private val context: Context) : PersonalUiaRecoveryDisk {
    private val identityFile = AtomicFile(File(context.noBackupFilesDir, "identity.aes"))
    // Replace the legacy document at its original path so there is no stale
    // selector to fall back to after the catalog has been written.
    private val profileFile = AtomicFile(File(context.noBackupFilesDir, "server-profile.json"))
    private val fleetOriginFile = AtomicFile(File(context.noBackupFilesDir, "fleet-origin-v1.json"))
    private val workspaceAgentFile = AtomicFile(File(context.noBackupFilesDir, "workspace-agent-v1.aes"))
    private val personalUiaRecoveryFiles = arrayOf(
        AtomicFile(File(context.noBackupFilesDir, "personal-uia-recovery-v1.aes")),
        AtomicFile(File(context.noBackupFilesDir, "personal-uia-recovery-alt-v1.aes")),
    )
    private val personalUiaNoticesFile = AtomicFile(File(context.noBackupFilesDir, "personal-uia-notices-v1.aes"))
    private val dodAnswerFile = AtomicFile(File(context.noBackupFilesDir, "dod-answer-v1.aes"))
    private val dodPolicyFile = AtomicFile(File(context.noBackupFilesDir, "dod-alert-policies-v1.aes"))
    private val dodDismissalFile = AtomicFile(File(context.noBackupFilesDir, "dod-dismissals-v1.aes"))
    private val dodWakeFile = AtomicFile(File(context.noBackupFilesDir, "dod-wake-v1.aes"))
    private val dodCheckpointFile = AtomicFile(File(context.noBackupFilesDir, "dod-reconnect-v1.aes"))
    private val resetMarker = AtomicFile(File(context.noBackupFilesDir, "setup-reset.pending"))
    private val siwcHostFile = AtomicFile(File(context.noBackupFilesDir, "chatgpt-host-id"))
    private val siwcRegistrationFile = AtomicFile(File(context.noBackupFilesDir, "chatgpt-registration.json"))
    private val gatewaySiwcFile = AtomicFile(File(context.noBackupFilesDir, "chatgpt-gateway-registrations-v1.json"))

    /** Messages that wait for the end of a reply. */
    val followUps by lazy {
        FollowUpStore(File(context.noBackupFilesDir, "follow-ups-v1"), ::followUpKey, ::syncDirectory)
    }

    /** Opt-in copies of the newest assistant messages. A change of profile erases only these. */
    val personalUiaCopies by lazy {
        FollowUpStore(
            File(context.noBackupFilesDir, "personal-uia-copies-v1"), ::followUpKey, ::syncDirectory, MaxPersonalUiaCopyBytes,
        )
    }

    fun loadOrGenerateIdentity(generate: () -> ByteArray): ByteArray {
        val keyStore = KeyStore.getInstance(KeyStoreName).apply { load(null) }
        val existing = keyStore.getKey(KeyAlias, null) as? SecretKey
        val wrapped = identityFile.readIfPresent { it.readBytes() }
        if (wrapped != null) {
            val key = checkNotNull(existing) { "Android Keystore no longer contains this device identity's wrapping key." }
            check(wrapped.size > 1 + IvBytes + TagBytes && wrapped[0] == FormatVersion) {
                "The saved device identity has an invalid format."
            }
            val decryptor = Cipher.getInstance(Transformation)
            decryptor.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TagBytes * 8, wrapped, 1, IvBytes))
            decryptor.updateAAD(AssociatedData)
            return decryptor.doFinal(wrapped, 1 + IvBytes, wrapped.size - 1 - IvBytes)
        }

        val key = existing ?: createWrappingKey()
        val identity = generate()
        try {
            val encryptor = Cipher.getInstance(Transformation)
            encryptor.init(Cipher.ENCRYPT_MODE, key)
            check(encryptor.iv.size == IvBytes) { "Android Keystore returned an unexpected AES-GCM IV." }
            encryptor.updateAAD(AssociatedData)
            val wrapped = byteArrayOf(FormatVersion) + encryptor.iv + encryptor.doFinal(identity)
            identityFile.writeAtomically(wrapped)
            return identity
        } catch (error: Exception) {
            identity.fill(0)
            throw error
        }
    }

    private val filePins = AtomicFile(File(context.noBackupFilesDir, "cloud-files-pins-v1.json"))

    fun readFilePins(): String? = filePins.readIfPresent(::readBoundedStateDocument)
    fun writeFilePins(json: String) {
        val bytes = json.encodeToByteArray()
        require(bytes.size <= MaxStateDocumentBytes)
        filePins.writeAtomically(bytes, durableDirectory = true)
    }

    fun readSessionProfiles(): SessionProfileCatalog = profileFile.readIfPresent { input ->
        SessionProfileCatalog.decode(readBoundedStateBytes(input, SessionProfileCatalog.MaxStoredBytes))
    } ?: SessionProfileCatalog()

    fun saveSessionProfiles(expected: SessionProfileCatalog, next: SessionProfileCatalog) {
        check(readSessionProfiles() == expected) { "The selected session profile changed. Review it again." }
        if (expected.active != next.active) clearDodWake()
        // An offline copy never outlives the selection of its profile.
        if (expected.active != next.active) expected.activeId?.let(personalUiaCopies::eraseProfile)
        if (expected.rows.any { it !in next.rows }) {
            // Erase before committing removal. A disposable notice cache must
            // never keep a forgotten profile alive if the key becomes unusable.
            try {
                writePersonalUiaNotices(readPersonalUiaNotices().retaining(next))
            } catch (_: Exception) {
                personalUiaNoticesFile.deleteChecked()
            }
            // Unsent messages must not outlive their profile. A changed document keeps its row id.
            val kept = next.rows.map { it.id }.toSet()
            expected.rows.map { it.id }.filterNot { it in kept }.forEach(followUps::eraseProfile)
            expected.rows.filterNot { it in next.rows }.map { it.id }.forEach(personalUiaCopies::eraseProfile)
            // Dismissed warnings name their profile, so they leave with it as well.
            synchronized(DodCheckpointStorageLock) {
                try {
                    val before = checkNotNull(dodDismissalRows())
                    val after = before.retaining(kept)
                    if (after != before) writeDodDismissals(after)
                } catch (_: Exception) {
                    dodDismissalFile.deleteChecked()
                }
            }
        }
        expected.commitWithRecovery(next, erase = { slot -> personalUiaRecoveryFiles[slot].deleteChecked() }) {
            profileFile.writeAtomically(it, durableDirectory = true)
        }
    }

    fun readFleetOrigin(): String? = fleetOriginFile.readIfPresent(::readProfileDocument)

    fun installFleetOrigin(json: String) = synchronized(FleetOriginStorageLock) {
        check(readFleetOrigin() == null) { "A Fleet origin is already pinned for this role." }
        val bytes = json.toByteArray(Charsets.UTF_8)
        check(bytes.size <= 32 * 1024)
        fleetOriginFile.writeAtomically(bytes, durableDirectory = true)
    }

    override fun hasPersonalUiaRecovery(): Boolean =
        atomicFileExists(personalUiaRecoveryFiles[readSessionProfiles().recoverySlot].baseFile)

    override fun readPersonalUiaRecovery(): ByteArray? {
        val catalog = readSessionProfiles()
        return readProtectedState(
            personalUiaRecoveryFiles[catalog.recoverySlot], MaxPersonalUiaRecoveryBytes,
            catalog.recoveryAssociatedData(PersonalUiaRecoveryAssociatedData),
        )
    }

    override fun writePersonalUiaRecovery(plain: ByteArray) {
        val catalog = readSessionProfiles()
        check(catalog.active != null)
        writeProtectedState(
            personalUiaRecoveryFiles[catalog.recoverySlot], plain, MaxPersonalUiaRecoveryBytes,
            catalog.recoveryAssociatedData(PersonalUiaRecoveryAssociatedData),
        )
    }

    override fun clearPersonalUiaRecovery() =
        personalUiaRecoveryFiles[readSessionProfiles().recoverySlot].deleteChecked()

    fun readPersonalUiaNotices(): PersonalUiaCompletionNotices {
        val bytes = readProtectedState(personalUiaNoticesFile, MaxPersonalUiaNoticeBytes, PersonalUiaNoticesData)
        return try { PersonalUiaCompletionNotices.decode(bytes) } finally { bytes?.fill(0) }
    }

    fun writePersonalUiaNotices(notices: PersonalUiaCompletionNotices) {
        val bytes = notices.encode() ?: return personalUiaNoticesFile.deleteChecked()
        try {
            writeProtectedState(personalUiaNoticesFile, bytes, MaxPersonalUiaNoticeBytes, PersonalUiaNoticesData)
        } finally {
            bytes.fill(0)
        }
    }

    // Called with SharedStorageLock. Never replace a damaged enrollment or
    // reuse the human device key as an R18 agent.
    fun workspaceAgentSeed(): ByteArray {
        check(!hasPendingReset())
        val existing = readProtectedState(workspaceAgentFile, 32, WorkspaceAgentData)
        if (existing != null) {
            if (existing.size == 32) return existing
            existing.fill(0)
            throw MalformedProtectedState()
        }
        val fresh = ByteArray(32)
        try {
            java.security.SecureRandom().nextBytes(fresh)
            writeProtectedState(workspaceAgentFile, fresh, 32, WorkspaceAgentData)
            return fresh
        } catch (error: Exception) {
            fresh.fill(0)
            throw error
        }
    }

    fun readDodAnswer(): ByteArray? = readProtectedState(dodAnswerFile, MaxDodAnswerBytes, DodAssociatedData)

    private class MalformedProtectedState : IllegalArgumentException("Invalid protected connection state.")

    private fun readProtectedState(file: AtomicFile, maxBytes: Int, associatedData: ByteArray): ByteArray? = file.readIfPresent { input ->
        val wrapped = ByteArray(maxBytes + 1 + IvBytes + TagBytes + 1)
        var size = 0
        while (size < wrapped.size) {
            val read = input.read(wrapped, size, wrapped.size - size)
            if (read < 0) break
            size += read
        }
        if (size <= 1 + IvBytes + TagBytes || size >= wrapped.size || wrapped[0] != FormatVersion) {
            throw MalformedProtectedState()
        }
        val cipher = Cipher.getInstance(Transformation).apply {
            init(Cipher.DECRYPT_MODE, identityWrappingKey(), GCMParameterSpec(TagBytes * 8, wrapped, 1, IvBytes))
            updateAAD(associatedData)
        }
        cipher.doFinal(wrapped, 1 + IvBytes, size - 1 - IvBytes)
    }

    fun writeDodAnswer(plain: ByteArray) {
        writeProtectedState(dodAnswerFile, plain, MaxDodAnswerBytes, DodAssociatedData)
    }

    private fun writeProtectedState(file: AtomicFile, plain: ByteArray, maxBytes: Int, associatedData: ByteArray) {
        require(plain.size in 1..maxBytes)
        val cipher = Cipher.getInstance(Transformation).apply {
            init(Cipher.ENCRYPT_MODE, identityWrappingKey())
            updateAAD(associatedData)
        }
        check(cipher.iv.size == IvBytes)
        val wrapped = byteArrayOf(FormatVersion) + cipher.iv + cipher.doFinal(plain)
        file.writeAtomically(wrapped, durableDirectory = true)
    }

    fun clearDodAnswer() = dodAnswerFile.deleteChecked()

    // Called with SharedStorageLock. Authenticate the active selector, complete
    // pinned profile and wrapped enrollment even on a cold FCM process start.
    // Reading a hint must never create a device identity or open a connection.
    private fun dodWakeData(): ByteArray {
        check(!hasPendingReset())
        val active = checkNotNull(readSessionProfiles().active)
        val wrapped = checkNotNull(identityFile.readIfPresent { readBoundedStateBytes(it) })
        val digest = java.security.MessageDigest.getInstance("SHA-256")
        digest.update("$KeyAlias:dod-wake-v1".encodeToByteArray())
        digest.update(SessionProfileCatalog(listOf(active), active.id).encode())
        return digest.digest(wrapped)
    }

    fun readDodWake(): DodWakeConsent? {
        if (!atomicFileExists(dodWakeFile.baseFile)) return null
        val plain = readProtectedState(dodWakeFile, MaxDodWakeBytes, dodWakeData()) ?: return null
        return try { DodWakeConsent.decode(plain) } finally { plain.fill(0) }
    }

    fun writeDodWake(consent: DodWakeConsent) {
        val plain = consent.encode()
        try { writeProtectedState(dodWakeFile, plain, MaxDodWakeBytes, dodWakeData()) }
        finally { plain.fill(0) }
    }

    fun clearDodWake() {
        cancelDodWake(context)
        dodWakeFile.deleteChecked()
    }

    private fun identityWrappingKey(): SecretKey {
        val keyStore = KeyStore.getInstance(KeyStoreName).apply { load(null) }
        return checkNotNull(keyStore.getKey(KeyAlias, null) as? SecretKey)
    }

    // Null means the disposable cache was confirmed damaged. Platform I/O
    // and Keystore failures propagate without replacing potentially valid rows.
    private fun dodCheckpoints(): DodNotificationCheckpoints? {
        val plain = try {
            readProtectedState(dodCheckpointFile, MaxDodCheckpointBytes, DodCheckpointAssociatedData)
        } catch (_: MalformedProtectedState) {
            return null
        } catch (_: AEADBadTagException) {
            return null
        } ?: return DodNotificationCheckpoints()
        return try {
            DodNotificationCheckpoints.decode(plain)
        } catch (_: IOException) {
            // This decoder reads an in-memory byte array, never the device filesystem.
            null
        } catch (_: IllegalArgumentException) {
            null
        }
    }

    private fun dodPolicies(): DodAlertPolicies {
        val plain = readProtectedState(dodPolicyFile, MaxDodPolicyBytes, DodPolicyData) ?: return DodAlertPolicies()
        return try { DodAlertPolicies.decode(plain) } finally { plain.fill(0) }
    }

    fun readDodPolicy(scope: DodCheckpointScope): DodAlertPolicy = synchronized(DodCheckpointStorageLock) {
        check(!hasPendingReset())
        dodPolicies().get(scope)
    }

    fun saveDodPolicy(
        scope: DodCheckpointScope, expected: DodAlertPolicy, next: DodAlertPolicy, current: () -> Boolean,
    ): Boolean = synchronized(DodCheckpointStorageLock) {
        if (!current() || hasPendingReset()) return@synchronized false
        val policies = dodPolicies()
        if (policies.get(scope) != expected || !current() || hasPendingReset()) return@synchronized false
        val encoded = policies.replace(scope, next).encode()
        try {
            writeProtectedState(dodPolicyFile, encoded, MaxDodPolicyBytes, DodPolicyData)
            dodAlertPolicyRevision.value++
        } finally {
            encoded.fill(0)
        }
        true
    }

    // Null means confirmed damage, as in dodCheckpoints. Platform failures propagate.
    private fun dodDismissalRows(): DodDismissalStore? {
        val plain = try {
            readProtectedState(dodDismissalFile, MaxDodDismissalBytes, DodDismissalData)
        } catch (_: MalformedProtectedState) {
            return null
        } catch (_: AEADBadTagException) {
            return null
        } ?: return DodDismissalStore()
        return try {
            DodDismissalStore.decode(plain)
        } catch (_: IOException) {
            // This decoder reads an in-memory byte array, never the device filesystem.
            null
        } catch (_: IllegalArgumentException) {
            null
        } finally {
            plain.fill(0)
        }
    }

    // Called with DodCheckpointStorageLock.
    private fun writeDodDismissals(rows: DodDismissalStore) {
        val encoded = rows.encode()
        try {
            writeProtectedState(dodDismissalFile, encoded, MaxDodDismissalBytes, DodDismissalData)
            dodDismissalRevision.value++
        } finally {
            encoded.fill(0)
        }
    }

    /** Never throws. What cannot be read hides nothing. */
    fun readDodDismissals(scope: DodCheckpointScope): DodDismissals = synchronized(DodCheckpointStorageLock) {
        try {
            if (hasPendingReset()) DodDismissals() else dodDismissalRows()?.get(scope) ?: DodDismissals()
        } catch (_: Exception) {
            DodDismissals()
        }
    }

    /** Null means that nothing was saved. [current] runs under the storage lock and must not take another one.
     * Confirmed damage starts a new store. A store that only cannot be read right now is never replaced. */
    fun saveDodDismissals(
        scope: DodCheckpointScope, current: () -> Boolean, change: (DodDismissals) -> DodDismissals,
    ): DodDismissals? = synchronized(DodCheckpointStorageLock) {
        try {
            if (!current() || hasPendingReset()) return@synchronized null
            val rows = dodDismissalRows() ?: DodDismissalStore()
            val before = rows.get(scope)
            val after = change(before)
            if (after == before) return@synchronized before
            if (!current() || hasPendingReset()) return@synchronized null
            writeDodDismissals(rows.replace(scope, after))
            after
        } catch (_: Exception) {
            null
        }
    }

    fun readDodCheckpoint(scope: DodCheckpointScope): DodReconnectCheckpoint? =
        synchronized(DodCheckpointStorageLock) { dodCheckpoints()?.get(scope) }

    fun writeDodCheckpoint(
        scope: DodCheckpointScope, checkpoint: DodReconnectCheckpoint?, current: () -> Boolean,
    ): Boolean = synchronized(DodCheckpointStorageLock) {
        if (!current() || hasPendingReset()) return@synchronized false
        val before = dodCheckpoints() ?: if (checkpoint != null) {
            // A confirmed live position can replace a damaged cache atomically.
            DodNotificationCheckpoints()
        } else return@synchronized true
        val after = before.record(scope, checkpoint)
        if (!current() || hasPendingReset()) return@synchronized false
        if (after != before) {
            writeProtectedState(dodCheckpointFile, after.encode(), MaxDodCheckpointBytes, DodCheckpointAssociatedData)
        }
        true
    }

    fun hasSavedSetup(): Boolean = atomicFileExists(identityFile.baseFile) || atomicFileExists(profileFile.baseFile)

    fun hasSavedIdentity(): Boolean = atomicFileExists(identityFile.baseFile)

    override fun hasPendingReset(): Boolean = atomicFileExists(resetMarker.baseFile)

    /** Call under the app-wide connection storage lock. Never send the legacy UUID to another gateway. */
    fun chatgptGatewayRegistration(gatewayScope: String, legacyScope: String): GatewaySiwcRegistration {
        val rows = readGatewaySiwcRegistrations()
        rows[gatewayScope]?.let { return it }
        val legacy = legacyGatewaySiwcRegistration(
            siwcRegistrationFile.readIfPresent(::readProfileDocument), legacyScope,
        ) { siwcHostFile.readIfPresent(::readProfileDocument) }
        // A legacy UUID can be migrated only once, even if an old route is
        // imported a second time. Retain all other gateway state on disk.
        val selected = legacy?.takeUnless { candidate -> rows.values.any { it.hostId == candidate.hostId } }
            ?: GatewaySiwcRegistration("urn:uuid:${UUID.randomUUID()}")
        writeGatewaySiwcRegistrations(rows + (gatewayScope to selected))
        return selected
    }

    fun saveChatgptGatewayRegistration(
        gatewayScope: String,
        expected: GatewaySiwcRegistration,
        next: GatewaySiwcRegistration,
    ) {
        val rows = readGatewaySiwcRegistrations()
        if (rows[gatewayScope] != expected || next.hostId != expected.hostId ||
            (next != expected && (next.revision <= expected.revision || next.revision - expected.revision != 1L))
        ) {
            throw SiwcFailure("The saved ChatGPT gateway sign-in changed. Start sign-in again.")
        }
        // Also sync an unchanged registration before token exchange. A
        // preceding failed directory sync may have left visible but not
        // durably confirmed bytes; mere readback cannot recover that.
        writeGatewaySiwcRegistrations(rows + (gatewayScope to next))
    }

    private fun readGatewaySiwcRegistrations(): Map<String, GatewaySiwcRegistration> =
        gatewaySiwcFile.readIfPresent { decodeGatewaySiwcRegistrations(readBoundedStateDocument(it)) }
            ?: emptyMap()

    private fun writeGatewaySiwcRegistrations(rows: Map<String, GatewaySiwcRegistration>) {
        val bytes = encodeGatewaySiwcRegistrations(rows).encodeToByteArray()
        require(bytes.size <= MaxStateDocumentBytes)
        gatewaySiwcFile.writeAtomically(bytes, durableDirectory = true)
    }

    private fun readBoundedStateDocument(input: InputStream): String =
        readBoundedStateBytes(input).decodeToString(throwOnInvalidSequence = true)

    private fun readBoundedStateBytes(input: InputStream, limit: Int = MaxStateDocumentBytes): ByteArray {
        val bytes = java.io.ByteArrayOutputStream()
        val chunk = ByteArray(8 * 1024)
        while (true) {
            val count = input.read(chunk)
            if (count < 0) break
            require(bytes.size() + count <= limit)
            bytes.write(chunk, 0, count)
        }
        return bytes.toByteArray()
    }

    fun purgeSetup() {
        // A marker failure must still lead directly to secure erasure. Attempt each
        // deletion independently so either removal of the seed or of its key fences it.
        val markerFailure = runCatching(::markResetPending).exceptionOrNull()
        val failures = listOf(
            runCatching { workspaceAgentFile.deleteChecked() }.exceptionOrNull(),
            runCatching { identityFile.deleteChecked() }.exceptionOrNull(),
            runCatching { deleteWrappingKey() }.exceptionOrNull(),
            runCatching { profileFile.deleteChecked() }.exceptionOrNull(),
            runCatching { VpnSettingsStore(context).clearPolicy() }.exceptionOrNull(),
            runCatching { clearDodAnswer() }.exceptionOrNull(),
            runCatching { clearDodWake() }.exceptionOrNull(),
            // The profile may already be gone. Erase both slots independently.
            runCatching { personalUiaRecoveryFiles[0].deleteChecked() }.exceptionOrNull(),
            runCatching { personalUiaRecoveryFiles[1].deleteChecked() }.exceptionOrNull(),
            runCatching { personalUiaNoticesFile.deleteChecked() }.exceptionOrNull(),
            runCatching { AtomicFile(File(context.noBackupFilesDir, "standing-diagnosis-v1.json")).deleteChecked() }.exceptionOrNull(),
            runCatching { synchronized(DodCheckpointStorageLock) { dodCheckpointFile.deleteChecked() } }.exceptionOrNull(),
            runCatching { synchronized(DodCheckpointStorageLock) { dodPolicyFile.deleteChecked() } }.exceptionOrNull(),
            runCatching { synchronized(DodCheckpointStorageLock) { dodDismissalFile.deleteChecked() } }.exceptionOrNull(),
            runCatching { siwcHostFile.deleteChecked() }.exceptionOrNull(),
            runCatching { siwcRegistrationFile.deleteChecked() }.exceptionOrNull(),
            runCatching { filePins.deleteChecked() }.exceptionOrNull(),
            runCatching { gatewaySiwcFile.deleteChecked() }.exceptionOrNull(),
            runCatching { followUps.eraseAll() }.exceptionOrNull(),
            runCatching { personalUiaCopies.eraseAll() }.exceptionOrNull(),
            runCatching { AndroidPlatformKeystore(context).delete(FollowUpKeySlot) }.exceptionOrNull(),
            runCatching { AndroidPlatformKeystore(context).delete(CloudTransferKeySlot) }.exceptionOrNull(),
            runCatching { CloudDraftStore.eraseAll(context) }.exceptionOrNull(),
        ).filterNotNull()
        if (failures.isNotEmpty()) {
            val failure = failures.first()
            failures.drop(1).forEach(failure::addSuppressed)
            if (markerFailure != null) {
                failure.addSuppressed(markerFailure)
                // Deleting the profile and wrapped seed can free space for the marker.
                runCatching(::markResetPending).exceptionOrNull()?.let(failure::addSuppressed)
            }
            throw failure
        }
        resetMarker.deleteChecked()
    }

    private fun markResetPending() {
        // Existence is the marker. Preserve it even if sync fails so another launch
        // can detect it and retry the purge.
        FileOutputStream(resetMarker.baseFile, true).use { it.fd.sync() }
    }

    private fun deleteWrappingKey() {
        val keyStore = KeyStore.getInstance(KeyStoreName).apply { load(null) }
        if (keyStore.containsAlias(KeyAlias)) keyStore.deleteEntry(KeyAlias)
        check(!keyStore.containsAlias(KeyAlias)) { "Android Keystore did not remove the wrapping key." }
    }

    private fun createWrappingKey(): SecretKey {
        if (context.packageManager.hasSystemFeature(PackageManager.FEATURE_STRONGBOX_KEYSTORE)) {
            try {
                return generateWrappingKey(strongBox = true)
            } catch (_: StrongBoxUnavailableException) {
                // Devices can advertise StrongBox while temporarily running out of key slots.
            }
        }
        return generateWrappingKey(strongBox = false)
    }

    private fun generateWrappingKey(strongBox: Boolean): SecretKey {
        val parameters = KeyGenParameterSpec.Builder(
            KeyAlias,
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

    private fun AtomicFile.writeAtomically(bytes: ByteArray, durableDirectory: Boolean = false) {
        val output = startWrite()
        try {
            output.write(bytes)
            if (durableDirectory) output.fd.sync()
            finishWrite(output)
        } catch (error: Exception) {
            failWrite(output)
            throw error
        }
        if (durableDirectory) syncDirectory(requireNotNull(baseFile.parentFile))
        check(readFully().contentEquals(bytes)) { "Android could not confirm that connection data was saved." }
    }

    private fun syncDirectory(directory: File) {
        val opened = Os.open(
            directory.path,
            OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC or OsConstants.O_NONBLOCK,
            0,
        )
        try {
            check(OsConstants.S_ISDIR(Os.fstat(opened).st_mode)) {
                "Connection data sync target is not a directory."
            }
            Os.fsync(opened)
        } finally {
            Os.close(opened)
        }
    }

    /** Own data key, so waiting messages never depend on the wrapping key of the device identity. */
    private fun followUpKey(create: Boolean): ByteArray {
        val keystore = AndroidPlatformKeystore(context)
        return try {
            keystore.unwrap(FollowUpKeySlot)
        } catch (missing: KeystoreException.Missing) {
            if (!create) throw missing
            val generated = ByteArray(32).also(SecureRandom()::nextBytes)
            try {
                keystore.wrap(FollowUpKeySlot, generated.copyOf())
                generated
            } catch (error: Exception) {
                generated.fill(0)
                throw error
            }
        }
    }

    private fun AtomicFile.deleteChecked() {
        delete()
        check(!atomicFileExists(baseFile)) {
            "Android could not remove saved connection data."
        }
    }

    private fun <T> AtomicFile.readIfPresent(read: (java.io.InputStream) -> T): T? {
        val input = try {
            openRead()
        } catch (error: FileNotFoundException) {
            if (atomicFileExists(baseFile)) throw error
            return null
        }
        return input.use(read)
    }

    private companion object {
        val FleetOriginStorageLock = Any()
        val DodCheckpointStorageLock = Any()
        const val KeyStoreName = "AndroidKeyStore"
        const val KeyAlias = "dev.harw.mobile.identity.v1"
        const val FollowUpKeySlot = "follow-ups-v1"
        const val Transformation = "AES/GCM/NoPadding"
        const val FormatVersion: Byte = 1
        const val IvBytes = 12
        const val MaxStateDocumentBytes = 1024 * 1024
        const val MaxDodAnswerBytes = MaxStateDocumentBytes
        const val TagBytes = 16
        val AssociatedData = KeyAlias.toByteArray(Charsets.UTF_8)
        val PersonalUiaRecoveryAssociatedData = "$KeyAlias:personal-uia-recovery-v1".encodeToByteArray()
        val PersonalUiaNoticesData = "$KeyAlias:personal-uia-notices-v1".encodeToByteArray()
        val WorkspaceAgentData = "$KeyAlias:workspace-agent-v1".encodeToByteArray()
        val DodAssociatedData = "$KeyAlias:exact-dod-answer-v1".encodeToByteArray()
        val DodPolicyData = "$KeyAlias:dod-alert-policies-v1".encodeToByteArray()
        val DodDismissalData = "$KeyAlias:dod-dismissals-v1".encodeToByteArray()
        val DodCheckpointAssociatedData = "$KeyAlias:dod-reconnect-v1".encodeToByteArray()
    }
}
