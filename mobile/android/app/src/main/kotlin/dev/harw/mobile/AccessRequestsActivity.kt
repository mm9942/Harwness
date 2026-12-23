package dev.harw.mobile

import android.Manifest
import android.app.Application
import android.app.KeyguardManager
import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.view.WindowManager
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.annotation.StringRes
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.core.content.ContextCompat
import androidx.core.view.WindowCompat
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileDeviceAccessApproval
import uniffi.harw_mobile_ffi.MobileDeviceAccessAsk
import uniffi.harw_mobile_ffi.MobileDeviceAccessChoice
import uniffi.harw_mobile_ffi.MobileDeviceAccessDetail
import uniffi.harw_mobile_ffi.MobileDeviceAccessException
import uniffi.harw_mobile_ffi.MobileDeviceAccessKind
import uniffi.harw_mobile_ffi.MobileDeviceAccessPage
import uniffi.harw_mobile_ffi.MobileDeviceAccessRequest
import uniffi.harw_mobile_ffi.MobileDeviceAccessReview
import uniffi.harw_mobile_ffi.MobileDeviceAccessRight
import uniffi.harw_mobile_ffi.MobileDeviceAccessState
import uniffi.harw_mobile_ffi.MobileDeviceAccessTerm
import uniffi.harw_mobile_ffi.MobileTier
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.serverProfileCode

internal const val OpenAccessRequestAction = "dev.harw.mobile.OPEN_ACCESS_REQUEST"
internal const val OpenAccessRequestsAction = "dev.harw.mobile.OPEN_ACCESS_REQUESTS"
internal const val ConnectWithOwnerAction = "dev.harw.mobile.CONNECT_WITH_OWNER"

private const val AccessCredentialKey = "awaiting_access_credential"
private const val AccessPageKey = "access_page"

/** The credential screen of Android 9 and 10 answers just before this window is in front again. */
private const val ReturnToFrontMs = 5_000L

internal enum class AccessPage { Requests, Join }

internal fun accessPage(action: String?): AccessPage =
    if (action == ConnectWithOwnerAction) AccessPage.Join else AccessPage.Requests

/** Server and profile that every read and every decision is bound to. */
internal typealias AccessSource = Pair<SessionProfileVisit, ServerProfile>

/** Starts one platform confirmation. A null result means success, a text means that it failed. */
internal typealias AccessAuthentication = (onAbandoned: () -> Unit, result: (String?) -> Unit) -> Unit

/** All of them can take 15 seconds and never run on the main thread. */
internal interface AccessRequestCalls {
    suspend fun page(profile: ServerProfile, after: String?): MobileDeviceAccessPage
    suspend fun get(profile: ServerProfile, id: String): MobileDeviceAccessDetail
    suspend fun ask(profile: ServerProfile, ask: MobileDeviceAccessAsk): MobileDeviceAccessRequest
    suspend fun review(
        profile: ServerProfile, id: String, revision: ULong, choice: MobileDeviceAccessChoice,
    ): AccessReviewed
    suspend fun setDefault(
        profile: ServerProfile, role: MobileTier, term: MobileDeviceAccessTerm, revision: ULong,
    ): MobileDeviceAccessPage
    suspend fun serverCode(profile: ServerProfile): String
}

/** One confirmed effect. It can be sent once, whatever the answer is. */
internal class AccessReviewed(
    val shown: MobileDeviceAccessReview,
    private val send: suspend () -> MobileDeviceAccessRequest,
    private val release: () -> Unit,
) {
    private var used = false
    private var closed = false

    suspend fun decide(): MobileDeviceAccessRequest {
        if (used || closed) throw MobileDeviceAccessException.ReviewUsed()
        used = true
        return send()
    }

    fun close() {
        if (closed) return
        closed = true
        release()
    }
}

/** What the owner chose. Nothing outside the request can be chosen. */
internal data class AccessSelection(
    val term: MobileDeviceAccessTerm,
    val role: MobileTier?,
    /** Only a role request can leave out the assistant. */
    val assistant: Boolean,
    val rights: Set<MobileDeviceAccessRight>,
)

private fun MobileDeviceAccessRequest.givesRole() =
    kind == MobileDeviceAccessKind.ROLE || kind == MobileDeviceAccessKind.JOIN

/** An owner device keeps its rights until revoked. */
internal fun ownerTermOnly(request: MobileDeviceAccessRequest): Boolean =
    !request.givesRole() && request.currentRole == MobileTier.OWNER

internal fun accessSelection(request: MobileDeviceAccessRequest) = AccessSelection(
    term = if (ownerTermOnly(request)) MobileDeviceAccessTerm.UntilRevoked else request.proposed,
    role = if (request.givesRole()) request.requestedRole?.takeIf { it in AddDeviceRoles } else null,
    assistant = request.assistant != null,
    rights = request.assistant?.permissions.orEmpty().toSet(),
)

