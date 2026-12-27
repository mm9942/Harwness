package dev.harw.mobile

import android.app.Activity
import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.graphics.Bitmap
import android.system.Os
import android.system.OsConstants
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.PhotoLibrary
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

internal object LocalUiaDevCapability {
    private val lib by lazy { System.loadLibrary("harw_mobile_ffi") }

    fun current(app: HarwApplication): LocalUiaProfile? {
        if (!BuildConfig.LOCAL_UIA) return null
        return try {
            lib
            LocalUiaProfile.parse(activeProfileNative(app))
        } catch (_: LinkageError) {
            null
        } catch (_: Exception) {
            null
        }
    }

    private external fun activeProfileNative(app: Application): String?
}

internal class PinDigits {
    private val bytes = ByteArray(16)
    var count by mutableIntStateOf(0)
        private set
    fun canAdd(pinLength: Int?): Boolean = count < bytes.size && (pinLength == null || count < pinLength)
    fun add(digit: Int) {
        val index = count
        if (index >= bytes.size || digit !in 0..9) return
        bytes[index] = (0x30 + digit).toByte()
        count = index + 1
    }
    fun erase() { if (count > 0) bytes[--count] = 0 }
    fun clear() { bytes.fill(0); count = 0 }
    fun take(): ByteArray = bytes.copyOf(count).also { clear() }
}

internal sealed interface DevUiaView {
    data object Opening : DevUiaView
    data class Gate(
        val new: Boolean,
        val prompt: Boolean = false,
        val info: String? = null,
        val optIn: Boolean = false,
        val biometric: Boolean = false,
        val recovering: Boolean = false,
        val disableBiometric: Boolean = false,
        val autoBiometric: Boolean = false,
        val changePin: Boolean = false,
        val pinLength: Int? = null,
    ) : DevUiaView {
        val needsConfirmation get() = new || changePin
    }
    data object OfferBiometric : DevUiaView
    data object Authorized : DevUiaView
    class Parked(val stopExact: (() -> Unit)?) : DevUiaView
    data object ParkedCheckUnavailable : DevUiaView
    class Ready(val chat: UiaRoomChatConnection, val biometricNotice: String? = null) : DevUiaView
    class Stop(
        val text: String,
        val restartableScope: VaultPinScope? = null,
        val diagnostic: VaultPinEnrollmentStage? = null,
    ) : DevUiaView
}

private data class DevUiaBinding(
    val native: AndroidUiaRoomPinNative,
    val pin: VaultPinController,
    val biometric: AndroidVaultBiometricSlot,
) {
    fun close() {
        try { biometric.close() } finally {
            try { pin.relock() } finally { native.close() }
        }
    }
}

internal enum class VaultAccess { Vault, AppStart, EnableBiometrics, DisableBiometrics, ConfirmPin, ChangePin }

