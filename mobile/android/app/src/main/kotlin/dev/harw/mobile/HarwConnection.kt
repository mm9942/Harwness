package dev.harw.mobile

import android.app.Activity
import android.app.Application
import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.net.ConnectivityManager
import android.net.Network
import android.net.Uri
import android.os.Bundle
import android.os.SystemClock
import android.util.Log
import android.view.Choreographer
import androidx.annotation.StringRes
import java.io.File
import java.lang.ref.WeakReference
import java.util.IdentityHashMap
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.isActive
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ApprovalDecision
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaChoice
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceipt
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceiptStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection
import uniffi.harw_mobile_ffi.MobileApproval
import uniffi.harw_mobile_ffi.MobileApprovalAuthorization
import uniffi.harw_mobile_ffi.ApprovalOutcome
import uniffi.harw_mobile_ffi.CloudCatalog
import uniffi.harw_mobile_ffi.MobileCloudAssistantSharedCommand
import uniffi.harw_mobile_ffi.MobileCloudAssistantSharedSnapshot
import uniffi.harw_mobile_ffi.MobileCloudAssistantSharedStatus
import uniffi.harw_mobile_ffi.MobileCloudAssistantSnapshot
import uniffi.harw_mobile_ffi.ChatgptProviderCredential
import uniffi.harw_mobile_ffi.ChatgptProviderStatus
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.ConnectionStatus
import uniffi.harw_mobile_ffi.ManageCommand
import uniffi.harw_mobile_ffi.ManageConfigEntry
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.ManageKnownProvider
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.ManageStepUp
import uniffi.harw_mobile_ffi.ManageSupport
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileUiaModelAccess
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileHolder
import uniffi.harw_mobile_ffi.MobileFleetHubWorker
import uniffi.harw_mobile_ffi.MobileInterruptOutcome
import uniffi.harw_mobile_ffi.MobileOwnerStatus
import uniffi.harw_mobile_ffi.MobileProject
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileSessionRow
import uniffi.harw_mobile_ffi.MobileShareInfo
import uniffi.harw_mobile_ffi.RoutePreference
import uniffi.harw_mobile_ffi.ScannedProfile
import uniffi.harw_mobile_ffi.MobileStagedChatFile
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.SessionSnapshot
import uniffi.harw_mobile_ffi.SubmitOutcome
import uniffi.harw_mobile_ffi.TorBootstrap
import uniffi.harw_mobile_ffi.generateIdentity
import uniffi.harw_mobile_ffi.signAdminEnrollment
import uniffi.harw_mobile_ffi.parseServerProfile
import uniffi.harw_mobile_ffi.validateFleetWorkerSessionProfile

internal enum class NetworkSignal { None, Nudge, Restart }

internal class DefaultNetworkTracker<T : Any> {
    private var current: T? = null

    fun changed(network: T): Boolean {
        val previous = current
        current = network
        return previous != null && previous != network
    }

    fun lost(network: T): Boolean {
        if (current != network) return false
        current = null
        return true
    }
}

internal fun networkSignal(phase: ConnectionPhase, stopping: Boolean, forgetting: Boolean, hasProfile: Boolean): NetworkSignal {
    if (stopping || forgetting || !hasProfile) return NetworkSignal.None
    return when (phase) {
        ConnectionPhase.CONNECTING, ConnectionPhase.RECONNECTING -> NetworkSignal.Nudge
        ConnectionPhase.FAILED -> NetworkSignal.Restart
        ConnectionPhase.CONNECTED, ConnectionPhase.DISCONNECTED, ConnectionPhase.REVOKED -> NetworkSignal.None
    }
}

/** Ergebnis einer ausgefuehrten Zeile fuer die Ergebniskarte. */
internal data class ManageCard(
    val line: String,
    val result: ManageRunResult,
)

/** Verwalten (Welle 3). Nie ein Geheimnis in diesem Zustand. */
internal data class ManageState(
    val support: ManageSupport? = null,
    val commands: List<ManageCommand> = emptyList(),
    val commandsRev: String? = null,
    val commandsLoaded: Boolean = false,
    val commandsError: String? = null,
    /** Laufende Zeile oder Aktion; bei `secret.put` nie mit Wert. */
    val running: String? = null,
    val card: ManageCard? = null,
    val catalog: CloudCatalog? = null,
    val catalogSessionId: String? = null,
    val catalogError: String? = null,
    val catalogSource: CloudModelSource? = null,
    val uiaModelAccess: MobileUiaModelAccess? = null,
    val uiaModelReview: UiaModelReview? = null,
    val modelError: String? = null,
    val known: List<ManageKnownProvider> = emptyList(),
    val knownError: String? = null,
    val config: List<ManageConfigEntry> = emptyList(),
    val configError: String? = null,
    /** Offene Herausforderung (genau eine). */
    val stepUp: ManageStepUp? = null,
    /** `SystemClock.elapsedRealtime()` bei Empfang. */
    val stepUpReceivedAt: Long = 0L,
    val stepUpError: String? = null,
    /** [stepUpError] reports a UIA model change whose confirmation was lost; it survives a disconnect. */
    val uiaModelUnconfirmed: Boolean = false,
)

internal class UiaModelReview(
    val source: CloudModelSource,
    val access: MobileUiaModelAccess,
    val sessionId: String?,
    val line: String,
)

internal fun ManageState.canConfirm(stepUp: ManageStepUp, now: Long): Boolean =
    this.stepUp === stepUp && running == null &&
        stepUpRemainingMs(stepUp.validForMs.toLong(), stepUpReceivedAt, now) > 0L

/** Stable id, never displayed: `closeGate` replaces it by the localized text. */
internal const val UIA_MODEL_UNCONFIRMED = "uia.model.unconfirmed"

internal fun ManageState.disconnected(): ManageState {
    val interrupted = uiaModelReview != null && running == STEPUP_CONFIRM_RUNNING
    val unconfirmed = interrupted || uiaModelUnconfirmed || stepUpError == UIA_MODEL_UNCONFIRMED
    return ManageState(stepUpError = UIA_MODEL_UNCONFIRMED.takeIf { unconfirmed }, uiaModelUnconfirmed = unconfirmed)
}

internal const val STEPUP_CONFIRM_RUNNING = "stepup.confirm"
private const val UIA_CANCEL_RUNNING = "uia.stepup.cancel"

/** Wendet das Ergebnis einer Zeile an: Herausforderung oeffnet den Dialog, alles andere wird Karte. */
internal fun applyManageResult(manage: ManageState, line: String, result: ManageRunResult, now: Long): ManageState {
    val challenge = result.stepup
    return if (result.effect == ManageEffect.STEPUP_REQUIRED && challenge != null) {
        manage.copy(
            running = null,
            card = null,
            commandsError = null,
            stepUp = challenge,
            stepUpReceivedAt = now,
            stepUpError = null,
            uiaModelUnconfirmed = false,
        )
    } else {
        manage.copy(running = null, card = ManageCard(line, result), commandsError = null)
    }
}

internal fun WorkspaceState.currentApproval(sessionId: String, generation: Long, approvalId: String): MobileApproval? {
    val view = windows[sessionId] ?: return null
    val snapshot = view.snapshot ?: return null
    if (!online || stopping || this.generation != generation || view.generation != generation ||
        view.answerReloadPending || snapshot.sessionId != sessionId || !snapshot.online || !snapshot.canApprove ||
        snapshot.detail == ApprovalReplayIncompleteNotice
    ) return null
    return snapshot.approvals.singleOrNull { it.id == approvalId }
}

internal data class WorkspaceState(
    val profile: ServerProfile? = null,
    val profileCatalog: SessionProfileCatalog = SessionProfileCatalog(),
    val workerProfileReviewed: Boolean = false,
    val deviceNodeId: String? = null,
    val phase: ConnectionPhase = ConnectionPhase.DISCONNECTED,
    val detail: String? = null,
    val canCreate: Boolean = false,
    val stopping: Boolean = false,
    val setupPending: Boolean = true,
    val setupNotice: String? = null,
    val setupError: String? = null,
    val sessions: List<MobileSession> = emptyList(),
    val sessionsLoaded: Boolean = false,
    val sessionSummariesGeneration: Long? = null,
    /** Which request of this connection returned [sessions]; later requests have higher numbers. */
    val sessionSummariesRequest: Long = 0L,
    val listError: String? = null,
    val creating: Boolean = false,
    val generation: Long? = null,
    val dodLinkGeneration: ULong? = null,
    val ownerStatusHubVerification: OwnerStatusHubVerification? = null,
    val windows: Map<String, WindowState> = emptyMap(),
    val pendingActions: Set<SessionAction> = emptySet(),
    val sessionResetEpoch: Long = 0L,
    val hasSavedSetup: Boolean = false,
    val forgetRequired: Boolean = false,
    val forgetting: Boolean = false,
    val cleanupError: String? = null,
    val chatgpt: ChatgptAccountState = ChatgptAccountState(),
    val routePreference: RoutePreference = DefaultProfileRoutePreference,
    val activeRoute: ConnectionRoute? = null,
    val tor: TorBootstrap? = null,
    val attempt: UInt = 0u,
    val nextRetryAtMs: ULong? = null,
    val projectsSupported: Boolean = false,
    val projects: List<MobileProject> = emptyList(),
    val projectsLoaded: Boolean = false,
    val projectSummariesGeneration: Long? = null,
    /** Actual observation, not the time a previously loaded screen is composed. */
    val projectSummariesObserved: CloudDirectoryStamp? = null,
    val projectSummariesCacheTicket: Long? = null,
    val projectSummariesRetention: Int = 0,
    val projectSummariesComplete: Boolean = false,
    val existingProjectAssignment: Boolean = false,
    val projectsError: String? = null,
    val projectsLegacy: Boolean = false,
    val projectsShare: MobileShareInfo? = null,
    /** Open project view; `null` while the project list is shown. */
    val projectView: ProjectSessionsState? = null,
    val manage: ManageState = ManageState(),
    /** True for the on-device connection (Cloud und Lokal laufen als zwei getrennte Verbindungen gleichzeitig). */
    val local: Boolean = false,
    val overviewLink: String? = null,
) {
    val online: Boolean get() = phase == ConnectionPhase.CONNECTED && !stopping
    val canSetUp: Boolean get() = !setupPending && !forgetRequired && cleanupError == null
    val canForget: Boolean get() = canSetUp && !hasConnection && !stopping && hasSavedSetup
    val workerProfile: Boolean get() = profileCatalog.active?.worker != null
    val profileReady: Boolean get() = profile != null && (!workerProfile || workerProfileReviewed)
    fun selectedProfileVisit(): SessionProfileVisit? =
        profileCatalog.activeId?.let { SessionProfileVisit(it, sessionResetEpoch) }
    fun profileVisit(): SessionProfileVisit? = selectedProfileVisit().takeIf { profileReady }
    val hasConnection: Boolean
        get() = !stopping && phase in setOf(
            ConnectionPhase.CONNECTING, ConnectionPhase.CONNECTED, ConnectionPhase.RECONNECTING,
        )

    fun canStopFailedCloud() =
        !local && phase == ConnectionPhase.FAILED && profileReady && canSetUp && !forgetting &&
            !stopping && generation == null && pendingActions.isEmpty()

    fun failedCloudStopped(nativePhase: ConnectionPhase): WorkspaceState {
        if (!stopping || phase != ConnectionPhase.FAILED || nativePhase != ConnectionPhase.DISCONNECTED) return this
        return connectionStatus(ConnectionPhase.DISCONNECTED, null, false, null)
            .routeStatus(null, null)
            .copy(creating = false, attempt = 0u, nextRetryAtMs = null, dodLinkGeneration = null)
    }

    fun clearSessions() = copy(
        canCreate = false,
        stopping = false,
        sessions = emptyList(),
        sessionsLoaded = false,
        sessionSummariesGeneration = null,
        sessionSummariesRequest = 0L,
        listError = null,
        projectsSupported = false,
        projects = emptyList(),
        projectsLoaded = false,
        projectSummariesGeneration = null,
        projectSummariesObserved = null,
        projectSummariesCacheTicket = null,
        projectSummariesRetention = 0,
        projectSummariesComplete = false,
        existingProjectAssignment = false,
        projectsError = null,
        projectsLegacy = false,
        projectsShare = null,
        projectView = null,
        manage = ManageState(),
        creating = false,
        generation = null,
        dodLinkGeneration = null,
        overviewLink = null,
        ownerStatusHubVerification = null,
        activeRoute = null,
        windows = emptyMap(),
        pendingActions = emptySet(),
        chatgpt = ChatgptAccountState(),
        sessionResetEpoch = sessionResetEpoch + 1,
        attempt = 0u,
        nextRetryAtMs = null,
    )

    fun invalidated(detail: String? = null) = if (phase == ConnectionPhase.REVOKED) this else clearSessions().copy(
        phase = ConnectionPhase.REVOKED,
        detail = detail,
        workerProfileReviewed = false,
        attempt = 0u,
        nextRetryAtMs = null,
    )

    fun forgetSetup(detail: String? = null): WorkspaceState {
        val cleared = if (forgetRequired) this else clearSessions()
        return cleared.copy(
            profile = null,
            profileCatalog = SessionProfileCatalog(),
            workerProfileReviewed = false,
            routePreference = DefaultProfileRoutePreference,
            deviceNodeId = null,
            phase = ConnectionPhase.DISCONNECTED,
            detail = detail,
            setupNotice = null,
            setupError = null,
            forgetRequired = true,
            forgetting = true,
            cleanupError = null,
            attempt = 0u,
            nextRetryAtMs = null,
        )
    }

    fun connectionStatus(phase: ConnectionPhase, detail: String?, canCreate: Boolean, generation: Long?) =
        copy(
            phase = phase, detail = detail, canCreate = canCreate, generation = generation,
            overviewLink = overviewLink.takeIf { phase == ConnectionPhase.CONNECTED && this.generation == generation },
            ownerStatusHubVerification = ownerStatusHubVerification?.takeIf {
                phase == ConnectionPhase.CONNECTED && it.generation == generation
            },
        )

    fun routeStatus(route: ConnectionRoute?, tor: TorBootstrap?) = copy(
        activeRoute = route, tor = tor,
        ownerStatusHubVerification = ownerStatusHubVerification.takeIf { route == ConnectionRoute.ONION },
    )

    fun cleanupCheckFailed(error: String = CLEANUP_CHECK_FAILED) = copy(
        setupPending = false,
        cleanupError = error,
    )
}

/** Stable id, never displayed: `loadSavedSetup` passes the localized text. */
internal const val CLEANUP_CHECK_FAILED = "cleanup.check.failed"

internal data class SessionProfileReview(
    val catalog: SessionProfileCatalog,
    val row: SavedSessionProfile,
    val profile: ServerProfile,
    val fleet: FleetWorkerReview? = null,
)

internal fun parseRememberedProfile(row: SavedSessionProfile): ServerProfile {
    val worker = row.worker ?: return parseServerProfile(row.document)
    return validateFleetWorkerSessionProfile(
        row.document, MobileFleetHubWorker(worker.node, worker.pin, worker.controlOnion, false, null),
    )
}

internal data class WindowState(
    val snapshot: SessionSnapshot? = null,
    val generation: Long? = null,
    val error: String? = null,
    /** Last known lease holder (`holder` frames); `null` = free or unknown. */
    val holder: MobileHolder? = null,
    val answerReloadPending: Boolean = false,
    val preserveAnswerWhileReloading: Boolean = false,
    /** The turn whose stop was requested; it runs on until the host reports its end. */
    val stoppingTurnId: String? = null,
)

internal fun WindowState.withCurrentAttachment(
    fresh: SessionSnapshot,
    generation: Long,
    holder: MobileHolder?,
): WindowState {
    // Keep the previous answer read-only until replay replaces it. Never append
    // deltas from a new attachment to text from its predecessor.
    val prior = snapshot
    val keepStale = !fresh.online && prior?.sessionId == fresh.sessionId &&
        (preserveAnswerWhileReloading ||
            (!prior?.liveText.isNullOrBlank() && fresh.detail?.let(::isAnswerReplayPending) == true))
    val shown = if (keepStale) {
        prior?.copy(
            online = false, canSubmit = false, canInterrupt = false, canApprove = false,
            detail = fresh.detail, planUpdates = emptyList(),
        ) ?: fresh
    } else fresh
    return copy(
        snapshot = shown, generation = generation.takeIf { fresh.online }, holder = holder,
        // Detach may have finished while the retained window had no observer.
        // A current read cannot be accepted until that detach has finished.
        answerReloadPending = false,
        preserveAnswerWhileReloading = keepStale,
        stoppingTurnId = stoppingTurnId?.takeIf { it == shown.runningTurnId },
    )
}

/** Only an accepted stop waits for the end of the turn; every other answer frees the button. */
internal fun WindowState.afterStop(turnId: String, accepted: Boolean, error: String?): WindowState =
    if (accepted || stoppingTurnId != turnId) this
    else copy(stoppingTurnId = null, error = error ?: this.error)

@StringRes
internal fun stopNotice(outcome: MobileInterruptOutcome): Int? = when (outcome) {
    MobileInterruptOutcome.ACCEPTED, MobileInterruptOutcome.ALREADY_FINISHED -> null
    MobileInterruptOutcome.NOT_ACTIVE -> R.string.follow_up_stop_not_active
    MobileInterruptOutcome.REFUSED -> R.string.follow_up_stop_refused
}

/** Main-thread tickets for native attachment reads; reload invalidates only its own session. */
internal class AttachmentReadEpochs {
    private val reads = mutableMapOf<String, Any>()

    fun begin(sessionId: String): Any = Any().also { reads[sessionId] = it }

    fun invalidate(sessionId: String) {
        reads.remove(sessionId)
    }

    fun finish(sessionId: String, ticket: Any): Boolean {
        if (reads[sessionId] !== ticket) return false
        reads.remove(sessionId)
        return true
    }
}

internal const val ProjectPageSize = 50u

/** Appends `incoming` to `existing` (or replaces it) and drops duplicates by session id, keeping the newest copy. */
internal fun mergeSessionRows(
    existing: List<MobileSessionRow>,
    incoming: List<MobileSessionRow>,
    replace: Boolean,
): List<MobileSessionRow> {
    val base = if (replace) emptyList() else existing
    val seen = incoming.mapTo(HashSet()) { it.sessionId }
    return base.filterNot { it.sessionId in seen } + incoming
}

internal fun replaceSessionRow(rows: List<MobileSessionRow>, updated: MobileSessionRow): List<MobileSessionRow> =
    rows.map { if (it.sessionId == updated.sessionId) updated else it }

internal fun withoutSessionRow(rows: List<MobileSessionRow>, sessionId: String): List<MobileSessionRow> =
    rows.filterNot { it.sessionId == sessionId }

/** Result of a project mutation, applied to the open project view on the main thread. */
internal sealed interface ProjectChange {
    data object None : ProjectChange
    data class Replace(val row: MobileSessionRow) : ProjectChange
    data class Remove(val sessionId: String) : ProjectChange
}

internal fun ProjectSessionsState.applyChange(change: ProjectChange): ProjectSessionsState = when (change) {
    ProjectChange.None -> this
    is ProjectChange.Replace -> copy(rows = replaceSessionRow(rows, change.row), error = null)
    is ProjectChange.Remove -> copy(rows = withoutSessionRow(rows, change.sessionId), error = null)
}

/** Kept only for the existing test; `submit` passes the localized text. */
internal const val BUSY_DRAFT_TEXT = "Die Session ist gerade belegt."

/** Maps a submit receipt to the draft outcome; BUSY keeps the draft so the user can retry later. */
internal fun busyDraftMessage(detail: String?, fallback: String = BUSY_DRAFT_TEXT): String =
    detail?.takeUnless { it.isBlank() } ?: fallback

/** The transient mobile echo has not been assigned a durable host item ID. */
internal fun isDurableRewriteItemId(id: String): Boolean =
    id.length in 1..128 && !id.startsWith("mobile-") && id.all { it in '!'..'~' }

internal fun SessionCursor.hasSameRewriteBoundary(other: SessionCursor): Boolean =
    generation == other.generation && durable == other.durable

internal fun SessionCursor.isAfterRewriteBoundary(other: SessionCursor): Boolean =
    generation > other.generation || generation == other.generation && durable > other.durable

internal data class DraftAttempt(
    val text: String,
    val head: SessionCursor,
    val id: String,
    val images: List<uniffi.harw_mobile_ffi.PromptImage> = emptyList(),
    /** Id der zu ersetzenden früheren Nachricht ("Neu generieren"): Verlauf wird davor abgeschnitten. */
    val rewindBefore: String? = null,
)

internal data class ChatgptTarget(
    val version: UInt,
    val label: String,
    val endpoint: String,
    val serverNodeId: String,
    val serverPublicKeyHex: String,
    val onion: String?,
    val generation: Long,
) {
    constructor(profile: ServerProfile, generation: Long) : this(
        profile.version, profile.label, profile.endpoint, profile.serverNodeId, profile.serverPublicKeyHex, profile.onion, generation,
    )

    val profile: ServerProfile get() = ServerProfile(version, label, endpoint, serverNodeId, serverPublicKeyHex, onion)
}
internal enum class ChatgptOperation { Checking, Browser, Validating, Linking, Unlinking }
internal data class ChatgptAccountState(
    val linked: Boolean? = null,
    val operation: ChatgptOperation? = null,
    val error: String? = null,
    val showPlanNotice: Boolean = false,
    val unavailable: String? = null,
)

internal fun ChatgptProviderStatus.toAccountState(
    text: (Int, String) -> String = { _, english -> english },
): ChatgptAccountState =
    ChatgptAccountState(linked = linked, unavailable = chatgptUnavailableMessage(availability, text))

internal fun ChatgptAccountState.canStartSignIn(): Boolean = linked == false && unavailable == null

internal sealed interface DraftResult {
    data object Accepted : DraftResult
    /** Exact host-issued future canonical item identity; queue admission by itself is not a commit. */
    data class ExactAccepted(val replacementItemId: String) : DraftResult
    data class Rejected(
        val error: String,
        val ambiguous: Boolean = false,
        /** Never queued, and the reason can pass by itself. */
        val retryable: Boolean = false,
    ) : DraftResult
}

/** Process owner. Public commands and state transitions run on Main; storage and UniFFI calls run on IO. */
/** Gemeinsame Sperre: Cloud- und Lokal-Verbindung lesen/erzeugen dieselbe Geraeteidentitaet. */
internal val SharedStorageLock = Mutex()

private const val ArchiveControllerLimit = 16

/** How long a tapped notification decides which assistant opens. A first Onion circuit can take minutes. */
private const val PersonalUiaAlertTargetMs = 10 * 60_000L

/** A verified selection for reading the alerts of one assistant. It opens no chat. */
internal class PersonalUiaAlertReference(
    val source: PersonalUiaSource,
    val selection: MobilePersonalUiaSelection,
    /** The slot of the same selection on the assistant page, or null. */
    val slot: Any?,
) {
    /** The host refused the notices on this connection. */
    var noticesRefused = false
}

/** One complete directory read. A listed assistant can lack a reference. */
internal class PersonalUiaAlertDirectory(
    val listed: Set<String>, val references: Map<String, PersonalUiaAlertReference>,
)