/** Null when the choice does not fit the request. The approvals flag is found by [AccessRequestsModel]. */
internal fun accessApproval(request: MobileDeviceAccessRequest, choice: AccessSelection): MobileDeviceAccessApproval? {
    val role = if (request.givesRole()) choice.role?.takeIf { it in AddDeviceRoles } ?: return null else null
    if (ownerTermOnly(request) && choice.term != MobileDeviceAccessTerm.UntilRevoked) return null
    val shown = request.assistant
    val assistant = when {
        shown == null -> null
        !choice.assistant -> if (request.kind == MobileDeviceAccessKind.ROLE) null else return null
        else -> shown.copy(permissions = shown.permissions.filter { it in choice.rights })
            .takeIf { it.permissions.isNotEmpty() } ?: return null
    }
    if (role == null && assistant == null) return null
    return MobileDeviceAccessApproval(term = choice.term, role = role, approvals = false, assistant = assistant)
}

/** A device never decides about itself, and an unknown own identity counts as the same device. */
internal fun accessDecidable(request: MobileDeviceAccessRequest, owner: Boolean, ownNode: String?): Boolean =
    owner && ownNode != null && request.node != ownNode && request.device != ownNode &&
        request.state == MobileDeviceAccessState.OPEN

/** The server's own reason in `Denied` is diagnosis and never shown. */
@StringRes
internal fun accessProblem(error: MobileDeviceAccessException): Int = when (error) {
    is MobileDeviceAccessException.NotConnected -> R.string.device_access_offline
    is MobileDeviceAccessException.SourceChanged -> R.string.device_access_error_source
    is MobileDeviceAccessException.Unsupported -> R.string.device_access_error_unsupported
    is MobileDeviceAccessException.Revoked -> R.string.device_access_error_revoked
    is MobileDeviceAccessException.Denied -> R.string.device_access_error_denied
    is MobileDeviceAccessException.NotFound -> R.string.device_access_error_missing
    is MobileDeviceAccessException.Changed -> R.string.device_access_error_changed
    is MobileDeviceAccessException.Busy -> R.string.device_access_error_busy
    is MobileDeviceAccessException.Invalid,
    is MobileDeviceAccessException.InvalidCode,
    is MobileDeviceAccessException.ReviewUsed,
    -> R.string.device_access_error_invalid
    is MobileDeviceAccessException.Unavailable -> R.string.device_access_error_unavailable
    is MobileDeviceAccessException.OutcomeUnknown -> R.string.device_access_error_unknown
}

@StringRes
private fun readProblem(error: Exception): Int =
    if (error is MobileDeviceAccessException) accessProblem(error) else R.string.device_access_error_unavailable

/** Only these answers prove that a sent change was not carried out. */
private fun nothingChanged(error: Exception): Boolean = when (error) {
    is MobileDeviceAccessException.NotConnected,
    is MobileDeviceAccessException.SourceChanged,
    is MobileDeviceAccessException.Denied,
    is MobileDeviceAccessException.Busy,
    is MobileDeviceAccessException.NotFound,
    is MobileDeviceAccessException.Invalid,
    is MobileDeviceAccessException.ReviewUsed,
    -> true
    else -> false
}

internal data class AccessNote(val texts: List<Int>, val literal: String? = null, val error: Boolean = true) {
    constructor(@StringRes text: Int, error: Boolean = true) : this(listOf(text), null, error)
}

internal sealed interface AccessList {
    data object Loading : AccessList
    /** [page] holds the rows of all pages read. Incomplete lists say so. */
    data class Ready(val page: MobileDeviceAccessPage, val complete: Boolean) : AccessList
    data class Failed(@StringRes val text: Int) : AccessList
}

internal sealed interface AccessStep {
    data object Reading : AccessStep
    data object Shown : AccessStep
    data object Reviewing : AccessStep
    class Reviewed(val review: AccessReviewed) : AccessStep
    class Confirming(val review: AccessReviewed) : AccessStep
    data object Sending : AccessStep
    /** The decision may have arrived. Only reading is possible. */
    data object Unknown : AccessStep
}

internal sealed interface AccessServerCode {
    data object Loading : AccessServerCode
    class Ready(val text: String) : AccessServerCode
    data object Unavailable : AccessServerCode
    data object Failed : AccessServerCode
}

internal data class AccessDetail(
    val id: String,
    val request: MobileDeviceAccessRequest?,
    val step: AccessStep,
    val note: AccessNote? = null,
    val code: AccessServerCode? = null,
)

/** [Check] stays until the list was read again: the question may have arrived. */
internal enum class AccessAsking { Ready, Sending, Check }

private const val MaxListPages = 5
private const val MaxListRestarts = 3
private const val ApplyingReadMs = 3_000L
private const val ApplyingReads = 40