/** Scoped authentication presentation. No unlocked state is serialized. */
internal class LocalUiaDevSession(
    private val app: HarwApplication,
    val profile: LocalUiaProfile,
    private val access: VaultAccess = VaultAccess.Vault,
    /** The phone UIA whose private room opens after the unlock; null is the anonymous room. */
    val uia: LocalPersonalUiaChoice? = null,
) {
    private val worker = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    val lifetime: Job get() = checkNotNull(worker.coroutineContext[Job])
    private val guard = Any()
    private val fence = LocalUiaRouteFence()
    private val profileMap = LocalUiaDevProfiles(app.noBackupFilesDir.toPath()) { path ->
        val fd = Os.open(path.toString(), OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC, 0)
        try {
            check(OsConstants.S_ISDIR(Os.fstat(fd).st_mode))
            Os.fsync(fd)
        } finally { Os.close(fd) }
    }
    private fun text(id: Int, vararg args: Any): String = app.harwDisplayContext().getString(id, *args)

    private var binding: DevUiaBinding? = null
    private var registered: VaultPinScope? = null
    private var nativePromptVisible = false
    @Volatile private var biometricAvailability = VaultBiometricAvailability.Unavailable
    @Volatile private var biometricSupported = false
    @Volatile private var pinLength: Int? = null

    private val biometricEnabled: Boolean
        get() = biometricSupported && biometricAvailability == VaultBiometricAvailability.Enrolled

    private fun biometricManagement(): VaultBiometricAvailability =
        if (!biometricSupported && biometricAvailability == VaultBiometricAvailability.Eligible) {
            VaultBiometricAvailability.Unavailable
        } else biometricAvailability
    private val projection = MutableStateFlow<DevUiaView>(DevUiaView.Opening)
    val view = projection.asStateFlow()
    val pin = PinDigits()
    val confirmation = PinDigits()

    init {
        worker.launch {
            var startupStage = VaultPinEnrollmentStage.Profile
            try {
                requireCurrent()
                val existing = profileMap.lookup(profile)
                startupStage = VaultPinEnrollmentStage.Claim
                val disk = existing?.let { AndroidVaultPinStateStore.reopenAssistantEnrollment(app, it) }
                val registration = disk?.read()?.registration
                val length = disk?.pinLength()
                val resumeGate = if (disk != null &&
                    (registration === VaultPinRegistration.Provisioning || registration is VaultPinRegistration.Recovering)
                ) {
                    val blocked = disk.enrollmentResumeBlocker()
                    if (blocked == null) DevUiaView.Gate(new = false, recovering = true)
                    else enrollmentStop(blocked, disk.scope.takeIf { mayRestartUncommitted(disk) })
                } else null
                val canUseBiometric = AndroidVaultBiometricSlot.supported(app)
                val slotState = if (registration is VaultPinRegistration.Ready && disk != null) {
                    AndroidVaultBiometricSlot.forSelectedStore(app, disk).use { it.availability() }
                } else VaultBiometricAvailability.Unavailable
                synchronized(guard) {
                    if (!fence.active()) return@synchronized
                    registered = existing
                    biometricSupported = canUseBiometric
                    biometricAvailability = slotState
                    pinLength = length
                    projection.value = when (registration) {
                        null, VaultPinRegistration.Fresh -> if (access == VaultAccess.Vault) DevUiaView.Gate(new = true, prompt = true)
                            else DevUiaView.Stop(text(R.string.pin_settings_requires_vault))
                        is VaultPinRegistration.Ready -> DevUiaView.Opening
                        VaultPinRegistration.Provisioning, is VaultPinRegistration.Recovering ->
                            if (access == VaultAccess.Vault) resumeGate ?: enrollmentStop(VaultPinEnrollmentStage.Claim)
                            else enrollmentStop(VaultPinEnrollmentStage.Claim)
                    }
                }
                if (registration is VaultPinRegistration.Ready && disk != null) {
                    AndroidUiaRoomPinNative.forSelectedStore(app, disk).use { probe ->
                        if (access != VaultAccess.Vault || !interceptParked(probe, disk.scope)) publishFreshPinGate()
                    }
                }
            } catch (e: CancellationException) { throw e }
            catch (_: Exception) { stop(enrollmentStop(startupStage)) }
        }
    }

    fun prompt() = synchronized(guard) {
        val gate = projection.value as? DevUiaView.Gate
        if (fence.active() && gate != null) projection.value = gate.copy(prompt = true)
    }

    fun enterPinDigit(gate: DevUiaView.Gate, digit: Int, confirming: Boolean, activity: Activity?) {
        val submit = synchronized(guard) {
            if (!fence.active() || projection.value !== gate) return
            val digits = if (confirming) confirmation else pin
            digits.add(digit)
            !confirming && gate.pinLength == digits.count
        }
        if (submit) authenticate(activity)
    }

    fun changePinFromLock() = synchronized(guard) {
        val gate = projection.value as? DevUiaView.Gate ?: return@synchronized
        if (!fence.active() || !gate.biometric || gate.changePin) return@synchronized
        clearDigits()
        projection.value = pinGate(prompt = true, change = true)
    }

    fun cancelPinChange(): Boolean = synchronized(guard) {
        if (access == VaultAccess.ChangePin || (projection.value as? DevUiaView.Gate)?.changePin != true) {
            return@synchronized false
        }
        clearDigits()
        projection.value = pinGate(prompt = true)
        true
    }

    fun authenticate(activity: Activity?) {
        val next = synchronized(guard) {
            val gate = projection.value as? DevUiaView.Gate ?: return
            if (!fence.active() || !gate.prompt || pin.count !in 8..16 ||
                (gate.needsConfirmation && confirmation.count !in 8..16)
            ) return
            val first = pin.take()
            val second = confirmation.take()
            projection.value = DevUiaView.Opening
            Triple(gate, first, second)
        }
        val authentication = worker.launch {
            val (gate, entered, confirmed) = next
            val enroll = gate.new
            val resume = gate.recovering
            try {
                requireCurrent()
                // Do not create any journal or hardware key for mismatched PINs.
                if (gate.needsConfirmation && !java.security.MessageDigest.isEqual(entered, confirmed)) {
                    showGate(enroll, text(R.string.local_uia_room_pin_mismatch), change = gate.changePin)
                    return@launch
                }
                val current = getBinding(enroll) ?: return@launch
                val scope = synchronized(guard) { registered }
                if (!enroll && !resume) {
                    checkNotNull(scope)
                    if (access == VaultAccess.Vault && interceptParked(current.native, scope)) return@launch
                }
                if (gate.changePin) {
                    authenticatePinChange(current, activity, entered, confirmed)
                    return@launch
                }
                var bioSetupFailed = false
                var bioShutdown: VaultBiometricAvailability? = null
                val action = when {
                    enroll -> current.pin.create(entered, confirmed)
                    resume -> current.pin.resumeEnrollment(entered)
                    gate.disableBiometric -> current.pin.unlockAndDisableBiometric(entered, current.biometric) {
                        bioShutdown = it
                    }
                    gate.optIn -> {
                        // Prove the PIN before any permanent optional claim. Do not keep the
                        // room open under a system prompt and do not regenerate staged material.
                        val check = current.pin.unlock(entered.copyOf())
                        if (check != VaultPinAction.Unlocked) {
                            when (check) {
                                VaultPinAction.Rejected -> showGate(false, text(R.string.local_uia_room_pin_rejected), optIn = true)
                                is VaultPinAction.Delayed -> showGate(false, delayInfo(check), optIn = true)
                                is VaultPinAction.RecoveryRequired -> stop(text(R.string.local_uia_room_recovery_required))
                                else -> showGate(false, text(R.string.local_uia_room_biometric_not_enabled), optIn = true)
                            }
                            return@launch
                        }
                        current.pin.relock()
                        requireCurrent()
                        val grant = try {
                            activity?.let {
                                requestBioGrant(
                                    it, current.biometric::prepareOptIn, current.biometric::showOptIn, current.biometric::cancel,
                                    current.biometric::finishExplicitOptInCancellation,
                                )
                            }
                        } catch (e: CancellationException) {
                            throw e
                        } catch (_: VaultBiometricException) {
                            null
                        }
                        if (grant == null) {
                            biometricAvailability = current.biometric.availability()
                            showGate(false, biometricSetupResult(), optIn = biometricAvailability == VaultBiometricAvailability.Eligible)
                            return@launch
                        }
                        try {
                            requireCurrent()
                            if (access == VaultAccess.Vault && scope != null && interceptParked(current.native, scope)) return@launch
                            current.pin.unlockAndEnableBiometric(entered, grant).also {
                                biometricAvailability = current.biometric.availability()
                                bioSetupFailed = it == VaultPinAction.Unlocked &&
                                    grant.state != VaultBiometricEnrollmentState.Enabled
                            }
                        } finally { grant.close() }
                    }
                    else -> current.pin.unlock(entered)
                }
                requireCurrent()
                if (bioSetupFailed) {
                    current.pin.relock()
                    showGate(false, biometricSetupResult(), optIn = access == VaultAccess.EnableBiometrics)
                    return@launch
                }
                if (action == VaultPinAction.Unlocked) {
                    pinLength = entered.size
                    biometricAvailability = current.biometric.availability()
                    if ((enroll || resume) && biometricManagement() == VaultBiometricAvailability.Eligible) {
                        synchronized(guard) {
                            if (fence.active()) projection.value = DevUiaView.OfferBiometric
                        }
                        return@launch
                    }
                    val notice = when (bioShutdown) {
                        VaultBiometricAvailability.Revoked, VaultBiometricAvailability.Eligible ->
                            text(R.string.local_uia_room_biometric_disabled)
                        VaultBiometricAvailability.RevocationPending ->
                            text(R.string.local_uia_room_biometric_key_pending)
                        null -> null
                        else -> text(R.string.local_uia_room_biometric_disable_unconfirmed)
                    }
                    if (gate.disableBiometric && bioShutdown != VaultBiometricAvailability.Eligible) {
                        current.pin.relock()
                        showGate(false, notice.orEmpty(), disable = true)
                    } else {
                        publishAuthenticated(current, notice)
                    }
                } else when (action) {
                    VaultPinAction.Rejected -> showGate(false, text(R.string.local_uia_room_pin_rejected), recovering = resume, optIn = gate.optIn, disable = gate.disableBiometric)
                    is VaultPinAction.Delayed -> showGate(false, delayInfo(action), recovering = resume, optIn = gate.optIn, disable = gate.disableBiometric)
                    VaultPinAction.ConfirmationMismatch -> showGate(true, text(R.string.local_uia_room_pin_mismatch))
                    VaultPinAction.InvalidPin -> showGate(enroll, text(R.string.local_uia_room_pin_invalid), recovering = resume)
                    is VaultPinAction.EnrollmentFailed -> stopEnrollment(action.stage)
                    is VaultPinAction.RecoveryRequired -> if (enroll) stopEnrollment(VaultPinEnrollmentStage.Claim) else stop(text(R.string.local_uia_room_recovery_required))
                    else -> if (enroll || resume) stopEnrollment(VaultPinEnrollmentStage.NativeBridge)
                        else stop(text(R.string.local_uia_room_assistant_unavailable))
                }
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                if (enroll || resume) stopEnrollment(VaultPinEnrollmentStage.Profile) else stop(text(R.string.local_uia_room_recovery_required))
            } finally {
                entered.fill(0)
                confirmed.fill(0)
            }
        }
        // A scheduled worker can be cancelled before entering its finally.
        authentication.invokeOnCompletion {
            next.second.fill(0)
            next.third.fill(0)
        }
    }

    private suspend fun authenticatePinChange(
        owner: DevUiaBinding, activity: Activity?, entered: ByteArray, confirmed: ByteArray,
    ) {
        try {
            val grant = activity?.let {
                requestBioGrant(it, owner.biometric::prepareUnlock, owner.biometric::showUnlock, owner.biometric::cancel)
            }
            if (grant != null) grant.use {
                requireCurrent()
                if (owner.pin.changePinWithBiometric(entered, confirmed, grant) == VaultPinAction.PinChanged) {
                    requireCurrent()
                    pinLength = entered.size
                    if (access == VaultAccess.ChangePin) synchronized(guard) {
                        if (fence.active()) projection.value = DevUiaView.Authorized
                    } else {
                        showGate(false, text(R.string.workspace_pin_changed))
                    }
                    return
                }
            }
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            // Return to the scoped keypad without claiming that the write completed.
        }
        pinLength = null
        showGate(false, text(R.string.workspace_pin_change_failed), change = true)
    }

    /** Never preserve an unlocked route across pause; only its own locked system prompt may overlap. */
    fun retainOnlyLockedBiometricPrompt(): Boolean = synchronized(guard) {
        nativePromptVisible && fence.active() && projection.value == DevUiaView.Opening
    }

    fun chooseBiometric(enable: Boolean) {
        val owner = synchronized(guard) {
            if (!fence.active() || projection.value != DevUiaView.OfferBiometric) return
            val current = binding ?: return
            projection.value = DevUiaView.Opening
            current
        }
        if (enable) {
            owner.pin.relock()
            synchronized(guard) {
                if (fence.active()) projection.value = pinGate(
                    prompt = true, info = text(R.string.local_uia_room_biometric_confirm_pin), optIn = true,
                )
            }
        } else worker.launch {
            // Off the main thread: selecting the room of a UIA writes files.
            try {
                if (allowsLocalAction()) publishAuthenticated(owner)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                stop(enrollmentStop(VaultPinEnrollmentStage.AssistantHandoff))
            }
        }
    }

    fun changeBiometric(enable: Boolean) = synchronized(guard) {
        val gate = projection.value as? DevUiaView.Gate ?: return@synchronized
        if (!fence.active() || gate.new || gate.recovering || gate.prompt) return@synchronized
        val available = biometricManagement()
        if (enable && available != VaultBiometricAvailability.Eligible) return@synchronized
        if (!enable && available !in setOf(
                VaultBiometricAvailability.Enrolled, VaultBiometricAvailability.Interrupted, VaultBiometricAvailability.RevocationPending,
            )
        ) return@synchronized
        clearDigits()
        projection.value = pinGate(
            prompt = true, optIn = enable, disable = !enable,
            info = if (enable) text(R.string.local_uia_room_biometric_confirm_pin)
                else text(R.string.local_uia_room_biometric_disable_confirm),
        )
    }

    fun biometricUnlock(activity: Activity) {
        val allowed = synchronized(guard) {
            val gate = projection.value as? DevUiaView.Gate
            if (!fence.active() || gate?.biometric != true || gate.optIn || gate.disableBiometric) false
            else {
                clearDigits()
                projection.value = DevUiaView.Opening
                true
            }
        }
        if (!allowed) return
        worker.launch {
            try {
                requireCurrent()
                val owner = getBinding(enroll = false) ?: return@launch
                val scope = synchronized(guard) { registered } ?: return@launch
                if (access == VaultAccess.Vault && interceptParked(owner.native, scope)) return@launch
                val grant = requestBioGrant(
                    activity, owner.biometric::prepareUnlock, owner.biometric::showUnlock, owner.biometric::cancel,
                )
                if (grant != null) {
                    try {
                        requireCurrent()
                        if (access == VaultAccess.Vault && interceptParked(owner.native, scope)) return@launch
                        if (owner.pin.unlockWithBiometric(grant) == VaultPinAction.Unlocked) {
                            requireCurrent()
                            publishAuthenticated(owner)
                            return@launch
                        }
                    } finally { grant.close() }
                }
                showGate(false, text(R.string.local_uia_room_biometric_unavailable))
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                showGate(false, text(R.string.local_uia_room_biometric_unavailable))
            }
        }
    }

    /** Worker-only. The one place that selects a UIA room, before its connection starts reading. */
    private fun publishAuthenticated(owner: DevUiaBinding, biometricNotice: String? = null) {
        if (access != VaultAccess.Vault) {
            val authenticated = owner.pin.session() != null
            owner.pin.relock()
            synchronized(guard) {
                if (fence.active()) projection.value = if (authenticated) DevUiaView.Authorized
                else enrollmentStop(VaultPinEnrollmentStage.AssistantHandoff)
            }
            return
        }
        val entry = enterUiaRoom(owner.pin.session(), access, uia?.id)
        if (entry is UiaRoomEntry.Refused) {
            stop(text(if (entry.code == -14L) R.string.local_uia_room_uia_missing else R.string.local_uia_room_uia_open_failed))
        } else synchronized(guard) {
            if (fence.admit { runCatching { owner.close() } }) {
                projection.value = if (entry is UiaRoomEntry.Opened) DevUiaView.Ready(entry.chat, biometricNotice)
                else enrollmentStop(VaultPinEnrollmentStage.AssistantHandoff)
            }
        }
        if (entry !is UiaRoomEntry.Opened) runCatching { owner.close() }
    }

    private suspend fun <T : AutoCloseable> requestBioGrant(
        activity: Activity,
        prepare: () -> VaultBiometricPromptTicket,
        show: (Activity, VaultBiometricPromptTicket, (Result<T>) -> Unit) -> Unit,
        cancel: (VaultBiometricPromptTicket) -> Unit,
        finishExplicitCancellation: ((VaultBiometricPromptTicket) -> Unit)? = null,
    ): T? {
        var ticket: VaultBiometricPromptTicket? = null
        var transferred = false
        try {
            val prepared = prepare()
            ticket = prepared
            val grant = withTimeoutOrNull(45_000) {
                withContext(Dispatchers.Main.immediate) {
                    if (activity.isFinishing || activity.isDestroyed ||
                        !synchronized(guard) {
                            (fence.active() && projection.value == DevUiaView.Opening).also { nativePromptVisible = it }
                        }
                    ) return@withContext null
                    val life = (activity as? LifecycleOwner)?.lifecycle ?: return@withContext null
                    if (life.currentState != Lifecycle.State.RESUMED) return@withContext null
                    val approved = suspendCancellableCoroutine<T?> { waiting ->
                        waiting.invokeOnCancellation { cancel(prepared) }
                        show(activity, prepared) { result ->
                            val item = result.getOrNull()
                            waiting.resume(item) { _, lost, _ -> lost?.close() }
                        }
                    } ?: return@withContext null
                    // Do not decrypt or restore a chat under an overlay or in background.
                    try {
                        life.currentStateFlow.first { it == Lifecycle.State.RESUMED || it == Lifecycle.State.DESTROYED }
                        if (life.currentState != Lifecycle.State.RESUMED || !fence.active()) {
                            approved.close()
                            null
                        } else approved
                    } catch (failure: Exception) {
                        approved.close()
                        throw failure
                    }
                }
            }
            transferred = grant != null
            return grant
        } finally {
            synchronized(guard) { nativePromptVisible = false }
            if (!transferred) ticket?.let {
                cancel(it)
                finishExplicitCancellation?.invoke(it)
            }
        }
    }

    fun requestReauth() = lockToPinGate(prompt = true)
    fun manageBiometric() = lockToPinGate(prompt = false)

    private fun lockToPinGate(prompt: Boolean) {
        val retired = synchronized(guard) {
            if (!fence.active() || projection.value !is DevUiaView.Ready) return
            clearDigits()
            projection.value = pinGate(prompt = prompt, auto = prompt)
            binding.also { binding = null }
        }
        runCatching { retired?.close() }
    }

    /** Scope-bound Library is discovered only after this route has a real native PIN lease. */
    suspend fun privateLibrary(): Pair<AndroidPrivateLibraryPort, PrivateLibrarySetup>? {
        val port = withContext(Dispatchers.IO) {
            if (!allowsLocalAction()) return@withContext null
            val authenticated = synchronized(guard) {
                binding?.pin?.session() as? PrivateLibraryAuthenticatedSession
            }
            authenticated?.library()
        } ?: return null
        val status = port.setupStatus()
        return if (status == PrivateLibrarySetup.Unavailable || !port.active.value) null else port to status
    }

    /** Read only a user-opened occurrence from the current authenticated room. */
    suspend fun previewPrivateRoomPhoto(
        room: UiaRoomChatConnection, expected: UiaRoomPhotoPreviewRequest,
    ): Bitmap? = withContext(Dispatchers.IO) {
        fun current() = (projection.value as? DevUiaView.Ready)?.chat === room &&
            expected.isFor(room.states.value) && allowsLocalAction()
        if (!current()) return@withContext null
        val port = synchronized(guard) {
            if ((projection.value as? DevUiaView.Ready)?.chat !== room) null
            else (binding?.pin?.session() as? PrivateLibraryAuthenticatedSession)?.library()
        } ?: return@withContext null
        if (!current() || !port.active.value) return@withContext null
        val bitmap = port.previewRoomPhoto(expected) ?: return@withContext null
        if (!current() || !port.active.value) {
            bitmap.recycle()
            return@withContext null
        }
        bitmap
    }

    fun manualCloudWork(): ManualCloudWorkPort? = synchronized(guard) {
        (binding?.pin?.session() as? UiaRoomChatSession)?.cloudWork(profile.key)
    }

    fun manualMemory(): UiaManualMemoryPort? = synchronized(guard) {
        (binding?.pin?.session() as? UiaRoomChatSession)?.memory()
    }

    /** Memory and notes of the selected UIA; null in the anonymous room. */
    fun roomBook(): LocalUiaBookPort? = synchronized(guard) {
        (binding?.pin?.session() as? UiaRoomChatSession)?.book()
    }

    /** Worker-only: the photo still belongs to the open Library of this unlock. */
    fun stillHoldsPhoto(image: PrivateLibraryAssistantImage): Boolean {
        val port = synchronized(guard) {
            (binding?.pin?.session() as? PrivateLibraryAuthenticatedSession)?.library()
        } ?: return false
        return port.lease === image.lease && port.active.value && port.boundVault == image.vault
    }

    fun allowsLocalAction(): Boolean {
        val current = fence.active() && LocalUiaDevCapability.current(app) == profile
        if (!current) stop(text(R.string.local_uia_room_profile_changed))
        return current
    }

    private fun requireCurrent() {
        check(fence.active())
        if (access == VaultAccess.AppStart) check(readAppPinProfile(app) == profile)
        else check(LocalUiaDevCapability.current(app) == profile ||
            ((access == VaultAccess.ConfirmPin || access == VaultAccess.ChangePin) && readAppPinProfile(app) == profile))
    }

    private fun getBinding(enroll: Boolean): DevUiaBinding? {
        synchronized(guard) { if (!fence.active()) return null; binding?.let { return it } }
        val existing = synchronized(guard) { registered }
        val disk = if (existing != null) AndroidVaultPinStateStore.open(app, existing) else {
            check(enroll)
            lateinit var allocated: VaultPinDiskStateStore
            val scope = profileMap.allocate(profile) {
                AndroidVaultPinStateStore.createForNewEnrollment(app).also { allocated = it }.scope
            }
            check(scope == allocated.scope)
            allocated
        }
        val native = AndroidUiaRoomPinNative.forSelectedStore(app, disk)
        val devices = object : UiaRoomPinDevices {
            override fun provisionNew(scope: VaultPinScope) = AndroidVaultPinMac.provisionNew(scope.vaultId)
            override fun openExisting(scope: VaultPinScope) = AndroidVaultPinMac.openExisting(scope.vaultId)
        }
        val backend = UiaRoomPinBackend(disk, VaultPinKdf(AndroidVaultPinKdf::deriveArgon2idV1), devices, native)
        val opened = DevUiaBinding(
            native, VaultPinController(disk.scope, disk, AndroidVaultPinClock(app), backend),
            AndroidVaultBiometricSlot.forSelectedStore(app, disk),
        )
        return synchronized(guard) {
            if (!fence.admit { runCatching { opened.close() } }) null else {
                registered = disk.scope
                binding = opened
                opened
            }
        }
    }

    private fun publishFreshPinGate() = synchronized(guard) {
        if (fence.active()) {
            clearDigits()
            if (access == VaultAccess.ChangePin && !biometricEnabled) {
                projection.value = DevUiaView.Stop(text(R.string.workspace_pin_change_failed))
                return@synchronized
            }
            projection.value = pinGate(
                prompt = true, optIn = access == VaultAccess.EnableBiometrics,
                disable = access == VaultAccess.DisableBiometrics,
                auto = access == VaultAccess.Vault || access == VaultAccess.AppStart,
                change = access == VaultAccess.ChangePin,
            )
        }
    }

    /** Native owns the exact scope predicate, including after Stop while its actor unwinds. */
    private fun interceptParked(native: AndroidUiaRoomPinNative, scope: VaultPinScope): Boolean {
        when (native.pendingParkedResponse()) {
            ParkedRoomPending.None -> return false
            ParkedRoomPending.Unavailable -> synchronized(guard) {
                if (fence.active()) projection.value = DevUiaView.ParkedCheckUnavailable
            }
            ParkedRoomPending.Pending -> {
                synchronized(guard) {
                    if (fence.active()) {
                        clearDigits()
                        projection.value = DevUiaView.Parked(PrivateAssistantAttemptAdmission.parkedStop(profile, scope))
                    }
                }
                // Separate worker: PIN/biometric calling paths return immediately,
                // release their credentials and never resume authentication here.
                worker.launch { watchParked(scope) }
            }
        }
        return true
    }

    private suspend fun watchParked(scope: VaultPinScope) {
        try {
            requireCurrent()
            val disk = AndroidVaultPinStateStore.open(app, scope)
            AndroidUiaRoomPinNative.forSelectedStore(app, disk).use { probe ->
                while (fence.active() && synchronized(guard) { registered == scope }) {
                    requireCurrent()
                    when (probe.pendingParkedResponse()) {
                        ParkedRoomPending.None -> {
                            publishFreshPinGate()
                            return
                        }
                        ParkedRoomPending.Unavailable -> {
                            synchronized(guard) {
                                if (fence.active()) projection.value = DevUiaView.ParkedCheckUnavailable
                            }
                            return
                        }
                        ParkedRoomPending.Pending -> {
                            val stopExact = PrivateAssistantAttemptAdmission.parkedStop(profile, scope)
                            synchronized(guard) {
                                val shown = projection.value as? DevUiaView.Parked
                                if (fence.active() && (shown == null || shown.stopExact != stopExact)) {
                                    projection.value = DevUiaView.Parked(stopExact)
                                }
                            }
                        }
                    }
                    delay(250)
                }
            }
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            synchronized(guard) {
                if (fence.active()) projection.value = DevUiaView.ParkedCheckUnavailable
            }
        }
    }

    fun retryParkedCheck() {
        val scope = synchronized(guard) {
            if (!fence.active() || projection.value != DevUiaView.ParkedCheckUnavailable) return
            val current = registered ?: return
            projection.value = DevUiaView.Opening
            current
        }
        worker.launch { watchParked(scope) }
    }

    fun stopParked(expected: DevUiaView.Parked) {
        val stopExact = synchronized(guard) {
            if (!fence.active() || projection.value !== expected) return
            val action = expected.stopExact ?: return
            projection.value = DevUiaView.Parked(null)
            action
        }
        stopExact()
    }

    private fun currentForEnrollmentRestart(): Boolean =
        fence.active() && LocalUiaDevCapability.current(app) == profile

    private fun mayRestartUncommitted(disk: VaultPinDiskStateStore): Boolean = try {
        disk.withUncommittedEnrollment {
            currentForEnrollmentRestart() && profileMap.lookup(profile) == disk.scope &&
                AndroidUiaRoomPinNative.forSelectedStore(app, disk).use { it.canRestartUncommitted() }
        } == true
    } catch (_: Exception) {
        false
    }

    private fun stopEnrollment(stage: VaultPinEnrollmentStage) {
        val (scope, retired) = synchronized(guard) {
            if (!fence.active()) return
            (registered to binding).also { binding = null }
        }
        val closed = runCatching { retired?.close() }.isSuccess
        val safe = if (closed && scope != null) runCatching {
            val disk = AndroidVaultPinStateStore.open(app, scope)
            scope.takeIf { mayRestartUncommitted(disk) }
        }.getOrNull() else null
        synchronized(guard) {
            if (fence.active() && registered == scope) {
                projection.value = enrollmentStop(stage, safe)
            }
        }
    }

    /** Only an explicit confirmation tied to the exact displayed proof can request a new scope. */
    fun restartUncommitted(expected: DevUiaView.Stop) {
        val scope = synchronized(guard) {
            val candidate = expected.restartableScope ?: return
            if (!fence.active() || projection.value !== expected || binding != null || registered != candidate) return
            clearDigits()
            projection.value = DevUiaView.Opening
            candidate
        }
        worker.launch {
            val newScope = try {
                requireCurrent()
                val disk = AndroidVaultPinStateStore.open(app, scope)
                AndroidUiaRoomPinNative.forSelectedStore(app, disk).use { proof ->
                    profileMap.replaceProvenUncommitted(
                        profile, disk, ::currentForEnrollmentRestart, proof::retireUncommitted,
                    ) { AndroidVaultPinStateStore.createForNewEnrollment(app).scope }
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                null
            }
            synchronized(guard) {
                if (!fence.active() || registered != scope || projection.value != DevUiaView.Opening) return@synchronized
                if (newScope == null) {
                    projection.value = DevUiaView.Stop(text(R.string.local_pin_restart_not_confirmed))
                } else {
                    registered = newScope
                    biometricAvailability = VaultBiometricAvailability.Unavailable
                    projection.value = DevUiaView.Gate(new = true)
                }
            }
        }
    }

    private fun pinGate(
        prompt: Boolean = false, info: String? = null, optIn: Boolean = false, disable: Boolean = false,
        auto: Boolean = false, change: Boolean = false,
    ): DevUiaView.Gate = DevUiaView.Gate(
        new = false, prompt = prompt, info = info, optIn = optIn,
        biometric = !optIn && !disable && !change && access != VaultAccess.ConfirmPin && biometricEnabled,
        disableBiometric = disable, autoBiometric = auto,
        changePin = change,
        pinLength = pinLength.takeIf { !optIn && !disable && !change && (access == VaultAccess.Vault || access == VaultAccess.AppStart) },
    )

    private fun showGate(
        new: Boolean, info: String, recovering: Boolean = false, optIn: Boolean = false, disable: Boolean = false,
        change: Boolean = false,
    ) = synchronized(guard) {
        if (fence.active()) {
            projection.value = if (new || recovering) DevUiaView.Gate(new, true, info, recovering = recovering)
                else pinGate(prompt = true, info = info, optIn = optIn, disable = disable, change = change)
        }
    }

    private fun biometricSetupResult(): String = when (biometricAvailability) {
        VaultBiometricAvailability.Eligible -> text(R.string.local_uia_room_biometric_try_later)
        VaultBiometricAvailability.Interrupted ->
            text(R.string.local_uia_room_biometric_interrupted)
        else -> text(R.string.local_uia_room_biometric_unconfirmed)
    }

    private fun delayInfo(action: VaultPinAction.Delayed): String =
        text(R.string.local_uia_room_pin_delay, (action.remainingMillis + 999) / 1000)

    private fun enrollmentStop(stage: VaultPinEnrollmentStage, restartableScope: VaultPinScope? = null): DevUiaView.Stop {
        val message = if (stage == VaultPinEnrollmentStage.AssistantHandoff) R.string.local_pin_assistant_handoff_failed
            else R.string.local_pin_setup_failed
        return DevUiaView.Stop(text(message, stage.code), restartableScope, stage)
    }

    private fun stop(text: String) = stop(DevUiaView.Stop(text))

    private fun stop(state: DevUiaView.Stop) {
        val retired = synchronized(guard) {
            if (!fence.active()) return
            projection.value = state
            binding.also { binding = null }
        }
        runCatching { retired?.close() }
    }

    /** Transient Activity loss may retain only a proven native one-shot write permit. */
    fun hideForActivity() = retire(allowParking = true)

    fun close() = retire(allowParking = false)

    private fun retire(allowParking: Boolean) {
        val (retired, exact) = synchronized(guard) {
            fence.close()
            nativePromptVisible = false
            clearDigits()
            val chat = (projection.value as? DevUiaView.Ready)?.chat
            projection.value = DevUiaView.Stop(text(R.string.local_uia_room_locked))
            binding.also { binding = null } to chat
        }
        try {
            if (allowParking) exact?.parkForActivity()
        } finally {
            // Normal revocation is mandatory unless native already atomically
            // fenced the read/Library lease for that exact foreground attempt.
            try { runCatching { retired?.close() } } finally { worker.cancel() }
        }
    }

    private fun clearDigits() { pin.clear(); confirmation.clear() }
}

@Composable
internal fun LocalUiaDevScreen(
    session: LocalUiaDevSession,
    onBack: () -> Unit,
    startInLibrary: Boolean = false,
    workHostState: WorkspaceState? = null,
    workConnection: HarwConnection? = null,
    cloudWorkHostState: WorkspaceState? = null,
    cloudWorkConnection: HarwConnection? = null,
    ownerStillCurrent: () -> Boolean = { false },
    authorizingWorkApproval: Boolean = false,
    onRespondWork: (LocalUiaWorkLink, String, Long, ChatApprovalResponse, () -> Boolean) -> Unit,
    /** Memory and notes, shown only in the open room of a UIA. */
    roomExtras: @Composable (LocalUiaRoomExtras, PrivateRoomTools) -> Unit =
        { _, tools -> PrivateRoomToolbar(tools) },
) {
    val context = LocalContext.current
    val uia = session.uia
    val view by session.view.collectAsState()
    val room = (view as? DevUiaView.Ready)?.chat
    val roomState = room?.let { it.states.collectAsState().value }
    val openRoom = roomState as? UiaRoomState.Open
    val lease = openRoom?.snapshot?.lease
    // The next conversation part has a new lease under the same unlock. The
    // draft belongs to the unlock, all authority checks below to the lease.
    val unlock = lease?.unlock
    val work = remember(session, unlock) { LocalUiaWorkNavigation() }
    val imageDraft = remember(work) { mutableStateOf<UiaRoomImageDraft?>(null) }
    val submittedDraft = remember(work) { mutableStateOf<SubmittedRoomDraft?>(null) }
    DisposableEffect(work) {
        onDispose {
            work.privateDraft.value = ""
            imageDraft.value = null
            submittedDraft.value = null
        }
    }
    // The question from System setup only fills an empty field. It is taken once and never sent by itself.
    val setupQuestion = LocalAssistantSetupQuestion.current
    if (unlock != null) LaunchedEffect(work) {
        val text = setupQuestion?.take(local = true)
        if (text != null && work.privateDraft.value.isEmpty()) work.privateDraft.value = text
    }
    var photoAgain by remember(work) { mutableStateOf(false) }
    val stalePhoto = imageDraft.value?.takeIf { uia != null && lease != null && it.lease !== lease }
    if (stalePhoto != null) LaunchedEffect(stalePhoto, lease) {
        val held = withContext(Dispatchers.IO) { session.stillHoldsPhoto(stalePhoto.selection) }
        val current = (room?.states?.value as? UiaRoomState.Open)?.snapshot
        if (current != null && current.lease === lease && imageDraft.value === stalePhoto) {
            val bound = rebindRoomImage(stalePhoto, current, held)
            imageDraft.value = bound
            photoAgain = bound == null
        }
    }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var setupVersion by remember(work) { mutableIntStateOf(0) }
    // Capture the exact version that produced this toolbar's callbacks.
    val roomModelRevision = localUiaModelRevision.collectAsState().value
    var choosingUiaModel by remember(work) { mutableStateOf(false) }
    val refused = (openRoom?.work as? UiaRoomWork.Failed)?.issue?.takeIf {
        it == UiaRoomRetryable.ModelChoice || it == UiaRoomRetryable.UiaMissing
    }
    val setup by key(uia, unlock, roomModelRevision) {
        produceState<LocalUiaRoomSetup?>(null, setupVersion, openRoom?.snapshot?.revision, refused, lifecycle) {
            if (uia == null || unlock == null) return@produceState
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) { value = readLocalUiaRoomSetup(context, uia) }
        }
    }
    if (refused == UiaRoomRetryable.ModelChoice) LaunchedEffect(roomState) { choosingUiaModel = true }
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
    val answerer = uia?.let { chosen ->
        UiaRoomAnswerer(
            name = setup?.persona?.name?.takeIf { it.isNotBlank() } ?: chosen.name.ifBlank { unnamed },
            destination = setup?.model?.destination ?: UiaRoomDestination.Unknown,
            persona = setup?.notice ?: UiaRoomPersonaNotice.None,
        )
    }
    // One photo confirmed for exactly one destination. The digest is compared, never shown.
    var photoConsent by remember(work) { mutableStateOf<RoomPhotoConsent?>(null) }
    var photoQuestion by remember(work) { mutableStateOf<RoomPhotoConsent?>(null) }
    var workAreaOpen by remember(work) { mutableStateOf(false) }
    val book = remember(session, unlock) { if (uia != null && unlock != null) session.roomBook() else null }
    val scope = rememberCoroutineScope()
    val cloudPort = remember(lease) { lease?.let { session.manualCloudWork() } }
    val cloudTarget by produceState<ManualCloudWorkTarget?>(null, lease, cloudWorkConnection,
        cloudWorkHostState?.generation, cloudWorkHostState?.profile, cloudWorkHostState?.online) {
        val generation = cloudWorkHostState?.generation
        value = if (cloudPort != null && generation != null && cloudWorkHostState?.online == true)
            cloudWorkConnection?.manualCloudWorkTarget(generation) else null
    }
    val cloudTask = remember(lease, cloudTarget) { ManualCloudWorkSelection() }
    fun permitsCloud(target: ManualCloudWorkTarget): Boolean =
        lease != null && (room?.states?.value as? UiaRoomState.Open)?.snapshot?.lease === lease &&
            cloudTarget === target && ownerStillCurrent() && target.native.isCurrent() && session.allowsLocalAction()

    val openCloud = cloudTask.openSession
    val selectedCloud = cloudTarget
    if (openCloud != null && selectedCloud != null && cloudWorkConnection != null && cloudWorkHostState != null &&
        cloudWorkHostState.generation == selectedCloud.generation
    ) {
        LaunchedEffect(openCloud, selectedCloud) {
            while (permitsCloud(selectedCloud)) delay(500)
            cloudTask.openSession = null
        }
        // Reuse normal cloud session UI, but never inherit Local Assistant approval authority.
        LocalUiaWorkConversation(
            link = openCloud.link, state = cloudWorkHostState, connection = cloudWorkConnection,
            allowed = { permitsCloud(selectedCloud) }, authorizingApproval = true,
            onBack = { cloudTask.openSession = null },
            windowOverride = openCloud.window, expectLocal = false,
        )
        return
    }

    fun mayUseWork(expectedGeneration: Long): Boolean {
        val current = room?.states?.value as? UiaRoomState.Open
        return lease != null && current?.snapshot?.lease === lease &&
            ownerStillCurrent() && workConnection?.canUseLocalUiaWork(expectedGeneration) == true &&
            session.allowsLocalAction()
    }

    val search = work.search
    val host = workHostState
    val connection = workConnection
    if (work.searchOpen && search != null && lease != null && host != null && connection != null &&
        host.local && host.online && host.generation == search.generation
    ) {
        fun allowed() = work.searchOpen && work.search === search && mayUseWork(search.generation)
        LaunchedEffect(search) {
            while (allowed() && connection.localAssistantSearchTargetCurrent(search, ::allowed)) {
                delay(1_000)
            }
            work.searchOpen = false
            work.search = null
        }
        val searchedWork = search.work
        if (search.showingWork && searchedWork != null) {
            LocalUiaWorkConversation(
                link = searchedWork.link,
                state = host,
                connection = connection,
                allowed = ::allowed,
                authorizingApproval = authorizingWorkApproval,
                onRespond = { id, generation, response ->
                    if (allowed()) {
                        onRespondWork(searchedWork.link, id, generation, response) {
                            search.showingWork && search.work === searchedWork && allowed()
                        }
                    }
                },
                onBack = { search.showingWork = false },
                windowOverride = searchedWork.window,
            )
        } else {
            AssistantSessionPicker(
                owner = search,
                summaries = host.sessions,
                fresh = localAssistantSummariesCurrent(host, search),
                manageable = search.canRename && localAssistantSummariesCurrent(host, search),
                allowArchive = false,
                projectChoices = assistantProjectChoices(host, search.generation),
                projectHostLabel = stringResource(R.string.local_uia_room_sessions_host),
                heading = stringResource(R.string.local_uia_room_sessions_title),
                scopeNotice = stringResource(R.string.local_uia_room_sessions_scope),
                onOpen = { id ->
                    if (!connection.localAssistantSearchTargetCurrent(search, ::allowed)) false
                    else localAssistantSummary(connection.state.value, search, id)?.let(search::select) == true
                },
                onChange = { change -> connection.changeLocalAssistantSession(search, change, ::allowed) },
                onBack = { work.searchOpen = false },
            )
        }
        return
    }

    val workLink = work.link
    if (work.detail && workLink != null && lease != null && workHostState != null && workConnection != null) {
        LocalUiaWorkConversation(
            link = workLink, state = workHostState, connection = workConnection,
            allowed = { mayUseWork(workLink.generation) }, authorizingApproval = authorizingWorkApproval,
            onRespond = { id, generation, response ->
                if (mayUseWork(workLink.generation)) {
                    onRespondWork(workLink, id, generation, response) {
                        work.detail && work.link === workLink && mayUseWork(workLink.generation)
                    }
                }
            },
            onBack = { work.detail = false },
        )
        return
    }
    BackHandler { onBack() }
    val activity = context.findVaultActivity()
    AutoVaultBiometric(session, view, activity)
    var libraryOpen by remember(view, startInLibrary) { mutableStateOf(startInLibrary) }
    Column(Modifier.fillMaxSize()) {
        // A private name is shown only while this room is unlocked and actually on screen.
        val title = when {
            openRoom != null && !libraryOpen -> answerer?.name ?: stringResource(R.string.local_uia_room_assistant)
            uia == null -> stringResource(R.string.local_uia_room_local_only)
            else -> stringResource(R.string.local_uia_room_private)
        }
        HarwHeader(title, onBack = onBack) { AssistantModeBadge(AssistantMode.PrivateLocal) }
        when (val showing = view) {
            DevUiaView.Authorized -> Unit
            DevUiaView.Opening -> Text(stringResource(R.string.local_uia_room_checking), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
            is DevUiaView.Parked -> {
                Text(stringResource(R.string.private_assistant_parked_pending), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                if (showing.stopExact != null) {
                    TextButton(
                        onClick = { session.stopParked(showing) },
                        modifier = Modifier.padding(horizontal = pageInset),
                    ) { Text(stringResource(R.string.private_assistant_attempt_stop)) }
                }
            }
            DevUiaView.ParkedCheckUnavailable -> {
                Text(stringResource(R.string.private_assistant_parked_check_unavailable), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                TextButton(onClick = session::retryParkedCheck, modifier = Modifier.padding(horizontal = pageInset)) {
                    Text(stringResource(R.string.private_assistant_parked_check_again))
                }
            }
            is DevUiaView.Stop -> {
                Text(showing.text, Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                showing.diagnostic?.let { stage ->
                    var copyFailed by remember(session, showing) { mutableStateOf(false) }
                    TextButton(
                        onClick = {
                            // Only a fixed enum code goes to the clipboard; no IDs, state, exception, or PIN.
                            copyFailed = !runCatching {
                                val clipboard = context.getSystemService(ClipboardManager::class.java)
                                    ?: return@runCatching false
                                clipboard.setPrimaryClip(ClipData.newPlainText("Harw", stage.code))
                                true
                            }.getOrDefault(false)
                        },
                        modifier = Modifier.padding(horizontal = pageInset),
                    ) { Text(stringResource(R.string.local_pin_copy_diagnostic)) }
                    if (copyFailed) Text(
                        stringResource(R.string.local_pin_copy_diagnostic_failed),
                        Modifier.padding(horizontal = pageInset),
                    )
                }
                if (showing.restartableScope != null) {
                    var confirmRestart by remember(session, showing) { mutableStateOf(false) }
                    OutlinedButton(
                        onClick = { confirmRestart = true },
                        modifier = Modifier.padding(horizontal = pageInset),
                    ) { Text(stringResource(R.string.local_pin_restart)) }
                    if (confirmRestart) HarwAlertDialog(
                        onDismissRequest = { confirmRestart = false },
                        title = { Text(stringResource(R.string.local_pin_restart)) },
                        text = { Text(stringResource(R.string.local_pin_restart_confirm_detail)) },
                        confirmButton = {
                            TextButton(onClick = {
                                confirmRestart = false
                                session.restartUncommitted(showing)
                            }) { Text(stringResource(R.string.local_pin_restart_confirm)) }
                        },
                        dismissButton = {
                            TextButton(onClick = { confirmRestart = false }) { Text(stringResource(android.R.string.cancel)) }
                        },
                    )
                }
            }
            DevUiaView.OfferBiometric -> {
                Text(stringResource(R.string.local_uia_room_biometric_offer), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                Button(onClick = { session.chooseBiometric(true) }, modifier = Modifier.padding(horizontal = pageInset)) {
                    Text(stringResource(R.string.local_uia_room_biometric_offer_accept))
                }
                TextButton(onClick = { session.chooseBiometric(false) }, modifier = Modifier.padding(horizontal = pageInset)) {
                    Text(stringResource(R.string.local_uia_room_biometric_offer_decline))
                }
            }
            is DevUiaView.Gate -> {
                if (!showing.prompt) {
                    Text(stringResource(when {
                        showing.recovering -> R.string.local_uia_room_gate_resume
                        showing.new -> R.string.local_uia_room_gate_new
                        else -> R.string.local_uia_room_gate_locked
                    }), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                    Button(onClick = session::prompt, modifier = Modifier.padding(horizontal = pageInset)) {
                        Text(stringResource(when {
                            showing.recovering -> R.string.local_uia_room_gate_resume_action
                            showing.new -> R.string.local_uia_room_gate_new_action
                            else -> R.string.local_uia_room_gate_unlock_action
                        }))
                    }
                } else {
                    PinPad(session, showing, activity, onCancel = onBack)
                }
            }
            is DevUiaView.Ready -> {
                // The anonymous room remembers only an opaque local ID for this vault profile.
                // Recheck the installed catalog after each unlock before allowing a send.
                val anonymousPreference = remember(session.profile) { AnonymousRoomModelPreference(context, session.profile) }
                val modelEpoch = remember(showing.chat, lease) { LocalUiaVaultReset.epoch(context, session.profile.key) }
                var chosenModel by remember(showing.chat, lease, roomModelRevision) {
                    mutableStateOf<Result<Pair<String?, uniffi.harw_mobile_ffi.LocalModel?>>?>(null)
                }
                var modelSaveFailed by remember(showing.chat, lease) { mutableStateOf(false) }
                var modelSaving by remember(showing.chat, lease) { mutableStateOf(false) }
                LaunchedEffect(showing.chat, lease, roomModelRevision, uia, lifecycle) {
                    if (uia != null) return@LaunchedEffect
                    lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                        chosenModel = null
                        chosenModel = withContext(Dispatchers.IO) {
                            runCatching {
                                val app = context.applicationContext
                                val id = anonymousPreference.read()
                                // Keep following the active local model when there is no explicit selection.
                                val effective = id ?: uniffi.harw_mobile_ffi.activeLocalModel(app.filesDir.path)
                                val model = effective?.let { selected ->
                                    val dir = ModelStore(app).modelsDir()
                                    uniffi.harw_mobile_ffi.configureLocalModelsDir(app.filesDir.path, dir.path)
                                    uniffi.harw_mobile_ffi.localModels(dir.path).singleOrNull {
                                        it.id == selected && it.state == uniffi.harw_mobile_ffi.ModelFileState.COMPLETE
                                    }
                                }
                                id to model
                            }
                        }
                    }
                }
                var choosingModel by remember(showing.chat, lease, roomModelRevision) { mutableStateOf(false) }
                fun chooseAnonymousModel(id: String?) {
                    if (modelSaving || !ownerStillCurrent() || !session.allowsLocalAction()) return
                    modelSaving = true
                    modelSaveFailed = false
                    scope.launch {
                        try {
                            if (!ownerStillCurrent() || !session.allowsLocalAction()) return@launch
                            withContext(Dispatchers.IO) {
                                anonymousPreference.write(id, modelEpoch, roomModelRevision)
                            }
                            chosenModel = null
                            choosingModel = false
                        } catch (cancelled: CancellationException) {
                            throw cancelled
                        } catch (_: Exception) {
                            modelSaveFailed = true
                        } finally {
                            modelSaving = false
                        }
                    }
                }
                val followUps by showing.chat.followUps.collectAsState()
                var followUpEdit by remember(showing.chat) { mutableStateOf<AssistantFollowUpEdit?>(null) }
                showing.biometricNotice?.let { Text(it, Modifier.padding(horizontal = pageInset)) }
                if (libraryOpen) {
                    // Only explicit Library navigation obtains its port. Opening
                    // the Assistant or searching ordinary sessions never does.
                    val library by produceState<Result<Pair<AndroidPrivateLibraryPort, PrivateLibrarySetup>?>?>(null, showing) {
                        value = try {
                            Result.success(session.privateLibrary())
                        } catch (error: CancellationException) {
                            throw error
                        } catch (error: Exception) {
                            Result.failure(error)
                        }
                    }
                    val available = library?.getOrNull()
                    val closeLibrary = { if (startInLibrary) onBack() else libraryOpen = false }
                    if (available != null) {
                        val expectedPort = available.first
                        val expectedRoom = roomState as? UiaRoomState.Open
                        val descriptionHeading = stringResource(R.string.private_library_assistant_draft_heading)
                        val receiver = expectedRoom?.takeIf { it.permitsSend }?.let { expected ->
                            PrivateLibraryCaptionReceiver stage@{ saved ->
                                val current = showing.chat.states.value as? UiaRoomState.Open ?: return@stage false
                                if (!libraryOpen || session.view.value !== showing || !ownerStillCurrent() ||
                                    !session.allowsLocalAction() || !expectedPort.active.value ||
                                    saved.lease !== expectedPort.lease || saved.vault != expectedPort.boundVault ||
                                    current.snapshot.lease !== expected.snapshot.lease ||
                                    current.snapshot.revision != expected.snapshot.revision || !current.permitsSend
                                ) return@stage false
                                val block = "$descriptionHeading\n" +
                                    saved.text.lineSequence().joinToString("\n") { "> $it" }
                                val draft = work.privateDraft.value
                                val next = if (draft.isBlank()) block else "$draft\n\n$block"
                                if (!uiaRoomAcceptsDraft(next)) return@stage false
                                // Only this room's existing unsent RAM draft. The
                                // user still has to press the private Send button.
                                work.privateDraft.value = next
                                libraryOpen = false
                                true
                            }
                        }
                        val imageReceiver = expectedRoom?.takeIf { it.permitsSend && imageDraft.value == null }
                            ?.let { expected ->
                                PrivateLibraryImageReceiver stage@{ selected ->
                                    val current = showing.chat.states.value as? UiaRoomState.Open ?: return@stage false
                                    if (!libraryOpen || session.view.value !== showing || !ownerStillCurrent() ||
                                        !session.allowsLocalAction() || !expectedPort.active.value ||
                                        selected.lease !== expectedPort.lease || selected.vault != expectedPort.boundVault ||
                                        current.snapshot.lease !== expected.snapshot.lease ||
                                        current.snapshot.revision != expected.snapshot.revision || !current.permitsSend ||
                                        imageDraft.value != null
                                    ) return@stage false
                                    imageDraft.value = UiaRoomImageDraft(current.snapshot.lease, current.snapshot.revision, selected)
                                    photoAgain = false
                                    libraryOpen = false
                                    true
                                }
                            }
                        PrivateLibraryGate(
                            expectedPort, available.second, onBack = closeLibrary,
                            captionReceiver = receiver, imageReceiver = imageReceiver,
                            destination = answerer?.destination ?: UiaRoomDestination.OnDevice,
                        )
                    } else {
                        BackHandler(onBack = closeLibrary)
                        Text(
                            stringResource(
                                if (library == null) R.string.local_uia_room_library_checking
                                else R.string.local_uia_room_library_unavailable,
                            ),
                            Modifier.padding(horizontal = pageInset, vertical = 16.dp),
                        )
                        TextButton(onClick = closeLibrary) { Text(stringResource(R.string.common_back)) }
                    }
                    return@Column
                }
                // The same checks for a message sent by hand and for the next one of the queue.
                fun submitRoom(request: UiaRoomSend, followUp: String? = null): Boolean {
                    val current = roomModelRevision == localUiaModelRevision.value &&
                        ownerStillCurrent() && session.allowsLocalAction() &&
                        (request.image == null || imageDraft.value === request.image)
                    val model = setup?.model
                    val choice = (model as? LocalUiaModelState.Chosen)?.choice
                    val photo = request.image?.selection
                    return when {
                        !current -> false
                        uia == null -> {
                            val picked = chosenModel?.getOrNull()
                            if (modelSaving || chosenModel == null) false
                            else if (modelSaveFailed || picked?.second == null) {
                                choosingModel = true
                                false
                            } else showing.chat.submit(request, activity, session.profile, picked.first, followUp)
                        }
                        setup?.missing == true -> {
                            setupVersion += 1
                            false
                        }
                        model == null || !model.sendable -> {
                            choosingUiaModel = true
                            false
                        }
                        // Attaching is not consent to send this photo to a provider.
                        photo != null && choice != null && !choice.onDevice &&
                            photoConsent?.covers(photo, choice.destination) != true -> {
                            photoQuestion = RoomPhotoConsent(photo, choice)
                            false
                        }
                        else -> showing.chat.submit(request, activity, session.profile, model.sentModel, followUp)
                            .also { if (it && followUp == null) photoAgain = false }
                    }
                }
                LaunchedEffect(showing.chat, roomState, followUps, setup, followUpEdit, chosenModel, modelSaving) {
                    // A model that is still being read is no reason to pause.
                    val reading = if (uia == null) chosenModel == null || modelSaving
                    else (setup?.model ?: LocalUiaModelState.Loading) === LocalUiaModelState.Loading
                    if (followUpEdit != null || reading) return@LaunchedEffect
                    val (id, request) = showing.chat.nextFollowUp() ?: return@LaunchedEffect
                    if (!submitRoom(request, id)) showing.chat.pauseFollowUps()
                }
                val roomTools = PrivateRoomTools(
                    model = when {
                        uia != null -> localUiaRoomModelLabel(setup?.model ?: LocalUiaModelState.Loading)
                        chosenModel == null || modelSaving -> stringResource(R.string.local_uia_room_models_loading)
                        else -> chosenModel?.getOrNull()?.second?.label ?: stringResource(R.string.local_uia_room_choose_model)
                    },
                    modelEnabled = openRoom?.permitsSend == true && !modelSaving,
                    onModel = { if (uia == null) choosingModel = true else choosingUiaModel = true },
                    onLibrary = { libraryOpen = true },
                    workOpen = workAreaOpen,
                    onWork = if (uia == null) null else ({ workAreaOpen = !workAreaOpen }),
                    inComposer = openRoom != null,
                )
                if (uia == null && modelSaveFailed && !choosingModel) {
                    Text(stringResource(R.string.local_uia_room_model_save_failed), color = MaterialTheme.colorScheme.error)
                }
                if (openRoom == null) PrivateRoomToolbar(roomTools)
                if (uia != null) {
                    if (setup?.missing == true) {
                        Text(stringResource(R.string.local_uia_room_missing_notice), Modifier.padding(horizontal = pageInset))
                    }
                    if (photoAgain && imageDraft.value == null) {
                        Text(stringResource(R.string.local_uia_room_photo_again), Modifier.padding(horizontal = pageInset))
                    }
                    val bookPort = book
                    if (openRoom != null && bookPort != null) {
                        // Reminders are reconciled here, so this stays composed while
                        // the room is open, also across conversation parts.
                        val generation = workHostState?.generation
                        val extras = remember(openRoom.snapshot, bookPort, generation, workConnection, setupVersion) {
                            val snapshot = openRoom.snapshot
                            val review = if (generation == null || workConnection == null || room == null) null
                            else LocalMemorySource(room, snapshot, workConnection, generation, uia.id) {
                                val current = room.states.value as? UiaRoomState.Open
                                current != null && current.snapshot === snapshot && current.permitsSend &&
                                    (session.view.value as? DevUiaView.Ready)?.chat === room && mayUseWork(generation)
                            }
                            LocalUiaRoomExtras(session.profile.key, uia, snapshot.pairs, bookPort, review)
                        }
                        Box(Modifier.fillMaxWidth().heightIn(max = 320.dp)) { roomExtras(extras, roomTools) }
                    }
                    if (choosingUiaModel && openRoom != null) {
                        val closeChoice = {
                            choosingUiaModel = false
                            setupVersion += 1
                        }
                        HarwAlertDialog(
                            onDismissRequest = closeChoice,
                            title = { Text(stringResource(R.string.local_uia_room_model_title, answerer?.name.orEmpty())) },
                            text = {
                                Column(Modifier.heightIn(max = 420.dp).verticalScroll(rememberScrollState())) {
                                    LocalUiaModelChoiceSection(
                                        uia, enabled = openRoom.permitsSend, onChanged = { setupVersion += 1 },
                                    )
                                }
                            },
                            confirmButton = {},
                            dismissButton = {
                                TextButton(onClick = closeChoice) { Text(stringResource(R.string.local_uia_room_close)) }
                            },
                        )
                    }
                    photoQuestion?.let { question ->
                        HarwAlertDialog(
                            onDismissRequest = { photoQuestion = null },
                            title = { Text(stringResource(R.string.local_uia_room_photo_send_title)) },
                            text = {
                                Text(stringResource(R.string.local_uia_room_photo_send_body, question.choice.providerName))
                            },
                            confirmButton = {
                                // Records the consent only; the user presses Send again.
                                TextButton(onClick = {
                                    photoConsent = question
                                    photoQuestion = null
                                }) { Text(stringResource(R.string.local_uia_room_photo_send_allow)) }
                            },
                            dismissButton = {
                                TextButton(onClick = { photoQuestion = null }) { Text(stringResource(R.string.common_cancel)) }
                            },
                        )
                    }
                }
                if (choosingModel) {
                    val manager = remember(context) { ModelManager(ModelStore(context.applicationContext)) }
                    val download by ModelDownloads.state.collectAsState()
                    val activeModel by produceState<String?>(null, showing) {
                        value = optionalVisionChoices {
                            withContext(Dispatchers.IO) {
                                val app = context.applicationContext
                                uniffi.harw_mobile_ffi.ProviderStore(app.filesDir.path, AndroidPlatformKeystore(app))
                                    .use { it.homeInfo().takeIf { info -> info.activeProvider == "local-gguf" }?.activeModel }
                            }
                        }
                    }

                    val catalog by produceState<Result<List<uniffi.harw_mobile_ffi.LocalModel>>?>(null, showing) {
                        value = try {
                            withContext(Dispatchers.IO) {
                                val app = context.applicationContext
                                val dir = ModelStore(app).modelsDir()
                                uniffi.harw_mobile_ffi.configureLocalModelsDir(app.filesDir.path, dir.path)
                                Result.success(uniffi.harw_mobile_ffi.localModels(dir.path).filter {
                                    it.state == uniffi.harw_mobile_ffi.ModelFileState.COMPLETE
                                })
                            }
                        } catch (error: CancellationException) {
                            throw error
                        } catch (error: Exception) {
                            Result.failure(error)
                        }
                    }
                    val installed = catalog?.getOrNull().orEmpty()
                    HarwAlertDialog(
                        onDismissRequest = { if (!modelSaving) choosingModel = false },
                        title = { Text(stringResource(R.string.local_uia_room_local_model_title)) },
                        text = {
                            Column(Modifier.heightIn(max = 320.dp).verticalScroll(rememberScrollState())) {
                                when {
                                    catalog == null -> Text(stringResource(R.string.local_uia_room_models_loading))
                                    catalog?.isFailure == true -> Text(stringResource(R.string.local_uia_room_models_failed))
                                    installed.isEmpty() -> Text(stringResource(R.string.local_uia_room_models_empty))
                                }
                                if (modelSaveFailed) Text(stringResource(R.string.local_uia_room_model_save_failed), color = MaterialTheme.colorScheme.error)
                                if (chosenModel?.isFailure == true || chosenModel?.getOrNull()?.let { it.first != null && it.second == null } == true) {
                                    Text(stringResource(R.string.local_uia_room_model_unreadable), color = MaterialTheme.colorScheme.error)
                                }
                                TextButton(enabled = !modelSaving, onClick = { chooseAnonymousModel(null) }) {
                                    Text(stringResource(R.string.local_uia_room_use_active_local_model))
                                }
                                Text(stringResource(R.string.local_uia_room_local_model_only))
                                val configured = installed.firstOrNull { it.id == (chosenModel?.getOrNull()?.first ?: activeModel) }
                                if (configured != null) {
                                    ProjectorBlock(
                                        configured, manager, download,
                                        (roomState as? UiaRoomState.Open)?.permitsSend != true,
                                        requestDownload = { file ->
                                            if (ownerStillCurrent() && session.allowsLocalAction()) ModelDownloads.start(context, file)
                                        },
                                    )
                                }
                                installed.forEach { model ->
                                    TextButton(enabled = !modelSaving, onClick = { chooseAnonymousModel(model.id) }) {
                                        Text(model.label)
                                    }
                                }
                            }
                        },
                        confirmButton = {},
                        dismissButton = {
                            TextButton(enabled = !modelSaving, onClick = { choosingModel = false }) {
                                Text(stringResource(R.string.local_uia_room_close))
                            }
                        },
                    )
                }
                UiaRoomPanel(
                    roomState ?: UiaRoomState.Locked,
                    tools = roomTools,
                    onRequestUnlock = session::requestReauth,
                    onRetryOpen = { if (session.allowsLocalAction()) showing.chat.reload() },
                    onSubmit = { request -> submitRoom(request) },
                    onRequestCancel = showing.chat::cancel,
                    onDismissIssue = showing.chat::dismissIssue,
                    modifier = Modifier.weight(1f),
                    draftState = work.privateDraft,
                    imageDraftState = imageDraft,
                    submittedDraftState = submittedDraft,
                    loadRoomPhoto = { expected ->
                        if (!ownerStillCurrent() || session.view.value !== showing || !expected.isFor(showing.chat.states.value)) null
                        else session.previewPrivateRoomPhoto(showing.chat, expected)
                    },
                    roomPhotoAllowed = { expected ->
                        ownerStillCurrent() && session.view.value === showing &&
                            expected.isFor(showing.chat.states.value)
                    },
                    transcriptPosition = work.privateTranscriptPosition,
                    // Its bookmarks never reach a model. A UIA has a real memory instead.
                    memoryPort = remember(lease) { if (uia == null) lease?.let { session.manualMemory() } else null },
                    memoryAllowed = session::allowsLocalAction,
                    answerer = answerer,
                    onContinue = { segment ->
                        ownerStillCurrent() && session.allowsLocalAction() && showing.chat.continueRoom(segment)
                    },
                    loadEarlier = if (uia == null || lease == null) null else ({ segment ->
                        if (!ownerStillCurrent() || session.view.value !== showing) null
                        else showing.chat.earlierPart(lease, segment)
                    }),
                    followUps = followUps,
                    followUpEdit = followUpEdit,
                    onFollowUpEdit = { followUpEdit = it },
                    onEnqueue = { text ->
                        ownerStillCurrent() && session.allowsLocalAction() && showing.chat.enqueueFollowUp(text)
                    },
                    onSaveFollowUp = showing.chat::editFollowUp,
                    onRemoveFollowUp = showing.chat::removeFollowUp,
                    onResumeFollowUps = {
                        // An open failure message would hold back what the user just released.
                        val open = showing.chat.states.value as? UiaRoomState.Open
                        val issue = open?.work as? UiaRoomWork.Failed
                        if (open != null && issue != null) showing.chat.dismissIssue(open.snapshot.lease, issue)
                        showing.chat.resumeFollowUps()
                    },
                    linkedWorkCard = {
                        RoomWorkArea(uia != null, workAreaOpen) {
                            if (cloudTarget != null && cloudPort != null) {
                                val target = cloudTarget
                                if (target != null) ManualCloudWorkCard(
                                    target = target, port = cloudPort, selection = cloudTask,
                                    allowed = { permitsCloud(target) },
                                )
                            }
                            val generation = workHostState?.generation
                            if (lease != null && generation != null && workConnection != null) {
                                OutlinedButton(
                                    enabled = !work.searchOpening && workHostState.local && workHostState.online,
                                    onClick = {
                                        if (!work.searchOpening && mayUseWork(generation)) {
                                            work.searchOpening = true
                                            work.searchIssue = false
                                            scope.launch {
                                                fun authorized() = mayUseWork(generation)
                                                try {
                                                    val previous = work.search
                                                    work.search = if (previous != null && previous.generation == generation &&
                                                        workConnection.localAssistantSearchTargetCurrent(previous, ::authorized)
                                                    ) previous else workConnection.localAssistantSearchTarget(generation, ::authorized)
                                                    work.searchOpen = work.search != null && authorized()
                                                    work.searchIssue = !work.searchOpen && authorized()
                                                } catch (error: CancellationException) {
                                                    throw error
                                                } catch (_: Exception) {
                                                    work.searchIssue = authorized()
                                                } finally {
                                                    work.searchOpening = false
                                                }
                                            }
                                        }
                                    },
                                ) { Text(stringResource(R.string.local_uia_room_sessions_search)) }
                                if (work.searchIssue) Text(stringResource(R.string.local_uia_room_sessions_search_unavailable))
                                LocalUiaWorkCard(
                                    work,
                                    enabled = workHostState.local && workHostState.online &&
                                        (work.link?.generation == generation || work.link == null && workHostState.canCreate),
                                    onOpen = { link ->
                                        if (mayUseWork(link.generation)) work.detail = true
                                    },
                                    onCreate = {
                                        if (!work.starting && work.link == null && mayUseWork(generation)) {
                                            work.starting = true
                                            work.issue = null
                                            scope.launch {
                                                try {
                                                    val result = workConnection.createLocalUiaWorkSession(generation, uia?.id) {
                                                        mayUseWork(generation)
                                                    }
                                                    if (mayUseWork(generation)) {
                                                        if (result is LocalUiaWorkCreate.Created) work.link = result.link
                                                        else work.issue = result
                                                    }
                                                } finally { work.starting = false }
                                            }
                                        }
                                    },
                                )
                            }
                        }
                    },
                )
            }
        }
    }
}

/** The user agreed that this photo goes to exactly this destination. */
private class RoomPhotoConsent(private val image: PrivateLibraryAssistantImage, val choice: uniffi.harw_mobile_ffi.UiaModelChoice) {
    fun covers(photo: PrivateLibraryAssistantImage, destination: String): Boolean =
        image === photo && choice.destination == destination
}

internal class PrivateRoomTools(
    val model: String,
    val modelEnabled: Boolean,
    val onModel: () -> Unit,
    val onLibrary: () -> Unit,
    val workOpen: Boolean,
    val onWork: (() -> Unit)?,
    val inComposer: Boolean = false,
)

@Composable
internal fun PrivateRoomToolbar(tools: PrivateRoomTools, book: @Composable RowScope.() -> Unit = {}) {
    // Memory/notes remain owned by the book; model, Library and work are beside the composer.
    if (tools.inComposer) {
        Row(Modifier.fillMaxWidth().padding(horizontal = pageInset), horizontalArrangement = Arrangement.End) { book() }
        return
    }
    Surface(
        modifier = Modifier.fillMaxWidth().padding(horizontal = pageInset),
        shape = MaterialTheme.shapes.large, color = MaterialTheme.colorScheme.surfaceContainerLow,
    ) {
        HarwTitleBar(
            modifier = Modifier.padding(horizontal = 4.dp),
            leading = {},
            title = {
                TextButton(
                    enabled = tools.modelEnabled, modifier = Modifier.fillMaxWidth(),
                    contentPadding = PaddingValues(horizontal = 6.dp), onClick = tools.onModel,
                ) {
                    Text(
                        tools.model, Modifier.weight(1f), maxLines = 1,
                        overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.labelLarge,
                    )
                    Icon(Icons.Outlined.KeyboardArrowDown, null)
                }
            },
            actions = {
                IconButton(onClick = tools.onLibrary) {
                    Icon(Icons.Outlined.PhotoLibrary, stringResource(R.string.local_uia_room_library))
                }
                if (tools.onWork != null) IconButton(onClick = tools.onWork) {
                    Icon(
                        if (tools.workOpen) Icons.Outlined.Close else Icons.Outlined.Info,
                        stringResource(if (tools.workOpen) R.string.local_uia_room_work_hide else R.string.local_uia_room_work_show),
                    )
                }
                book()
            },
        )
    }
}

/** The anonymous room shows its cards directly, the room of a UIA behind one toggle. */
@Composable
private fun RoomWorkArea(collapsible: Boolean, open: Boolean, cards: @Composable () -> Unit) {
    if (!collapsible) {
        cards()
        return
    }
    if (open) Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        cards()
        Surface(
            modifier = Modifier.fillMaxWidth(),
            color = MaterialTheme.colorScheme.surfaceContainer,
            shape = MaterialTheme.shapes.medium,
        ) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(stringResource(R.string.local_uia_room_server_title), style = MaterialTheme.typography.titleSmall)
                for (line in listOf(
                    R.string.local_uia_room_server_background, R.string.local_uia_room_server_initiative,
                    R.string.local_uia_room_server_devices, R.string.local_uia_room_server_team,
                )) Text(
                    stringResource(R.string.local_uia_room_list_item, stringResource(line)),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
    }
}

@Composable
internal fun AutoVaultBiometric(session: LocalUiaDevSession, view: DevUiaView, activity: Activity?) {
    val gate = view as? DevUiaView.Gate
    LaunchedEffect(session, gate?.autoBiometric, activity) {
        if (gate?.autoBiometric != true || !gate.biometric || activity == null) return@LaunchedEffect
        val life = (activity as? LifecycleOwner)?.lifecycle ?: return@LaunchedEffect
        life.currentStateFlow.first { it == Lifecycle.State.RESUMED }
        session.biometricUnlock(activity)
    }
}

@Composable
internal fun PinPad(
    session: LocalUiaDevSession,
    gate: DevUiaView.Gate,
    activity: Activity?,
    onCancel: () -> Unit,
) {
    var confirming by remember(gate) { mutableStateOf(false) }
    val digits = if (confirming) session.confirmation else session.pin
    val digitEnabled = gate.prompt && digits.canAdd(gate.pinLength)
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val availableHeight = maxHeight
        val keySize = ((maxWidth - 68.dp) / 3).coerceIn(48.dp, 72.dp)
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).heightIn(min = availableHeight)
                .padding(horizontal = 24.dp, vertical = 18.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            Column(
                Modifier.widthIn(max = 340.dp).fillMaxWidth(),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text(stringResource(when {
                    confirming -> R.string.workspace_pin_repeat
                    gate.changePin -> R.string.workspace_pin_new
                    else -> R.string.workspace_pin_title
                }), style = MaterialTheme.typography.headlineMedium)
                Text(if (digits.count == 0) stringResource(R.string.workspace_pin_length) else "•".repeat(digits.count),
                    style = MaterialTheme.typography.bodyLarge,
                    color = if (digits.count == 0) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.primary)
                gate.info?.let { Text(it) }
                for (row in listOf(listOf(1, 2, 3), listOf(4, 5, 6), listOf(7, 8, 9))) {
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        for (digit in row) {
                            PinDigitButton(digit, Modifier.weight(1f), keySize, digitEnabled) {
                                session.enterPinDigit(gate, digit, confirming, activity)
                            }
                        }
                    }
                }
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    TextButton(onClick = {
                        if (confirming) {
                            session.confirmation.clear()
                            confirming = false
                        } else if (!session.cancelPinChange()) onCancel()
                    }, Modifier.weight(1f)) { Text(stringResource(R.string.workspace_pin_cancel)) }
                    PinDigitButton(0, Modifier.weight(1f), keySize, digitEnabled) {
                        session.enterPinDigit(gate, 0, confirming, activity)
                    }
                    TextButton(onClick = digits::erase, Modifier.weight(1f)) { Text(stringResource(R.string.workspace_pin_delete)) }
                }
                Button(onClick = {
                    if (gate.needsConfirmation && !confirming) confirming = true else session.authenticate(activity)
                }, modifier = Modifier.fillMaxWidth(), enabled = gate.pinLength?.let { digits.count == it } ?: (digits.count >= 8)) {
                    Text(stringResource(when {
                        gate.needsConfirmation && !confirming -> R.string.workspace_pin_continue
                        gate.changePin -> R.string.workspace_pin_change_biometric
                        gate.new -> R.string.workspace_pin_set_up
                        gate.disableBiometric -> R.string.workspace_pin_disable_biometric
                        gate.optIn -> R.string.workspace_pin_confirm
                        else -> R.string.workspace_pin_unlock
                    }))
                }
                if (gate.biometric && activity != null) {
                    TextButton(onClick = { session.biometricUnlock(activity) }, Modifier.fillMaxWidth()) {
                        Text(stringResource(R.string.pin_biometric_login))
                    }
                    TextButton(onClick = session::changePinFromLock, Modifier.fillMaxWidth()) {
                        Text(stringResource(R.string.workspace_pin_change_biometric))
                    }
                }
            }
        }
    }
}

internal fun insidePinDigit(width: Int, height: Int, x: Float, y: Float): Boolean {
    val radius = minOf(width, height) / 2f
    val dx = x - width / 2f
    val dy = y - height / 2f
    return radius > 0f && dx * dx + dy * dy <= radius * radius
}

// Compose may extend a small touch target past the drawn edge. Filter both ends
// of a tap before clickable handles it, leaving drag events to the scroll view.
private fun Modifier.limitPinDigitTouches(): Modifier = pointerInput(Unit) {
    awaitPointerEventScope {
        while (true) {
            val event = awaitPointerEvent(PointerEventPass.Initial)
            for (change in event.changes) {
                if (change.pressed == change.previousPressed) continue
                if (!insidePinDigit(size.width, size.height, change.position.x, change.position.y)) change.consume()
            }
        }
    }
}

@Composable
private fun PinDigitButton(
    digit: Int, modifier: Modifier, keySize: androidx.compose.ui.unit.Dp, enabled: Boolean, onClick: () -> Unit,
) {
    val interactions = remember { MutableInteractionSource() }
    val pressed by interactions.collectIsPressedAsState()
    val colors = MaterialTheme.colorScheme
    val diameter = (keySize - 4.dp).coerceAtLeast(48.dp)
    Box(modifier.height(keySize), contentAlignment = Alignment.Center) {
        Surface(
            modifier = Modifier.widthIn(max = diameter).aspectRatio(1f)
                .clip(CircleShape)
                .limitPinDigitTouches()
                .clickable(
                    interactionSource = interactions, indication = null, enabled = enabled, role = Role.Button,
                ) { if (enabled) onClick() },
            shape = CircleShape,
            color = if (enabled && pressed) colors.primaryContainer else colors.surfaceContainerHigh,
            contentColor = when {
                !enabled -> colors.onSurfaceVariant
                pressed -> colors.onPrimaryContainer
                else -> colors.onSurface
            },
        ) {
            Box(contentAlignment = Alignment.Center) {
                Text(digit.toString(), style = MaterialTheme.typography.headlineSmall)
            }
        }
    }
}

@Composable
private fun PrivateLibraryGate(
    port: AndroidPrivateLibraryPort,
    initial: PrivateLibrarySetup,
    onBack: () -> Unit,
    captionReceiver: PrivateLibraryCaptionReceiver?,
    imageReceiver: PrivateLibraryImageReceiver?,
    destination: UiaRoomDestination,
) {
    val active by port.active.collectAsState()
    var setup by remember(port.lease) { mutableStateOf<PrivateLibrarySetup?>(null) }
    LaunchedEffect(port.lease, initial) { setup = port.setupStatus() }
    var busy by remember(port.lease) { mutableStateOf(false) }
    var failure by remember(port.lease) { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    if (!active) {
        TextButton(onClick = onBack) { Text(stringResource(R.string.common_back)) }
        Text(stringResource(R.string.local_uia_room_library_locked), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
        return
    }
    if (setup == PrivateLibrarySetup.Ready) {
        PrivateLibraryScreen(
            port, onBack = onBack, draftReceiver = null, captionReceiver = captionReceiver,
            assistantImageReceiver = imageReceiver, destination = destination,
        )
        return
    }
    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        TextButton(onClick = onBack) { Text(stringResource(R.string.common_back)) }
        Text(stringResource(R.string.local_uia_room_library_setup_title))
        Text(stringResource(R.string.local_uia_room_library_setup_body))
        if (failure || setup == PrivateLibrarySetup.Unavailable) {
            Text(stringResource(R.string.local_uia_room_library_setup_failed))
        }
        Button(
            enabled = !busy && !failure && setup == PrivateLibrarySetup.New,
            onClick = {
                busy = true
                scope.launch {
                    try {
                        port.provision()
                        setup = port.setupStatus()
                        failure = setup != PrivateLibrarySetup.Ready
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: Exception) {
                        failure = true
                    } finally { busy = false }
                }
            },
        ) { Text(stringResource(R.string.local_uia_room_library_setup_action)) }
    }
}