/** Eine Verbindung zu genau einem Backend: Gateway (Cloud) oder On-Device-Host ([localBackend]). */
internal class HarwConnection(private val context: Context, private val localBackend: Boolean = false) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val commands = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val mutableState = MutableStateFlow(WorkspaceState())
    val state = mutableState.asStateFlow()
    private val mutablePersonalUiaSelections = MutableStateFlow(PersonalUiaSelections())
    val personalUiaSelections = mutablePersonalUiaSelections.asStateFlow()
    val personalUiaAlerts = PersonalUiaAlertConsent()
    /** The assistant of a slot, by identity. An entry itself does not name it. */
    private val personalUiaInstances = IdentityHashMap<Any, String>()
    private val personalUiaAlertReferences = mutableMapOf<String, PersonalUiaAlertReference>()
    private var personalUiaAlertTarget: PersonalUiaAlertTarget? = null
    private val personalUiaExpiry = mutableMapOf<Any, Job>()
    private val mutablePersonalUiaReceipts = MutableStateFlow<Map<Any, PersonalUiaReceiptEntry>>(emptyMap())
    val personalUiaReceipts = mutablePersonalUiaReceipts.asStateFlow()

    private val store by lazy { DeviceStore(context) }
    private val onionRollover by lazy { AndroidOnionRollover(context) }
    private val cloudFilePins by lazy { CloudFilePins(store) }
    /** Only for the cloud connection. */
    val cloudTransfers by lazy { CloudTransfers(context, scope, CloudTransferLink()) }

    /** The complete set of hosts for the on-device assistant. Null: there is no enrolment to use. */
    internal suspend fun assistantHosts(): CloudHostSet? {
        if (localBackend) return null
        return CloudTransferLink().run {
            settled()
            core()?.let { hosts(it) }
        }
    }

    val endpointAccess = EndpointAccess(scope, state) { anchor ->
        val native = core
        if (native == null || localBackend || state.value.endpointAnchor() != anchor) null
        else native.openEndpoint(anchor.profile)
    }

    suspend fun workspaceAgent(anchor: PinnedOnionAnchor): uniffi.harw_mobile_ffi.MobileWorkspaceAgent {
        val native = checkNotNull(core)
        fun current() = !localBackend && state.value.endpointAnchor() == anchor
        check(current())
        var candidate: uniffi.harw_mobile_ffi.MobileWorkspaceAgent? = null
        try {
            withContext(Dispatchers.IO) {
                val seed = storageLock.withLock {
                    check(current())
                    store.workspaceAgentSeed()
                }
                try {
                    candidate = native.workspaceAgent(anchor.profile, seed)
                } finally {
                    seed.fill(0)
                }
            }
            check(current() && core === native)
            return checkNotNull(candidate).also { candidate = null }
        } finally {
            candidate?.close()
        }
    }

    fun pinnedOnionAccess(): PinnedOnionAccess? {
        val anchor = PinnedOnionAnchor.of(state.value) ?: return null
        val native = core ?: return null
        return PinnedOnionAccess(
            anchor, state, cloudFilePins, context.noBackupFilesDir.path, native, cloudTransfers,
            { readyCore, profile ->
                onionRollover.mount(readyCore, profile)
            },
        ) { core === native }
    }

    // A direct overview is tied to a single active protected bearer.
    // Network handover retires both the view and any in-flight results.
    private var dodNetworkEpoch = 0L

    internal fun dodOverviewAccess(): DodOverviewAccess? {
        val active = state.value
        val anchor = PinnedOnionAnchor.of(active) ?: return null
        val link = active.overviewLink ?: return null
        val native = core ?: return null
        val network = dodNetworkEpoch
        val catalog = active.profileCatalog
        fun current(): Boolean {
            val now = state.value
            return native === core && network == dodNetworkEpoch && now.overviewLink == link && now.profileCatalog == catalog &&
                now.profileReady && now.canSetUp && !now.workerProfile && PinnedOnionAnchor.of(now) == anchor &&
                (!requiresProtectedChat(anchor.profile) || HarwVpnService.readyForChat(now.profileVisit()))
        }
        if (!current()) return null
        return DodOverviewAccess(anchor, catalog, cloudFilePins, native, ::current) { target ->
            withContext(Dispatchers.IO) {
                val verified = storageLock.withLock {
                    !store.hasPendingReset() && store.hasSavedIdentity() && store.readSessionProfiles() == catalog
                }
                check(verified)
                onionRollover.mount(native, target)
            }
        }
    }

    fun cloudFilesSources(): CloudFilesSources {
        val owner = state.value
        val profile = checkNotNull(owner.profile)
        val device = checkNotNull(owner.deviceNodeId)
        return AndroidCloudFilesSources(profile, device, cloudFilePins, { target ->
            val native = loadCore()
            withContext(Dispatchers.IO) {
                try {
                    onionRollover.mount(native, target)
                } catch (_: Exception) {
                    throw uniffi.harw_mobile_ffi.CloudBrowseException.IdentityChanged()
                }
            }
            native
        }, cloudTransfers) {
            val now = state.value
            !localBackend && !now.forgetting && !now.forgetRequired && !now.setupPending && !now.stopping &&
                now.profile == profile && now.deviceNodeId == device && now.sessionResetEpoch == owner.sessionResetEpoch &&
                now.generation == owner.generation && now.phase != ConnectionPhase.REVOKED
        }
    }

    private val storageLock = SharedStorageLock
    private val personalUiaRecovery by lazy { PersonalUiaRecoveryStore(store, storageLock) }
    private val assistantSettings by lazy { DeviceAssistantSettings(context) }
    val dodAnswers by lazy {
        DodAnswerStore(store, storageLock, scope, { dodAlertScope(state.value) }, ::answerDod)
    }
    val dodWake by lazy { DodPushRegistration(context, scope, state) { core } }
    private val coreLock = Mutex()
    private val ownerStatusRead = Mutex()
    private var core: MobileCore? = null
    private var archiveCore: MobileCore? = null
    private val archiveControllers = LinkedHashMap<ArchiveScope, ArchiveForkController>()
    private var lifecycle = 0L
    private var connectJob: Job? = null
    private var presenceJob: Job? = null
    private var listLoop: Job? = null
    private var refreshJob: Job? = null
    private var projectsJob: Job? = null
    private var projectSessionsJob: Job? = null
    private var projectCursor: String? = null
    private var setupJob: Job? = null
    private var accountJob: Job? = null
    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var networkJob: Job? = null
    private val gate = SessionActionGate()
    private val observers = mutableMapOf<String, Int>()
    /** Chats on a screen of this app, the latest one last. Queued messages also observe a chat, but show none. */
    private val screens = LinkedHashMap<String, Int>()
    private var screensEpoch = 0L
    /** Started windows. Without one no chat is shown. */
    private val foreground = mutableSetOf<MainActivity>()
    /** Weak, because a retired core closes with its last reference. */
    private var announcedCore: WeakReference<MobileCore>? = null
    private var announcedChat: String? = null
    private var frameTicket: Pair<MobileCore, ULong>? = null
    private var framePending = false
    private val opened = mutableSetOf<String>()
    /** Generation in which the reader of a chat was last opened. */
    private val readers = mutableMapOf<String, Long>()
    private val openedAt = mutableMapOf<String, Long>()
    private val detachJobs = mutableMapOf<String, Job>()
    private val detaching = mutableSetOf<String>()
    private val attachmentReadEpochs = AttachmentReadEpochs()
    private val events = CoreEvents()
    /** Only for the on-device host. */
    private val hostReviews by lazy { HostReviews(context, scope) { events.statusChanged() } }
    /** Never reset, so an old list can not look newer than an accepted message. */
    private var summaryRequests = 0L
    val followUps: FollowUps = FollowUps(scope, FollowUpLink())

    init {
        (context.applicationContext as? Application)?.registerActivityLifecycleCallbacks(ForegroundWindows())
        if (localBackend) {
            change { it.copy(local = true, setupPending = false) }
        } else {
            dodWake // Observe the selected enrollment, including reconnect after token rotation.
            loadSavedSetup()
            scope.launch {
                state.map(::dodAlertScope).distinctUntilChanged().collectLatest { dodAnswers.activate(it) }
            }
            // Every finished dial is checked, whichever screen is open. The read never dials.
            scope.launch {
                state.map(::onionRotationCheck).distinctUntilChanged().collect { check ->
                    val app = context as? HarwApplication ?: return@collect
                    if (check == null) return@collect
                    readOnionRotation(app, check.profile)?.let { updateOnionRotationNotice(app, it) }
                }
            }
            scope.launch {
                cloudFilePins.changes.drop(1).collect {
                    cloudTransfers.hostsChanged()
                    HostTools.changed()
                }
            }
        }
    }

    private fun loadSavedSetup() {
        change { it.copy(setupPending = true) }
        scope.launch {
            val (pending, enrolled) = try {
                withContext(Dispatchers.IO) {
                    storageLock.withLock { store.hasPendingReset() to store.hasSavedIdentity() }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                change { it.cleanupCheckFailed(statusText(R.string.connection_status_cleanup_check_failed)) }
                return@launch
            }
            if (pending) {
                beginForgetSetup()
                change { it.copy(setupPending = false) }
                return@launch
            }
            // A reset removes its marker before the transfers, so it can have ended in between.
            if (!localBackend && !enrolled && setupRemovalFailed { cloudTransfers.eraseLeftovers() }) {
                change { it.cleanupCheckFailed(statusText(R.string.connection_status_setup_removal_failed)) }
                return@launch
            }
            try {
                val (hasSavedSetup, catalog, profile) = withContext(Dispatchers.IO) {
                    storageLock.withLock {
                        val catalog = store.readSessionProfiles()
                        Triple(store.hasSavedSetup(), catalog, catalog.active?.let(::parseRememberedProfile))
                    }
                }
                publishProfileCatalog(
                    catalog, profile, hasSavedSetup = hasSavedSetup,
                    resetVisit = state.value.profile != null || state.value.profileCatalog.activeId != null,
                )
                change { it.copy(setupPending = false, cleanupError = null) }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                change {
                    it.copy(
                        profile = null,
                        profileCatalog = SessionProfileCatalog(),
                        workerProfileReviewed = false,
                        setupError = labelledError(statusText(R.string.connection_status_label_saved_profile), error),
                        hasSavedSetup = true,
                        setupPending = false,
                        cleanupError = null,
                    )
                }
            }
        }
    }

    fun exportEnrollment(uri: Uri) = setup(statusText(R.string.connection_status_label_export_enrollment)) {
        val native = loadCore()
        withContext(Dispatchers.IO) {
            val document = native.exportEnrollmentJson()
            checkNotNull(context.contentResolver.openOutputStream(uri, "wt")) {
                statusText(R.string.connection_status_document_unavailable)
            }.use { it.write(document.toByteArray(Charsets.UTF_8)) }
        }
        change { it.copy(setupNotice = statusText(R.string.connection_status_enrollment_saved)) }
    }

    fun importProfile(uri: Uri) = importProfileDocument(statusText(R.string.connection_status_label_import_profile), allowOwnerStatusHub = true) {
        checkNotNull(context.contentResolver.openInputStream(uri)) {
            statusText(R.string.connection_status_document_unavailable)
        }.use(::readProfileDocument)
    }

    // Called with storageLock held. The sealed recovery record authenticates
    // the whole old profile, including absence of a Hub. Never discard it here.
    private fun requireNoHubCheckpoint(ticket: Long) {
        if (ticket != personalUiaRecovery.current() || personalUiaSelections.value.entries.isNotEmpty() ||
            personalUiaReceipts.value.isNotEmpty() || store.hasPersonalUiaRecovery()
        ) throw StatusHubCheckpointPresent()
    }

    suspend fun reviewStatusHub(source: WorkspaceState, document: () -> String): StatusHubLink {
        check(!localBackend && state.value === source && source.canLinkStatusHub() && gate.generation == null)
        val ticket = personalUiaRecovery.current()
        val review = withContext(Dispatchers.IO) {
            storageLock.withLock {
                requireNoHubCheckpoint(ticket)
                check(!store.hasPendingReset())
                source.checkStatusHubStorage(store.readSessionProfiles(), store.hasSavedIdentity())
            }
            StatusHubLink.review(source, ticket, document(), ::parseServerProfile)
        }
        check(review.current(state.value, personalUiaRecovery.current(), personalUiaReceipts.value.isNotEmpty()))
        return review
    }

    fun confirmStatusHub(review: StatusHubLink) {
        val failed = context.getString(R.string.harw_link_hub_invalid)
        if (localBackend || gate.generation != null ||
            !review.current(state.value, personalUiaRecovery.current(), personalUiaReceipts.value.isNotEmpty())
        ) {
            change { it.copy(setupError = failed) }
            return
        }
        setup(context.getString(R.string.harw_link_hub_review)) {
            try {
                val native = loadCore(requireSavedIdentity = true)
                val device = withContext(Dispatchers.IO) { native.enrollment() }
                val before = review.source
                val writing = state.value
                check(before.deviceNodeId == null || before.deviceNodeId == device.nodeId)
                check(review.distinctFrom(device.nodeId, device.publicKeyHex))
                check(writing == before.copy(
                    setupPending = true, setupError = null, setupNotice = null, deviceNodeId = device.nodeId,
                ))
                val saved = persistProfileCatalog(before.profileCatalog, review.next) {
                    requireNoHubCheckpoint(review.recoveryTicket)
                    if (state.value !== writing || !store.hasSavedIdentity()) throw StatusHubLinkChanged()
                }
                check(saved.catalog == review.next && saved.profile == review.profile)
                // No session source change. Retain the active row, visit, drafts,
                // attachment owners and existing transport policy.
                change { current ->
                    check(current.profileCatalog == before.profileCatalog && current.profile == before.profile)
                    current.copy(
                        profileCatalog = saved.catalog, profile = saved.profile, ownerStatusHubVerification = null,
                        setupNotice = if (saved.error == null) context.getString(R.string.harw_route_status_hub_unverified) else null,
                    )
                }
                check(saved.error == null)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: StatusHubCheckpointPresent) {
                error(context.getString(R.string.harw_link_hub_checkpoint))
            } catch (_: Exception) {
                error(failed)
            }
        }
    }

    private fun onionRolloverVisit(): OnionRolloverProfileVisit? {
        val selected = state.value
        val profile = selected.profile?.takeIf { it.onion != null } ?: return null
        val device = selected.deviceNodeId ?: return null
        val source = selected.profileVisit() ?: return null
        if (localBackend || selected.workerProfile || selected.hasConnection || selected.stopping || !selected.canSetUp) return null
        return OnionRolloverProfileVisit(profile, device, source, lifecycle)
    }

    private fun matchesOnionRolloverVisit(visit: OnionRolloverProfileVisit): Boolean {
        val selected = state.value
        return !localBackend && !selected.hasConnection && !selected.stopping &&
            selected.profile == visit.profile && selected.deviceNodeId == visit.deviceNodeId &&
            selected.profileVisit() == visit.source && !selected.workerProfile && lifecycle == visit.lifecycle
    }

    private fun requireOnionRolloverProfile(visit: OnionRolloverProfileVisit) {
        val active = store.readSessionProfiles().active
        check(matchesOnionRolloverVisit(visit) && active?.id == visit.source.id &&
            active?.let(::parseRememberedProfile) == visit.profile) {
            context.getString(R.string.harw_route_profile_changed)
        }
    }

    fun reviewOnionRollover(uri: Uri, onReviewed: (ReviewedOnionRollover) -> Unit) {
        val visit = onionRolloverVisit() ?: return
        setup(statusText(R.string.connection_status_label_onion_rollover)) {
            val native = loadCore(requireSavedIdentity = true)
            val reviewed = withContext(Dispatchers.IO) {
                val role = requireNotNull(context.contentResolver.openInputStream(uri)).use(::readOnionRolloverRole)
                storageLock.withLock {
                    requireOnionRolloverProfile(visit)
                    ReviewedOnionRollover(visit, role, native.reviewOnionRollover(visit.profile, role))
                }
            }
            if (matchesOnionRolloverVisit(visit)) onReviewed(reviewed)
        }
    }

    fun installOnionRollover(reviewed: ReviewedOnionRollover) {
        val visit = reviewed.visit
        if (onionRolloverVisit() != visit) return
        setup(statusText(R.string.connection_status_label_onion_rollover)) {
            val native = loadCore(requireSavedIdentity = true)
            withContext(Dispatchers.IO) {
                storageLock.withLock {
                    requireOnionRolloverProfile(visit)
                    onionRollover.install(native, visit.profile, reviewed)
                }
            }
            if (matchesOnionRolloverVisit(visit)) change {
                it.copy(routePreference = RoutePreference.ONION, setupNotice = statusText(R.string.connection_status_onion_role_enrolled))
            }
        }
    }

    fun prepareOnionRolloverRecovery(onReady: (OnionRolloverRecoveryTarget) -> Unit) {
        val visit = onionRolloverVisit() ?: return
        setup(context.getString(R.string.harw_onion_recovery_action)) {
            val native = loadCore(requireSavedIdentity = true)
            val role = withContext(Dispatchers.IO) {
                storageLock.withLock {
                    requireOnionRolloverProfile(visit)
                    checkNotNull(onionRollover.mountRoleKey(native, visit.profile)) {
                        context.getString(R.string.harw_onion_recovery_enrollment_required)
                    }
                }
            }
            if (matchesOnionRolloverVisit(visit)) onReady(OnionRolloverRecoveryTarget(visit, visit.profile, role))
        }
    }

    fun recoverOnionRollover(target: OnionRolloverRecoveryTarget, uri: Uri) {
        val visit = target.visit
        if (onionRolloverVisit() != visit || target.profile != visit.profile) return
        setup(context.getString(R.string.harw_onion_recovery_action)) {
            check(matchesOnionRolloverVisit(visit)) {
                context.getString(R.string.harw_route_profile_changed)
            }
            // A failed visible dial can still own an automatic retry. Stop it
            // before the explicit, independent recovery operation takes over.
            stopRetainedCloudDial()
            val recoveryVisit = visit.copy(lifecycle = lifecycle)
            val native = loadCore(requireSavedIdentity = true)
            val generation = withContext(Dispatchers.IO) {
                val invalid = context.getString(R.string.harw_onion_recovery_invalid_file)
                val bundle = requireNotNull(context.contentResolver.openInputStream(uri)) { invalid }
                    .use { readOnionRolloverRecovery(it, invalid) }
                storageLock.withLock {
                    requireOnionRolloverProfile(recoveryVisit)
                    check(onionRollover.mountRoleKey(native, visit.profile) == target.roleKey) {
                        context.getString(R.string.harw_onion_recovery_enrollment_required)
                    }
                }
                native.recoverOnionRollover(visit.profile, target.roleKey, bundle)
            }
            if (matchesOnionRolloverVisit(recoveryVisit)) change {
                it.copy(
                    routePreference = RoutePreference.ONION,
                    setupNotice = context.getString(R.string.harw_onion_recovery_done, generation.toString()),
                )
            }
        }
    }

    fun importScannedProfile(scanned: ScannedProfile) {
        importProfileDocument(statusText(R.string.connection_status_label_scan_profile)) { scanned.documentJson }
    }

    fun showEnrollmentQr(onPreview: (Bitmap) -> Unit) = setup(statusText(R.string.connection_status_label_show_enrollment_qr)) {
        val native = loadCore()
        val image = withContext(Dispatchers.IO) {
            val enrollment = native.enrollment()
            check(enrollment.version == 1U) { statusText(R.string.connection_status_enrollment_version_unsupported) }
            pairingQrImage(enrollmentQrText(enrollment.label, enrollment.nodeId, enrollment.publicKeyHex))
        }
        onPreview(image)
    }

    private fun importProfileDocument(
        operation: String,
        allowOwnerStatusHub: Boolean = false,
        read: () -> String,
    ): Boolean {
        val current = state.value
        if (current.hasConnection || current.stopping || !current.canSetUp) return false
        setup(operation) {
            applyProfileDocument(withContext(Dispatchers.IO) { read() }, statusText(R.string.connection_status_profile_imported), allowOwnerStatusHub)
        }
        return true
    }

    private suspend fun applyProfileDocument(
        document: String,
        notice: String,
        allowOwnerStatusHub: Boolean = false,
    ) {
        val profile = withContext(Dispatchers.IO) { parseServerProfile(document) }
        // Neither the enrollment server's reply nor a pairing QR can
        // appoint a second trust anchor for this profile.
        require(allowOwnerStatusHub || profile.ownerStatusHub == null) {
            context.getString(R.string.chat_owner_status_import_required)
        }
        val catalog = state.value.profileCatalog
        val row = catalog.rows.firstOrNull { it.worker == null && it.document == document }
            ?: SavedSessionProfile(UUID.randomUUID().toString(), document)
        val next = catalog.remember(row).select(catalog.activeId, row)
        val switching = catalog.active != row
        val retarget = switching || HarwVpnService.needsChatRoute(state.value.profileVisit())
        val vpn = if (retarget) HarwVpnService.captureChatRoute(state.value.selectedProfileVisit(), profile) else null
        if (switching) fenceSessionProfile()
        val saved = persistProfileCatalog(catalog, next)
        publishChangedSource(saved, retarget, vpn)
        change { it.copy(setupNotice = notice) }
    }

    fun selectSessionProfile(review: SessionProfileReview, onSelected: (SessionProfileVisit) -> Unit): Boolean {
        val current = state.value
        if (localBackend || !current.canSetUp || current.stopping || current.profileCatalog != review.catalog) return false
        setup(statusText(R.string.connection_status_label_select_source), onSuccess = {
            state.value.profileVisit()?.let(onSelected)
        }) {
            val before = review.catalog
            val row = review.row
            val profile = withContext(Dispatchers.IO) { parseRememberedProfile(row) }
            check(profile == review.profile) { statusText(R.string.connection_status_profile_changed) }
            suspend fun verifyWorker() {
                val expected = review.fleet
                check(row.worker == expected?.binding) { statusText(R.string.connection_status_fleet_binding_changed) }
                if (expected != null) {
                    check(FleetRoleSession.reviewWorker(context, expected.proof.worker, profile) == expected) {
                        statusText(R.string.connection_status_fleet_adoption_changed)
                    }
                }
            }
            verifyWorker()
            val next = before.remember(row).select(before.activeId, row)
            val switching = before.active != row
            val retarget = switching || !state.value.profileReady || HarwVpnService.needsChatRoute(state.value.profileVisit())
            val vpn = if (retarget) HarwVpnService.captureChatRoute(state.value.selectedProfileVisit(), profile) else null
            if (switching) fenceSessionProfile()
            verifyWorker()
            val saved = persistProfileCatalog(before, next)
            var failure = saved.error
            if (failure == null) {
                try {
                    verifyWorker()
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    failure = error
                }
            }
            publishChangedSource(saved, retarget, vpn, workerReviewed = row.worker != null, error = failure)
            change { it.copy(setupNotice = statusText(R.string.connection_status_source_selected)) }
        }
        return true
    }

    fun forgetSessionProfile(expected: SessionProfileCatalog, row: SavedSessionProfile) {
        val current = state.value
        if (localBackend || !current.canSetUp || current.stopping || current.profileCatalog != expected) return
        setup(statusText(R.string.connection_status_label_forget_profile)) {
            val next = expected.forget(expected.activeId, row)
            val switching = expected.active == row
            val vpn = if (switching) HarwVpnService.captureChatRoute(state.value.selectedProfileVisit(), null) else null
            if (switching) fenceSessionProfile()
            val saved = persistProfileCatalog(expected, next)
            val retainedReview = saved.catalog.active == expected.active && state.value.workerProfileReviewed
            publishChangedSource(saved, switching, vpn, workerReviewed = retainedReview)
            change { it.copy(setupNotice = statusText(R.string.connection_status_profile_removed)) }
        }
    }

    private data class ProfileWrite(val catalog: SessionProfileCatalog, val profile: ServerProfile?, val error: Exception?)

    private suspend fun persistProfileCatalog(
        expected: SessionProfileCatalog,
        next: SessionProfileCatalog,
        beforeWrite: () -> Unit = {},
    ): ProfileWrite {
        return try {
            withContext(Dispatchers.IO) {
                storageLock.withLock {
                    check(!store.hasPendingReset()) { statusText(R.string.connection_status_setup_removal_pending) }
                    check(store.readSessionProfiles() == expected) { statusText(R.string.connection_status_profile_changed) }
                    beforeWrite()
                    // Fence writes waiting on this same lock before replacing the selector.
                    if (expected.active != next.active) personalUiaRecovery.next()
                    val failure = try {
                        if (expected != next) store.saveSessionProfiles(expected, next)
                        null
                    } catch (error: Exception) {
                        if (error is CancellationException) throw error
                        error
                    }
                    // A directory sync failure can leave either selector visible. Reconcile
                    // from the same authoritative file before publishing or attempting a dial.
                    val actual = store.readSessionProfiles()
                    check(actual == next || (failure != null && actual == expected)) {
                        statusText(R.string.connection_status_profile_unconfirmed)
                    }
                    ProfileWrite(actual, actual.active?.let(::parseRememberedProfile), failure)
                }
            }
        } catch (error: Exception) {
            if (error is CancellationException || error is StatusHubCheckpointPresent || error is StatusHubLinkChanged) throw error
            change { it.copy(cleanupError = statusText(R.string.connection_status_source_unverified)) }
            throw error
        }.also { saved ->
            if (saved.error != null) {
                change { it.copy(cleanupError = statusText(R.string.connection_status_source_not_durable)) }
            }
        }
    }

    private fun publishProfileCatalog(
        catalog: SessionProfileCatalog,
        profile: ServerProfile?,
        workerReviewed: Boolean = false,
        hasSavedSetup: Boolean = state.value.hasSavedSetup || catalog.rows.isNotEmpty(),
        resetVisit: Boolean = true,
    ) {
        change { it.withProfileCatalog(catalog, profile, workerReviewed, hasSavedSetup, resetVisit) }
    }

    private fun WorkspaceState.withProfileCatalog(
        catalog: SessionProfileCatalog,
        profile: ServerProfile?,
        workerReviewed: Boolean,
        hasSavedSetup: Boolean,
        resetVisit: Boolean,
    ): WorkspaceState {
        val replaced = profileCatalog.active != catalog.active || this.profile != profile
        val base = if (replaced && resetVisit) {
            clearSessions().copy(phase = ConnectionPhase.DISCONNECTED, detail = null, tor = null)
        } else this
        return base.copy(
            profile = profile,
            profileCatalog = catalog,
            workerProfileReviewed = workerReviewed,
            routePreference = if (catalog.active?.worker != null) RoutePreference.ONION else loadRoutePreference(profile),
            hasSavedSetup = hasSavedSetup,
        )
    }

    private fun publishChangedSource(
        saved: ProfileWrite,
        retarget: Boolean,
        vpn: HarwVpnService.ChatRouteChange?,
        workerReviewed: Boolean = false,
        error: Exception? = saved.error,
    ) {
        val current = state.value
        val next = current.withProfileCatalog(
            saved.catalog, saved.profile, workerReviewed,
            current.hasSavedSetup || saved.catalog.rows.isNotEmpty(), resetVisit = true,
        )
        val routeChanged = if (error == null && retarget) {
            if (vpn == null) HarwVpnService.ownsHub()
            else !vpn.commit(next.selectedProfileVisit(), next.profile)
        } else false
        val failure = error ?: if (routeChanged) IllegalStateException(
            statusText(R.string.connection_status_vpn_route_changed),
        ) else null
        change {
            next.copy(
                workerProfileReviewed = workerReviewed && failure == null,
                cleanupError = if (routeChanged && !next.workerProfile) failure?.message else next.cleanupError,
            )
        }
        failure?.let { throw it }
    }

    private suspend fun fenceSessionProfile() {
        if (state.value.hasConnection) {
            disconnect()
            state.first { !it.stopping }
        }
        clearSessionActions()
        stopRetainedCloudDial()
        unwatchNetwork()
        // Profile replacement retires the single active Cloud display cache, not the local store.
        if (!localBackend) withContext(Dispatchers.IO) { CloudDirectoryCache.clear(context) }
        listLoop?.cancelAndJoin()
        refreshJob?.cancelAndJoin()
        projectsJob?.cancelAndJoin()
        projectSessionsJob?.cancelAndJoin()
        commands.coroutineContext[Job]?.children?.toList()?.also { jobs ->
            jobs.forEach(Job::cancel)
            jobs.joinAll()
        }
        observers.clear()
        screens.clear()
        announceScreen()
        detaching.clear()
        projectCursor = null
        clearArchiveAccess()
        CloudFileHandoff.withdrawAll(context)
        // A callback that already captured the old core can only reach that
        // disconnected source. The Fleet role may still hold it during JNI
        // startup, so let its last reference close it after native cleanup.
        if (!localBackend) endpointAccess.standing.detach().join()
        // The on-device assistant's open visits also use the runtime of this core.
        if (!localBackend) HostTools.withdraw()
        // The transfers use the runtime of this core.
        if (!localBackend) cloudTransfers.release()
        val retired = coreLock.withLock { core.also { core = null } }
        withContext(Dispatchers.IO) { retired?.clearListener() }
        if (!localBackend) HostTools.changed()
    }

    private val adminPrefs by lazy { context.getSharedPreferences(AdminPrefsName, Context.MODE_PRIVATE) }

    /** Zuletzt benutzte Admin-Adresse (Vorschlag im Dialog), falls vorhanden. */
    fun lastAdminUrl(): String? = adminPrefs.getString(AdminPrefBase, null)

    /**
     * Selbstbedienungs-Einrichtung: holt ein Nonce vom Admin-Dienst, sendet die öffentlichen
     * Anmeldefelder samt Besitznachweis (Signatur über das Nonce) und öffnet danach die
     * Freigabeseite im Browser. Der private Schlüssel verlässt die App nie.
     */
    fun startAdminEnrollment(input: String, openBrowser: (android.net.Uri) -> Unit) = setup(statusText(R.string.connection_status_label_admin_setup)) {
        val base = normalizeAdminUrl(input)
            ?: error(statusText(R.string.connection_status_admin_address_invalid))
        val requestStartedAt = System.currentTimeMillis()
        val request = withContext(Dispatchers.IO) {
            val seed = storageLock.withLock {
                store.loadOrGenerateIdentity { generateIdentity(DeviceLabel).privateKey }
            }
            try {
                val nonce = adminJsonCall("$base/api/enroll/nonce", null).getString("nonce")
                val proof = signAdminEnrollment(seed, DeviceLabel, nonce)
                val body = org.json.JSONObject()
                    .put("nonce", nonce)
                    .put("node_id", proof.nodeId)
                    .put("public_key_hex", proof.publicKeyHex)
                    .put("label", proof.label)
                    .put("signature_hex", proof.signatureHex)
                    .toString()
                val reply = adminJsonCall("$base/api/enroll", body)
                val remaining = if (reply.has("expires_in")) reply.optLong("expires_in", -1L)
                    else AdminServerTtlSeconds // Legacy gateways may omit the receipt lifetime.
                check(remaining in 1..AdminServerTtlSeconds) {
                    statusText(R.string.connection_status_admin_request_expired)
                }
                AdminRequest(reply.getString("req"), reply.optString("fingerprint"), base, remaining)
            } finally {
                seed.fill(0)
            }
        }
        check(AdminRequestPattern.matches(request.id)) { statusText(R.string.connection_status_admin_request_id_invalid) }
        val sameRequest = adminPrefs.getString(AdminPrefReq, null) == request.id &&
            adminPrefs.getString(AdminPrefBase, null) == request.base
        val originalStartedAt = if (sameRequest) adminPrefs.getLong(AdminPrefAt, requestStartedAt)
            else requestStartedAt
        val deadline = adminCallbackDeadline(requestStartedAt, request.remainingSeconds)
        val originalDeadline = if (sameRequest) adminPrefs.getLong(
            AdminPrefDeadline, originalStartedAt + AdminRequestMaxAgeMs,
        ) else deadline
        adminPrefs.edit()
            .putString(AdminPrefReq, request.id)
            .putLong(AdminPrefAt, originalStartedAt)
            .putLong(AdminPrefDeadline, minOf(deadline, originalDeadline))
            .putString(AdminPrefBase, request.base)
            .apply()
        change {
            it.copy(setupNotice = statusText(R.string.connection_status_admin_request_sent, request.fingerprint))
        }
        withContext(Dispatchers.Main) { openBrowser(android.net.Uri.parse("${request.base}/enroll?req=${request.id}")) }
    }

    /**
     * Nimmt den Rückweg `harw://profile?req=<id>&data=<base64url>` an. Der Link ist unvertraute
     * Eingabe: er muss zur offenen Anfrage dieses Telefons und seiner ursprünglichen Frist passen;
     * das Profil läuft danach durch denselben Parser wie jeder Import.
     */
    fun installAdminProfile(req: String?, data: String?, onInstalled: () -> Unit) {
        val pending = adminPrefs.getString(AdminPrefReq, null)
        val started = adminPrefs.getLong(AdminPrefAt, 0L)
        val now = System.currentTimeMillis()
        val deadline = adminPrefs.getLong(AdminPrefDeadline, started + AdminRequestMaxAgeMs)
        val fresh = deadline >= now && now - started in 0..AdminRequestMaxAgeMs
        if (req == null || data == null || pending == null || req != pending || !fresh ||
            !AdminRequestPattern.matches(req) || data.length > 20_000
        ) {
            change { it.copy(setupError = statusText(R.string.connection_status_admin_link_rejected)) }
            return
        }
        val current = state.value
        if (current.hasConnection || current.stopping || !current.canSetUp) {
            change { it.copy(setupError = statusText(R.string.connection_status_disconnect_first)) }
            return
        }
        setup(statusText(R.string.connection_status_label_admin_profile)) {
            val document = withContext(Dispatchers.IO) {
                String(android.util.Base64.decode(data, android.util.Base64.URL_SAFE or android.util.Base64.NO_PADDING or android.util.Base64.NO_WRAP), Charsets.UTF_8)
            }
            applyProfileDocument(document, statusText(R.string.connection_status_admin_profile_installed))
            adminPrefs.edit().remove(AdminPrefReq).remove(AdminPrefAt).remove(AdminPrefDeadline).apply()
            onInstalled()
        }
    }

    fun selectRoute(expectedProfile: ServerProfile, preference: RoutePreference) {
        val current = state.value
        if (localBackend || current.workerProfile || !current.canSetUp || current.hasConnection || current.stopping ||
            current.profile != expectedProfile || current.routePreference == preference ||
            !routeChoiceEnabled(preference, expectedProfile)
        ) return

        setup(context.getString(R.string.harw_route_settings_title)) {
            if (preference != RoutePreference.ONION) {
                val native = loadCore(requireSavedIdentity = true)
                check(!withContext(Dispatchers.IO) { onionRollover.mount(native, expectedProfile) }) {
                    statusText(R.string.connection_status_managed_rollover)
                }
            }
            // Remove any retryable native intent carrying the previously consented
            // mode before recording the new one. A network callback may not revive it.
            stopRetainedCloudDial()
            val native = if (preference == RoutePreference.ONION) null else loadCore()
            withContext(Dispatchers.IO) {
                storageLock.withLock {
                    val saved = store.readSessionProfiles().active?.let(::parseRememberedProfile)
                    check(saved?.routePreferenceKey() == expectedProfile.routePreferenceKey()) {
                        context.getString(R.string.harw_route_profile_changed)
                    }
                    check(native == null || !onionRollover.mount(native, expectedProfile)) {
                        context.getString(R.string.harw_onion_role_requires_onion)
                    }
                    val key = expectedProfile.routePreferenceKey()
                    val previous = routePrefs.all[key] as? String
                    if (!routePrefs.edit().putString(key, preference.name).commit()) {
                        // SharedPreferences may update its process cache before disk commit fails.
                        routePrefs.edit().putString(key, previous).commit()
                        error(context.getString(R.string.harw_route_save_failed))
                    }
                }
            }
            change {
                if (it.profile != expectedProfile) it
                else it.copy(
                    phase = ConnectionPhase.DISCONNECTED,
                    detail = null,
                    activeRoute = null,
                    tor = null,
                    routePreference = preference,
                )
            }
        }
    }

    private val routePrefs by lazy { context.getSharedPreferences(RoutePrefsName, Context.MODE_PRIVATE) }

    private fun loadRoutePreference(profile: ServerProfile?): RoutePreference = try {
        storedProfileRoute(profile?.let { routePrefs.getString(it.routePreferenceKey(), null) })
    } catch (_: RuntimeException) {
        DefaultProfileRoutePreference
    }

    private suspend fun stopRetainedCloudDial() {
        ++lifecycle
        withContext(Dispatchers.IO) { core?.disconnect() }
        connectJob?.cancelAndJoin()
        networkJob?.cancelAndJoin()
        presenceJob?.cancelAndJoin()
        withContext(Dispatchers.IO) { core?.disconnect() }
    }

    fun reportCameraUnavailable() {
        change { it.copy(setupError = statusText(R.string.connection_status_camera_needed)) }
    }

    fun reportServiceError(error: Exception) {
        change { it.copy(setupError = labelledError(statusText(R.string.connection_status_label_start_connection), error)) }
    }

    internal fun requiresProtectedChat(profile: ServerProfile): Boolean =
        android.os.Build.VERSION.SDK_INT >= 29 &&
            (HarwVpnService.ownsHub() || VpnSettingsStore(context).requiresProtectedChat(profile.routePreferenceKey()))

    private fun chatRoute(source: WorkspaceState): RoutePreference? {
        val profile = source.profile ?: return null
        val protectedRoute = requiresProtectedChat(profile)
        return selectedChatRoute(
            profile, source.routePreference, source.workerProfile, protectedRoute,
            !protectedRoute || HarwVpnService.readyForChat(source.profileVisit()),
        )
    }

    fun connect(force: Boolean = false, expected: SessionProfileVisit? = null): Boolean {
        val start = state.value
        if (expected != null && start.profileVisit() != expected) return false
        val profile = start.profile ?: return false
        if (start.stopping || !start.canSetUp) return start.hasConnection
        if (!start.profileReady) {
            change { it.copy(setupError = statusText(R.string.connection_status_review_worker_first)) }
            return false
        }
        if (start.hasConnection && !force) return true
        val route = chatRoute(start)
        if (route == null) {
            val issue = if (requiresProtectedChat(profile)) R.string.chat_vpn_route_required
                else R.string.harw_route_unavailable
            change { it.copy(setupError = context.getString(issue)) }
            return false
        }
        val request = ++lifecycle
        change {
            it.copy(
                local = false,
                phase = ConnectionPhase.CONNECTING, detail = null, listError = null,
                setupError = null, setupNotice = null,
            )
        }
        connectJob = scope.launch {
            try {
                val native = loadCore(requireSavedIdentity = start.workerProfile)
                if (request != lifecycle) return@launch
                val routePoller = scope.launch {
                    while (isActive && request == lifecycle) {
                        delay(500)
                        val live = withContext(Dispatchers.IO) { native.status() }
                        if (request == lifecycle) change {
                            it.routeStatus(live.route, live.tor).copy(
                                attempt = live.attempt,
                                nextRetryAtMs = live.nextRetryAtMs,
                            )
                        }
                    }
                }
                val status = try {
                    withContext(Dispatchers.IO) {
                        val managed = storageLock.withLock {
                            check(request == lifecycle && store.readSessionProfiles().active == start.profileCatalog.active &&
                                store.readSessionProfiles().active?.let(::parseRememberedProfile) == profile) {
                                context.getString(R.string.harw_route_profile_changed)
                            }
                            onionRollover.mount(native, profile)
                        }
                        if (managed) withContext(Dispatchers.Main.immediate) {
                            if (request == lifecycle) change { it.copy(routePreference = RoutePreference.ONION) }
                        }
                        val admitted = withContext(Dispatchers.Main.immediate) {
                            check(request == lifecycle && state.value.profileVisit() == start.profileVisit() &&
                                state.value.profile == profile && chatRoute(start) == route) {
                                context.getString(R.string.harw_route_profile_changed)
                            }
                            if (managed) RoutePreference.ONION else route
                        }
                        native.setProfileRoutePreference(profile, admitted)
                        native.connect(profile)
                        native.status()
                    }
                } finally {
                    routePoller.cancel()
                }
                if (request != lifecycle) return@launch
                applyStatus(status)
                if (request == lifecycle) startPolling(native, request)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (request == lifecycle) {
                    closeGate()
                    if (error is MobileException.Revoked) {
                        invalidate()
                    } else {
                        change { it.connectionStatus(ConnectionPhase.FAILED, error.displayMessage(), false, null) }
                    }
                }
            }
        }
        return true
    }

    fun connectLocal(force: Boolean = false): Boolean {
        val start = state.value
        if (start.stopping || !start.canSetUp) return start.hasConnection
        if (start.hasConnection && !force) return true
        val request = ++lifecycle
        change {
            it.copy(
                local = true,
                phase = ConnectionPhase.CONNECTING, detail = null, listError = null,
                setupError = null, setupNotice = null,
            )
        }
        connectJob = scope.launch {
            try {
                val native = loadCore()
                if (request != lifecycle) return@launch
                val status = withContext(Dispatchers.IO) {
                    DeviceTools.register(context, native)
                    HostTools.register(context, native)
                    native.connectLocal(context.filesDir.path, AndroidPlatformKeystore(context))
                    native.status()
                }
                if (request != lifecycle) return@launch
                applyStatus(status)
                if (request == lifecycle) startPolling(native, request)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (request == lifecycle) {
                    closeGate()
                    change { it.connectionStatus(ConnectionPhase.FAILED, error.displayMessage(), false, null) }
                }
            }
        }
        return true
    }

    /** Creates an untitled chat. Only an explicit project selection is applied here. */
    fun startChat(
        projectKey: String?,
        model: String? = null,
        opened: (String, String?) -> Unit,
        notice: (String) -> Unit,
        uiaId: String? = null,
        memoryProfile: uniffi.harw_mobile_ffi.MobileLocalMemoryProfile =
            uniffi.harw_mobile_ffi.MobileLocalMemoryProfile.LOCAL_INDEPENDENT,
    ) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val visit = state.value.overviewVisit() ?: return
        val current = state.value
        if (!current.canCreate || current.creating) return
        change { it.copy(creating = true, listError = null) }
        commands.launch {
            try {
                val existing = projectKey?.takeIf { it.isNotEmpty() }
                var assigned: String? = null
                var note: String? = null
                var configured = true
                val session = withContext(Dispatchers.IO) {
                    val providers = if (current.local) uniffi.harw_mobile_ffi.ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)) else null
                    val uias = if (current.local) uniffi.harw_mobile_ffi.UiaStore(context.filesDir.path) else null
                    if (model != null) providers?.validateChatModel(model)
                    if (uiaId != null && uias?.listUias()?.none { it.id == uiaId } != false) {
                        error(statusText(R.string.connection_status_uia_profile_unavailable))
                    }
                    val supported = native.projectsSupported()
                    val created = if (existing != null && supported) {
                        assigned = existing
                        native.createInProjectOnLink(existing, null, visit.link)
                    } else {
                        native.createSessionOnLink(null, visit.link)
                    }
                    if (existing != null && !supported) note = statusText(R.string.connection_status_no_projects_support)
                    try {
                        if (model != null) {
                            if (providers != null) providers.setChatModel(created.sessionId, model)
                            else native.setSessionModelOnLink(created.sessionId, model, visit.link)
                        }
                        if (uias != null) {
                            if (memoryProfile != uniffi.harw_mobile_ffi.MobileLocalMemoryProfile.LOCAL_INDEPENDENT) {
                                uias.setSessionMemoryProfile(created.sessionId, memoryProfile)
                            }
                            val selected = uiaId ?: assigned?.let { uias.projectDefaultUia(it)?.id }
                            if (selected != null) uias.setSessionUia(created.sessionId, selected)
                        }
                    } catch (error: Exception) {
                        if (error is CancellationException) throw error
                        configured = false
                        note = statusText(R.string.connection_status_chat_config_failed, error.displayMessage())
                    }
                    created
                }
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    change { it.copy(sessions = listOf(session) + it.sessions.filterNot { s -> s.sessionId == session.sessionId }) }
                    // On failure keep the original unsent draft and its route. The new
                    // session may still inherit a different model or project UIA.
                    if (configured) opened(session.sessionId, assigned)
                    note?.let(notice)
                    refreshSessions()
                    refreshProjectsQuietly()
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation && state.value.overviewVisit() == visit) notice(labelledError(statusText(R.string.connection_status_label_new_chat), error))
            } finally {
                if (gate.generation == generation) change { it.copy(creating = false) }
            }
        }
    }

    /**
     * Legt ein Projekt mit [name] an (Wire: `session.create_in` mit dem Namen als Projektschluessel).
     * [result] bekommt `null` bei Erfolg, sonst eine Erklaerung.
     */
    fun createProject(name: String, result: (String?) -> Unit, opened: (String, String) -> Unit) {
        val slug = slugify(name)
        if (slug.isBlank()) {
            result(statusText(R.string.connection_status_name_required))
            return
        }
        val generation = gate.generation
        val native = core
        val current = state.value
        val visit = current.overviewVisit()
        if (generation == null || native == null || visit == null || !current.canCreate) {
            result(statusText(R.string.connection_status_create_not_allowed))
            return
        }
        if (!current.projectsSupported) {
            result(statusText(R.string.connection_status_no_projects_support))
            return
        }
        commands.launch {
            try {
                val session = withContext(Dispatchers.IO) { native.createInProjectOnLink(slug, null, visit.link) }
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    opened(session.sessionId, slug)
                    refreshProjectsQuietly()
                    result(null)
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                result(statusText(R.string.connection_status_project_create_failed, slug, error.displayMessage()))
            }
        }
    }

    fun stopFailedCloud(expected: WorkspaceState): Boolean {
        if (localBackend || state.value !== expected || !expected.canStopFailedCloud() || gate.generation != null) {
            return false
        }
        // A network restart can still be in IO after FAILED. Cancel its publication
        // before the first suspension and drain it between the two native closes.
        networkJob?.cancel()
        dodWake.disconnected()
        change { it.copy(stopping = true) }
        setup(context.getString(R.string.harw_route_stop_failed)) {
            try {
                stopRetainedCloudDial()
                commands.coroutineContext[Job]?.children?.toList()?.joinAll()
                val phase = withContext(Dispatchers.IO) { core?.status()?.phase ?: ConnectionPhase.DISCONNECTED }
                if (phase == ConnectionPhase.REVOKED) invalidate()
                else change { it.failedCloudStopped(phase) }
            } catch (_: MobileException.Revoked) {
                invalidate()
            } finally {
                change { it.copy(stopping = false) }
            }
        }
        return true
    }

    fun disconnect() {
        val withdrawal = if (localBackend) null else dodWake.disconnected()
        if (!state.value.hasConnection) return
        ++lifecycle
        closeGate()
        change { it.copy(stopping = true, canCreate = false) }
        scope.launch {
            // A missing relay or slow Onion circuit must not hold the user on
            // the old connection. The native close also cancels the wake visit.
            if (withdrawal != null) kotlinx.coroutines.withTimeoutOrNull(2_000L) { withdrawal.join() }
            val error = try {
                val native = core
                val revoked = withContext(Dispatchers.IO) {
                    native?.disconnect()
                    native?.status()?.phase == ConnectionPhase.REVOKED
                }
                if (revoked) {
                    invalidate()
                    return@launch
                }
                null
            } catch (error: Exception) {
                error.displayMessage()
            }
            connectJob?.join()
            presenceJob?.cancelAndJoin()
            listLoop?.cancelAndJoin()
            refreshJob?.cancelAndJoin()
            accountJob?.cancelAndJoin()
            commands.coroutineContext[Job]?.children?.toList()?.joinAll()
            // Connect may have reached native code immediately after the first disconnect.
            val native = core
            val (revoked, finalError) = withContext(Dispatchers.IO) {
                try {
                    native?.let { if (it.status().phase != ConnectionPhase.DISCONNECTED) it.disconnect() }
                    (native?.status()?.phase == ConnectionPhase.REVOKED) to null
                } catch (error: Exception) {
                    false to error.displayMessage()
                }
            }
            if (revoked) {
                invalidate()
                return@launch
            }
            change {
                it.copy(
                    phase = ConnectionPhase.DISCONNECTED,
                    detail = finalError ?: error,
                    stopping = false,
                    creating = false,
                )
            }
        }
    }

    fun forgetSetup() {
        if (state.value.canForget) beginForgetSetup()
    }

    fun retryCleanup() {
        val current = state.value
        if (current.cleanupError == null || current.forgetting || current.setupPending) return
        if (!current.forgetRequired) {
            loadSavedSetup()
            return
        }
        beginForgetSetup()
    }

    fun refreshChatgptAccount() {
        val current = state.value
        val profile = current.profile ?: return
        val generation = current.generation ?: return
        runChatgpt(ChatgptTarget(profile, generation), ChatgptOperation.Checking) { native, target ->
            val status = withContext(Dispatchers.IO) { native.chatgptProviderStatus(target.profile) }
            status.toAccountState(::chatgptText)
        }
    }

    fun startChatgptSignIn(target: ChatgptTarget) {
        if (!state.value.chatgpt.canStartSignIn()) return
        runChatgpt(target, ChatgptOperation.Browser) { native, captured ->
            val key = captured.profile.chatgptGatewayScope()
            val registration = withContext(Dispatchers.IO) {
                storageLock.withLock {
                    ensureChatgptTarget(captured)
                    store.chatgptGatewayRegistration(key, captured.profile.windowKey())
                }
            }
            var persisted = registration
            val tokens = signInWithChatgpt(
                hostId = registration.hostId,
                returningClient = registration.clientId,
                expectedSubject = registration.subject,
                openBrowser = { url ->
                    ensureChatgptTarget(captured)
                    try {
                        context.startActivity(
                            Intent(Intent.ACTION_VIEW, Uri.parse(url))
                                .addCategory(Intent.CATEGORY_BROWSABLE)
                                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                        )
                    } catch (_: android.content.ActivityNotFoundException) {
                        throw SiwcFailure(statusText(R.string.connection_status_chatgpt_no_browser))
                    }
                },
                onVerifying = {
                    ensureChatgptTarget(captured)
                    changeChatgpt { it.copy(operation = ChatgptOperation.Validating) }
                },
                beforeTokenExchange = { issuedClient ->
                    storageLock.withLock {
                        ensureChatgptTarget(captured)
                        val pending = siwcStep(R.string.l10n_connection_siwc_client_mismatch) {
                            persisted.beforeExchange(issuedClient)
                        }
                        siwcStep(R.string.l10n_connection_siwc_saved_changed) {
                            store.saveChatgptGatewayRegistration(key, persisted, pending)
                        }
                        persisted = pending
                    }
                    ensureChatgptTarget(captured)
                },
                failureText = ::chatgptText,
            )
            ensureChatgptTarget(captured)
            withContext(Dispatchers.IO) {
                storageLock.withLock {
                    ensureChatgptTarget(captured)
                    val confirmed = siwcStep(R.string.l10n_connection_siwc_registration_mismatch) {
                        persisted.afterVerification(tokens.clientId, tokens.identity.subject)
                    }
                    siwcStep(R.string.l10n_connection_siwc_saved_changed) {
                        store.saveChatgptGatewayRegistration(key, persisted, confirmed)
                    }
                }
            }
            ensureChatgptTarget(captured)
            changeChatgpt { it.copy(operation = ChatgptOperation.Linking) }
            val status = withContext(Dispatchers.IO) {
                ensureChatgptTarget(captured)
                native.linkChatgptProvider(
                    captured.profile,
                    ChatgptProviderCredential(
                        tokens.clientId, tokens.accessToken, tokens.refreshToken, tokens.idToken,
                        tokens.scope, tokens.expiresAt, tokens.earliestRefreshAt,
                        tokens.identity.subject, tokens.identity.email,
                    ),
                )
            }
            if (!status.linked) throw SiwcFailure(statusText(R.string.connection_status_chatgpt_not_accepted))
            ChatgptAccountState(linked = true, showPlanNotice = registration.subject == null)
        }
    }

    fun unlinkChatgptAccount(target: ChatgptTarget) {
        if (state.value.chatgpt.linked != true) return
        runChatgpt(target, ChatgptOperation.Unlinking) { native, captured ->
            val key = captured.profile.chatgptGatewayScope()
            val registration = withContext(Dispatchers.IO) {
                storageLock.withLock {
                    ensureChatgptTarget(captured)
                    store.chatgptGatewayRegistration(key, captured.profile.windowKey())
                }
            }
            var warning: String? = null
            val status = withContext(Dispatchers.IO) {
                ensureChatgptTarget(captured)
                try {
                    native.unlinkChatgptProvider(captured.profile)
                } catch (error: MobileException.Session) {
                    if (error.detail != ChatgptUnlinkWarning) throw error
                    warning = statusText(R.string.connection_status_chatgpt_unlink_warning)
                    native.chatgptProviderStatus(captured.profile)
                }
            }
            if (status.linked) throw SiwcFailure(statusText(R.string.connection_status_chatgpt_still_linked))
            withContext(Dispatchers.IO) {
                storageLock.withLock {
                    ensureChatgptTarget(captured)
                    siwcStep(R.string.l10n_connection_siwc_saved_changed) {
                        store.saveChatgptGatewayRegistration(key, registration, registration.afterUnlink())
                    }
                }
            }
            ChatgptAccountState(linked = false, error = warning)
        }
    }

    fun cancelChatgptBrowser() {
        if (state.value.chatgpt.operation !in setOf(ChatgptOperation.Browser, ChatgptOperation.Validating)) return
        accountJob?.cancel()
        changeChatgpt { it.copy(operation = null) }
    }

    fun dismissChatgptPlanNotice() = changeChatgpt { it.copy(showPlanNotice = false) }

    private fun runChatgpt(
        target: ChatgptTarget,
        operation: ChatgptOperation,
        perform: suspend (MobileCore, ChatgptTarget) -> ChatgptAccountState,
    ) {
        val native = core ?: return
        if (!isChatgptTarget(target) || accountJob?.isActive == true) return
        changeChatgpt { it.copy(operation = operation, error = null) }
        accountJob = scope.launch {
            try {
                val result = perform(native, target)
                if (isChatgptTarget(target)) changeChatgpt { result }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (isChatgptTarget(target)) {
                    val detail = chatgptFailureMessage(operation, error, ::chatgptText)
                    Log.w(LogTag, "ChatGPT ${operation.name} failed: ${error.javaClass.simpleName}")
                    changeChatgpt { it.copy(operation = null, error = detail) }
                }
            }
        }
    }

    private fun isChatgptTarget(target: ChatgptTarget): Boolean =
        state.value.online && gate.generation == target.generation &&
            state.value.profile?.windowKey() == target.profile.windowKey()

    private fun ensureChatgptTarget(target: ChatgptTarget) {
        if (!isChatgptTarget(target)) throw SiwcFailure(statusText(R.string.connection_status_chatgpt_selection_changed))
    }

    private fun changeChatgpt(transform: (ChatgptAccountState) -> ChatgptAccountState) {
        change { it.copy(chatgpt = transform(it.chatgpt)) }
    }

    fun retainSession(sessionId: String, epoch: Long) {
        observe(sessionId, epoch)
        if (state.value.sessionResetEpoch != epoch) return
        if (screensEpoch != epoch) {
            screens.clear()
            screensEpoch = epoch
        }
        screens[sessionId] = (screens.remove(sessionId) ?: 0) + 1
        announceScreen()
    }

    fun releaseSession(sessionId: String, epoch: Long) {
        if (screensEpoch == epoch) {
            val count = screens[sessionId] ?: 0
            if (count > 1) screens[sessionId] = count - 1 else screens.remove(sessionId)
        }
        announceScreen()
        unobserve(sessionId, epoch)
    }

    private fun observe(sessionId: String, epoch: Long) {
        if (state.value.sessionResetEpoch != epoch) return
        detachJobs.remove(sessionId)?.cancel()
        observers[sessionId] = (observers[sessionId] ?: 0) + 1
    }

    private fun unobserve(sessionId: String, epoch: Long) {
        if (state.value.sessionResetEpoch != epoch) return
        val count = observers[sessionId] ?: return
        if (count > 1) {
            observers[sessionId] = count - 1
            return
        }
        observers.remove(sessionId)
        detachJobs[sessionId] = scope.launch {
            // Configuration changes briefly dispose and rebuild the same Activity.
            delay(5_000)
            if (state.value.sessionResetEpoch != epoch) return@launch
            detachJobs.remove(sessionId)
            detachSession(sessionId)
            change { it.copy(windows = it.windows - sessionId) }
        }
    }

    private fun shownSession(): String? =
        if (foreground.isEmpty() || screensEpoch != state.value.sessionResetEpoch) null else screens.keys.lastOrNull()

    /** Only names the open chat to the diagnosis of the display. It must never disturb the chat. */
    private fun announceScreen() {
        val native = core ?: return
        val shown = shownSession()
        if (announcedCore?.get() === native && announcedChat == shown) return
        try {
            native.diagnosticsUiShown(shown)
            announcedCore = WeakReference(native)
            announcedChat = shown
        } catch (_: Exception) {
            announcedCore = null
        }
    }

    /** Without a diagnosis of the display there is no ticket, and so no frame to wait for. */
    private fun publishScreen(native: MobileCore, sessionId: String, snapshot: SessionSnapshot) {
        try {
            val ticket = native.diagnosticsUiPublished(sessionId, snapshot.runningTurnId, snapshot.head) ?: return
            frameTicket = native to ticket
            if (!framePending) confirmFrame()
        } catch (_: Exception) {
        }
    }

    /** One chain at a time. A ticket that arrives meanwhile gets its own frames afterwards. */
    private fun confirmFrame() {
        val (native, ticket) = frameTicket ?: return
        frameTicket = null
        val frames = Choreographer.getInstance()
        // The second frame starts only after the first one was drawn.
        frames.postFrameCallback {
            frames.postFrameCallback {
                framePending = false
                try {
                    if (core === native) native.diagnosticsUiRendered(ticket)
                } catch (_: Exception) {
                }
                confirmFrame()
            }
        }
        framePending = true
    }

    /** A connection can be created after its window started, so a resume counts as well. */
    private inner class ForegroundWindows : Application.ActivityLifecycleCallbacks {
        private fun change(activity: Activity, shown: Boolean) {
            if (activity !is MainActivity) return
            if (if (shown) foreground.add(activity) else foreground.remove(activity)) announceScreen()
        }

        override fun onActivityStarted(activity: Activity) = change(activity, true)
        override fun onActivityResumed(activity: Activity) {
            change(activity, true)
            if (!localBackend && activity is MainActivity) cloudTransfers.restore()
        }
        override fun onActivityStopped(activity: Activity) = change(activity, false)
        override fun onActivityDestroyed(activity: Activity) = change(activity, false)
        override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) = Unit
        override fun onActivityPaused(activity: Activity) = Unit
        override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) = Unit
    }

    /** Reattach the reader, not the turn. This never sends or interrupts a prompt. */
    fun reloadAnswer(sessionId: String) {
        val native = core ?: return
        gate.generation ?: return
        val request = lifecycle
        val previous = state.value.windows[sessionId] ?: return
        if (previous.snapshot == null || sessionId !in observers ||
            sessionId !in opened || !detaching.add(sessionId)
        ) return

        // The old read can return a snapshot but must not re-register this attachment.
        // A reload never races a pending first open for this session.
        attachmentReadEpochs.invalidate(sessionId)
        opened.remove(sessionId)
        readers.remove(sessionId)
        openedAt.remove(sessionId)
        change {
            it.copy(windows = it.windows + (sessionId to previous.copy(
                snapshot = previous.snapshot.copy(planUpdates = emptyList()),
                generation = null, error = null, answerReloadPending = true,
                preserveAnswerWhileReloading = true,
            )))
        }
        commands.launch {
            var failure: String? = null
            try {
                withContext(Dispatchers.IO) { native.detachSession(sessionId) }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                failure = error.displayMessage()
            } finally {
                detaching.remove(sessionId)
                if (request == lifecycle && sessionId in observers) {
                    change { current ->
                        val window = current.windows[sessionId] ?: return@change current
                        current.copy(windows = current.windows + (sessionId to window.copy(
                            answerReloadPending = false, error = failure,
                        )))
                    }
                    // The regular reader now opens this same session and replays
                    // its authoritative transcript and current running turn.
                    events.statusChanged()
                }
            }
        }
    }

    private fun detachSession(sessionId: String) {
        readers.remove(sessionId)
        openedAt.remove(sessionId)
        if (!opened.remove(sessionId) || !detaching.add(sessionId)) return
        val native = core
        val generation = gate.generation
        commands.launch {
            try {
                withContext(Dispatchers.IO) { native?.detachSession(sessionId) }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation != null && gate.generation == generation && sessionId in observers) {
                    windowError(sessionId, error.displayMessage())
                }
            } finally {
                detaching.remove(sessionId)
            }
        }
    }

    /** The system can end a reader in the background without a new connection. */
    fun recheckReaders() {
        readers.clear()
        events.statusChanged()
    }

    fun refreshSessions() {
        val generation = gate.generation ?: return
        val native = core ?: return
        if (refreshJob?.isActive == true) return
        val request = ++summaryRequests
        refreshJob = scope.launch {
            try {
                val sessions = withContext(Dispatchers.IO) { native.listSessions() }
                if (generation == gate.generation) {
                    change {
                        it.copy(
                            sessions = sessions, sessionsLoaded = true, sessionSummariesGeneration = generation,
                            sessionSummariesRequest = request, listError = null,
                        )
                    }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    val notice = context.harwDisplayContext().getString(sessionQueryNotice(state.value.activeRoute, error))
                    change { it.copy(listError = notice) }
                }
            }
        }
    }

    // ---- Verwalten (Welle 3, C7e) ----

    private fun newMsgId(): String = java.util.UUID.randomUUID().toString()

    private inline fun changeManage(crossinline transform: (ManageState) -> ManageState) {
        change { it.copy(manage = transform(it.manage)) }
    }

    fun refreshManageSupport() {
        val generation = gate.generation ?: return
        val native = core ?: return
        scope.launch {
            try {
                val support = withContext(Dispatchers.IO) { native.manageSupport() }
                if (generation == gate.generation) changeManage { it.copy(support = support) }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
            }
        }
    }

    fun refreshCommands(sessionId: String?) {
        val generation = gate.generation ?: return
        val native = core ?: return
        scope.launch {
            try {
                val list = withContext(Dispatchers.IO) { native.commands(sessionId) }
                if (generation == gate.generation) {
                    changeManage {
                        it.copy(commands = list.commands, commandsRev = list.rev, commandsLoaded = true, commandsError = null)
                    }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    changeManage { it.copy(commandsLoaded = true, commandsError = labelledError(statusText(R.string.connection_status_label_load_commands), error)) }
                }
            }
        }
    }

    /** Fetch this session's catalog without reading or replacing another screen's shared cache. */
    suspend fun composerCommandCatalog(sessionId: String, expectedGeneration: Long): List<ManageCommand> {
        val native = core ?: return emptyList()
        fun current() = gate.generation == expectedGeneration && core === native &&
            state.value.online && state.value.windows[sessionId]?.generation == expectedGeneration
        if (!current()) return emptyList()
        val list = withContext(Dispatchers.IO) {
            if (!native.manageSupport().manage) emptyList() else native.commands(sessionId).commands
        }
        return if (current()) list else emptyList()
    }

    /** Read only from this exact enrolled Cloud connection and current native link. */
    suspend fun readDod(expected: DodAlertScope, query: uniffi.harw_mobile_ffi.MobileDodQuery): DodReadResult {
        val native = core ?: return DodReadResult.Unavailable
        fun current() = core === native && dodAlertScope(state.value) == expected
        if (!current()) return DodReadResult.Unavailable
        val result = try {
            withContext(Dispatchers.IO) {
                if (!current()) DodReadResult.Unavailable
                else {
                    val started = android.os.SystemClock.elapsedRealtime()
                    DodReadResult.Ready(native.dodSnapshot(expected.link, query), started)
                }
            }
        } catch (_: MobileException.Denied) {
            if (current()) dodWake.refused()
            DodReadResult.Unsupported
        } catch (_: MobileException.Busy) {
            DodReadResult.Busy
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (error is MobileException.Denied) DodReadResult.Unsupported
            else DodReadResult.Unavailable
        }
        return if (current()) result else DodReadResult.Unavailable
    }

    /** Receipt recovery has a separate authenticated action visit. A failure
     * only leaves the saved answer unresolved, never disabling DoD reads. */
    suspend fun readDodReceipt(
        expected: DodAlertScope, actor: String, binding: Any,
        request: uniffi.harw_mobile_ffi.MobileDodAnswerRequest,
    ): DodAnswerResult {
        val native = core ?: return DodAnswerResult.Unavailable
        fun current() = core === native && dodAnswers.recipientCurrent(expected, actor, binding) &&
            dodAnswers.state.value.receiptRequest(actor, request.requestId) == request
        if (!current()) return DodAnswerResult.Unavailable
        val receipt = try {
            withContext(Dispatchers.IO) {
                if (!current()) return@withContext null
                native.dodAnswerReceipt(expected.link, actor, request)
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            return DodAnswerResult.Unavailable
        }
        if (!current()) return DodAnswerResult.Unavailable
        if (receipt == null) return DodAnswerResult.Unknown
        return if (receipt.request == request) DodAnswerResult.Accepted(receipt)
            else DodAnswerResult.Unavailable
    }

    /** Scoped exactly to the current authenticated device and connection.
     * A lost response is ambiguous; never silently resend a mutation.
     */
    private suspend fun answerDod(expectedScope: DodAlertScope, actorScope: String, binding: Any, request: uniffi.harw_mobile_ffi.MobileDodAnswerRequest): DodAnswerResult {
        val native = core ?: return DodAnswerResult.Unavailable
        fun current() = core === native && dodAnswers.recipientCurrent(expectedScope, actorScope, binding)
        if (!current()) return DodAnswerResult.Unavailable
        val result = try {
            withContext(Dispatchers.IO) {
                if (!current()) DodAnswerResult.Unavailable
                else {
                    val receipt = native.dodAnswer(expectedScope.link, actorScope, request)
                    if (receipt.request == request) DodAnswerResult.Accepted(receipt)
                    else DodAnswerResult.Unknown
                }
            }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            DodAnswerResult.Unknown
        }
        return if (current()) result else DodAnswerResult.Unknown
    }

    /** Fuehrt eine Zeile aus; `onDone(null)` bei Fehler oder wenn ein Step-up offen ist. */
    fun runCommand(
        sessionId: String?,
        line: String,
        publishCard: Boolean = true,
        onDone: (ManageRunResult?) -> Unit = {},
    ) {
        val generation = gate.generation ?: return
        val native = core ?: return
        if (state.value.manage.stepUp != null) {
            changeManage { it.copy(commandsError = statusText(R.string.connection_status_stepup_open)) }
            onDone(null)
            return
        }
        changeManage { it.copy(running = line, commandsError = null) }
        scope.launch {
            try {
                val result = withContext(Dispatchers.IO) { native.command(sessionId, line, newMsgId()) }
                if (generation == gate.generation) {
                    changeManage {
                        if (publishCard || result.stepup != null) applyManageResult(it, line, result, SystemClock.elapsedRealtime())
                        else it.copy(running = null, commandsError = null)
                    }
                    onDone(result)
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    changeManage {
                        it.copy(running = null, commandsError = if (publishCard) labelledError(line, error) else null)
                    }
                    onDone(null)
                }
            }
        }
    }

    fun clearCommandCard() {
        changeManage { it.copy(card = null) }
    }

    /** Setzt das Modell einer Cloud-Session (`session.set_model`, `<provider>/<modell>`); gilt ab der naechsten Nachricht. */
    fun setSessionModel(sessionId: String, model: String, onDone: (String?) -> Unit = {}) {
        val generation = gate.generation ?: return onDone(statusText(R.string.connection_status_not_connected))
        val native = core ?: return onDone(statusText(R.string.connection_status_not_connected))
        scope.launch {
            try {
                withContext(Dispatchers.IO) { native.setSessionModel(sessionId, model) }
                if (generation == gate.generation) {
                    refreshCatalog(sessionId)
                    onDone(null)
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) onDone(labelledError(statusText(R.string.connection_status_label_change_model), error))
            }
        }
    }

    private var catalogRequest = 0L

    fun refreshCatalog(sessionId: String?) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val source = cloudModelSource(state.value)
        val request = ++catalogRequest
        fun current() = generation == gate.generation && core === native && request == catalogRequest &&
            source == cloudModelSource(state.value)
        scope.launch {
            try {
                val (catalog, access) = withContext(Dispatchers.IO) {
                    val access = source?.let { native.uiaModelAccess(it.profile) }
                    native.catalog(sessionId) to access
                }
                if (current()) changeManage {
                    it.copy(
                        catalog = catalog, catalogSessionId = sessionId, catalogSource = source, catalogError = null,
                        uiaModelAccess = access, modelError = null,
                    )
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (current()) changeManage {
                    it.copy(catalogError = labelledError(statusText(R.string.connection_status_label_load_catalog), error), uiaModelAccess = null)
                }
            }
        }
    }

    /** Stage only the exact UIA model from this cloud catalog. The device prompt confirms it separately. */
    fun reviewUiaModel(source: CloudModelSource, catalog: CloudCatalog, provider: String, model: String) {
        val native = core ?: return
        val workspace = state.value
        val manage = workspace.manage
        if (!workspace.currentCloudCatalog(source, catalog) || gate.generation != source.generation ||
            manage.running != null || manage.stepUp != null
        ) return
        val access = manage.uiaModelAccess ?: return
        val line = uiaModelLine(catalog, provider, model) ?: return
        if (uiaModelWriteBlock(manage.support, true) != null) return
        val review = UiaModelReview(source, access, manage.catalogSessionId, line)
        changeManage { it.copy(running = line, card = null, modelError = null) }
        fun current() = core === native && gate.generation == source.generation &&
            cloudModelSource(state.value) == source && state.value.manage.running == line
        scope.launch {
            try {
                val result = withContext(Dispatchers.IO) { native.reviewUiaModel(access, provider, model, newMsgId()) }
                if (!current()) return@launch
                changeManage {
                    applyManageResult(it, line, result, SystemClock.elapsedRealtime())
                        .copy(uiaModelReview = review.takeIf { result.stepup != null })
                }
                if (result.reasonCode == "stale") refreshCatalog(review.sessionId)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (current()) changeManage {
                    it.copy(running = null, modelError = statusText(R.string.connection_status_uia_review_failed, error.displayMessage()))
                }
            }
        }
    }

    fun refreshKnownProviders() {
        val generation = gate.generation ?: return
        val native = core ?: return
        scope.launch {
            try {
                val known = withContext(Dispatchers.IO) { native.knownProviders(newMsgId()) }
                if (generation == gate.generation) changeManage { it.copy(known = known, knownError = null) }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    changeManage { it.copy(knownError = labelledError(statusText(R.string.connection_status_label_load_providers), error)) }
                }
            }
        }
    }

    fun refreshConfig() {
        val generation = gate.generation ?: return
        val native = core ?: return
        scope.launch {
            try {
                val entries = withContext(Dispatchers.IO) { native.configGet(null) }
                if (generation == gate.generation) changeManage { it.copy(config = entries, configError = null) }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    changeManage { it.copy(configError = labelledError(statusText(R.string.connection_status_label_load_settings), error)) }
                }
            }
        }
    }

    private fun manageWrite(label: String, call: (MobileCore) -> ManageRunResult) {
        val generation = gate.generation ?: return
        val native = core ?: return
        if (state.value.manage.stepUp != null) {
            changeManage { it.copy(configError = statusText(R.string.connection_status_stepup_open)) }
            return
        }
        changeManage { it.copy(running = label, configError = null) }
        scope.launch {
            try {
                val result = withContext(Dispatchers.IO) { call(native) }
                if (generation == gate.generation) {
                    changeManage { applyManageResult(it, label, result, SystemClock.elapsedRealtime()) }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    changeManage { it.copy(running = null, configError = labelledError(label, error)) }
                }
            }
        }
    }

    fun setConfig(key: String, value: String) {
        val id = newMsgId()
        manageWrite("config.set") { it.configSet(key, value, id) }
    }

    fun resetConfig(key: String) {
        val id = newMsgId()
        manageWrite("config.reset") { it.configReset(key, id) }
    }

    /** Legt einen Provider an: optional `secretPut`, dann die Zeile. Der Wert wird nur durchgereicht. */
    fun addProvider(request: ProviderAddRequest, secret: String?, onDone: (String?) -> Unit) {
        val generation = gate.generation ?: return
        val native = core ?: return
        if (state.value.manage.stepUp != null) {
            onDone(statusText(R.string.connection_status_stepup_open))
            return
        }
        changeManage { it.copy(running = "provider.add", commandsError = null) }
        scope.launch {
            try {
                val id = newMsgId()
                val (line, result) = withContext(Dispatchers.IO) {
                    val handle = if (secret != null) {
                        native.secretPut(request.keyName, request.name, secret).handle
                    } else {
                        null
                    }
                    val built = providerAddLine(request, handle)
                        ?: throw IllegalArgumentException(statusText(R.string.connection_status_provider_input_invalid))
                    built to native.command(null, built, id)
                }
                if (generation == gate.generation) {
                    changeManage { applyManageResult(it, line, result, SystemClock.elapsedRealtime()) }
                    onDone(null)
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    changeManage { it.copy(running = null) }
                    onDone(error.displayMessage())
                }
            }
        }
    }

    fun confirmStepUp(stepUp: ManageStepUp) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val manage = state.value.manage
        if (!manage.canConfirm(stepUp, SystemClock.elapsedRealtime())) return
        val review = manage.uiaModelReview
        if (review != null && review.source != cloudModelSource(state.value)) return
        fun current() = generation == gate.generation && core === native && state.value.manage.stepUp === stepUp &&
            (review == null || review.source == cloudModelSource(state.value))
        changeManage { it.copy(running = STEPUP_CONFIRM_RUNNING, stepUpError = null, uiaModelUnconfirmed = false) }
        scope.launch {
            try {
                val result = withContext(Dispatchers.IO) {
                    if (review != null) native.confirmUiaModel(review.access, stepUp)
                    else native.stepupConfirm(stepUp)
                }
                if (!current()) return@launch
                val saved = review != null && uiaModelSaved(result)
                changeManage {
                    val done = it.copy(
                        stepUp = null, running = null, stepUpError = null, uiaModelUnconfirmed = false, uiaModelReview = null,
                        card = ManageCard(review?.line ?: stepUp.action, result),
                    )
                    if (saved) done.copy(catalog = null, uiaModelAccess = null) else done
                }
                val action = stepUp.action
                if (review != null && (saved || result.reasonCode == "stale")) refreshCatalog(review.sessionId)
                if (review == null && (action.startsWith("models.") || action.startsWith("provider."))) refreshCatalog(null)
                if (action.startsWith("config.") || action.startsWith("mode.")) refreshConfig()
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (current()) changeManage {
                    val unconfirmed = review != null && (error is MobileException.Transport ||
                        error is MobileException.Disconnected || error is MobileException.Ambiguous)
                    val message = when {
                        review == null -> error.displayMessage()
                        unconfirmed -> statusText(R.string.connection_status_uia_model_unconfirmed)
                        else -> statusText(R.string.connection_status_uia_model_not_confirmed, error.displayMessage())
                    }
                    it.copy(
                        stepUp = null, running = null, uiaModelReview = null,
                        stepUpError = message, uiaModelUnconfirmed = unconfirmed,
                    )
                }
            }
        }
    }

    fun cancelStepUp(stepUp: ManageStepUp, reason: String? = null) {
        val manage = state.value.manage
        if (manage.stepUp !== stepUp || manage.running == STEPUP_CONFIRM_RUNNING) return
        val review = manage.uiaModelReview
        val generation = gate.generation
        val native = core
        val shown = when (reason) {
            null -> null
            "expired" -> statusText(R.string.connection_status_stepup_expired)
            else -> reason
        }
        changeManage {
            val running = if (review != null && generation != null && native != null) UIA_CANCEL_RUNNING else it.running
            it.copy(
                stepUp = null, uiaModelReview = null, stepUpError = shown, uiaModelUnconfirmed = false, running = running,
            )
        }
        if (generation == null || native == null) return
        scope.launch {
            try {
                withContext(Dispatchers.IO) {
                    if (review != null) native.cancelUiaModel(review.access, stepUp)
                    else native.stepupCancel(stepUp.stepupId)
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (reason == null && generation == gate.generation && state.value.manage.stepUp == null) {
                    changeManage { it.copy(stepUpError = error.displayMessage(), uiaModelUnconfirmed = false) }
                }
            } finally {
                if (review != null && generation == gate.generation && state.value.manage.running == UIA_CANCEL_RUNNING) {
                    changeManage { it.copy(running = null) }
                }
            }
        }
    }

    fun noteStepUpError(stepUp: ManageStepUp, text: String) {
        changeManage {
            if (it.stepUp === stepUp) it.copy(stepUpError = text, uiaModelUnconfirmed = false) else it
        }
    }

    fun clearStepUpError() {
        changeManage { it.copy(stepUpError = null, uiaModelUnconfirmed = false) }
    }

    // ---- Projekte und Seiten (Paket A5) ----

    fun refreshProjects() {
        val generation = gate.generation ?: return
        val native = core ?: return
        if (projectsJob?.isActive == true) return
        projectsJob = scope.launch {
            val snapshotTicket = if (localBackend) null else CloudDirectoryCache.ticket()
            try {
                val (supported, page, canAssignExisting) = withContext(Dispatchers.IO) {
                    Triple(
                        native.projectsSupported(),
                        native.listProjects(null, null, null),
                        native.existingProjectAssignmentSupported(),
                    )
                }
                val (observed, retention) = if (localBackend) null to 0 else withContext(Dispatchers.IO) {
                    CloudDirectoryCache.stamp(context) to CloudDirectoryCache.retention(context)
                }
                if (generation == gate.generation) {
                    change {
                        it.copy(
                            projectsSupported = supported,
                            projects = page.projects,
                            projectsLoaded = true,
                            projectSummariesGeneration = generation,
                            projectSummariesObserved = observed,
                            projectSummariesCacheTicket = snapshotTicket,
                            projectSummariesRetention = retention,
                            projectSummariesComplete = page.nextCursor == null && !page.legacy,
                            existingProjectAssignment = canAssignExisting,
                            projectsError = null,
                            projectsLegacy = page.legacy,
                            projectsShare = page.share,
                            projectView = it.projectView?.let { v ->
                                v.copy(
                                    project = page.projects.firstOrNull { p -> p.projectKey == v.projectKey } ?: v.project,
                                    projects = page.projects,
                                    share = page.share,
                                )
                            },
                        )
                    }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    val notice = statusText(
                        onionListNotice(state.value.activeRoute, error) ?: R.string.unified_home_project_error,
                    )
                    change { it.copy(projectsError = notice) }
                }
            }
        }
    }

    /** Opens the session list of one project (`""` = "Ohne Projekt"). */
    fun openProject(projectKey: String) {
        if (state.value.projectView?.projectKey == projectKey) {
            refreshProjectSessions()
            return
        }
        projectSessionsJob?.cancel()
        projectCursor = null
        val project = state.value.projects.firstOrNull { it.projectKey == projectKey }
        change {
            it.copy(
                projectView = ProjectSessionsState(
                    project = project,
                    legacy = it.projectsLegacy,
                    share = it.projectsShare,
                    projects = it.projects,
                    loading = true,
                    projectKey = projectKey,
                ),
            )
        }
        loadProjectSessions(replace = true)
    }

    fun closeProject() {
        projectSessionsJob?.cancel()
        projectCursor = null
        change { it.copy(projectView = null) }
        refreshProjects()
    }

    fun setProjectQuery(query: String) {
        if (state.value.projectView == null) return
        projectCursor = null
        change { it.copy(projectView = it.projectView?.copy(query = query, loading = true)) }
        loadProjectSessions(replace = true)
    }

    fun refreshProjectSessions() {
        if (state.value.projectView == null) return
        projectCursor = null
        loadProjectSessions(replace = true)
    }

    fun loadMoreProjectSessions() {
        val view = state.value.projectView ?: return
        if (view.loading || !view.hasMore || projectCursor == null) return
        change { it.copy(projectView = it.projectView?.copy(loading = true)) }
        loadProjectSessions(replace = false)
    }

    private fun loadProjectSessions(replace: Boolean) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val view = state.value.projectView ?: return
        val key = view.projectKey
        val query = view.query.takeUnless { it.isBlank() }
        val cursor = if (replace) null else projectCursor
        projectSessionsJob?.cancel()
        projectSessionsJob = scope.launch {
            try {
                val page = withContext(Dispatchers.IO) {
                    native.listSessionsPage(key, query, false, cursor, ProjectPageSize).filterDreamVisibility()
                }
                if (generation == gate.generation && state.value.projectView != null) {
                    projectCursor = page.nextCursor
                    change {
                        it.copy(
                            projectView = it.projectView?.copy(
                                rows = mergeSessionRows(it.projectView.rows, page.sessions, replace),
                                hasMore = page.nextCursor != null,
                                loading = false,
                                error = null,
                                legacy = page.legacy,
                            ),
                        )
                    }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation) {
                    val message = onionListNotice(state.value.activeRoute, error)?.let { statusText(it) }
                        ?: error.displayMessage()
                    change {
                        it.copy(projectView = it.projectView?.copy(loading = false, error = message))
                    }
                }
            }
        }
    }

    /** Creates a session in the open project and selects it. */
    fun createInProject(select: (String) -> Unit) {
        val key = state.value.projectView?.projectKey ?: return
        createInProject(key, select)
    }

    /**
     * Creates a session in [projectKey] (`""` = "Ohne Projekt") and selects it.
     * Falls back to a plain session when the gateway has no project support.
     */
    fun createInProject(projectKey: String, select: (String) -> Unit) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val visit = state.value.overviewVisit() ?: return
        if (!state.value.canCreate || state.value.creating) return
        if (!state.value.projectsSupported) {
            createSession(null, select)
            return
        }
        change { it.copy(creating = true) }
        commands.launch {
            try {
                val session = withContext(Dispatchers.IO) { native.createInProjectOnLink(projectKey, null, visit.link) }
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    select(session.sessionId)
                    if (state.value.projectView?.projectKey == projectKey) refreshProjectSessions()
                    refreshProjectsQuietly()
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    val message = labelledError(statusText(R.string.connection_status_label_new_session), error)
                    if (state.value.projectView?.projectKey == projectKey) {
                        projectViewError(message)
                    } else {
                        change { it.copy(projectsError = message) }
                    }
                }
            } finally {
                if (gate.generation == generation) change { it.copy(creating = false) }
            }
        }
    }

    /** Takes over a profile session so it can be continued from the phone. */
    fun adoptSession(sessionId: String, done: (Boolean) -> Unit = {}) {
        projectMutation(statusText(R.string.connection_status_label_adopt_session), done) { native, link ->
            native.adoptSessionOnLink(sessionId, link)
            ProjectChange.None
        }
    }

    fun renameSession(sessionId: String, title: String) {
        projectMutation(statusText(R.string.connection_status_label_rename)) { native, link ->
            ProjectChange.Replace(native.renameSessionOnLink(sessionId, title, link))
        }
    }

    /** The waiting messages of an archived session. A failure must not hide the successful archive. */
    private suspend fun forgetFollowUps(key: FollowUpKey?) {
        if (key == null) return
        try {
            withContext(Dispatchers.Main.immediate) { followUps.forget(key) }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
        }
    }

    fun archiveSession(sessionId: String) {
        val followUpKey = FollowUpKey.of(ChatFileSlot(ChatFileOwner.of(state.value), sessionId))
        projectMutation(statusText(R.string.connection_status_label_archive)) { native, link ->
            native.archiveSessionOnLink(sessionId, true, link)
            forgetFollowUps(followUpKey)
            ProjectChange.Remove(sessionId)
        }
    }

    fun assignProject(sessionId: String, projectKey: String) {
        projectMutation(statusText(R.string.connection_status_label_assign_project)) { native, link ->
            native.setProjectOnLink(sessionId, projectKey, link)
            ProjectChange.Remove(sessionId)
        }
    }

    private fun cloudAssistantSelected(profile: ServerProfile, generation: Long): Boolean {
        val current = state.value
        return !localBackend && current.online && !current.stopping &&
            current.profile == profile && current.generation == generation && gate.generation == generation
    }

    fun personalUiaSourceCurrent(expected: PersonalUiaSource): Boolean =
        !localBackend && gate.generation == expected.generation && personalUiaSource(state.value) == expected

    suspend fun rememberPersonalUiaVisit(expected: PersonalUiaSource, access: PersonalUiaAccess): Boolean {
        if (!personalUiaSourceCurrent(expected)) return false
        val scope = state.value.personalUiaReceiptScope() ?: return false
        val reference = access.reference() ?: return false
        val name = access.presentation()?.displayName ?: return false
        val instance = access.conversationOwner()
        val selections = personalUiaSelections.value
        val previous = selections.entries.firstOrNull { it.reference.sameInstance(reference) }
        if (previous == null && selections.entries.size >= MaxPersonalUiaSelections) return false
        val exact = previous?.takeIf { it.reference.sameReference(reference) }
        val receipts = personalUiaReceipts.value
        val restored = access.recoveredReceipt?.takeIf { it.isRecoverable() }
        if (receipts.keys.any { pending ->
                !personalUiaSelectionKeepsReceipt(pending, previous?.slot, exact != null, restored != null)
            } || access.recoveryTicket?.let { it != personalUiaRecovery.current() } == true
        ) {
            restored?.purge()
            return false
        }
        val sameConfiguration = previous?.takeIf { it.reference.sameConfiguration(reference) }
        val entry = PersonalUiaEntry(
            scope, reference, exact?.slot ?: Any(), expected, name,
            access.recoveredCycle?.reference ?: sameConfiguration?.activity, exact?.completedReceipt,
            access.recoveredCycle?.document ?: sameConfiguration?.cycleDocument,
        )
        val entries = if (previous == null) selections.entries + entry else selections.entries.map {
            if (it === previous) entry else it
        }
        val existing = exact?.slot?.let(receipts::get)
        val durable = personalUiaRecovery.next()
        val written = savePersonalUiaRecovery(
            expected, entry, existing?.handle ?: restored, durable,
            protectUnopened = selections.entries.isEmpty() && access.recoveryTicket == null,
        )
        if (written == PersonalUiaRecoveryWrite.Unchanged || durable != personalUiaRecovery.current() ||
            !personalUiaSourceCurrent(expected) || personalUiaReceipts.value !== receipts
        ) {
            restored?.purge()
            return false
        }
        // A newer configuration or coordinator epoch requires a fresh slot. Bind only
        // this verified visit after the receipt and recovery checks have succeeded.
        val reopened = access.reopenedSlot
        if (reopened != null && (personalUiaSelections.value !== selections || !reopened.bind(previous?.slot, entry.slot))) {
            restored?.purge()
            return false
        }
        if (previous != null && exact == null) {
            personalUiaExpiry.remove(previous.slot)?.cancel()
            receipts[previous.slot]?.let { forgetPersonalUiaReceipt(it, persistSelection = false) }
            previous.completedReceipt?.handle?.purge()
        }
        if (selections.selectedSlot !== entry.slot) personalUiaAlerts.stop()
        if (previous != null && exact == null) personalUiaInstances.remove(previous.slot)
        if (instance != null) {
            personalUiaInstances[entry.slot] = instance
            personalUiaAlertReferences.remove(instance)
        }
        val target = personalUiaAlertTarget
        personalUiaAlertTarget = null
        if (target?.notices == true && target.instanceId == instance) personalUiaNoticeOpening.request(entry.slot)
        mutablePersonalUiaSelections.value = PersonalUiaSelections(entries, entry.slot)
        if (restored != null && existing == null) {
            val receipt = PersonalUiaReceiptEntry(scope, entry.slot, restored)
            mutablePersonalUiaReceipts.value = personalUiaReceipts.value + (entry.slot to receipt)
        } else {
            restored?.purge()
        }
        return true
    }

    suspend fun personalUiaRecoveryAvailable(): Boolean = personalUiaRecovery.available()

    /** Local check of a saved copy. Opens no visit and loads no core. Null means delete it. */
    suspend fun openPersonalUiaTranscript(
        expected: PersonalUiaReceiptScope, instanceId: String, document: ByteArray,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaTranscript? {
        val native = checkNotNull(core)
        fun current() = !localBackend && core === native && state.value.personalUiaReceiptScope() == expected
        check(current())
        val selections = personalUiaSelections.value.entries.map { it.reference }
        return withContext(Dispatchers.IO) {
            native.openPersonalUiaTranscript(expected.profile, instanceId, selections, document)
        }.also { check(current()) }
    }

    suspend fun canSelectPersonalUia(expected: PersonalUiaSource): Boolean {
        val native = core ?: return false
        val ticket = personalUiaRecovery.current()
        fun current() = core === native && personalUiaSourceCurrent(expected) &&
            ticket == personalUiaRecovery.current() && personalUiaReceipts.value.isEmpty()
        if (!current()) return false
        if (personalUiaSelections.value.entries.isNotEmpty()) return true
        val owner = state.value.personalUiaReceiptScope()?.recoveryOwner() ?: return false
        val allowed = personalUiaRecovery.canReplaceUnopened(owner, ticket) { document ->
            native.personalUiaRecoveryIsSelectionOnly(expected.profile, document)
        }
        return allowed && current()
    }

    suspend fun discardUnopenedPersonalUiaRecovery(expected: PersonalUiaSource): Boolean {
        if (!personalUiaSourceCurrent(expected) || personalUiaSelections.value.entries.isNotEmpty()) return false
        val ticket = personalUiaRecovery.next()
        return personalUiaRecovery.clear(ticket) && ticket == personalUiaRecovery.current()
    }

    suspend fun restorePersonalUiaVisit(
        expected: PersonalUiaSource,
        reauthorizeSelectionOnly: Boolean = false,
    ): PersonalUiaAccess? {
        val native = core ?: return null
        val owner = state.value.personalUiaReceiptScope()?.recoveryOwner() ?: return null
        val ticket = personalUiaRecovery.current()
        fun current() = core === native && ticket == personalUiaRecovery.current() &&
            personalUiaSourceCurrent(expected) && personalUiaSelections.value.entries.isEmpty()
        if (!current()) return null
        val saved = personalUiaRecovery.read(owner, ticket) ?: return null
        try {
            if (!current()) return null
            val restored = if (reauthorizeSelectionOnly) {
                native.reauthorizePersonalUiaRecovery(expected.profile, saved.native)
            } else {
                native.restorePersonalUiaRecovery(expected.profile, saved.native)
            }
            var accepted = false
            try {
                if (!current()) return null
                val cycle = saved.cycle?.let {
                    PersonalUiaSavedCycle(restored.visit.restoreCycleActivity(it), it.copyOf())
                }
                if (!current()) return null
                return PersonalUiaAccess(
                    restored.visit, { core === native && personalUiaSourceCurrent(expected) },
                    restored.pending, ticket, recoveredCycle = cycle,
                ).also { accepted = true }
            } finally {
                if (!accepted) {
                    restored.pending?.purge()
                    restored.visit.retire()
                }
            }
        } finally {
            saved.clear()
        }
    }

    private suspend fun savePersonalUiaRecovery(
        expected: PersonalUiaSource,
        entry: PersonalUiaEntry,
        pending: MobilePersonalUiaReceipt?,
        ticket: Long,
        protectUnopened: Boolean = false,
        preserveOnFailure: Boolean = pending != null,
    ): PersonalUiaRecoveryWrite {
        if (!personalUiaSourceCurrent(expected) || state.value.personalUiaReceiptScope() != entry.scope) {
            return PersonalUiaRecoveryWrite.Unchanged
        }
        val native = core
        val document = try {
            native?.encodePersonalUiaRecovery(expected.profile, entry.reference, pending)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        if ((pending != null || entry.cycleDocument != null) && document == null) return PersonalUiaRecoveryWrite.Unchanged
        return personalUiaRecovery.replace(
            entry.scope.recoveryOwner(), document, ticket, protectUnopened, preserveOnFailure, cycle = entry.cycleDocument,
        ) { previous -> native?.personalUiaRecoveryIsSelectionOnly(expected.profile, previous) == true }
    }

    suspend fun persistPendingPersonalUiaReceipt(expected: PersonalUiaSource, receipt: PersonalUiaReceiptEntry): Boolean {
        val selected = personalUiaSelections.value.selected ?: return false
        if (!personalUiaReceiptCurrent(expected, receipt)) return false
        val ticket = personalUiaRecovery.next()
        // An interrupted submit must be recoverable after process death. A volatile
        // selection may be browsed, but cannot authorize a dispatch.
        val recorded = savePersonalUiaRecovery(expected, selected, receipt.handle, ticket, preserveOnFailure = true)
        return recorded == PersonalUiaRecoveryWrite.Recorded && ticket == personalUiaRecovery.current() &&
            personalUiaReceiptCurrent(expected, receipt)
    }

    private fun clearPersonalUiaRecovery() {
        val ticket = personalUiaRecovery.next()
        scope.launch { personalUiaRecovery.clear(ticket) }
    }

    private fun persistPersonalUiaSelectionOnly(entry: PersonalUiaEntry) {
        val expected = personalUiaSource(state.value)
        if (expected == null) {
            // A send may be cancelled during disconnect. Keep its sealed cycle
            // until the same selection can be verified again.
            if (entry.cycleDocument == null) clearPersonalUiaRecovery()
            return
        }
        val ticket = personalUiaRecovery.next()
        scope.launch { savePersonalUiaRecovery(expected, entry, null, ticket) }
    }

    suspend fun removePersonalUiaSelection(entry: PersonalUiaEntry): Boolean {
        val current = personalUiaSelections.value
        if (current.entries.none { it.slot === entry.slot } || entry.slot in personalUiaReceipts.value) return false
        if (current.selectedSlot === entry.slot) {
            val ticket = personalUiaRecovery.next()
            if (!personalUiaRecovery.clear(ticket) || ticket != personalUiaRecovery.current()) return false
        }
        val latest = personalUiaSelections.value
        if (latest.entries.none { it.slot === entry.slot }) return false
        personalUiaReceipts.value[entry.slot]?.let { forgetPersonalUiaReceipt(it, persistSelection = false) }
        latest.entries.firstOrNull { it.slot === entry.slot }?.completedReceipt?.handle?.purge()
        if (latest.selectedSlot === entry.slot) personalUiaAlerts.stop()
        personalUiaInstances.remove(entry.slot)
        personalUiaExpiry.remove(entry.slot)?.cancel()
        mutablePersonalUiaSelections.value = PersonalUiaSelections(
            latest.entries.filterNot { it.slot === entry.slot }, latest.selectedSlot.takeUnless { it === entry.slot },
        )
        return true
    }

    suspend fun discardPersonalUiaReceipt(entry: PersonalUiaReceiptEntry): Boolean {
        val selected = personalUiaSelections.value.selected ?: return false
        val keepCycle = selected.cycleDocument != null
        val source = personalUiaSource(state.value)
        fun current() = selected.slot === entry.selection && personalUiaSelections.value.selectedSlot === entry.selection &&
            personalUiaReceipts.value[entry.selection] === entry &&
            (!keepCycle || source != null && personalUiaSelections.value.selected === selected &&
                personalUiaReceiptCurrent(source, entry))
        if (!current()) return false
        val committed = personalUiaRecovery.discardReceipt(keepCycle) { ticket ->
            savePersonalUiaRecovery(checkNotNull(source), selected, null, ticket, preserveOnFailure = true)
        }
        if (!committed || !current()) return false
        forgetPersonalUiaReceipt(entry, persistSelection = !keepCycle)
        return true
    }

    /** The coordinator's check time bounds every foreground projection of
     * this slot across windows. A timer can only retire content. */
    fun observePersonalUiaGrant(slot: Any, started: Long, validFor: ULong) {
        if (personalUiaSelections.value.selectedSlot !== slot) return
        personalUiaExpiry.remove(slot)?.cancel()
        val expiry = scope.launch(start = kotlinx.coroutines.CoroutineStart.LAZY) {
            delay(remainingPersonalUiaGrant(started, validFor, SystemClock.elapsedRealtime()))
            personalUiaExpiry.remove(slot)
            retirePersonalUiaProjection(slot)
        }
        personalUiaExpiry[slot] = expiry
        expiry.start()
    }

    fun retirePersonalUiaProjection(slot: Any) {
        personalUiaExpiry.remove(slot)?.cancel()
        personalUiaAlerts.enabled.value?.takeIf { it.slot === slot }?.let { personalUiaAlerts.stop(it) }
        val current = personalUiaSelections.value
        if (current.entries.none { it.slot === slot }) return
        mutablePersonalUiaSelections.value = current.copy(entries = current.entries.map {
            if (it.slot === slot) it.withoutPresentation() else it
        })
    }

    fun clearPersonalUiaNames() {
        personalUiaExpiry.values.forEach { it.cancel() }
        personalUiaExpiry.clear()
        val current = personalUiaSelections.value
        mutablePersonalUiaSelections.value = current.copy(entries = current.entries.map { it.withoutPresentation() })
    }

    fun personalUiaActivityCurrent(expected: PersonalUiaSource, entry: PersonalUiaEntry): Boolean =
        personalUiaSourceCurrent(expected) && state.value.personalUiaReceiptScope() == entry.scope &&
            personalUiaSelections.value.selectedSlot === entry.slot

    fun personalUiaActivityReferenceCurrent(expected: PersonalUiaSource, entry: PersonalUiaEntry): Boolean =
        personalUiaActivityCurrent(expected, entry) &&
            entry.activityAnchor(expected).matches(personalUiaSelections.value.selected?.activityAnchor(expected))

    /** Commit the read selector before the first and only admission attempt. */
    suspend fun savePersonalUiaCycle(
        expected: PersonalUiaSource,
        entry: PersonalUiaEntry,
        activity: MobilePersonalUiaActivityReference,
        document: ByteArray,
    ): Boolean {
        fun current() = personalUiaSelections.value.selected === entry && personalUiaReceipts.value.isEmpty() &&
            personalUiaWorkExportCurrent(expected, entry)
        if (!current()) return false
        val next = entry.withActivity(activity, document.copyOf())
        val ticket = personalUiaRecovery.next()
        val written = savePersonalUiaRecovery(expected, next, null, ticket, preserveOnFailure = true)
        currentCoroutineContext().ensureActive()
        if (written != PersonalUiaRecoveryWrite.Recorded || ticket != personalUiaRecovery.current() || !current()) return false
        return replacePersonalUiaActivity(expected, entry, activity, next.cycleDocument)
    }

    fun replacePersonalUiaActivity(
        expected: PersonalUiaSource,
        entry: PersonalUiaEntry,
        activity: MobilePersonalUiaActivityReference,
        cycle: ByteArray? = null,
    ): Boolean {
        if (!personalUiaActivityCurrent(expected, entry)) return false
        val current = personalUiaSelections.value
        val selected = current.selected ?: return false
        if (!entry.activityAnchor(expected).matches(selected.activityAnchor(expected))) return false
        val next = current.copy(entries = current.entries.map {
            if (it === selected) selected.withActivity(activity, cycle) else it
        })
        return mutablePersonalUiaSelections.compareAndSet(current, next)
    }

    suspend fun readSavedPersonalUiaActivity(
        expected: PersonalUiaSource,
        entry: PersonalUiaEntry,
        reauthorize: Boolean,
        stillReading: () -> Boolean,
    ): PersonalUiaActivityObservation<MobilePersonalUiaActivityReference>? {
        val native = core ?: return null
        val activity = entry.activity ?: return null
        fun current() = stillReading() && core === native && personalUiaActivityReferenceCurrent(expected, entry)
        if (!current()) return null
        if (!reauthorize) {
            val status = native.readPersonalUiaActivity(expected.profile, activity)
            return if (current()) PersonalUiaActivityObservation(entry.activityAnchor(expected), status) else null
        }
        val refreshed = native.refreshPersonalUiaActivity(expected.profile, activity)
        if (!current() || !replacePersonalUiaActivity(expected, entry, refreshed.reference, entry.cycleDocument)) return null
        return PersonalUiaActivityObservation(entry.activityAnchor(expected, refreshed.reference), refreshed.status)
    }

    /** Local read marker only. No job operation, acceptance, network request or grant change. */
    suspend fun personalUiaCompletionSeen(
        expected: PersonalUiaSource,
        entry: PersonalUiaEntry,
        observation: PersonalUiaActivityObservation<MobilePersonalUiaActivityReference>,
        acknowledge: Boolean,
    ): Boolean? {
        fun current() = personalUiaActivityReferenceCurrent(expected, entry)
        if (entry.activity == null) return null
        val event = observation.visible(current(), entry.activityAnchor(expected))?.completionNotice() ?: return null
        return personalUiaEventSeen(expected, event, acknowledge, ::current)
    }

    /** The assistant of a verified entry, or null after its selection was dropped. */
    fun personalUiaInstance(slot: Any): String? = personalUiaInstances[slot]

    /** Null means that a directory read has to find the assistant first. */
    fun personalUiaAlertReference(expected: PersonalUiaSource, instanceId: String): PersonalUiaAlertReference? {
        if (!personalUiaSourceCurrent(expected)) return null
        val cached = personalUiaAlertReferences[instanceId]
        if (cached?.source == expected) return cached
        val known = if (cached != null && cached.source.copy(generation = expected.generation) == expected) {
            // The selection survives a reconnect. What the last connection refused does not.
            PersonalUiaAlertReference(expected, cached.selection, cached.slot)
        } else {
            personalUiaSelections.value.selected
                ?.takeIf { personalUiaInstances[it.slot] == instanceId && it.scope == state.value.personalUiaReceiptScope() }
                ?.let { PersonalUiaAlertReference(expected, it.reference, it.slot) }
        }
        if (known == null) personalUiaAlertReferences.remove(instanceId)
        else personalUiaAlertReferences[instanceId] = known
        return known
    }

    /** One complete directory with a verified selection for each of the [wanted]. Null means unknown.
     * Never while a window is open: these reads would make its chat busy. */
    suspend fun refreshPersonalUiaAlertReferences(
        expected: PersonalUiaSource, wanted: Set<String>,
    ): PersonalUiaAlertDirectory? {
        val native = core ?: return null
        fun current() = core === native && personalUiaSourceCurrent(expected)
        if (foreground.isNotEmpty() || !current()) return null
        val choices = try {
            discoverPersonalUias(expected)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        if (choices == null) return null
        try {
            val references = mutableMapOf<String, PersonalUiaAlertReference>()
            for (choice in choices) {
                val instanceId = choice.instanceId
                if (instanceId !in wanted || foreground.isNotEmpty()) continue
                val visit = try {
                    native.openDiscoveredPersonalUiaVisit(expected.profile, choice.selection)
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    if (!current()) return null
                    continue
                }
                // Reading alerts refuses a directory row itself, so only the verified selection is kept.
                val selection = try {
                    visit.selection()
                } finally {
                    visit.retire()
                }
                if (!current()) return null
                if (selection == null) continue
                val slot = personalUiaSelections.value.selected?.takeIf {
                    personalUiaInstances[it.slot] == instanceId && it.reference.sameReference(selection)
                }?.slot
                val reference = PersonalUiaAlertReference(expected, selection, slot)
                references[instanceId] = reference
                personalUiaAlertReferences[instanceId] = reference
            }
            return PersonalUiaAlertDirectory(choices.map { it.instanceId }.toSet(), references)
        } finally {
            choices.forEach { it.selection.close() }
        }
    }

    suspend fun readPersonalUiaAlert(
        expected: PersonalUiaSource, reference: PersonalUiaAlertReference,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaAlert? {
        val native = core ?: return null
        fun current() = core === native && reference.source == expected && personalUiaSourceCurrent(expected)
        if (!current()) return null
        return native.readPersonalUiaAlert(expected.profile, reference.selection).takeIf { current() }
    }

    suspend fun readPersonalUiaNoticeAlert(
        expected: PersonalUiaSource, reference: PersonalUiaAlertReference,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeAlert? {
        val native = core ?: return null
        fun current() = core === native && reference.source == expected && personalUiaSourceCurrent(expected)
        if (!current()) return null
        return native.readPersonalUiaNoticeAlert(expected.profile, reference.selection).takeIf { current() }
    }

    /** The tap on a notification without a live binding, also after a restart of the app. True if the
     * assistant page should open. It then opens this assistant and leaves the stored choice as it is. */
    suspend fun openSavedPersonalUiaAlert(link: String): Boolean {
        if (localBackend || !isPersonalUiaAlertLink(link)) return false
        state.first { !it.setupPending }
        try {
            fleetCore()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            return false
        }
        val owner = state.value.personalUiaReceiptScope() ?: return false
        val target = PersonalUiaAlertChoices.of(context, state.value)?.take(link) ?: return false
        if (state.value.personalUiaReceiptScope() != owner) return false
        personalUiaAlertTarget = target
        scope.launch {
            delay(PersonalUiaAlertTargetMs)
            if (personalUiaAlertTarget === target) personalUiaAlertTarget = null
        }
        val slot = personalUiaSelections.value.selectedSlot
        if (slot != null && personalUiaInstances[slot] == target.instanceId) {
            if (target.notices) personalUiaNoticeOpening.request(slot)
        } else if (personalUiaReceipts.value.isEmpty()) {
            clearPersonalUiaNames()
        }
        return true
    }

    private suspend fun personalUiaEventSeen(
        expected: PersonalUiaSource, event: String, acknowledge: Boolean, current: () -> Boolean,
    ): Boolean? {
        val profile = state.value.profileCatalog.active?.takeIf { it.id == expected.profileVisit.id } ?: return null
        return try {
            withContext(Dispatchers.IO) {
                storageLock.withLock {
                    if (!current() || store.hasPendingReset() || store.readSessionProfiles().active != profile) {
                        return@withLock null
                    }
                    val seen = store.readPersonalUiaNotices()
                    if (seen.contains(profile.id, event)) return@withLock true
                    if (!acknowledge) return@withLock false
                    currentCoroutineContext().ensureActive()
                    if (!current()) return@withLock null
                    store.writePersonalUiaNotices(seen.acknowledge(profile.id, event))
                    true
                }
            }.takeIf { current() }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
    }

    fun completePersonalUiaReceipt(expected: PersonalUiaSource, entry: PersonalUiaReceiptEntry) {
        val selected = personalUiaSelections.value
        val owner = selected.selected ?: return
        if (!personalUiaActivityCurrent(expected, owner) || owner.slot !== entry.selection || owner.scope != entry.scope) return
        val receipts = personalUiaReceipts.value
        if (receipts[entry.selection] !== entry) return
        val hasReference = entry.handle.hasOwnerWorkReference()
        if (!mutablePersonalUiaReceipts.compareAndSet(receipts, receipts - entry.selection)) return
        val latest = replacePersonalUiaWorkReceipt(owner.completedReceipt, entry, hasReference) { it.handle.purge() }
        mutablePersonalUiaSelections.value = selected.copy(entries = selected.entries.map {
            if (it.slot === owner.slot) it.withCompletedReceipt(latest) else it
        })
        persistPersonalUiaSelectionOnly(owner)
    }

    fun personalUiaWorkExportCurrent(expected: PersonalUiaSource, entry: PersonalUiaEntry): Boolean {
        val current = state.value
        val selected = personalUiaSelections.value.selected
        return personalUiaSourceCurrent(expected) && current.personalUiaReceiptScope() == entry.scope &&
            selected?.slot === entry.slot &&
            personalUiaWorkReceiptCurrent(
                entry.completedReceipt, selected?.completedReceipt, pending = personalUiaReceipts.value.isNotEmpty(),
            ) &&
            entry.completedReceipt?.handle?.hasOwnerWorkReference() == true
    }

    suspend fun exportPersonalUiaWorkReference(expected: PersonalUiaSource, entry: PersonalUiaEntry): ByteArray? {
        val native = core ?: return null
        val receipt = entry.completedReceipt ?: return null
        if (!personalUiaWorkExportCurrent(expected, entry)) return null
        val document = native.exportPersonalUiaWorkReference(expected.profile, receipt.handle)
        if (core !== native || !personalUiaWorkExportCurrent(expected, entry)) {
            document.fill(0)
            return null
        }
        return document
    }

    fun retainPersonalUiaReceipt(expected: PersonalUiaSource, entry: PersonalUiaReceiptEntry): Boolean {
        if (!personalUiaSourceCurrent(expected) || state.value.personalUiaReceiptScope() != entry.scope ||
            personalUiaSelections.value.selectedSlot !== entry.selection
        ) return false
        val receipts = personalUiaReceipts.value
        if (receipts.isNotEmpty() || !mutablePersonalUiaReceipts.compareAndSet(receipts, mapOf(entry.selection to entry))) return false
        personalUiaRecovery.next()
        return true
    }

    fun forgetPersonalUiaReceipt(entry: PersonalUiaReceiptEntry, persistSelection: Boolean = true) {
        val receipts = personalUiaReceipts.value
        if (receipts[entry.selection] === entry && mutablePersonalUiaReceipts.compareAndSet(receipts, receipts - entry.selection)) {
            entry.handle.purge()
            if (persistSelection) {
                personalUiaSelections.value.selected?.takeIf { it.slot === entry.selection }?.let(::persistPersonalUiaSelectionOnly)
            }
        }
    }

    fun personalUiaReceiptCurrent(expected: PersonalUiaSource, entry: PersonalUiaReceiptEntry): Boolean =
        personalUiaSourceCurrent(expected) && state.value.personalUiaReceiptScope() == entry.scope &&
            personalUiaSelections.value.selectedSlot === entry.selection && personalUiaReceipts.value[entry.selection] === entry

    suspend fun readPersonalUiaReceipt(
        expected: PersonalUiaSource,
        entry: PersonalUiaReceiptEntry,
    ): MobilePersonalUiaReceiptStatus? {
        val native = core ?: return null
        fun current() = core === native && personalUiaReceiptCurrent(expected, entry)
        if (!current()) return null
        return native.readPersonalUiaReceipt(expected.profile, entry.handle).takeIf { current() }
    }

    suspend fun localPersonalUias(): List<LocalPersonalUiaChoice>? {
        if (!localBackend) return null
        val source = state.value.localPersonalUiaSource() ?: return null
        val choices = try {
            withContext(Dispatchers.IO) {
                uniffi.harw_mobile_ffi.UiaStore(context.filesDir.path).use { store ->
                    localPersonalUiaChoices(store.listUias())
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            return null
        }
        return choices.takeIf { state.value.localPersonalUiaSource() == source }
    }

    suspend fun discoverPersonalUias(expected: PersonalUiaSource): List<MobilePersonalUiaChoice>? {
        val native = core ?: return null
        fun current() = core === native && personalUiaSourceCurrent(expected)
        if (!current()) return null
        currentCoroutineContext().ensureActive()
        val choices = native.discoverPersonalUias(expected.profile)
        var delivered = false
        try {
            currentCoroutineContext().ensureActive()
            if (!current()) return null
            delivered = true
            return choices
        } finally {
            if (!delivered) choices.forEach { it.selection.close() }
        }
    }

    /** One directory read with the choice stored for this server profile; null if the list
     * is unreadable. The caller closes the result. With [forOpening] a tapped notification decides instead. */
    suspend fun cloudUiaRows(expected: PersonalUiaSource, forOpening: Boolean = false): CloudUiaRows? {
        if (!personalUiaSourceCurrent(expected)) return null
        val server = state.value.cloudUiaScope() ?: return null
        val choices = try {
            discoverPersonalUias(expected)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        if (choices == null) return null
        var delivered = false
        try {
            // The complete list of the server. A copy of an assistant that is missing goes.
            if (personalUiaSourceCurrent(expected)) {
                val owner = state.value
                val listed = choices.map { it.instanceId }.toSet()
                PersonalUiaOfflineCopies.of(context, owner)?.retain(listed)
                endMissingPersonalUiaAlerts(context, owner, listed)
            }
            if (!personalUiaSourceCurrent(expected)) return null
            val target = personalUiaAlertTarget.takeIf { forOpening }
            if (target != null) {
                // Never another assistant instead. A missing one is reported as missing.
                val named = choices.singleOrNull { it.instanceId == target.instanceId }
                if (named == null) personalUiaAlertTarget = null
                return CloudUiaRows(choices, named, hasSetting = true).also { delivered = true }
            }
            var stored = withContext(Dispatchers.IO) { assistantSettings.cloudChoice(server) }
            if (stored == null) {
                val earlier = migratedCloudUia(expected, choices)
                if (earlier != null) {
                    stored = withContext(Dispatchers.IO) {
                        if (personalUiaSourceCurrent(expected)) {
                            assistantSettings.adoptCloudChoice(server, earlier.instanceId)
                        }
                        // Another window may have stored its own choice first.
                        assistantSettings.cloudChoice(server)
                    }
                }
            }
            if (!personalUiaSourceCurrent(expected)) return null
            val chosen = chosenCloudUia(choices, server, stored) { it.instanceId }
            return CloudUiaRows(choices, chosen, stored != null).also { delivered = true }
        } finally {
            if (!delivered) choices.forEach { it.selection.close() }
        }
    }

    /** The selection made before this setting existed. Only reads the recovery record. */
    private suspend fun migratedCloudUia(
        expected: PersonalUiaSource,
        choices: List<MobilePersonalUiaChoice>,
    ): MobilePersonalUiaChoice? {
        // An older record must not override a newer selection.
        personalUiaSelections.value.selected?.let { selected ->
            return earlierCloudUia(choices) { selected.reference.sameInstance(it.selection) }
        }
        val native = core ?: return null
        val owner = state.value.personalUiaReceiptScope()?.recoveryOwner() ?: return null
        val saved = personalUiaRecovery.read(owner, personalUiaRecovery.current()) ?: return null
        val recorded = try {
            if (core !== native || !personalUiaSourceCurrent(expected)) return null
            native.personalUiaRecoveryInstanceId(expected.profile, saved.native)
        } finally {
            saved.clear()
        }
        if (recorded == null) return null
        return earlierCloudUia(choices) { it.instanceId == recorded }
    }

    /** Stores the choice for this server profile only. Opens no visit and grants nothing. */
    suspend fun chooseCloudUia(expected: PersonalUiaSource, choice: MobilePersonalUiaChoice): Boolean {
        if (!personalUiaSourceCurrent(expected)) return false
        val server = state.value.cloudUiaScope() ?: return false
        // Compare before suspending: the page may release its rows meanwhile.
        val kept = personalUiaSelections.value.selected?.takeIf { it.reference.sameInstance(choice.selection) }?.slot
        val instanceId = choice.instanceId
        personalUiaAlertTarget = null
        // Leaving the page must not separate the stored choice from the shown name.
        return withContext(NonCancellable) {
            val stored = withContext(Dispatchers.IO) {
                personalUiaSourceCurrent(expected) && assistantSettings.setCloudChoice(server, instanceId)
            }
            val selected = personalUiaSelections.value.selected
            if (stored && selected != null && selected.slot !== kept) clearPersonalUiaNames()
            stored
        }
    }

    suspend fun openPersonalUiaVisit(
        expected: PersonalUiaSource,
        choice: MobilePersonalUiaChoice,
    ): PersonalUiaAccess? {
        val native = core ?: return null
        fun current() = core === native && personalUiaSourceCurrent(expected)
        fun canSelect() = current() && personalUiaReceipts.value.isEmpty()
        if (!canSelect()) return null
        currentCoroutineContext().ensureActive()
        val visit = native.openDiscoveredPersonalUiaVisit(expected.profile, choice.selection)
        var delivered = false
        try {
            currentCoroutineContext().ensureActive()
            // Saved visits may be reauthorized after a change. A fresh picker
            // choice must still match its exact configuration and owner.
            if (!canSelect() || visit.selection()?.use { it.sameReference(choice.selection) } != true) return null
            return PersonalUiaAccess(visit, ::current).also { delivered = true }
        } finally {
            if (!delivered) visit.retire()
        }
    }

    suspend fun reopenPersonalUiaVisit(
        expected: PersonalUiaSource,
        entry: PersonalUiaEntry,
        activityOnly: Boolean = false,
    ): PersonalUiaAccess? {
        val native = core ?: return null
        val slot = PersonalUiaReopenSlot(entry.slot)
        fun current() = core === native && personalUiaSourceCurrent(expected) &&
            state.value.personalUiaReceiptScope() == entry.scope &&
            personalUiaSelections.value.entries.any { slot.matches(it.slot) }
        if (!current()) return null
        val visit = if (activityOnly) native.reopenPersonalUiaActivityVisit(expected.profile, entry.reference)
        else native.reopenPersonalUiaVisit(expected.profile, entry.reference)
        if (!current()) {
            visit.retire()
            return null
        }
        val original = personalUiaReceipts.value[entry.slot]
        val historical = if (!activityOnly && original != null) {
            runCatching { native.reauthorizePersonalUiaReceipt(expected.profile, visit, original.handle) }
                .getOrNull()
        } else null
        if (!current() || (historical != null && personalUiaReceipts.value[entry.slot] !== original)) {
            historical?.purge()
            visit.retire()
            return null
        }
        return PersonalUiaAccess(visit, ::current, historical, reopenedSlot = slot.takeUnless { activityOnly })
    }

    fun canReadSessionBoard(target: SessionBoardTarget): Boolean =
        target.current(state.value) && gate.generation == target.generation &&
            core?.canReadSessionBoard(target.session, target.link, target.visit, target.head) == true

    suspend fun readSessionBoard(
        target: SessionBoardTarget,
        selected: () -> Boolean,
    ): uniffi.harw_mobile_ffi.MobileSessionBoard? {
        val native = core ?: return null
        if (!selected() || !canReadSessionBoard(target)) return null
        return try {
            val result = native.readSessionBoard(target.session, target.link, target.visit, target.head)
            result?.takeIf { core === native && selected() && canReadSessionBoard(target) }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            null
        }
    }

    /** Snapshot one explicit status read without changing the ordinary route or profile identity. */
    fun ownerStatusTarget(sessionId: String): OwnerStatusTarget? {
        val before = state.value
        val profile = before.profile ?: return null
        val hub = profile.ownerStatusHub ?: return null
        val generation = before.generation ?: return null
        val device = before.deviceNodeId ?: return null
        val target = OwnerStatusTarget(
            profile.copy(ownerStatusHub = hub.copy()), generation, before.sessionResetEpoch, device, sessionId,
            before.windows[sessionId]?.snapshot?.approvalVisit,
        )
        return target.takeIf(::ownerStatusTargetCurrent)
    }

    fun ownerStatusTargetCurrent(target: OwnerStatusTarget): Boolean {
        return !localBackend && target.currentFor(state.value) &&
            gate.generation == target.generation &&
            core?.canReadFencedOwnerStatus(target.profile, target.sessionId) == true
    }

    /** An explicit specialist read, with no local, direct IP or V1 fallback. */
    suspend fun fencedOwnerStatus(target: OwnerStatusTarget, stillSelected: () -> Boolean): MobileOwnerStatus? {
        val native = core ?: return null
        if (!stillSelected() || !ownerStatusTargetCurrent(target) || !ownerStatusRead.tryLock()) return null
        return try {
            change { it.copy(ownerStatusHubVerification = null) }
            val observed = withContext(Dispatchers.IO) {
                native.fencedOwnerStatus(target.profile, target.sessionId)
            }
            if (core !== native || !ownerStatusTargetCurrent(target)) return null
            var published = false
            change { current ->
                val verification = target.verificationFor(current, stillSelected()) ?: return@change current
                published = true
                current.copy(ownerStatusHubVerification = verification)
            }
            observed.takeIf { published }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            // Do not surface transport details, profile pins or session IDs.
            null
        } finally {
            ownerStatusRead.unlock()
        }
    }

    /** Pure local native hello check; opening Home does not call a remote Assistant method. */
    suspend fun cloudAssistantTarget(profile: ServerProfile, generation: Long): CloudAssistantTarget? {
        val native = core ?: return null
        if (!cloudAssistantSelected(profile, generation)) return null
        val offered = withContext(Dispatchers.IO) {
            val access = native.cloudAssistantAccess(profile) ?: return@withContext null
            val shared = native.cloudAssistantSharedSupported(access)
            CloudAssistantTarget(
                profile, generation, access,
                recallSupported = native.cloudAssistantRecallSupported(access),
                modelsSupported = native.cloudAssistantModelsSupported(access),
                sharedSupported = shared,
                sharedDeviceFingerprint = if (shared) native.cloudAssistantSharedDeviceFingerprint(access) else null,
            )
        } ?: return null
        return if (core === native && cloudAssistantSelected(profile, generation)) {
            offered
        } else {
            offered.access.destroy()
            null
        }
    }

    suspend fun cloudAssistantTargetCurrent(target: CloudAssistantTarget): Boolean {
        val native = core ?: return false
        if (!cloudAssistantSelected(target.profile, target.generation)) return false
        val current = withContext(Dispatchers.IO) { native.cloudAssistantAccessCurrent(target.access) }
        return current && core === native && cloudAssistantSelected(target.profile, target.generation)
    }

    suspend fun cloudAssistantModels(target: CloudAssistantTarget): List<String> {
        val native = core ?: throw MobileException.Disconnected()
        if (!target.modelsSupported || !cloudAssistantSelected(target.profile, target.generation)) throw MobileException.Disconnected()
        val models = withContext(Dispatchers.IO) { native.cloudAssistantModels(target.access) }
        if (core !== native || !cloudAssistantTargetCurrent(target)) throw MobileException.Disconnected()
        return models
    }

    suspend fun cloudAssistantCancelSupported(target: CloudAssistantTarget): Boolean {
        val native = core ?: return false
        if (!cloudAssistantSelected(target.profile, target.generation)) return false
        val supported = withContext(Dispatchers.IO) { native.cloudAssistantCancelSupported(target.access) }
        return supported && core === native && cloudAssistantSelected(target.profile, target.generation)
    }

    /** `true`: the host found and stopped this reply. A lost answer is [MobileException.Ambiguous]. */
    suspend fun cloudAssistantCancel(target: CloudAssistantTarget, clientMessageId: String, shared: Boolean): Boolean {
        val native = core ?: throw MobileException.Disconnected()
        if (!cloudAssistantSelected(target.profile, target.generation)) throw MobileException.Disconnected()
        val stopped = withContext(Dispatchers.IO) { native.cloudAssistantCancel(target.access, clientMessageId, shared) }
        if (core !== native || !cloudAssistantSelected(target.profile, target.generation)) throw MobileException.Disconnected()
        return stopped
    }

    /** Explicit specialist RPC only. Never falls through to the normal session composer. */
    suspend fun cloudAssistantCall(
        target: CloudAssistantTarget,
        operation: CloudAssistantCommand,
    ): MobileCloudAssistantSnapshot {
        val native = core ?: throw MobileException.Disconnected()
        if (!cloudAssistantSelected(target.profile, target.generation)) throw MobileException.Disconnected()
        val result = withContext(Dispatchers.IO) {
            val access = target.access
            val snapshot = when (operation) {
                CloudAssistantCommand.Status -> native.cloudAssistantStatus(access)
                CloudAssistantCommand.Provision -> native.cloudAssistantProvision(access)
                CloudAssistantCommand.Revoke -> native.cloudAssistantRevoke(access)
                is CloudAssistantCommand.Submit -> {
                    if (operation.model != null) {
                        if (!target.modelsSupported) throw MobileException.Denied("Cloud Assistant models not negotiated")
                        native.cloudAssistantSubmitModel(access, operation.id, operation.text, operation.model, operation.recallMessageIds)
                    } else if (operation.recallMessageIds.isEmpty()) {
                        native.cloudAssistantSubmit(access, operation.id, operation.text)
                    } else {
                        if (!target.recallSupported) throw MobileException.Denied("Cloud Assistant recall was not negotiated")
                        native.cloudAssistantSubmitWithRecall(access, operation.id, operation.text, operation.recallMessageIds)
                    }
                }
            }
            if (!native.cloudAssistantAccessCurrent(access)) throw MobileException.Disconnected()
            snapshot
        }
        if (core !== native || !cloudAssistantSelected(target.profile, target.generation)) throw MobileException.Disconnected()
        return result
    }

    /** The opted-in shared room has no per-device, local, or ordinary session fallback. */
    suspend fun cloudSharedAssistantCall(
        target: CloudAssistantTarget,
        action: CloudSharedAssistantAction,
    ): MobileCloudAssistantSharedSnapshot {
        val native = core ?: throw MobileException.Disconnected()
        if (!target.sharedSupported) throw MobileException.Denied("Shared Assistant was not negotiated")
        return withContext(Dispatchers.IO) {
            val access = target.access
            fun requireCurrent() {
                if (core !== native || !cloudAssistantSelected(target.profile, target.generation) ||
                    !native.cloudAssistantAccessCurrent(access)
                ) throw MobileException.Disconnected()
                if (!native.cloudAssistantSharedSupported(access)) {
                    throw MobileException.Denied("Shared Assistant is no longer available")
                }
            }
            fun status(): MobileCloudAssistantSharedSnapshot {
                requireCurrent()
                return native.cloudAssistantShared(access, MobileCloudAssistantSharedCommand.Status).also { requireCurrent() }
            }
            fun requireStatus(condition: Boolean) {
                if (!condition) throw MobileException.Denied("Shared Assistant status changed")
            }

            // Revalidate each consented authority change against the current link and
            // room. Approval requires an independently entered complete fingerprint.
            val command = when (action) {
                CloudSharedAssistantAction.Status -> return@withContext status()
                CloudSharedAssistantAction.Provision -> {
                    requireStatus(status().status == MobileCloudAssistantSharedStatus.UNPROVISIONED)
                    MobileCloudAssistantSharedCommand.Provision
                }
                CloudSharedAssistantAction.RequestJoin -> {
                    requireStatus(status().status == MobileCloudAssistantSharedStatus.NOT_GRANTED)
                    MobileCloudAssistantSharedCommand.RequestJoin
                }
                CloudSharedAssistantAction.Revoke -> {
                    requireStatus(status().status == MobileCloudAssistantSharedStatus.OWNER)
                    MobileCloudAssistantSharedCommand.RevokeRoom
                }
                is CloudSharedAssistantAction.Approve -> {
                    val device = action.device
                    val current = status()
                    requireStatus(
                        current.status == MobileCloudAssistantSharedStatus.OWNER &&
                            validCloudSharedRequestId(device.requestId) && device.pending &&
                            canonicalCloudSharedFingerprint(action.fingerprint) == device.keyFingerprintHex &&
                            current.devices.any { it == device },
                    )
                    MobileCloudAssistantSharedCommand.Approve(device.requestId)
                }
                is CloudSharedAssistantAction.Remove -> {
                    val current = status()
                    requireStatus(
                        current.status == MobileCloudAssistantSharedStatus.OWNER &&
                            validCloudSharedRequestId(action.device.requestId) &&
                            current.devices.any { it == action.device },
                    )
                    MobileCloudAssistantSharedCommand.WithdrawOrRemove(action.device.requestId)
                }
                is CloudSharedAssistantAction.Leave -> {
                    val current = status()
                    requireStatus(
                        current.status == action.expectedStatus &&
                            (current.status == MobileCloudAssistantSharedStatus.PENDING ||
                                current.status == MobileCloudAssistantSharedStatus.PARTICIPANT) &&
                            validCloudSharedRequestId(action.requestId) && current.ownRequestId == action.requestId,
                    )
                    MobileCloudAssistantSharedCommand.WithdrawOrRemove(action.requestId)
                }
                is CloudSharedAssistantAction.Send ->
                    MobileCloudAssistantSharedCommand.Submit(action.id, action.text)
            }
            requireCurrent()
            native.cloudAssistantShared(access, command).also { requireCurrent() }
        }.also {
            if (core !== native || !cloudAssistantSelected(target.profile, target.generation)) throw MobileException.Disconnected()
        }
    }

    suspend fun changeCloudAssistantSession(
        target: CloudAssistantTarget,
        change: AssistantSessionChange,
    ) {
        val native = core ?: throw MobileException.Disconnected()
        val before = state.value
        if (!cloudAssistantSelected(target.profile, target.generation) ||
            !canManageCloudAssistantSessions(before, target) ||
            before.sessions.asSequence().take(CloudAssistantSummaryLimit).none { it.sessionId == change.id }
        ) throw MobileException.Disconnected()
        if (change is AssistantSessionChange.AssignProject &&
            change.destination !in assistantProjectChoices(before, target.generation)
        ) throw MobileException.Denied("Project selection changed")
        val followUpKey = FollowUpKey.of(ChatFileSlot(ChatFileOwner.of(before), change.id))
        withContext(Dispatchers.IO) {
            when (change) {
                is AssistantSessionChange.Rename -> native.cloudAssistantRenameSession(target.access, change.id, change.title)
                is AssistantSessionChange.Archive -> {
                    native.cloudAssistantArchiveSession(target.access, change.id)
                    forgetFollowUps(followUpKey)
                }
                is AssistantSessionChange.AssignProject ->
                    native.cloudAssistantAssignExistingProject(target.access, change.id, change.destination.key)
            }
            if (!native.cloudAssistantAccessCurrent(target.access)) throw MobileException.Disconnected()
        }
        if (core !== native || !cloudAssistantSelected(target.profile, target.generation)) throw MobileException.Disconnected()
        refreshSessions()
        if (change is AssistantSessionChange.Archive || change is AssistantSessionChange.AssignProject) refreshProjectsQuietly()
    }

    /** Read from the profile that is still selected after the asynchronous native call. */
    suspend fun sessionHomePage(
        expectedScope: SessionHomeScope,
        expectedGeneration: Long,
        cursor: String?,
        includeDreams: Boolean = false,
    ): uniffi.harw_mobile_ffi.MobileSessionPage? {
        val native = core ?: return null
        if (!canUseSessionHome(expectedScope, expectedGeneration)) return null
        val page = withContext(Dispatchers.IO) {
            native.listSessionsPage(null, null, false, cursor, SessionHomePageSize.toUInt(), includeDreams)
                .filterDreamVisibility(includeDreams)
        }
        return page.takeIf {
            core === native && canUseSessionHome(expectedScope, expectedGeneration)
        }
    }

    suspend fun systemSessionsPage(
        expectedScope: SessionHomeScope,
        expectedGeneration: Long,
        cursor: String?,
    ): SystemSessionPage? {
        val native = core ?: return null
        if (!canUseSessionHome(expectedScope, expectedGeneration)) return null
        val result = withContext(Dispatchers.IO) {
            val complete = native.systemSessionRowsSupported()
            val legacyDream = !complete && native.dreamSessionRowsSupported()
            val page = native.listSessionsPage(
                null, null, false, cursor, SessionHomePageSize.toUInt(), legacyDream, complete,
            ).let { data ->
                if (complete || legacyDream) {
                    data.copy(sessions = data.sessions.filter { it.purpose.isSystemRun() })
                } else {
                    // A pre-catalog host can only supply its already authorized regular page.
                    // Accept the exact legacy producer fingerprint, never the title alone.
                    data.projectLegacyDreamsForInternal()
                }
            }
            SystemSessionPage(page, complete, legacyDiscovery = !complete && !legacyDream)
        }
        return result.takeIf { core === native && canUseSessionHome(expectedScope, expectedGeneration) }
    }

    fun canUseSessionHome(scope: SessionHomeScope, generation: Long): Boolean {
        val current = state.value
        return current.online && current.generation == generation &&
            gate.generation == generation && sessionHomeScope(current) == scope
    }

    /** Sessions ohne Projekt (für Vorschläge zusammengehöriger Chats). */
    suspend fun unassignedRows(): List<uniffi.harw_mobile_ffi.MobileSessionRow> {
        val native = core ?: return emptyList()
        if (!state.value.projectsSupported) return emptyList()
        return try {
            withContext(Dispatchers.IO) { native.listSessionsPage("", null, false, null, ProjectPageSize).filterDreamVisibility().sessions }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            emptyList()
        }
    }

    /** Ordnet mehrere Sessions einem Projekt zu (legt es dabei an, falls es das noch nicht gibt). */
    fun assignMany(sessionIds: List<String>, projectKey: String) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val visit = state.value.overviewVisit() ?: return
        commands.launch {
            try {
                withContext(Dispatchers.IO) { sessionIds.forEach { native.setProjectOnLink(it, projectKey, visit.link) } }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
            }
            if (generation == gate.generation && state.value.overviewVisit() == visit) {
                refreshSessions()
                refreshProjectsQuietly()
            }
        }
    }

    private fun refreshProjectsQuietly() {
        projectsJob?.cancel()
        refreshProjects()
    }

    private fun projectViewError(message: String) {
        change { it.copy(projectView = it.projectView?.copy(error = message)) }
    }

    private fun projectMutation(
        label: String,
        done: (Boolean) -> Unit = {},
        block: suspend (MobileCore, String) -> ProjectChange,
    ) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val visit = state.value.overviewVisit() ?: return
        commands.launch {
            try {
                val outcome = withContext(Dispatchers.IO) { block(native, visit.link) }
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    change { it.copy(projectView = it.projectView?.applyChange(outcome)) }
                    if (outcome is ProjectChange.Remove) refreshProjectsQuietly()
                }
                done(state.value.overviewVisit() == visit)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                done(false)
                if (generation == gate.generation && state.value.overviewVisit() == visit) projectViewError(labelledError(label, error))
            }
        }
    }

    /** Actions for `WorkspaceScreen` (A4); `onNew` selects the created session through `select`. */
    fun projectActions(visit: OverviewVisit?, key: String, select: (String) -> Unit): ProjectSessionsActions {
        fun current(): Boolean {
            val state = this.state.value
            return visit != null && state.overviewVisit() == visit && state.projectView?.projectKey == key
        }
        return ProjectSessionsActions(
            onNew = { if (current()) createInProject(key, select) },
            onRefresh = { if (current()) refreshProjectSessions() },
            onLoadMore = { if (current()) loadMoreProjectSessions() },
            onRename = { id, title -> if (current()) renameSession(id, title) },
            onArchive = { id -> if (current()) archiveSession(id) },
            onAssign = { id, project -> if (current()) assignProject(id, project) },
        )
    }

    suspend fun manualCloudWorkTarget(expectedGeneration: Long): ManualCloudWorkTarget? {
        val native = core ?: return null
        val stateBefore = state.value
        if (localBackend || !stateBefore.online || stateBefore.generation != expectedGeneration) return null
        val profile = stateBefore.profile ?: return null
        val access = withContext(Dispatchers.IO) { native.manualCloudWorkAccess() } ?: return null
        val after = state.value
        if (core !== native || !after.online || after.generation != expectedGeneration || after.profile != profile ||
            !access.isCurrent()) return null
        return ManualCloudWorkTarget(access, expectedGeneration, profile.label)
    }

    /** A single explicit empty work session, never dispatched to a Cloud core. */
    suspend fun createLocalUiaWorkSession(
        expectedGeneration: Long,
        uiaId: String? = null,
        stillAuthorized: () -> Boolean,
    ): LocalUiaWorkCreate {
        val native = core ?: return LocalUiaWorkCreate.Unavailable
        fun current() = core === native && canUseLocalUiaWork(expectedGeneration)
        if (!current() || !state.value.canCreate || state.value.creating || !stillAuthorized()) {
            return LocalUiaWorkCreate.Unavailable
        }
        change { it.copy(creating = true) }
        try {
            val work = withContext(Dispatchers.IO) {
                createWorkSessionOnce({ native.createSession(LocalUiaWorkTitle) }) { session ->
                    if (uiaId != null) uniffi.harw_mobile_ffi.UiaStore(context.filesDir.path).use {
                        it.setSessionUia(session.sessionId, uiaId)
                    }
                }
            }
            val created = work.session
            if (!current() || !stillAuthorized()) return LocalUiaWorkCreate.Unconfirmed
            change { state ->
                state.copy(sessions = listOf(created) + state.sessions.filterNot { it.sessionId == created.sessionId })
            }
            refreshSessions()
            // The session stays visible, but it does not run with the chosen UIA.
            if (!work.assigned) return LocalUiaWorkCreate.Unconfirmed
            return LocalUiaWorkCreate.Created(
                LocalUiaWorkLink(
                    created.sessionId, expectedGeneration, LocalUiaWorkTitle,
                    System.currentTimeMillis(), android.os.SystemClock.elapsedRealtime(),
                ),
            )
        } catch (error: CancellationException) {
            throw error
        } catch (_: Exception) {
            return LocalUiaWorkCreate.Unconfirmed
        } finally {
            if (core === native && gate.generation == expectedGeneration) change { it.copy(creating = false) }
        }
    }

    suspend fun localAssistantSearchTarget(
        generation: Long, stillAuthorized: () -> Boolean,
    ): LocalAssistantSearchTarget? {
        val native = core ?: return null
        if (!canUseLocalUiaWork(generation) || !stillAuthorized()) return null
        val scope = withContext(Dispatchers.IO) {
            native.localAssistantSessionAccess()?.let { it to native.localAssistantCanRenameSession(it) }
        } ?: return null
        if (core !== native || !canUseLocalUiaWork(generation) || !stillAuthorized()) {
            scope.first.close()
            return null
        }
        return LocalAssistantSearchTarget(generation, scope.first, scope.second)
    }

    suspend fun localAssistantSearchTargetCurrent(
        target: LocalAssistantSearchTarget, stillAuthorized: () -> Boolean,
    ): Boolean {
        val native = core ?: return false
        if (!canUseLocalUiaWork(target.generation) || !stillAuthorized()) return false
        val current = withContext(Dispatchers.IO) { native.localAssistantSessionAccessCurrent(target.access) }
        return current && core === native && canUseLocalUiaWork(target.generation) && stillAuthorized()
    }

    /** A local review never follows a reconnect or a tab change to another host. */
    suspend fun localMemoryPage(
        target: LocalAssistantSearchTarget, cursor: String?, uiaId: String, saved: List<String>,
        stillAuthorized: () -> Boolean,
    ): uniffi.harw_mobile_ffi.MobileLocalMemoryPage {
        val native = core ?: throw MobileException.Disconnected()
        if (!canUseLocalUiaWork(target.generation) || !stillAuthorized()) throw MobileException.Disconnected()
        val page = coroutineScope {
            val read = async(Dispatchers.IO) { native.localAssistantMemoryPage(target.access, cursor, uiaId, saved) }
            try {
                read.await()
            } finally {
                // A blocking native read does not see coroutine cancellation.
                // Signal this scan and let the scope join it before access.close().
                if (!isActive) target.access.cancelMemoryReview()
            }
        }
        if (core !== native || !canUseLocalUiaWork(target.generation) || !stillAuthorized()) {
            throw MobileException.Disconnected()
        }
        return page
    }

    suspend fun changeLocalAssistantSession(
        target: LocalAssistantSearchTarget, change: AssistantSessionChange, stillAuthorized: () -> Boolean,
    ) {
        val native = core ?: throw MobileException.Disconnected()
        val before = state.value
        if (!target.canRename || !canUseLocalUiaWork(target.generation) || !stillAuthorized() ||
            localAssistantSummary(before, target, change.id) == null
        ) throw MobileException.Disconnected()
        if (change is AssistantSessionChange.AssignProject &&
            change.destination !in assistantProjectChoices(before, target.generation)
        ) throw MobileException.Denied("Project selection changed")
        withContext(Dispatchers.IO) {
            when (change) {
                is AssistantSessionChange.Rename -> native.localAssistantRenameSession(target.access, change.id, change.title)
                is AssistantSessionChange.AssignProject ->
                    native.localAssistantAssignExistingProject(target.access, change.id, change.destination.key)
                is AssistantSessionChange.Archive -> throw MobileException.Denied("Archive unavailable in Local Assistant")
            }
            if (!native.localAssistantSessionAccessCurrent(target.access)) throw MobileException.Disconnected()
        }
        if (core !== native || !canUseLocalUiaWork(target.generation) || !stillAuthorized()) {
            throw MobileException.Disconnected()
        }
        refreshSessions()
        if (change is AssistantSessionChange.AssignProject) refreshProjectsQuietly()
    }

    fun canUseLocalUiaWork(expectedGeneration: Long): Boolean {
        val current = state.value
        return localBackend && current.local && current.online &&
            gate.generation == expectedGeneration && current.generation == expectedGeneration
    }

    fun createSession(title: String?, select: (String) -> Unit) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val visit = state.value.overviewVisit() ?: return
        val current = state.value
        if (!current.canCreate || current.creating) return
        change { it.copy(creating = true, listError = null) }
        commands.launch {
            try {
                val session = withContext(Dispatchers.IO) { native.createSessionOnLink(title, visit.link) }
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    change { it.copy(sessions = listOf(session) + it.sessions.filterNot { existing -> existing.sessionId == session.sessionId }) }
                    select(session.sessionId)
                    refreshSessions()
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    change { it.copy(listError = labelledError(statusText(R.string.connection_status_label_new_session), error)) }
                }
            } finally {
                if (gate.generation == generation) change { it.copy(creating = false) }
            }
        }
    }

    /** Archive belongs to the live authenticated backend, not to a replayed window state. */
    private suspend fun archiveBinding(sessionId: String): NativeArchiveBinding? {
        val native = core ?: return null
        val generation = gate.generation ?: return null
        val initial = state.value
        if (!archiveSourceKnown(initial, sessionId, generation)) return null
        val (scope, retainedRewrite) = withContext(Dispatchers.IO) {
            native.archiveScope()?.let { it to native.archivePreviousAvailable(it) }
        } ?: return null
        val current = state.value
        if (core !== native || gate.generation != generation ||
            initial.profile != current.profile || !archiveSourceKnown(current, sessionId, generation)
        ) return null
        val attachment = ArchiveAttachment(
            archiveScopeFor(scope, sessionId), generation,
            archiveCheckpointV1 = true, archiveRetainedRewriteV1 = retainedRewrite,
        )
        return NativeArchiveBinding(native, scope, attachment)
    }

    suspend fun cloudLibraryScope(): uniffi.harw_mobile_ffi.MobileCloudLibraryScope? {
        val native = core ?: return null
        val before = state.value
        val generation = before.generation ?: return null
        if (localBackend || !before.online || before.profile == null) return null
        val scope = withContext(Dispatchers.IO) { native.cloudLibraryScope() } ?: return null
        val current = state.value
        return scope.takeIf {
            current.online && current.generation == generation && current.profile == before.profile && core === native
        }
    }

    suspend fun cloudLibrary(
        scope: uniffi.harw_mobile_ffi.MobileCloudLibraryScope,
        command: uniffi.harw_mobile_ffi.MobileCloudLibraryCommand,
    ): uniffi.harw_mobile_ffi.MobileCloudLibraryReply {
        val before = state.value
        val native = core ?: throw MobileException.Disconnected()
        if (localBackend || !before.online || before.generation == null) throw MobileException.Disconnected()
        val result = native.cloudLibrary(scope, command)
        val current = state.value
        if (!current.online || current.generation != before.generation || current.profile != before.profile || core !== native) {
            (result as? uniffi.harw_mobile_ffi.MobileCloudLibraryReply.Preview)?.jpeg?.fill(0)
            if (command !is uniffi.harw_mobile_ffi.MobileCloudLibraryCommand.List &&
                command !is uniffi.harw_mobile_ffi.MobileCloudLibraryCommand.Preview
            ) throw MobileException.Ambiguous("Cloud Library connection changed during save")
            throw MobileException.Disconnected()
        }
        return result
    }

    fun cloudLibraryCaptionAccess(
        scope: uniffi.harw_mobile_ffi.MobileCloudLibraryScope,
        revision: ULong,
        assetId: String,
    ): uniffi.harw_mobile_ffi.CloudLibraryCaptionAccess {
        val native = core ?: throw MobileException.Disconnected()
        if (localBackend || !state.value.online) throw MobileException.Disconnected()
        return native.cloudLibraryCaptionAccess(scope, revision, assetId)
    }

    suspend fun libraryVisionChoices(): List<uniffi.harw_mobile_ffi.LocalVisionChoice> {
        val native = core ?: throw MobileException.Disconnected()
        if (!localBackend || !state.value.online) throw MobileException.Disconnected()
        return withContext(Dispatchers.IO) {
            // Importing a model does not necessarily activate it. Register
            // the configured directory independently of the active route.
            uniffi.harw_mobile_ffi.configureLocalModelsDir(
                context.filesDir.path, ModelStore(context.applicationContext).modelsDir().path,
            )
            native.libraryVisionChoices()
        }
    }

    suspend fun cloudLibraryCaptionLocal(
        access: uniffi.harw_mobile_ffi.CloudLibraryCaptionAccess,
        device: HarwConnection,
        choice: uniffi.harw_mobile_ffi.LocalVisionChoice,
    ): uniffi.harw_mobile_ffi.CloudLibraryGeneratedCaption {
        val native = core ?: throw MobileException.Disconnected()
        val localNative = device.core ?: throw MobileException.Disconnected()
        if (localBackend || !state.value.online || !device.localBackend || !device.state.value.online) {
            throw MobileException.Disconnected()
        }
        return native.cloudLibraryCaptionLocal(access, localNative, choice)
    }

    suspend fun cloudLibraryCaptionApi(
        access: uniffi.harw_mobile_ffi.CloudLibraryCaptionAccess,
        provider: uniffi.harw_mobile_ffi.ProviderStore,
        choice: uniffi.harw_mobile_ffi.ApiVisionChoice,
    ): uniffi.harw_mobile_ffi.CloudLibraryGeneratedCaption {
        val native = core ?: throw MobileException.Disconnected()
        if (localBackend || !state.value.online) throw MobileException.Disconnected()
        return native.cloudLibraryCaptionApi(access, provider, choice)
    }

    suspend fun saveCloudLibraryCaption(
        caption: uniffi.harw_mobile_ffi.CloudLibraryGeneratedCaption,
    ) {
        val native = core ?: throw MobileException.Disconnected()
        if (localBackend || !state.value.online) throw MobileException.Disconnected()
        native.cloudLibrarySaveCaption(caption)
    }

    private fun archiveSourceKnown(current: WorkspaceState, sessionId: String, generation: Long): Boolean =
        current.online && current.generation == generation &&
            (current.windows[sessionId]?.generation == generation || current.sessions.any { it.sessionId == sessionId })

    suspend fun archiveAttachment(sessionId: String): ArchiveAttachment? = archiveBinding(sessionId)?.attachment

    /** Retain unresolved same-operation retries after the sheet, route, or Activity is closed. */
    suspend fun archiveAccess(sessionId: String): ArchiveForkController? {
        val active = archiveBinding(sessionId) ?: return null
        if (archiveCore !== active.native) {
            archiveControllers.clear()
            archiveCore = active.native
        }
        val scope = active.attachment.scope
        archiveControllers.keys.removeAll {
            it.profileId != scope.profileId || it.serverId != scope.serverId || it.backend != scope.backend
        }
        val existing = archiveControllers[scope]
        if (existing != null) return existing
        if (archiveControllers.size >= ArchiveControllerLimit) {
            val replaceable = archiveControllers.entries.firstOrNull { (_, controller) ->
                val status = controller.state.value
                !status.busy && !status.outcomeUnknown
            }?.key ?: return null
            archiveControllers.remove(replaceable)
        }
        val port = NativeArchiveForkPort(
            binding = { archiveBinding(sessionId)?.takeIf { it.native === active.native } },
            onCreated = { child ->
                change { state ->
                    state.copy(sessions = listOf(child) + state.sessions.filterNot { it.sessionId == child.sessionId })
                }
                // The host inherited and authorized the source project. No client-side reassign.
                refreshSessions()
                refreshProjectSessions()
            },
        )
        return ArchiveForkController(scope, port).also { archiveControllers[scope] = it }
    }

    /** Normal Fork is based only on this exact attached displayed prefix, not the archive. */
    suspend fun forkDisplayedSession(
        sourceId: String,
        generation: Long,
        head: SessionCursor,
        rows: List<uniffi.harw_mobile_ffi.TranscriptEntry>,
    ): String {
        val native = core ?: throw MobileException.Disconnected()
        val current = state.value
        if (generation != gate.generation || current.generation != generation || !current.online ||
            current.windows[sourceId]?.generation != generation
        ) throw MobileException.Disconnected()
        if (!current.canCreate) throw IllegalStateException(statusText(R.string.connection_status_create_chat_denied))
        if (current.creating) throw IllegalStateException(statusText(R.string.connection_status_chat_being_created))
        change { it.copy(creating = true, listError = null) }
        try {
            val child = withContext(Dispatchers.IO) {
                native.forkDisplayedSession(sourceId, head, rows)
            }
            val after = state.value
            if (child.sessionId == sourceId || child.sessionId.isBlank() || core !== native ||
                gate.generation != generation || after.profile != current.profile
            ) throw IllegalStateException(statusText(R.string.connection_status_fork_unconfirmed))
            change { state -> state.copy(sessions = listOf(child) +
                state.sessions.filterNot { it.sessionId == child.sessionId }) }
            refreshSessions()
            refreshProjectSessions()
            return child.sessionId
        } finally {
            if (core === native && gate.generation == generation) change { it.copy(creating = false) }
        }
    }

    /** Fork: neue Session mit dem Verlauf der Quelle bis vor der Nachricht [beforeItem]; bleibt im selben Projekt. */
    fun forkSession(sourceId: String, beforeItem: String, projectKey: String?, select: (String) -> Unit, failed: (String) -> Unit) {
        val generation = gate.generation ?: return
        val native = core ?: return
        val visit = state.value.overviewVisit() ?: return
        val current = state.value
        if (!current.canCreate || current.creating) return
        change { it.copy(creating = true, listError = null) }
        commands.launch {
            try {
                val session = withContext(Dispatchers.IO) {
                    val created = native.forkSessionOnLink(sourceId, beforeItem, null, visit.link)
                    val key = projectKey?.takeIf { it.isNotEmpty() && it != NoProjectKey }
                    if (key != null) {
                        try { native.setProjectOnLink(created.sessionId, key, visit.link) } catch (error: Exception) {
                            if (error is CancellationException) throw error
                        }
                    }
                    created
                }
                if (generation == gate.generation && state.value.overviewVisit() == visit) {
                    change { it.copy(sessions = listOf(session) + it.sessions.filterNot { existing -> existing.sessionId == session.sessionId }) }
                    select(session.sessionId)
                    refreshSessions()
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (generation == gate.generation && state.value.overviewVisit() == visit) failed(labelledError(statusText(R.string.connection_status_label_fork), error))
            } finally {
                if (gate.generation == generation) change { it.copy(creating = false) }
            }
        }
    }

    fun exactRewindAvailable(sessionId: String, generation: Long, requireReceipt: Boolean = true): Boolean {
        val native = core ?: return false
        val current = state.value
        val window = current.windows[sessionId] ?: return false
        val snapshot = window.snapshot ?: return false
        return current.online && current.generation == generation && gate.generation == generation &&
            window.generation == generation && snapshot.online && snapshot.canSubmit &&
            snapshot.runningTurnId == null && if (requireReceipt) {
                native.supportsExactRewriteReceipts()
            } else {
                native.supportsExactRewind()
            }
    }

    suspend fun supportsChatFiles(): Boolean {
        val native = core ?: return false
        return withContext(Dispatchers.IO) { native.supportsChatFiles() }
    }

    suspend fun saveChatFile(slot: ChatFileSlot, generation: Long, row: ChatFileDownload, destination: java.io.File) {
        val native = core ?: error("Nicht verbunden.")
        val current = state.value
        check(!slot.newChat && gate.generation == generation && ChatFileOwner.of(current) == slot.owner)
        val pinned = native.chatFileScope(current.profile.takeUnless { localBackend }, slot.id)
        try {
            withContext(Dispatchers.IO) {
                native.saveChatFile(pinned, row.itemId, row.index, row.file, destination.absolutePath)
            }
        } finally {
            pinned.destroy()
        }
    }

    fun submit(
        sessionId: String, generation: Long, attempt: DraftAttempt,
        cloudLibraryScope: uniffi.harw_mobile_ffi.MobileCloudLibraryScope? = null,
        files: List<DraftChatFile> = emptyList(),
        fileSlot: ChatFileSlot? = null,
        fileProgress: (String, ChatFilePhase, String?) -> Unit = { _, _, _ -> },
        result: (DraftResult) -> Unit,
    ): Boolean =
        runAction(sessionId, generation, SessionActionKind.Send, failure = { error ->
            result(DraftResult.Rejected(
                error.displayMessage(),
                // After these the host may have the message all the same.
                ambiguous = error is MobileException.Ambiguous || error is MobileException.Revoked ||
                    error is MobileException.Internal,
                retryable = error is MobileException.Disconnected,
            ))
        }) { native ->
            val receipt = if (files.isNotEmpty()) {
                val slot = requireNotNull(fileSlot)
                val current = state.value
                check(!slot.newChat && slot.id == sessionId && gate.generation == generation &&
                    ChatFileOwner.of(current) == slot.owner && files.readyFor(generation) && attempt.rewindBefore == null)
                val pinned = native.chatFileScope(current.profile.takeUnless { localBackend }, sessionId)
                val staged = mutableListOf<MobileStagedChatFile>()
                try {
                    for (file in files) {
                        fileProgress(file.id, ChatFilePhase.Uploading, null)
                        try {
                            val source = requireNotNull(file.localCopy)
                            staged += withContext(Dispatchers.IO) {
                                native.stageChatFile(pinned, source.absolutePath, file.name, file.mime)
                            }
                            fileProgress(file.id, ChatFilePhase.Uploaded, null)
                        } catch (error: Exception) {
                            if (error is CancellationException) throw error
                            val detail = error.displayMessage()
                            fileProgress(file.id, ChatFilePhase.Failed, detail)
                            // Only submit can leave the delivery of a message uncertain.
                            throw IllegalStateException(detail, error)
                        }
                    }
                    withContext(Dispatchers.IO) {
                        native.submitChatFiles(pinned, attempt.text, attempt.head, attempt.id, attempt.images, staged, cloudLibraryScope)
                    }
                } finally {
                    staged.forEach { it.destroy() }
                    pinned.destroy()
                }
            } else withContext(Dispatchers.IO) {
                if (cloudLibraryScope != null) {
                    native.submitCloudLibraryImages(cloudLibraryScope, sessionId, attempt.text, attempt.head, attempt.id, attempt.images)
                } else if (attempt.images.isEmpty() && attempt.rewindBefore == null) {
                    native.submit(sessionId, attempt.text, attempt.head, attempt.id)
                } else {
                    native.submitEdit(sessionId, attempt.text, attempt.head, attempt.id, attempt.images, attempt.rewindBefore)
                }
            }
            val outcome = when (receipt.outcome) {
                SubmitOutcome.ACCEPTED -> receipt.replacementItemId
                    ?.takeIf { attempt.rewindBefore != null && isDurableRewriteItemId(it) }
                    ?.let { DraftResult.ExactAccepted(it) } ?: DraftResult.Accepted
                SubmitOutcome.STALE -> DraftResult.Rejected(statusText(R.string.connection_status_draft_stale), retryable = true)
                SubmitOutcome.QUEUE_FULL -> DraftResult.Rejected(receipt.detail ?: statusText(R.string.connection_status_draft_queue_full), retryable = true)
                SubmitOutcome.DENIED -> DraftResult.Rejected(receipt.detail ?: statusText(R.string.connection_status_draft_denied))
                SubmitOutcome.BUSY -> DraftResult.Rejected(busyDraftMessage(receipt.detail, statusText(R.string.connection_status_session_busy)), retryable = true)
                SubmitOutcome.IN_FLIGHT -> DraftResult.Rejected(receipt.detail ?: statusText(R.string.connection_status_draft_in_flight), ambiguous = true)
            }
            if (receipt.outcome == SubmitOutcome.ACCEPTED) followUps.accepted(sessionId)
            result(outcome)
        }

    /**
     * Asks about a message whose delivery is unknown, with its original head. Only an acceptance is an
     * answer; everything else leaves the delivery unknown.
     */
    fun recheck(
        sessionId: String, generation: Long, attempt: DraftAttempt, result: (DraftResult) -> Unit,
    ): Boolean =
        runAction(sessionId, generation, SessionActionKind.Send, failure = { error ->
            result(DraftResult.Rejected(error.displayMessage(), ambiguous = true))
        }) { native ->
            val receipt = withContext(Dispatchers.IO) {
                native.recheckSubmit(sessionId, attempt.text, attempt.head, attempt.id, attempt.images)
            }
            val outcome = when (receipt.outcome) {
                SubmitOutcome.ACCEPTED -> DraftResult.Accepted
                SubmitOutcome.STALE -> DraftResult.Rejected(statusText(R.string.follow_up_check_stale), ambiguous = true)
                SubmitOutcome.QUEUE_FULL, SubmitOutcome.DENIED, SubmitOutcome.BUSY, SubmitOutcome.IN_FLIGHT ->
                    DraftResult.Rejected(receipt.detail ?: statusText(R.string.follow_up_check_open), ambiguous = true)
            }
            if (receipt.outcome == SubmitOutcome.ACCEPTED) followUps.accepted(sessionId)
            result(outcome)
        }

    suspend fun sessionMediaPreview(
        expectedProfile: ServerProfile?,
        expectedDevice: String?,
        expectedGeneration: Long?,
        expectedRewrite: UInt?,
        sessionId: String,
        itemId: String,
        index: UInt,
        expectedMedia: String,
        mode: uniffi.harw_mobile_ffi.MobileMediaPreviewMode,
    ): uniffi.harw_mobile_ffi.MobileMediaPreview {
        val native = core ?: return uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
        val generation = expectedGeneration ?: return uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
        val rewrite = expectedRewrite ?: return uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
        if (expectedMedia.isEmpty() || !isDurableRewriteItemId(itemId)) {
            return uniffi.harw_mobile_ffi.MobileMediaPreview.Unreadable
        }
        fun stillAttached(): Boolean {
            val current = state.value
            val window = current.windows[sessionId] ?: return false
            val snapshot = window.snapshot ?: return false
            if (native !== core || !current.online || current.generation != generation ||
                current.profile != expectedProfile || current.deviceNodeId != expectedDevice ||
                window.generation != generation || window.answerReloadPending || !snapshot.online ||
                snapshot.sessionId != sessionId || snapshot.head?.generation != rewrite
            ) return false
            // A per-row ordinal may only resolve the exact retained opaque
            // reference projected into that authorized message, never a new slot.
            val row = snapshot.transcript.singleOrNull { it.id == itemId } ?: return false
            return row.kind == uniffi.harw_mobile_ffi.TranscriptKind.USER &&
                row.images.getOrNull(index.toInt()) == expectedMedia
        }
        if (!stillAttached()) return uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
        // This only captures a witness under the native state lock. It must
        // happen before waiting on another dispatcher or issuing any RPC.
        val pinned = try {
            native.mediaPreviewScope(expectedProfile, sessionId)
        } catch (_: MobileException.Denied) {
            return uniffi.harw_mobile_ffi.MobileMediaPreview.Denied
        } catch (_: MobileException.Revoked) {
            return uniffi.harw_mobile_ffi.MobileMediaPreview.Denied
        } catch (_: MobileException) {
            return uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
        }
        try {
            if (!stillAttached()) return uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
            val result = withContext(Dispatchers.IO) { native.mediaPreview(pinned, itemId, index, mode) }
            return if (stillAttached()) result else uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
        } finally {
            pinned.destroy()
        }
    }

    suspend fun archiveMediaPreview(
        expected: ArchiveAttachment,
        checkpointId: String,
        row: ArchiveRowLocator,
        index: UInt,
        mode: uniffi.harw_mobile_ffi.MobileMediaPreviewMode,
    ): uniffi.harw_mobile_ffi.MobileMediaPreview {
        val sessionId = expected.scope.sessionId
        val active = archiveBinding(sessionId)?.takeIf { it.attachment == expected }
            ?: return uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
        val result = withContext(Dispatchers.IO) {
            active.native.archiveMediaPreview(
                active.scope, sessionId, checkpointId,
                uniffi.harw_mobile_ffi.MobileArchiveRowLocator(row.sequence, row.itemId), index, mode,
            )
        }
        return if (archiveBinding(sessionId) == active) result
        else uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
    }

    /** Setzt eine durch Neustart unterbrochene Session fort; `true` bei Erfolg. */
    suspend fun resumeSession(sessionId: String): Boolean {
        val native = core ?: return false
        return withContext(Dispatchers.IO) {
            try {
                native.resumeSession(sessionId)
                true
            } catch (_: Exception) {
                false
            }
        }
    }

    suspend fun diagnostics(command: DiagnosticCommand): DiagnosticView? {
        val native = core ?: return null
        val view = withContext(Dispatchers.IO) {
            when (command) {
                DiagnosticCommand.Refresh -> Unit
                DiagnosticCommand.Clear -> native.diagnosticsClear()
                is DiagnosticCommand.Set -> native.diagnosticsSetLevel(command.domain, command.level)
                is DiagnosticCommand.Trace -> native.diagnosticsEnableTrace(command.domain)
            }
            DiagnosticView(native.diagnosticsSnapshot(), uniffi.harw_mobile_ffi.Domain.entries.associateWith {
                native.diagnosticsLevel(it)
            })
        }
        return view.takeIf { core === native }
    }

    suspend fun apiImageEditChoices(): List<uniffi.harw_mobile_ffi.ApiImageEditChoice> {
        if (!localBackend) return emptyList()
        val native = core ?: return emptyList()
        return withContext(Dispatchers.IO) { native.apiImageEditChoices() }
    }

    suspend fun prepareApiImageEdit(
        choice: uniffi.harw_mobile_ffi.ApiImageEditChoice,
        png: ByteArray,
        instruction: String,
    ): uniffi.harw_mobile_ffi.ApiImageEditDraft {
        check(localBackend) { "Bildbearbeitung ist nicht im Cloud-Chat verfügbar" }
        val native = core ?: error("Lokaler Host ist nicht verbunden")
        // Caller owns the native preview handle and dispatches preparation off the UI thread.
        return native.prepareApiImageEdit(choice, png, instruction)
    }

    suspend fun confirmApiImageEdit(
        draft: uniffi.harw_mobile_ffi.ApiImageEditDraft,
        explicitlySynchronous: Boolean,
    ): uniffi.harw_mobile_ffi.ApiImageEditAsset {
        check(localBackend) { "Bildbearbeitung ist nicht im Cloud-Chat verfügbar" }
        val native = core ?: error("Lokaler Host ist nicht verbunden")
        return withContext(Dispatchers.IO) { native.confirmApiImageEdit(draft, explicitlySynchronous) }
    }

    suspend fun apiVisionChoices(): List<uniffi.harw_mobile_ffi.ApiVisionChoice> {
        if (!localBackend) return emptyList()
        val native = core ?: return emptyList()
        return withContext(Dispatchers.IO) { native.apiVisionChoices() }
    }

    suspend fun apiVisionDescribe(
        choice: uniffi.harw_mobile_ffi.ApiVisionChoice,
        image: uniffi.harw_mobile_ffi.PromptImage,
    ): String {
        check(localBackend) { "Keine lokale API-Bildroute verfügbar" }
        val native = core ?: error("Lokaler Host ist nicht verbunden")
        return native.apiVisionDescribe(choice, image)
    }

    suspend fun apiVisionObserve(
        choice: uniffi.harw_mobile_ffi.ApiVisionChoice,
        image: uniffi.harw_mobile_ffi.PromptImage,
    ): uniffi.harw_mobile_ffi.ApiVisionObservation {
        check(localBackend) { "Keine lokale API-Bildroute verfügbar" }
        val native = core ?: error("Lokaler Host ist nicht verbunden")
        return native.apiVisionObserve(choice, image)
    }

    suspend fun withAutoTitle(
        expectedProfile: ServerProfile?,
        expectedGeneration: Long,
        sessionId: String,
        generate: suspend (List<uniffi.harw_mobile_ffi.AutoTitleSeedPair>) -> String?,
    ) {
        val native = core ?: return
        fun current(): Boolean = state.value.let {
            core === native && it.online && it.profile == expectedProfile && it.generation == expectedGeneration &&
                it.windows[sessionId]?.generation == expectedGeneration
        }
        if (!current()) return
        // This native method only captures the current link and must stay before dispatch.
        val access = native.autoTitleAccess(sessionId, expectedProfile) ?: return
        try {
            if (!current()) return
            val pairs = withContext(Dispatchers.IO) { native.autoTitleSeed(access) } ?: return
            if (!current()) return
            val title = generate(pairs) ?: return
            if (!current()) return
            val outcome = withContext(Dispatchers.IO) { native.publishAutoTitle(access, title) }
            if (current() && outcome == uniffi.harw_mobile_ffi.AutoTitlePublication.APPLIED) {
                refreshSessions()
                refreshProjectSessions()
            }
        } finally {
            access.destroy()
        }
    }

    suspend fun sessionTitleLocalModels(): List<uniffi.harw_mobile_ffi.SessionTitleLocalChoice> {
        if (!localBackend) return emptyList()
        val native = core ?: return emptyList()
        return withContext(Dispatchers.IO) { native.sessionTitleLocalChoices() }
    }

    suspend fun generateLocalSessionTitle(
        choice: uniffi.harw_mobile_ffi.SessionTitleLocalChoice,
        pairs: List<uniffi.harw_mobile_ffi.SessionTitleTurn>,
    ): String {
        check(localBackend) { "Das gewählte Titelmodell ist nicht lokal geladen." }
        val native = core ?: error("Das gewählte Titelmodell ist nicht lokal geladen.")
        return withContext(Dispatchers.IO) { native.sessionTitleGenerateLocal(choice, pairs) }
    }

    suspend fun localVisionChoices(): List<uniffi.harw_mobile_ffi.LocalVisionChoice> {
        check(localBackend) { "Kein lokales Modell verfügbar" }
        val native = core ?: error("Lokaler Host ist nicht verbunden")
        return withContext(Dispatchers.IO) { native.localVisionChoices() }
    }

    suspend fun localVisionDescribe(
        choice: uniffi.harw_mobile_ffi.LocalVisionChoice,
        images: List<uniffi.harw_mobile_ffi.LocalVisionImage>,
        progress: uniffi.harw_mobile_ffi.LocalVisionProgress,
    ) {
        check(localBackend) { "Kein lokales Modell verfügbar" }
        val native = core ?: error("Lokaler Host ist nicht verbunden")
        // UniFFI serializes the bounded image payload before yielding to the Rust future.
        withContext(Dispatchers.IO) { native.localVisionDescribe(choice, images, progress) }
    }

    suspend fun hybridVisionChoices(): List<uniffi.harw_mobile_ffi.HybridVisionChoice> {
        check(localBackend) { "Cloud-Bildanalyse ist nur im lokalen Chat verfügbar" }
        val native = core ?: error("Lokaler Chat ist nicht verbunden")
        return withContext(Dispatchers.IO) { native.hybridVisionChoices() }
    }

    suspend fun hybridVisionReply(
        choice: uniffi.harw_mobile_ffi.HybridVisionChoice,
        images: List<uniffi.harw_mobile_ffi.PromptImage>,
        question: String,
        progress: uniffi.harw_mobile_ffi.HybridVisionProgress,
    ): String {
        check(localBackend) { "Cloud-Bildanalyse ist nur im lokalen Chat verfügbar" }
        val native = core ?: error("Lokaler Chat ist nicht verbunden")
        return native.hybridVisionReply(choice, images, question, progress)
    }

    /** Nimmt der aktive Host Bilder am Prompt an (Feature `images`)? */
    suspend fun supportsImages(): Boolean {
        val native = core ?: return false
        return withContext(Dispatchers.IO) { native.supportsImages() }
    }

    /** Upload progress of the images of one message; `null` while none is being uploaded. */
    suspend fun promptImageProgress(clientMessageId: String): uniffi.harw_mobile_ffi.PromptImageProgress? {
        val native = core ?: return null
        return withContext(Dispatchers.IO) { native.promptImageProgress(clientMessageId) }
    }

    /** Stoppt einen Kind-Agenten (`/agent stop <id>`); `onDone(null)` bei Erfolg, sonst ein lokalisierter Fehlertext. */
    fun stopAgent(sessionId: String, agentId: String, onDone: (String?) -> Unit) =
        stopTarget(onDone) { it.stopAgent(sessionId, agentId, newMsgId()) }

    /** Bricht einen Hintergrund-Job ab (`/jobs stop <id>`); `onDone(null)` bei Erfolg, sonst ein lokalisierter Fehlertext. */
    fun cancelJob(sessionId: String, workId: String, onDone: (String?) -> Unit) =
        stopTarget(onDone) { it.cancelJob(sessionId, workId, newMsgId()) }

    /**
     * Globale Jobs-/Agenten-Uebersicht (Wire-Feature `overview`): fuehrt `call` auf einem IO-Thread gegen den
     * nativen Kern dieser Verbindung aus. Fehler kommen als `Result.failure` mit Anzeigetext zurueck; `cause` ist der
     * Fehler des Kerns und fehlt, wenn die Ansicht nicht mehr zur Verbindung passt.
     */
    suspend fun <T> overviewCall(visit: OverviewVisit, call: (MobileCore, String) -> T): Result<T> {
        fun unavailable() = Result.failure<T>(
            IllegalStateException(context.getString(R.string.harw_route_profile_changed)),
        )
        val native = core ?: return unavailable()
        fun current() = core === native && gate.generation == visit.generation && state.value.overviewVisit() == visit
        if (!current()) return unavailable()
        val result: Result<T> = withContext(Dispatchers.IO) {
            try {
                if (state.value.overviewVisit() != visit) return@withContext unavailable()
                Result.success(call(native, visit.link))
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                Result.failure(IllegalStateException(error.displayMessage(), error))
            }
        }
        return if (current()) result else unavailable()
    }

    /** Neue Idempotenz-Kennung fuer eine schreibende Uebersichts-Aktion. */
    fun overviewMsgId(): String = newMsgId()

    private fun stopTarget(onDone: (String?) -> Unit, call: (MobileCore) -> ManageRunResult) {
        val generation = gate.generation
        val native = core
        if (generation == null || native == null) {
            onDone(statusText(R.string.connection_status_not_connected))
            return
        }
        scope.launch {
            val failure = try {
                val result = withContext(Dispatchers.IO) { call(native) }
                when {
                    result.ok && result.effect != ManageEffect.REFUSED -> null
                    else -> result.text.ifBlank { statusText(R.string.connection_status_host_refused) }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                error.displayMessage()
            }
            if (generation == gate.generation) onDone(failure)
        }
    }

    fun interrupt(sessionId: String, generation: Long, turnId: String) {
        val window = state.value.windows[sessionId] ?: return
        if (window.snapshot?.runningTurnId != turnId || window.stoppingTurnId == turnId) return
        // Also after the link closed: a retained window would otherwise keep "Stopping" for this turn.
        fun answered(accepted: Boolean, error: String?) {
            change { current ->
                val shown = current.windows[sessionId] ?: return@change current
                current.copy(windows = current.windows + (sessionId to shown.afterStop(turnId, accepted, error)))
            }
        }
        val admitted = runAction(sessionId, generation, SessionActionKind.Interrupt, failure = { error ->
            answered(
                accepted = false,
                if (error is MobileException.Ambiguous) statusText(R.string.follow_up_stop_unconfirmed)
                else error.displayMessage(),
            )
        }) { native ->
            val outcome = withContext(Dispatchers.IO) { native.interruptTurn(sessionId, turnId) }
            answered(outcome == MobileInterruptOutcome.ACCEPTED, stopNotice(outcome)?.let { statusText(it) })
            if (outcome != MobileInterruptOutcome.ACCEPTED && gate.generation == generation) {
                // The shown turn may be out of date.
                events.statusChanged()
                refreshSessions()
            }
        }
        if (!admitted) return
        change { current ->
            val shown = current.windows[sessionId] ?: return@change current
            current.copy(windows = current.windows + (sessionId to shown.copy(stoppingTurnId = turnId)))
        }
        // Whoever stops a reply wants to decide what comes next, whatever the host answers.
        followUps.pause(sessionId)
    }

    fun decide(
        sessionId: String,
        generation: Long,
        approvalId: String,
        decision: ApprovalDecision,
        reviewed: MobileApproval? = null,
    ): Boolean {
        val approval = state.value.currentApproval(sessionId, generation, approvalId) ?: return false
        if (decision !in approval.decisions || reviewed != null && reviewed != approval) return false
        return runAction(sessionId, generation, SessionActionKind.Decide) { native ->
            val receipt = withContext(Dispatchers.IO) {
                if (state.value.currentApproval(sessionId, generation, approvalId) != approval) {
                    return@withContext null
                }
                native.decide(sessionId, approvalId, decision)
            }
            if (receipt == null) {
                approvalFailure(sessionId, generation, context.harwDisplayContext().getString(R.string.review_gone))
                return@runAction
            }
            if (gate.generation != generation || receipt.outcome == ApprovalOutcome.RESOLVED) return@runAction
            val detail = receipt.detail ?: when (receipt.outcome) {
                ApprovalOutcome.ALREADY_RESOLVED -> context.harwDisplayContext().getString(R.string.review_done)
                ApprovalOutcome.EXPIRED -> context.harwDisplayContext().getString(R.string.review_timeout)
                ApprovalOutcome.DENIED -> context.harwDisplayContext().getString(R.string.review_refused)
                ApprovalOutcome.RESOLVED -> error("Successful decisions are handled above")
            }
            windowError(sessionId, detail)
        }
    }

    private fun currentChatApproval(sessionId: String, generation: Long, response: ChatApprovalResponse): Boolean {
        val current = state.value
        return current.currentApproval(sessionId, generation, response.request.id) == response.request &&
            current.windows[sessionId]?.snapshot?.approvalVisit == response.visit &&
            response.decision in response.request.decisions
    }

    fun pinChatApproval(
        sessionId: String,
        generation: Long,
        response: ChatApprovalResponse,
    ): MobileApprovalAuthorization? {
        val native = core ?: return null
        if (!currentChatApproval(sessionId, generation, response) ||
            SessionAction(sessionId, SessionActionKind.Decide) in state.value.pendingActions
        ) return null
        return try {
            native.pinApprovalAuthorizationForVisit(
                sessionId, response.request.id, response.decision, response.reply, response.visit,
            )
        } catch (error: Exception) {
            approvalFailure(sessionId, generation, error.displayMessage())
            null
        }
    }

    fun respondToChatApproval(
        sessionId: String,
        generation: Long,
        response: ChatApprovalResponse,
        authorization: MobileApprovalAuthorization,
    ): Boolean {
        if (!currentChatApproval(sessionId, generation, response)) return false
        return runAction(
            sessionId, generation, SessionActionKind.Decide,
            finished = authorization::destroy,
        ) { native ->
            val receipt = withContext(Dispatchers.IO) {
                if (!currentChatApproval(sessionId, generation, response)) return@withContext null
                native.respondPinnedApproval(authorization)
            }
            if (gate.generation != generation || receipt?.outcome == ApprovalOutcome.RESOLVED) return@runAction
            val detail = receipt?.detail ?: when (receipt?.outcome) {
                ApprovalOutcome.ALREADY_RESOLVED -> context.harwDisplayContext().getString(R.string.review_done)
                ApprovalOutcome.EXPIRED -> context.harwDisplayContext().getString(R.string.review_timeout)
                ApprovalOutcome.DENIED -> context.harwDisplayContext().getString(R.string.review_refused)
                else -> context.harwDisplayContext().getString(R.string.review_gone)
            }
            windowError(sessionId, detail)
        }
    }

    fun approvalFailure(sessionId: String, generation: Long, detail: String) {
        if (generation == gate.generation && state.value.windows[sessionId]?.generation == generation) {
            windowError(sessionId, detail)
        }
    }

    private fun runAction(
        sessionId: String,
        generation: Long,
        kind: SessionActionKind,
        failure: ((Exception) -> Unit)? = null,
        finished: (() -> Unit)? = null,
        action: suspend (MobileCore) -> Unit,
    ): Boolean {
        val native = core ?: return false
        val window = state.value.windows[sessionId] ?: return false
        val snapshot = window.snapshot ?: return false
        if (window.generation != generation || !snapshot.online) return false
        val allowed = when (kind) {
            SessionActionKind.Send -> snapshot.canSubmit
            SessionActionKind.Interrupt -> snapshot.canInterrupt
            SessionActionKind.Decide -> snapshot.canApprove
        }
        if (!allowed) return false
        val key = SessionAction(sessionId, kind)
        val ticket = gate.begin(generation, key) ?: return false
        windowError(sessionId, null)
        change { it.copy(pendingActions = it.pendingActions + key) }
        val job = commands.launch {
            try {
                action(native)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (failure != null) {
                    failure(error)
                } else if (gate.generation == generation) {
                    windowError(sessionId, error.displayMessage())
                }
            } finally {
                if (gate.finish(ticket)) change { it.copy(pendingActions = it.pendingActions - key) }
            }
        }
        if (finished != null) job.invokeOnCompletion { finished() }
        return true
    }

    private fun watchNetwork() {
        if (networkCallback != null) return
        val manager = connectivity ?: return
        val callback = object : ConnectivityManager.NetworkCallback() {
            private val networks = DefaultNetworkTracker<Network>()

            override fun onLost(network: Network) {
                val owner = this
                scope.launch {
                    if (networkCallback !== owner || !networks.lost(network)) return@launch
                    dodNetworkEpoch++
                    core?.networkRouteChanged()
                }
            }

            override fun onAvailable(network: Network) {
                val owner = this
                scope.launch {
                    if (networkCallback !== owner) return@launch
                    if (networks.changed(network)) {
                        dodNetworkEpoch++
                        core?.networkRouteChanged()
                    }
                    if (!localBackend) cloudTransfers.networkAvailable()
                    networkAvailable()
                }
            }
        }
        try {
            manager.registerDefaultNetworkCallback(callback)
            networkCallback = callback
        } catch (error: Exception) {
            Log.w("HarwConnection", "network callback unavailable", error)
        }
    }

    private fun unwatchNetwork() {
        val callback = networkCallback ?: return
        networkCallback = null
        try {
            connectivity?.unregisterNetworkCallback(callback)
        } catch (_: Exception) {
        }
    }

    internal fun networkAvailable() {
        val s = state.value
        if (!s.canSetUp || (!localBackend && (!s.profileReady || readManualDisconnect(context)))) return
        val route = if (localBackend) null else chatRoute(s) ?: return
        val epoch = lifecycle
        fun current(): Boolean {
            val now = state.value
            return epoch == lifecycle && now.canSetUp && !now.stopping &&
                (localBackend || (now.profile == s.profile && now.profileVisit() == s.profileVisit() &&
                    !readManualDisconnect(context) && chatRoute(now) == route))
        }
        when (networkSignal(s.phase, s.stopping, s.forgetting, s.profile != null)) {
            NetworkSignal.None -> return
            NetworkSignal.Nudge -> {
                if (networkJob?.isActive == true) return
                networkJob = scope.launch {
                    val native = core ?: return@launch
                    if (current()) runCatching { withContext(Dispatchers.IO) { native.networkAvailable() } }
                }
            }
            NetworkSignal.Restart -> {
                if (networkJob?.isActive == true) return
                networkJob = scope.launch {
                    val native = core ?: return@launch
                    val status = try {
                        withContext(Dispatchers.IO) {
                            if (!localBackend && s.profile != null) {
                                val managed = storageLock.withLock {
                                    check(store.readSessionProfiles().active == s.profileCatalog.active)
                                    onionRollover.mount(native, s.profile)
                                }
                                if (!withContext(Dispatchers.Main.immediate) { current() }) return@withContext null
                                if (managed || route == RoutePreference.ONION) {
                                    native.setProfileRoutePreference(s.profile, RoutePreference.ONION)
                                }
                            }
                            native.networkAvailable()
                            native.status()
                        }
                    } catch (error: Exception) {
                        if (error is CancellationException) throw error
                        if (error is MobileException.Revoked && current()) invalidate()
                        return@launch
                    }
                    if (status == null || !current()) return@launch
                    if (status.phase in setOf(
                            ConnectionPhase.CONNECTING, ConnectionPhase.CONNECTED, ConnectionPhase.RECONNECTING,
                        )
                    ) {
                        val request = ++lifecycle
                        applyStatus(status)
                        startPolling(native, request)
                    } else {
                        applyStatus(status)
                    }
                }
            }
        }
    }

    private fun startPolling(native: MobileCore, request: Long) {
        presenceJob = scope.launch {
            while (isActive && request == lifecycle) {
                val status = withContext(Dispatchers.IO) { native.status() }
                if (request != lifecycle) break
                applyStatus(status)
                if (status.phase in setOf(ConnectionPhase.DISCONNECTED, ConnectionPhase.FAILED, ConnectionPhase.REVOKED)) break
                if (status.phase == ConnectionPhase.CONNECTED) refreshWindows(native, request)
                events.awaitStatus(1_000)
            }
        }
        listLoop = scope.launch {
            while (isActive && request == lifecycle && state.value.hasConnection) {
                refreshSessions()
                refreshProjects()
                // Session events still wake this loop immediately. Avoid issuing full
                // remote directory reads every three seconds when nothing has changed.
                events.awaitSessions(15_000)
            }
        }
    }

    private suspend fun refreshWindows(native: MobileCore, request: Long) {
        val generation = gate.generation ?: return
        val now = SystemClock.elapsedRealtime()
        val windows = observers.keys.filterNot { it in detaching }.map { id ->
            // Opening again starts a reader that has ended and changes nothing for a live one. It also
            // wakes this loop, so a chat that stays offline is opened at most once per second.
            val attached = id in opened && readers[id] == generation &&
                (state.value.windows[id]?.snapshot?.online == true || openedAt[id]?.let { now - it < 1_000L } == true)
            if (!attached) openedAt[id] = now
            Triple(id, attached, attachmentReadEpochs.begin(id))
        }
        if (windows.isEmpty()) return
        val results = try {
            withContext(Dispatchers.IO) {
                windows.map { (id, attached, ticket) ->
                    Triple(id, ticket, try {
                        Result.success(
                            (if (attached) native.snapshot(id) else native.openSession(id)).let { snap ->
                                (if (localBackend) hostReviews.decorate(native, id, snap) else snap) to runCatching { native.sessionHolder(id) }.getOrNull()
                            },
                        )
                    } catch (error: Exception) {
                        if (error is CancellationException) throw error
                        Result.failure(error)
                    })
                }
            }
        } catch (error: CancellationException) {
            for ((id, _, ticket) in windows) attachmentReadEpochs.finish(id, ticket)
            throw error
        }
        val current = results.filter { (id, ticket, _) -> attachmentReadEpochs.finish(id, ticket) }
        if (request != lifecycle || gate.generation != generation || current.isEmpty()) return
        val updates = state.value.windows.toMutableMap()
        val read = windows.filter { it.second }.map { it.first }.toSet()
        for ((id, _, result) in current) {
            if (id in detaching) continue
            val snapshot = result.getOrNull()?.first
            val holder = result.getOrNull()?.second
            if (snapshot != null) {
                opened.add(id)
                if (id !in read) readers[id] = generation
            } else if (id in read) {
                // The core no longer knows this reader, so the next pass opens it.
                opened.remove(id)
                readers.remove(id)
            }
            if (id !in observers) {
                if (id !in detachJobs) detachSession(id)
                continue
            }
            val previous = updates[id] ?: WindowState()
            updates[id] = if (snapshot != null) {
                previous.withCurrentAttachment(snapshot, generation, holder)
            } else {
                previous.copy(generation = null, error = result.exceptionOrNull()?.displayMessage())
            }
        }
        change { it.copy(windows = updates) }
        // A failed read reports nothing. Data that is not shown is what the diagnosis looks for.
        val shown = shownSession() ?: return
        if (shown in detaching) return
        current.firstOrNull { it.first == shown }?.third?.getOrNull()?.let { publishScreen(native, shown, it.first) }
    }

    private fun applyStatus(status: ConnectionStatus) {
        if (status.phase == ConnectionPhase.REVOKED) {
            invalidate()
            return
        }
        if (status.phase == ConnectionPhase.CONNECTED) {
            if (status.route == ConnectionRoute.ONION && state.value.phase != ConnectionPhase.CONNECTED) {
                Log.i("HarwOnion", "Authenticated session.hello completed over Onion")
            }
            if (gate.generation == null) gate.open()
        } else {
            closeGate()
        }
        change {
            it.connectionStatus(status.phase, status.detail, status.canCreate, gate.generation)
                .routeStatus(status.route, status.tor)
                .copy(attempt = status.attempt, nextRetryAtMs = status.nextRetryAtMs,
                    dodLinkGeneration = status.dodLinkGeneration, overviewLink = status.overviewLink)
        }
    }

    private fun invalidate() {
        unwatchNetwork()
        if (state.value.phase == ConnectionPhase.REVOKED) return
        if (!localBackend) {
            dodWake.retire()
            HarwVpnService.withdrawChatRoute(state.value.profileVisit())
            CloudFileHandoff.withdrawAll(context)
        }
        clearSessionActions()
        clearArchiveAccess()
        change {
            it.invalidated(statusText(
                if (it.workerProfile) R.string.connection_status_worker_not_authorized
                else R.string.connection_status_server_not_authorized,
            ))
        }
        if (!localBackend) {
            // Rare, security-sensitive retirement: fence and destroy the display cache before returning.
            CloudDirectoryCache.clear(context)
            HostTools.changed()
        }
    }

    private fun beginForgetSetup() {
        unwatchNetwork()
        if (state.value.forgetting) return
        if (!localBackend) {
            dodWake.retire()
            CloudFileHandoff.withdrawAll(context)
            FleetRoleSession.stop()
            HostTools.withdraw()
            cloudTransfers.stop()
        }
        clearSessionActions()
        clearArchiveAccess()
        setupJob?.cancel()
        change { it.forgetSetup(statusText(R.string.connection_status_removing_setup)) }
        if (!localBackend) CloudDirectoryCache.clear(context)
        purgeSetup()
    }

    private fun clearArchiveAccess() {
        archiveControllers.clear()
        archiveCore = null
    }

    private fun clearSessionActions() {
        followUps.reset()
        ++lifecycle
        gate.close()
        accountJob?.cancel()
        opened.clear()
        readers.clear()
        openedAt.clear()
        if (localBackend) hostReviews.clear()
        detachJobs.values.forEach(Job::cancel)
        detachJobs.clear()
    }

    private fun purgeSetup() {
        scope.launch {
            // The standing diagnosis uses the identity that is erased below.
            if (!localBackend) endpointAccess.standing.detach().join()
            // Setup erasure can only wait on local storage writes before erasing the
            // identity. Native RPCs and Android document providers can finish later.
            val storageFailed = setupRemovalFailed {
                withContext(Dispatchers.IO) {
                    storageLock.withLock {
                        cloudFilePins.clearCache()
                        store.purgeSetup()
                        if (!routePrefs.edit().clear().commit()) error("route preference not cleared")
                    }
                }
            }
            setupJob?.cancelAndJoin()
            connectJob?.join()
            presenceJob?.cancelAndJoin()
            listLoop?.cancelAndJoin()
            refreshJob?.cancelAndJoin()
            accountJob?.cancelAndJoin()
            commands.coroutineContext[Job]?.children?.toList()?.joinAll()
            // Before the core goes: open transfers delete their files with its runtime.
            val transfersFailed = !localBackend && setupRemovalFailed { cloudTransfers.erase() }
            val native = coreLock.withLock { core.also { core = null } }
            val disposalFailed = setupRemovalFailed {
                withContext(Dispatchers.IO) {
                    native?.let {
                        it.clearListener()
                        it.destroy()
                    }
                }
            }
            if (storageFailed || transfersFailed || disposalFailed) {
                change {
                    it.copy(
                        forgetting = false,
                        detail = null,
                        cleanupError = statusText(R.string.connection_status_setup_removal_failed),
                    )
                }
            } else {
                change {
                    it.copy(
                        hasSavedSetup = false,
                        forgetting = false,
                        forgetRequired = false,
                        detail = statusText(R.string.connection_status_setup_removed),
                    )
                }
                // The assistant now hears that there is no host.
                if (!localBackend) HostTools.changed()
            }
        }
    }

    private suspend fun setupRemovalFailed(remove: suspend () -> Unit): Boolean = try {
        remove()
        false
    } catch (error: Exception) {
        if (error is CancellationException) throw error
        true
    }

    private fun closeGate() {
        gate.close()
        accountJob?.cancel()
        // Capabilities, drafts and pending device approvals belong to the closed link.
        change {
            val manage = it.manage.disconnected()
            it.copy(
                generation = null, pendingActions = emptySet(), chatgpt = ChatgptAccountState(),
                manage = if (manage.uiaModelUnconfirmed) {
                    manage.copy(stepUpError = statusText(R.string.connection_status_uia_model_unconfirmed))
                } else manage,
            )
        }
    }

    internal suspend fun fleetCore(): MobileCore {
        check(!localBackend && !state.value.forgetting && !state.value.forgetRequired) {
            statusText(R.string.connection_status_fleet_identity_unavailable)
        }
        return loadCore(requireSavedIdentity = true)
    }

    private suspend fun loadCore(requireSavedIdentity: Boolean = false): MobileCore = coreLock.withLock {
        if (requireSavedIdentity) withContext(Dispatchers.IO) {
            storageLock.withLock {
                check(store.hasSavedIdentity() && !store.hasPendingReset()) {
                    statusText(R.string.connection_status_enroll_first)
                }
            }
        }
        val nativeCore = core ?: withContext(Dispatchers.IO) {
            val privateKey = storageLock.withLock {
                if (requireSavedIdentity) check(store.hasSavedIdentity() && !store.hasPendingReset())
                store.loadOrGenerateIdentity { generateIdentity(DeviceLabel).privateKey }
            }
            try {
                val native = MobileCore(privateKey, DeviceLabel)
                native.setListener(events)
                if (!localBackend) try {
                    native.setTorDirectories(File(context.noBackupFilesDir, "tor/state").path, File(context.cacheDir, "tor").path)
                } catch (error: MobileException) {
                    // Only the onion route needs Tor storage; direct connections must keep working.
                    Log.w(LogTag, "Tor storage is unavailable; the onion route will fail", error)
                }
                native to native.enrollment().nodeId
            } finally {
                privateKey.fill(0)
            }
        }.let { (native, nodeId) ->
            core = native
            // The core can be loaded on another thread.
            scope.launch { announceScreen() }
            if (!localBackend) endpointAccess.standing.attach(native, context.noBackupFilesDir)
            change { it.copy(deviceNodeId = nodeId, hasSavedSetup = true) }
            native
        }
        // Files can keep the shared core and active Onion tickets with no
        // main session. Watch for network changes for the core's lifetime.
        if (!localBackend && !state.value.forgetting && state.value.phase != ConnectionPhase.REVOKED) {
            watchNetwork()
        }
        nativeCore
    }

    private fun setup(label: String, onSuccess: (() -> Unit)? = null, action: suspend () -> Unit) {
        if (!state.value.canSetUp) return
        change { it.copy(setupError = null, setupNotice = null, setupPending = true) }
        setupJob = scope.launch {
            var succeeded = false
            try {
                action()
                succeeded = true
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                change { it.copy(setupError = labelledError(label, error)) }
            } finally {
                change { it.copy(setupPending = false) }
                // Also after an error: a profile can be saved or removed already.
                if (!localBackend) {
                    cloudTransfers.hostsChanged()
                    HostTools.changed()
                }
            }
            if (succeeded) onSuccess?.invoke()
        }
    }

    private inner class CloudTransferLink : CloudTransferPort {
        private fun usable() = !localBackend &&
            state.value.let { !it.setupPending && !it.forgetting && !it.forgetRequired }

        override suspend fun settled() {
            state.first { !it.setupPending }
        }

        override suspend fun core(): MobileCore? {
            if (!usable()) return null
            val enrolled = withContext(Dispatchers.IO) {
                storageLock.withLock { store.hasSavedIdentity() && !store.hasPendingReset() }
            }
            if (!enrolled || !usable()) return null
            // Transfers of an erased device must never create a new identity.
            return loadCore(requireSavedIdentity = true).takeIf { usable() }
        }

        override suspend fun hosts(core: MobileCore): CloudHostSet = withContext(Dispatchers.IO) {
            val device = core.enrollment().nodeId
            val hosts = storageLock.withLock {
                // An erased or half erased setup must not look like a device without any hosts.
                check(usable() && store.hasSavedIdentity() && !store.hasPendingReset())
                val catalog = store.readSessionProfiles()
                val saved = catalog.rows.associateWith(::parseRememberedProfile)
                val active = catalog.active?.let { saved.getValue(it) }
                cloudHostSet(
                    active, saved.values.toList(), savedFilePins(store.readFilePins()),
                    active?.let { device + "/" + it.chatgptGatewayScope() }, device,
                )
            }
            val unverified = mutableSetOf<String>()
            for (host in hosts) {
                try {
                    onionRollover.mount(core, host.target)
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    unverified += host.target.serverNodeId
                }
            }
            CloudHostSet(hosts, unverified)
        }
    }

    /** Storage takes the shared lock, which is never held during a network call. */
    private inner class FollowUpLink : FollowUpPort {
        override val state: StateFlow<WorkspaceState> get() = this@HarwConnection.state
        override val summaryRequests: Long get() = this@HarwConnection.summaryRequests

        override fun submit(
            sessionId: String, generation: Long, attempt: DraftAttempt, result: (DraftResult) -> Unit,
        ): Boolean = this@HarwConnection.submit(sessionId, generation, attempt, result = result)

        override fun recheck(
            sessionId: String, generation: Long, attempt: DraftAttempt, result: (DraftResult) -> Unit,
        ): Boolean = this@HarwConnection.recheck(sessionId, generation, attempt, result)

        override fun retain(sessionId: String, epoch: Long) {
            observe(sessionId, epoch)
            events.statusChanged()
        }

        override fun release(sessionId: String, epoch: Long) = unobserve(sessionId, epoch)

        override fun text(id: Int): String = statusText(id)

        override suspend fun load(key: FollowUpKey): FollowUpLoad = withContext(Dispatchers.IO) {
            storageLock.withLock { store.followUps.load(key) }
        }

        override suspend fun save(key: FollowUpKey, queue: FollowUpQueue) {
            val reset = followUps.resets
            withContext(Dispatchers.IO) {
                storageLock.withLock {
                    // A write that waited here must not bring back what a removed profile left behind.
                    check(reset == followUps.resets && !store.hasPendingReset())
                    store.followUps.save(key, queue)
                }
            }
        }

        override suspend fun delete(key: FollowUpKey) = withContext(Dispatchers.IO) {
            storageLock.withLock { store.followUps.delete(key) }
        }
    }

    private fun windowError(id: String, error: String?) {
        change { it.copy(windows = it.windows + (id to (it.windows[id] ?: WindowState()).copy(error = error))) }
    }

    /** Status texts follow the app's own language choice, which the application context does not carry. */
    private fun statusText(@StringRes id: Int, vararg args: Any): String =
        context.harwDisplayContext().getString(id, *args)

    @Suppress("UNUSED_PARAMETER")
    private fun chatgptText(@StringRes id: Int, english: String): String = statusText(id)

    /** Registration steps fail with English text; show it in the app's language instead. */
    private inline fun <T> siwcStep(@StringRes id: Int, block: () -> T): T = try {
        block()
    } catch (_: SiwcFailure) {
        throw SiwcFailure(statusText(id))
    }

    private fun labelledError(label: String, error: Throwable): String =
        statusText(R.string.connection_status_labelled_error, label, error.displayMessage())

    private fun Throwable.displayMessage(): String = displayMessageIn(context.harwDisplayContext())

    /** The shown notifications belong to the profile that was left. Only a revocation ends its consents. */
    private fun leavePersonalUiaAlerts(before: WorkspaceState, next: WorkspaceState) {
        personalUiaAlertReferences.clear()
        personalUiaAlertTarget = null
        context.getSystemService(NotificationManager::class.java)?.let(::withdrawPersonalUiaAlerts)
        if (next.phase == ConnectionPhase.REVOKED) scope.launch { clearPersonalUiaAlerts(context, before) }
    }

    private inline fun change(transform: (WorkspaceState) -> WorkspaceState) {
        val before = mutableState.value
        val next = transform(before)
        val selected = personalUiaSelections.value
        if (!localBackend && before.endpointAnchor() != next.endpointAnchor()) {
            endpointAccess.stopAll()
            endpointAccess.captures.clear()
        }
        if (!localBackend && before.invalidatesPersonalUiaRecovery(next)) {
            clearPersonalUiaRecovery()
            PersonalUiaOfflineCopies.eraseProfile(context, scope, before)
            leavePersonalUiaAlerts(before, next)
        }
        val nextScope = next.personalUiaReceiptScope()
        personalUiaAlerts.enabled.value?.let { watch ->
            if (!watch.matches(personalUiaSource(next), selected.selectedSlot) ||
                selected.selected?.scope != nextScope
            ) personalUiaAlerts.stop(watch)
        }
        if (selected.entries.any { it.scope != nextScope }) {
            personalUiaReceipts.value.values.forEach { forgetPersonalUiaReceipt(it, persistSelection = false) }
            selected.entries.forEach { it.completedReceipt?.handle?.purge() }
            personalUiaExpiry.values.forEach { it.cancel() }
            personalUiaExpiry.clear()
            personalUiaInstances.clear()
            mutablePersonalUiaSelections.value = PersonalUiaSelections()
        } else if (selected.entries.any { it.source != null && it.source != personalUiaSource(next) }) {
            clearPersonalUiaNames()
        }
        mutableState.value = next
    }

    private companion object {
        // This fixed label is part of the persisted enrollment format.
        const val DeviceLabel = "Harw Android"
        const val AdminPrefsName = "harw_admin_enroll"
        const val AdminPrefReq = "req"
        const val AdminPrefAt = "started_at_ms"
        const val AdminPrefDeadline = "callback_deadline_ms"
        const val AdminPrefBase = "base_url"
        const val LogTag = "HarwConnection"
        const val RoutePrefsName = "harw_connection"
        // Matches the native core's detail exactly; the displayed warning is a resource.
        const val ChatgptUnlinkWarning = "The server removed its local ChatGPT link. Revocation at OpenAI was not confirmed. Review the agent in ChatGPT Settings."
    }
}

internal fun displayedForkFailure(context: Context, error: Throwable): String = when (error) {
    is MobileException.Disconnected, is MobileException.Ambiguous, is MobileException.Transport ->
        context.getString(R.string.chat_fork_disconnected)
    else -> error.displayMessageIn(context)
}

private fun Throwable.displayMessageIn(display: Context): String = when (this) {
    is MobileException.InvalidIdentity -> detail
    is MobileException.InvalidProfile -> detail
    is MobileException.Connect -> detail
    is MobileException.Session -> detail
    is MobileException.Denied -> detail
    is MobileException.Busy -> detail
    is MobileException.Transport -> detail
    is MobileException.Ambiguous -> detail
    is MobileException.Internal -> detail
    is MobileException.Disconnected -> display.getString(R.string.connection_status_connection_lost)
    is MobileException.Revoked -> display.getString(R.string.connection_status_authorization_stopped)
    is AdminServiceException -> display.getString(textRes, *args)
    is LocalizedFailure -> display.getString(textRes)
    else -> localizedMessage ?: display.getString(R.string.connection_status_operation_failed)
}