/** The screen's state and its only way to the server. Used on one thread; tests need no Android. */
internal class AccessRequestsModel(
    private val scope: CoroutineScope,
    private val calls: AccessRequestCalls,
    private val visit: () -> AccessSource?,
    private val pause: suspend (Long) -> Unit = { delay(it) },
    private val onPage: suspend (MobileDeviceAccessPage) -> Unit = {},
) {
    private val mutableList = MutableStateFlow<AccessList>(AccessList.Loading)
    val list: StateFlow<AccessList> = mutableList.asStateFlow()
    private val mutableRefreshing = MutableStateFlow(false)
    val refreshing: StateFlow<Boolean> = mutableRefreshing.asStateFlow()
    private val mutableDetail = MutableStateFlow<AccessDetail?>(null)
    val detail: StateFlow<AccessDetail?> = mutableDetail.asStateFlow()
    private val mutableNote = MutableStateFlow<AccessNote?>(null)
    val note: StateFlow<AccessNote?> = mutableNote.asStateFlow()
    private val mutableAsking = MutableStateFlow(AccessAsking.Ready)
    val asking: StateFlow<AccessAsking> = mutableAsking.asStateFlow()
    private val mutableChangingDefault = MutableStateFlow(false)
    val changingDefault: StateFlow<Boolean> = mutableChangingDefault.asStateFlow()
    private val mutableAdding = MutableStateFlow(false)
    /** 'Add device' covers the list and any request. */
    val adding: StateFlow<Boolean> = mutableAdding.asStateFlow()

    private var bound: AccessSource? = null
    private var listJob: Job? = null
    /** Answers with an older ticket belong to something that is no longer shown. */
    private var listTicket = 0
    private var detailTicket = 0
    private var defaultTicket = 0
    private var askTicket = 0
    private var wantedPages = MaxListPages

    /** Another server closes everything that belongs to the previous one. */
    fun checkSource() {
        source()
    }

    private fun source(): AccessSource? {
        val now = visit()
        if (bound != null && now != bound) leaveSource()
        bound = now
        return now
    }

    private fun leaveSource() {
        closeReview()
        listJob?.cancel()
        listJob = null
        listTicket++
        detailTicket++
        defaultTicket++
        askTicket++
        bound = null
        wantedPages = MaxListPages
        mutableRefreshing.value = false
        mutableAsking.value = AccessAsking.Ready
        mutableChangingDefault.value = false
        mutableDetail.value = null
        mutableList.value = AccessList.Loading
        mutableNote.value = AccessNote(R.string.device_access_error_source)
    }

    private fun same(source: AccessSource): Boolean {
        if (bound == source && visit() == source) return true
        if (bound == source) leaveSource()
        return false
    }

    /** A review that is being sent closes itself. */
    private fun closeReview() {
        when (val step = mutableDetail.value?.step) {
            is AccessStep.Reviewed -> step.review.close()
            is AccessStep.Confirming -> step.review.close()
            else -> Unit
        }
    }

    fun close() {
        closeReview()
        detailTicket++
    }

    // The list

    /** [force] replaces a running read, because its answer can be older than what just happened. */
    fun reload(force: Boolean = true) {
        val source = source()
        if (!force && listJob?.isActive == true) return
        listJob?.cancel()
        val mine = ++listTicket
        if (source == null) {
            mutableRefreshing.value = false
            mutableList.value = AccessList.Failed(R.string.device_access_offline)
            return
        }
        mutableRefreshing.value = true
        listJob = scope.launch {
            val result = readList(source)
            if (mine != listTicket || !same(source)) return@launch
            mutableRefreshing.value = false
            mutableList.value = result
            if (result is AccessList.Ready) {
                if (mutableAsking.value == AccessAsking.Check) mutableAsking.value = AccessAsking.Ready
                onPage(result.page)
            }
        }
    }

    fun more() {
        wantedPages += MaxListPages
        reload()
    }

    private suspend fun readList(source: AccessSource): AccessList {
        repeat(MaxListRestarts) {
            readPages(source)?.let { return it }
        }
        return AccessList.Failed(R.string.device_access_error_changed)
    }

    /** Null when the list changed between two pages, so that it must be read from the start. */
    private suspend fun readPages(source: AccessSource): AccessList? {
        val rows = LinkedHashMap<String, MobileDeviceAccessRequest>()
        var page: MobileDeviceAccessPage? = null
        var read = 0
        while (read < wantedPages && (page == null || page.more != null)) {
            val next = try {
                calls.page(source.second, page?.more)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                if (page == null) return AccessList.Failed(readProblem(error))
                if (error is MobileDeviceAccessException.Changed) return null
                // What was read is shown as incomplete.
                break
            }
            next.requests.associateByTo(rows) { it.id }
            page = next
            read++
        }
        val last = page ?: return AccessList.Failed(R.string.device_access_error_unavailable)
        return AccessList.Ready(last.copy(requests = rows.values.toList()), complete = last.more == null)
    }

    // One request

    private fun listed(id: String): MobileDeviceAccessRequest? =
        (mutableList.value as? AccessList.Ready)?.page?.requests?.firstOrNull { it.id == id }

    private fun holds(mine: Int, source: AccessSource): Boolean = mine == detailTicket && same(source)

    private inline fun update(change: (AccessDetail) -> AccessDetail) {
        mutableDetail.value = mutableDetail.value?.let(change)
    }

    fun showAdding(shown: Boolean) {
        mutableAdding.value = shown
    }

    /** Always the current state, whatever revision a notice was about. */
    fun open(id: String) {
        // A tapped notice must not stay hidden behind an open scan.
        mutableAdding.value = false
        // Never lose sight of a decision that is on its way.
        if (mutableDetail.value?.step == AccessStep.Sending) return
        val source = source() ?: return
        closeReview()
        val mine = ++detailTicket
        mutableNote.value = null
        mutableDetail.value = AccessDetail(id, listed(id), AccessStep.Reading)
        scope.launch { follow(source, mine, id) }
    }

    /** Reads the state again, also after an unknown outcome. */
    fun check() {
        val now = mutableDetail.value ?: return
        if (now.step != AccessStep.Shown && now.step != AccessStep.Unknown) return
        val source = source() ?: return
        val unknown = now.step == AccessStep.Unknown
        val mine = ++detailTicket
        update { it.copy(step = AccessStep.Reading, note = null) }
        scope.launch { follow(source, mine, now.id, unknown) }
    }

    /** One step back. False when nothing was open. */
    fun back(): Boolean {
        val now = mutableDetail.value ?: return false
        when (now.step) {
            AccessStep.Sending, is AccessStep.Confirming -> Unit
            AccessStep.Reviewing, is AccessStep.Reviewed -> {
                closeReview()
                detailTicket++
                update { it.copy(step = AccessStep.Shown, note = null) }
            }
            AccessStep.Reading, AccessStep.Shown, AccessStep.Unknown -> {
                detailTicket++
                mutableDetail.value = null
            }
        }
        return true
    }

    /**
     * Reads the request and, while the server still applies it, again for two minutes. After an
     * [unknown] outcome only a successful read makes a new review possible.
     */
    private suspend fun follow(
        source: AccessSource, mine: Int, id: String, unknown: Boolean = false,
        @StringRes openNote: Int? = if (unknown) R.string.device_access_not_recorded else null,
        @StringRes closedNote: Int? = null,
    ) {
        var first = true
        repeat(ApplyingReads) {
            val read = try {
                calls.get(source.second, id)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                if (!holds(mine, source)) return
                val problem = readProblem(error)
                if (first && unknown) update {
                    it.copy(
                        step = AccessStep.Unknown,
                        note = AccessNote(listOf(R.string.device_access_error_unknown, problem).distinct()),
                    )
                } else update { it.copy(step = AccessStep.Shown, note = AccessNote(problem)) }
                return
            }
            if (!holds(mine, source)) return
            val row = read.request
            val applying = row.state == MobileDeviceAccessState.APPLYING
            update {
                it.copy(
                    request = row, code = null,
                    step = if (applying) AccessStep.Reading else AccessStep.Shown,
                    note = if (!first) it.note
                        else (if (row.state == MobileDeviceAccessState.OPEN) openNote else closedNote)
                            ?.let { text -> AccessNote(text) },
                )
            }
            first = false
            if (!applying) {
                showCode(source, mine, read)
                return
            }
            pause(ApplyingReadMs)
            if (!holds(mine, source)) return
        }
        update { it.copy(step = AccessStep.Shown) }
    }

    /** Only a read of an approved new device carries the finished server details. */
    private suspend fun showCode(source: AccessSource, mine: Int, read: MobileDeviceAccessDetail) {
        if (read.request.kind != MobileDeviceAccessKind.JOIN || read.request.state != MobileDeviceAccessState.APPLIED) return
        val profile = read.serverProfile
        if (profile == null) {
            update { it.copy(code = AccessServerCode.Unavailable) }
            return
        }
        update { it.copy(code = AccessServerCode.Loading) }
        val code = try {
            AccessServerCode.Ready(calls.serverCode(profile))
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            AccessServerCode.Failed
        }
        if (holds(mine, source)) update { it.copy(code = code) }
    }

    // Review and decision

    /** Shows the exact effect. Null refuses the request. Changes nothing. */
    fun review(selection: AccessSelection?) {
        val now = mutableDetail.value ?: return
        val request = now.request ?: return
        if (now.step != AccessStep.Shown || request.state != MobileDeviceAccessState.OPEN) return
        val source = source() ?: return
        val choice = if (selection == null) MobileDeviceAccessChoice.Refuse else {
            val approval = accessApproval(request, selection)
            if (approval == null) {
                update { it.copy(note = AccessNote(R.string.device_access_error_invalid)) }
                return
            }
            MobileDeviceAccessChoice.Approve(approval)
        }
        val mine = ++detailTicket
        update { it.copy(step = AccessStep.Reviewing, note = null) }
        scope.launch { startReview(source, mine, request, choice, findApprovals = request.kind != MobileDeviceAccessKind.JOIN) }
    }

    /** The request of a scanned device, with exactly what was chosen there. */
    fun proposed(id: String, approval: MobileDeviceAccessApproval) {
        if (mutableDetail.value?.step == AccessStep.Sending) return
        val source = source() ?: return
        closeReview()
        val mine = ++detailTicket
        mutableNote.value = null
        mutableDetail.value = AccessDetail(id, null, AccessStep.Reading)
        reload()
        scope.launch {
            follow(source, mine, id)
            val now = mutableDetail.value
            val request = now?.request
            if (!holds(mine, source) || request == null || now?.step != AccessStep.Shown ||
                request.state != MobileDeviceAccessState.OPEN
            ) return@launch
            update { it.copy(step = AccessStep.Reviewing) }
            startReview(source, mine, request, MobileDeviceAccessChoice.Approve(approval), findApprovals = false)
        }
    }

    private suspend fun startReview(
        source: AccessSource, mine: Int, request: MobileDeviceAccessRequest,
        choice: MobileDeviceAccessChoice, findApprovals: Boolean,
    ) {
        val review = try {
            readReview(source, mine, request, choice, findApprovals) ?: return
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            if (!holds(mine, source)) return
            when (error) {
                is MobileDeviceAccessException.Changed -> readChanged(source, mine, request.id)
                // An earlier decision about this request has no known outcome yet.
                is MobileDeviceAccessException.OutcomeUnknown -> readUnknown(source, mine, request.id)
                else -> update { it.copy(step = AccessStep.Shown, note = AccessNote(readProblem(error))) }
            }
            return
        }
        if (!holds(mine, source)) {
            review.close()
            return
        }
        update { it.copy(request = review.shown.request, step = AccessStep.Reviewed(review), note = null) }
    }

    /**
     * The server accepts a choice for a known device only with its present approvals flag, which the
     * request does not contain. Both tries only read, and the review shows the flag. It is never changed.
     */
    private suspend fun readReview(
        source: AccessSource, mine: Int, request: MobileDeviceAccessRequest,
        choice: MobileDeviceAccessChoice, findApprovals: Boolean,
    ): AccessReviewed? = try {
        calls.review(source.second, request.id, request.revision, choice)
    } catch (denied: MobileDeviceAccessException.Denied) {
        if (!findApprovals || choice !is MobileDeviceAccessChoice.Approve) throw denied
        if (holds(mine, source)) calls.review(
            source.second, request.id, request.revision,
            MobileDeviceAccessChoice.Approve(choice.approval.copy(approvals = true)),
        ) else null
    }

    private suspend fun readChanged(source: AccessSource, mine: Int, id: String) {
        update { it.copy(step = AccessStep.Reading) }
        follow(
            source, mine, id,
            openNote = R.string.device_access_error_changed, closedNote = R.string.device_access_error_decided,
        )
    }

    private suspend fun readUnknown(source: AccessSource, mine: Int, id: String) {
        update { it.copy(step = AccessStep.Unknown, note = AccessNote(R.string.device_access_error_unknown)) }
        follow(source, mine, id, unknown = true)
    }

    /**
     * The separate confirmation of what is shown. [ready] is asked before and after it: the window must be
     * in front and unlocked. Exactly one decision is sent, and only for this same review.
     */
    fun decide(reviewed: AccessStep.Reviewed, ready: suspend () -> Boolean, authenticate: AccessAuthentication) {
        val now = mutableDetail.value ?: return
        if (now.step !== reviewed) return
        val source = source() ?: return
        if (mutableDetail.value?.step !== reviewed) return
        val step = AccessStep.Confirming(reviewed.review)
        fun waiting() = mutableDetail.value?.step === step
        fun undo(note: AccessNote?) {
            if (waiting()) update { it.copy(step = AccessStep.Reviewed(step.review), note = note) }
        }
        update { it.copy(step = step, note = null) }
        var answered = false
        authenticate({ undo(null) }) { error ->
            if (!answered && waiting()) {
                answered = true
                if (error != null) undo(AccessNote(listOf(R.string.device_access_nothing_sent), error))
                else scope.launch {
                    val allowed = ready()
                    if (!waiting() || !same(source)) return@launch
                    if (allowed) send(source, step.review) else undo(AccessNote(R.string.device_access_nothing_sent))
                }
            }
        }
    }

    private suspend fun send(source: AccessSource, review: AccessReviewed) {
        val id = review.shown.request.id
        val mine = ++detailTicket
        update { it.copy(step = AccessStep.Sending, note = null) }
        try {
            val row = review.decide()
            if (!holds(mine, source)) return
            update { it.copy(request = row, step = AccessStep.Reading) }
            reload()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            if (!holds(mine, source)) return
            reload()
            when {
                error is MobileDeviceAccessException.Changed -> readChanged(source, mine, id)
                nothingChanged(error) -> update {
                    it.copy(
                        step = AccessStep.Shown,
                        note = AccessNote(listOf(readProblem(error), R.string.device_access_nothing_sent)),
                    )
                }
                else -> readUnknown(source, mine, id)
            }
            return
        } finally {
            review.close()
        }
        follow(source, mine, id)
    }

    // The default durations of an owner device and the questions of any other

    fun changeDefault(
        shown: MobileDeviceAccessPage, role: MobileTier, term: MobileDeviceAccessTerm,
        ready: suspend () -> Boolean, authenticate: AccessAuthentication,
    ) {
        val source = source() ?: return
        if (mutableChangingDefault.value || !shown.owner || role !in AddDeviceRoles) return
        val mine = ++defaultTicket
        mutableChangingDefault.value = true
        mutableNote.value = null
        fun done(note: AccessNote?) {
            if (mine != defaultTicket) return
            defaultTicket++
            mutableChangingDefault.value = false
            mutableNote.value = note
        }
        var answered = false
        authenticate({ done(null) }) { error ->
            if (!answered && mine == defaultTicket) {
                answered = true
                if (error != null) done(AccessNote(listOf(R.string.device_access_nothing_sent), error))
                else scope.launch {
                    val allowed = ready()
                    if (mine != defaultTicket || !same(source)) return@launch
                    if (!allowed) {
                        done(AccessNote(R.string.device_access_nothing_sent))
                        return@launch
                    }
                    val note = try {
                        calls.setDefault(source.second, role, term, shown.revision)
                        AccessNote(R.string.device_access_default_saved, error = false)
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: MobileDeviceAccessException.Changed) {
                        AccessNote(R.string.device_access_default_changed)
                    } catch (failed: Exception) {
                        if (nothingChanged(failed)) AccessNote(listOf(readProblem(failed), R.string.device_access_nothing_sent))
                        else AccessNote(R.string.device_access_default_unknown)
                    }
                    if (mine != defaultTicket || !same(source)) return@launch
                    done(note)
                    reload()
                }
            }
        }
    }

    fun ask(ask: MobileDeviceAccessAsk) {
        val source = source() ?: return
        if (mutableAsking.value != AccessAsking.Ready) return
        val mine = ++askTicket
        mutableAsking.value = AccessAsking.Sending
        mutableNote.value = null
        scope.launch {
            var row: MobileDeviceAccessRequest? = null
            val note = try {
                row = calls.ask(source.second, ask)
                AccessNote(R.string.device_access_ask_sent, error = false)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: MobileDeviceAccessException.Denied) {
                AccessNote(R.string.device_access_ask_denied)
            } catch (error: Exception) {
                if (nothingChanged(error) || error is MobileDeviceAccessException.Changed) AccessNote(readProblem(error))
                else null
            }
            if (mine != askTicket || !same(source)) return@launch
            mutableAsking.value = if (note == null) AccessAsking.Check else AccessAsking.Ready
            mutableNote.value = note ?: AccessNote(R.string.device_access_ask_unknown)
            reload()
            if (row != null && mutableDetail.value == null) {
                detailTicket++
                mutableDetail.value = AccessDetail(row.id, row, AccessStep.Shown)
            }
        }
    }
}

private class CoreAccessCalls(private val connection: HarwConnection) : AccessRequestCalls {
    private suspend fun <T> native(call: suspend (MobileCore) -> T): T {
        val core = try {
            connection.fleetCore()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // Nothing was sent without a core.
            throw MobileDeviceAccessException.NotConnected()
        }
        return withContext(Dispatchers.IO) { call(core) }
    }

    override suspend fun page(profile: ServerProfile, after: String?) = native { it.deviceAccessPage(profile, after) }

    override suspend fun get(profile: ServerProfile, id: String) = native { it.deviceAccessGet(profile, id) }

    override suspend fun ask(profile: ServerProfile, ask: MobileDeviceAccessAsk) =
        native { it.deviceAccessAsk(profile, ask) }

    override suspend fun review(
        profile: ServerProfile, id: String, revision: ULong, choice: MobileDeviceAccessChoice,
    ): AccessReviewed = native { core ->
        val reviewed = core.deviceAccessReview(profile, id, revision, choice)
        AccessReviewed(
            shown = reviewed.shown(),
            send = { native { it.deviceAccessDecide(profile, reviewed) } },
            release = reviewed::close,
        )
    }

    override suspend fun setDefault(
        profile: ServerProfile, role: MobileTier, term: MobileDeviceAccessTerm, revision: ULong,
    ) = native { it.deviceAccessSetDefault(profile, role, term, revision) }

    override suspend fun serverCode(profile: ServerProfile): String =
        withContext(Dispatchers.IO) { serverProfileCode(profile) }
}

/** Keeps a review and a sent decision over a rotation. */
internal class AccessRequestsViewModel(application: Application) : AndroidViewModel(application) {
    private val connection = (application as HarwApplication).connection
    private val notifications = application.getSystemService(NotificationManager::class.java)

    /** From a notice, until the app is unlocked. */
    var alert by mutableStateOf<AccessRequestVisit?>(null)

    /** The app connects by itself once per server. Afterwards only the button does. */
    var connectedFor: SessionProfileVisit? = null

    val requests = AccessRequestsModel(
        scope = viewModelScope,
        calls = CoreAccessCalls(connection),
        visit = {
            val state = connection.state.value
            val visit = state.profileVisit()
            val profile = state.profile
            if (state.local || visit == null || profile == null) null else visit to profile
        },
        onPage = ::withdrawAnswered,
    )

    /** What the list shows as answered needs no notice any more. New ones are announced by the observer. */
    private suspend fun withdrawAnswered(page: MobileDeviceAccessPage) {
        val live = accessLive(connection.state.value) ?: return
        val manager = notifications ?: return
        applyAccessPage(getApplication<Application>(), manager, live.scope, live.node, page, post = false) {
            accessLive(connection.state.value) == live
        }
    }

    override fun onCleared() {
        requests.close()
    }
}

/** Device requests of the connected server, and the guide for a phone that is not connected yet. */
internal class AccessRequestsActivity : HarwLocaleActivity() {
    private val connection get() = (application as HarwApplication).connection
    private val model by viewModels<AccessRequestsViewModel>()
    private val authorization = ApprovalAuthorization(this)
    private val notificationPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        startConnection()
    }
    private val keyguard by lazy { getSystemService(KeyguardManager::class.java) }
    private var page by mutableStateOf(AccessPage.Requests)
    private var themePref by mutableStateOf("system")
    private var startupPin by mutableStateOf<LocalUiaProfile?>(null)
    private var startupAuth by mutableStateOf<LocalUiaDevSession?>(null)
    private var startupAuthenticated by mutableStateOf(false)
    private var closeAfterConnect = false

    /** The credential screen covered this window, and its confirmation is still missing. */
    private var openForCredential = false

    private val startupPinListener = SharedPreferences.OnSharedPreferenceChangeListener { _, _ -> lockAgain() }
    private val themeListener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
        if (key == PREF_THEME) themePref = readThemePref(this)
        if (key == PREF_SCREENSHOT_PROTECTION) applyProtectedWindowPreference()
    }

    private fun applyProtectedWindowPreference() {
        val flag = WindowManager.LayoutParams.FLAG_SECURE
        if (readScreenshotProtection(this)) window.addFlags(flag) else window.clearFlags(flag)
    }

    private fun gateOpen() = startupPin == null || startupAuthenticated

    private fun lockAgain() {
        startupAuthenticated = false
        refreshStartupPin()
    }

    private fun refreshStartupPin() {
        val desired = readAppPinProfile(this)
        startupPin = desired
        if (startupAuth?.profile == desired) return
        startupAuth?.close()
        startupAuth = desired?.let { LocalUiaVaultReset.open(application as HarwApplication, it, VaultAccess.AppStart) }
    }

    /** A notice is a one-use link. The plain intent left behind can never open it again. */
    private fun take(intent: Intent?) {
        page = accessPage(intent?.action)
        if (intent?.action == OpenAccessRequestAction) {
            // Null for a link that was used, for example after a rotation.
            accessRequestLinks.consume(intent.dataString)?.let { model.alert = it }
        }
        setIntent(AccessRequestsActivity.intent(this, page))
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        applyProtectedWindowPreference()
        take(intent)
        savedInstanceState?.getString(AccessPageKey)?.let { saved ->
            AccessPage.entries.firstOrNull { it.name == saved }?.let { page = it }
        }
        refreshStartupPin()
        authorization.restoreCredentialState(savedInstanceState?.getBoolean(AccessCredentialKey) == true)
        enableEdgeToEdge()
        themePref = readThemePref(this)
        getSharedPreferences(UI_PREFS, MODE_PRIVATE).registerOnSharedPreferenceChangeListener(themeListener)
        setContent {
            val dark = themeDarkOverride(themePref) ?: isSystemInDarkTheme()
            SideEffect {
                val activityWindow = window
                WindowCompat.getInsetsController(activityWindow, activityWindow.decorView).apply {
                    isAppearanceLightStatusBars = !dark
                    isAppearanceLightNavigationBars = !dark
                }
            }
            HarwTheme(dark = dark) {
                Surface(Modifier.fillMaxSize()) {
                    Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                        if (gateOpen()) UnlockedContent() else AppPinGate()
                    }
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        take(intent)
    }

    override fun onStart() {
        super.onStart()
        getSharedPreferences(PinPrefs, MODE_PRIVATE).registerOnSharedPreferenceChangeListener(startupPinListener)
        // The PIN can also be set or changed while this window is hidden.
        if (!startupAuthenticated || startupPin != readAppPinProfile(this)) lockAgain()
    }

    override fun onResume() {
        super.onResume()
        // The result comes first. Without a success this is an ordinary return, which needs the PIN.
        if (openForCredential && !authorization.awaitingCredential) {
            openForCredential = false
            lockAgain()
        }
    }

    override fun onStop() {
        getSharedPreferences(PinPrefs, MODE_PRIVATE).unregisterOnSharedPreferenceChangeListener(startupPinListener)
        if (authorization.awaitingCredential && startupAuthenticated) {
            // Android 9 and 10 confirm on a screen of their own, which stops this window.
            openForCredential = true
        } else {
            if (!authorization.awaitingCredential) authorization.cancel()
            startupAuth?.close()
            startupAuth = null
            startupAuthenticated = false
            startupPin = readAppPinProfile(this)
        }
        super.onStop()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putBoolean(AccessCredentialKey, authorization.awaitingCredential)
        outState.putString(AccessPageKey, page.name)
        super.onSaveInstanceState(outState)
    }

    override fun onDestroy() {
        authorization.cancel()
        startupAuth?.close()
        startupAuth = null
        getSharedPreferences(UI_PREFS, MODE_PRIVATE).unregisterOnSharedPreferenceChangeListener(themeListener)
        super.onDestroy()
    }

    /** The same gate as MainActivity. A notice must not lead around the app PIN. */
    @Composable
    private fun AppPinGate() {
        val gate = startupAuth
        if (gate != null) VaultAuthenticationScreen(gate, this, stringResource(R.string.pin_app_locked), ::finish) {
            if (startupAuth === gate && readAppPinProfile(this) == gate.profile &&
                lifecycle.currentState == Lifecycle.State.RESUMED
            ) {
                startupAuthenticated = true
                gate.close()
                startupAuth = null
            }
        } else {
            Column {
                HarwHeader(title = stringResource(R.string.pin_app_locked), onBack = ::finish) {}
                TextButton(onClick = ::refreshStartupPin) { Text(stringResource(R.string.pin_try_again)) }
            }
        }
    }

    private fun unlocked() = !isFinishing && gateOpen() && lifecycle.currentState == Lifecycle.State.RESUMED &&
        keyguard?.isDeviceLocked == false

    private suspend fun ready(): Boolean {
        withTimeoutOrNull(ReturnToFrontMs) { lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED } }
        return unlocked()
    }

    private fun confirm(title: String, label: String, onAbandoned: () -> Unit, result: (String?) -> Unit) {
        if (!unlocked()) {
            onAbandoned()
            return
        }
        authorization.confirm(label, title, onAbandoned) { error ->
            if (error == null) openForCredential = false
            result(error)
        }
    }

    /**
     * Nothing is composed or read before the window is in front and unlocked. Later it is only covered while
     * something else is in front: the camera question also pauses this window and must find its caller again.
     */
    @Composable
    private fun UnlockedContent() {
        val phase by lifecycle.currentStateFlow.collectAsState()
        val visible = phase == Lifecycle.State.RESUMED && keyguard?.isDeviceLocked == false
        var opened by remember { mutableStateOf(false) }
        if (visible && !opened) opened = true
        if (opened) when (page) {
            AccessPage.Requests -> Requests(visible)
            AccessPage.Join -> DeviceJoinGuide(
                connection, onClose = ::finish, onConnect = { connect(close = true) },
            )
        }
        if (!visible) Surface(Modifier.fillMaxSize()) {}
    }

    @Composable
    private fun Requests(visible: Boolean) {
        val state by connection.state.collectAsState()
        val alert = model.alert
        LaunchedEffect(visible, state.setupPending, alert) {
            val target = alert?.takeIf { visible && !state.setupPending } ?: return@LaunchedEffect
            model.alert = null
            // A notice about another server opens the list of this one.
            if (target.scope == accessScope(state)) model.requests.open(target.id)
        }
        val visit = state.profileVisit()
        val connects = visible && state.canSetUp && !state.hasConnection && !state.stopping &&
            state.phase == ConnectionPhase.DISCONNECTED && state.profileReady
        LaunchedEffect(connects, visit) {
            if (!connects || visit == null || model.connectedFor == visit ||
                !readAutoConnect(this@AccessRequestsActivity) || readManualDisconnect(this@AccessRequestsActivity)
            ) return@LaunchedEffect
            model.connectedFor = visit
            startConnection()
        }
        AccessRequestsScreen(
            model = model.requests,
            connection = connection,
            confirm = ::confirm,
            ready = ::ready,
            onClose = ::finish,
            onConnect = { connect(close = false) },
        )
    }

    private fun connect(close: Boolean) {
        writeManualDisconnect(this, false)
        closeAfterConnect = close
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            // Whatever the answer is, the connection follows.
            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            startConnection()
        }
    }

    private fun startConnection() {
        (application as HarwApplication).localAutostart.resume()
        try {
            HarwConnectionService.startFrom(this)
        } catch (error: Exception) {
            connection.reportServiceError(error)
        }
        if (closeAfterConnect) finish()
    }

    companion object {
        fun intent(context: Context, page: AccessPage): Intent =
            Intent(context, AccessRequestsActivity::class.java).setAction(
                when (page) {
                    AccessPage.Requests -> OpenAccessRequestsAction
                    AccessPage.Join -> ConnectWithOwnerAction
                },
            )
    }
}
