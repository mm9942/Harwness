package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.yield
import uniffi.harw_mobile_ffi.MobileTerminalChoice
import uniffi.harw_mobile_ffi.MobileTerminalCursorKey
import uniffi.harw_mobile_ffi.MobileTerminalDirectory
import uniffi.harw_mobile_ffi.MobileTerminalException
import uniffi.harw_mobile_ffi.MobileTerminalFrame
import uniffi.harw_mobile_ffi.MobileTerminalOpen
import uniffi.harw_mobile_ffi.MobileTerminalPartialInput
import uniffi.harw_mobile_ffi.MobileTerminalPhase
import uniffi.harw_mobile_ffi.MobileTerminalProfile
import uniffi.harw_mobile_ffi.MobileTerminalReceipt
import uniffi.harw_mobile_ffi.MobileTerminalResizeReceipt
import uniffi.harw_mobile_ffi.MobileTerminalScreenUpdate
import uniffi.harw_mobile_ffi.MobileTerminalSource
import uniffi.harw_mobile_ffi.MobileTerminalStatus
import uniffi.harw_mobile_ffi.MobileTerminalStreamIssue
import uniffi.harw_mobile_ffi.MobileTerminalRow
import uniffi.harw_mobile_ffi.MobileTerminalWindow
import uniffi.harw_mobile_ffi.ServerProfile

private const val TerminalInputNoticeMillis = 3_000L
private const val TerminalResizeAdmissionMillis = 2_000L
private const val TerminalTextPageRows = 64u

/** Tabs of one view, and also the attached windows that the native side allows in the whole app. */
internal const val TerminalMaxTabs = 4

internal fun terminalResumeRetryDelay(attempt: Int): Long? =
    if (attempt in 0 until 4) 250L shl attempt else null

/**
 * Unique identities for the next screen: typing updates a row in place, scrolling moves rows.
 * Each step runs over all rows before the next one, so an unchanged row never loses its identity.
 */
internal fun terminalRowIds(
    rows: List<MobileTerminalRow>,
    previousRows: List<MobileTerminalRow>,
    previousIds: List<Int>,
): List<Int> {
    val ids = arrayOfNulls<Int>(rows.size)
    val unused = BooleanArray(previousIds.size) { true }
    val shared = minOf(rows.size, previousIds.size)
    fun take(index: Int, previous: Int) {
        ids[index] = previousIds[previous]
        unused[previous] = false
    }
    for (index in 0 until shared) if (rows[index] == previousRows[index]) take(index, index)
    val moved = HashMap<MobileTerminalRow, ArrayDeque<Int>>()
    for (previous in unused.indices) {
        if (unused[previous]) moved.getOrPut(previousRows[previous]) { ArrayDeque() }.addLast(previous)
    }
    for (index in rows.indices) {
        if (ids[index] == null) moved[rows[index]]?.removeFirstOrNull()?.let { take(index, it) }
    }
    for (index in 0 until shared) if (ids[index] == null && unused[index]) take(index, index)
    var spare = 0
    var next = (previousIds.maxOrNull() ?: -1) + 1
    return List(rows.size) { index ->
        ids[index] ?: run {
            while (spare < unused.size && !unused[spare]) spare++
            if (spare < unused.size) previousIds[spare++] else next++
        }
    }
}

/** Whether the host accepted the end or reported a final state. */
internal fun terminalEnded(phase: MobileTerminalPhase): Boolean = when (phase) {
    MobileTerminalPhase.CLOSING, MobileTerminalPhase.EXITED,
    MobileTerminalPhase.REVOKED, MobileTerminalPhase.LOST -> true
    MobileTerminalPhase.ATTACHED, MobileTerminalPhase.DETACHED, MobileTerminalPhase.UNKNOWN -> false
}

/** Where the requested end of a tab's session stands. A confirmed end closes the tab instead. */
internal sealed interface TerminalEnd {
    data object Running : TerminalEnd
    /** The request may have arrived. */
    data class Unconfirmed(val reason: Int = R.string.terminal_tab_end_unconfirmed) : TerminalEnd
    /** Nothing was sent, or the host refused it. */
    data class NotEnded(val reason: Int) : TerminalEnd
}

internal fun terminalEndResult(confirmed: Boolean): TerminalEnd? =
    if (confirmed) null else TerminalEnd.Unconfirmed()

/** A failed retry says nothing about an [earlier] request that may have arrived. */
internal fun terminalEndFailure(error: Exception, earlier: TerminalEnd.Unconfirmed? = null): TerminalEnd = when {
    error is MobileTerminalException.Unknown -> TerminalEnd.Unconfirmed()
    earlier != null -> TerminalEnd.Unconfirmed(terminalIssue(error))
    else -> TerminalEnd.NotEnded(terminalIssue(error))
}

/** The tab that follows a closed one: its right neighbour, else its left one. */
internal fun <T> terminalNeighbour(tabs: List<T>, closed: T): T? {
    val index = tabs.indexOfFirst { it === closed }
    if (index < 0) return null
    return tabs.getOrNull(index + 1) ?: tabs.getOrNull(index - 1)
}

/** The native start is busy both when this app holds all its windows and when the host refuses for its limit. */
internal fun terminalStartIssue(error: Exception, attachedInApp: Int): Int = when {
    error !is MobileTerminalException.Busy -> terminalIssue(error)
    attachedInApp >= TerminalMaxTabs -> R.string.shell_limit
    else -> R.string.terminal_tab_limit_host
}

/** The offered profiles, or only the [wanted] one while it still runs under the same account. */
internal fun terminalLaunchProfiles(
    offered: List<MobileTerminalProfile>,
    wanted: MobileTerminalProfile?,
): List<MobileTerminalProfile> =
    if (wanted == null) offered else offered.filter { it.id == wanted.id && it.account == wanted.account }

/** A chosen folder is never dropped: an older host refuses it instead. */
private fun MobileTerminalDirectory.prepare(
    profile: MobileTerminalProfile,
    grid: TerminalGrid,
    folder: String?,
): MobileTerminalOpen =
    if (folder == null) prepareOpen(profile.id, grid.rows, grid.cols)
    else prepareOpenIn(profile.id, grid.rows, grid.cols, folder)

private fun MobileTerminalStatus.terminalTarget() = RemoteTerminalVisit.TerminalTarget(
    nodeId, account, profile, terminalId, requestId, writerEpoch,
)

/** Terminal attachments owned by the connection service, independently of their views. */
internal class RemoteTerminalServiceOwner(private val scope: CoroutineScope) {
    private val visits = mutableMapOf<String, RemoteTerminalVisit>()
    private var closed = false

    fun prepare(window: String, access: PinnedOnionAccess): RemoteTerminalVisit? {
        if (closed || !access.current()) return null
        visits[window]?.let { previous ->
            if (previous.matches(access.anchor)) return previous
            previous.close()
        }
        val visit = RemoteTerminalVisit(scope, access, { visits.values.sumOf { it.attachedWindows } }) { retired ->
            if (visits[window] === retired) visits.remove(window)
        }
        return visit.takeUnless { it.isClosed }?.also { visits[window] = it }
    }

    fun retireVisits() {
        visits.values.toList().forEach(RemoteTerminalVisit::close)
    }

    fun close() {
        closed = true
        retireVisits()
    }
}

/** Terminal directory and up to four attached client windows. */
internal class RemoteTerminalVisit(
    parent: CoroutineScope,
    private val access: PinnedOnionAccess,
    private val attachedInApp: () -> Int,
    private val onClosed: (RemoteTerminalVisit) -> Unit,
) {
    private val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
    private val known = mutableListOf<Source>()
    private val input = RemoteTerminalInputGate<Tab>()
    var isClosed by mutableStateOf(false)
        private set
    private var presenting by mutableStateOf(false)
    private val presentation = TerminalPresentationOwner()
    val isPresented get() = presenting && !isClosed
    fun isPresentedBy(owner: Any) = presentation.presenter === owner && visible()
    private var nextTab = 0
    private var navigationEpoch = 0L
    private var pendingOperation by mutableStateOf<Job?>(null)
    private var pendingOperationId: Any? = null
    private var selected by mutableStateOf<Source?>(null)
    private var resumeTarget: ResumeTarget? = null
    private var closedTarget: ResumeTarget? = null
    private var resumeRetries = 0
    private var resumeRetry: Job? = null
    private var replacementAttempt: ResumeTarget? = null
    private var pendingReplacement: CarrierReplacement? = null
    private val resumeOwnerScope = access.anchor.profile.chatgptGatewayScope()
    var pins by mutableStateOf<List<ServerProfile>>(emptyList())
        private set
    val selectedPin get() = selected?.pin
    var tabs by mutableStateOf<List<Tab>>(emptyList())
        private set
    var active by mutableStateOf<Tab?>(null)
        private set
    var writer by mutableStateOf<RemoteTerminalInputGate.Ticket<Tab>?>(null)
        private set
    var inputReady by mutableStateOf(false)
        private set
    var notice by mutableStateOf<Int?>(null)
        private set
    var busy by mutableStateOf(false)
        private set
    // Tied to the operation, so a dismissed confirmation, refresh or lookup
    // can never leave a different profile marked as connecting.
    var openingProfile by mutableStateOf<MobileTerminalProfile?>(null)
        private set
    val connectingSource get() = busy && pendingOperation == null
    var plan by mutableStateOf<Plan?>(null)
        private set
    var ending by mutableStateOf<Choice?>(null)
        private set
    /** The tab whose end needs a confirmation. A directory refresh clears [ending], but not this. */
    var endingTab by mutableStateOf<Tab?>(null)
        private set
    var tabMenu by mutableStateOf<Tab?>(null)
        private set
    /** The one session that is being opened from the tab row or from Files. */
    var launch by mutableStateOf<Launch?>(null)
        private set
    /** A launch that only needs the size of its terminal. */
    val launchToStart: Launch?
        get() = launch?.takeIf {
            it.profile != null && !it.starting && it.failure == null && pendingOperation == null
        }
    val choosesLaunchHost: Boolean
        get() = launch?.let {
            it.pin == null && it.sourceId == null && it.failure == null && pins.size > 1
        } == true
    val hasTabRoom: Boolean
        get() = tabs.size + (if (launch?.starting == true) 1 else 0) < TerminalMaxTabs
    internal val attachedWindows: Int get() = tabs.count { it.window != null }
    var observed by mutableStateOf<MobileTerminalStatus?>(null)
        private set
    internal var resumeIssue by mutableStateOf<ResumeIssue?>(null)
        private set
    var receipts by mutableStateOf<List<MobileTerminalReceipt>>(emptyList())
        private set
    var profiles by mutableStateOf<List<MobileTerminalProfile>>(emptyList())
        private set
    var choices by mutableStateOf<List<Choice>>(emptyList())
        private set

    internal class Source(val pin: ServerProfile, val native: MobileTerminalSource, val lease: AutoCloseable, parent: CoroutineScope) {
        val recoveryScope = native.recoveryScope()
        val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
        var retired = false
        var directory: MobileTerminalDirectory? = null
    }

    private data class CarrierReplacement(
        val pin: ServerProfile,
        val target: ResumeTarget,
        val view: Long,
        val directorySource: Source?,
    )

    class Plan internal constructor(
        internal val source: Source,
        internal val profile: MobileTerminalProfile,
        internal val native: MobileTerminalOpen,
        val receipt: MobileTerminalReceipt,
    ) {
        val grid = TerminalGrid(receipt.rows, receipt.cols)
    }

    /** One new session on its way from the tap to its tab. The tap is the confirmation, so it starts at most once. */
    internal class Launch(
        val directory: String?,
        internal val sourceId: String? = null,
        internal val wanted: MobileTerminalProfile? = null,
    ) {
        var pin by mutableStateOf<ServerProfile?>(null)
            private set
        var profiles by mutableStateOf<List<MobileTerminalProfile>>(emptyList())
            internal set
        var profile by mutableStateOf<MobileTerminalProfile?>(null)
            internal set
        var starting by mutableStateOf(false)
            internal set
        var failure by mutableStateOf<Int?>(null)
            internal set
        /** The user opened progress or is still in the picker that started this session. */
        var detail by mutableStateOf(false)
            internal set
        val choosesProfile: Boolean get() = profile == null && failure == null && profiles.size > 1
        internal var source: Source? = null
        internal var listing: MobileTerminalDirectory? = null
        internal var job: Job? = null

        fun selectHost(chosen: ServerProfile, fromPicker: Boolean): Boolean {
            if (pin != null || failure != null) return false
            if (fromPicker) detail = true
            pin = chosen
            return true
        }

        fun selectProfile(chosen: MobileTerminalProfile) {
            if (!choosesProfile || profiles.none { it === chosen }) return
            detail = true
            profile = chosen
        }

        /** True exactly once. */
        internal fun claimStart(): Boolean {
            if (profile == null || starting || failure != null) return false
            starting = true
            return true
        }

        companion object {
            /** Same profile and start folder. An unknown folder stays unknown. */
            fun duplicate(status: MobileTerminalStatus) =
                Launch(status.startDirectory, wanted = MobileTerminalProfile(status.profile, status.account))
        }
    }

    class Choice internal constructor(internal val source: Source, internal val native: MobileTerminalChoice, val status: MobileTerminalStatus)
    class Screen private constructor(
        val rows: List<MobileTerminalRow>,
        val scrollback: UShort,
        val displayEpoch: ULong,
        /** Presentation identity of each row. A row keeps it when output scrolls it to another index. */
        val rowIds: List<Int>,
    ) {
        constructor(rows: List<MobileTerminalRow>, scrollback: UShort, displayEpoch: ULong) :
            this(rows, scrollback, displayEpoch, List(rows.size) { it })

        companion object {
            fun applyUpdate(update: MobileTerminalScreenUpdate, previous: Screen?): Screen {
                // A scrolled screen repeats rows that are already laid out. Keep their instances.
                val known = previous?.takeIf { update.changed.size > 1 }?.rows?.associateBy { it }.orEmpty()
                fun kept(row: MobileTerminalRow) = known[row] ?: row
                val rows = when {
                    update.replace -> update.changed.map { kept(it.row) }
                    update.changed.isEmpty() -> checkNotNull(previous).rows
                    else -> checkNotNull(previous).rows.toMutableList().apply {
                        for (change in update.changed) this[change.index.toInt()] = kept(change.row)
                    }
                }
                return if (previous != null && previous.rows === rows && previous.scrollback == update.scrollback &&
                    previous.displayEpoch == update.displayEpoch
                ) previous else Screen(
                    rows, update.scrollback, update.displayEpoch,
                    when {
                        previous == null -> List(rows.size) { it }
                        previous.rows === rows -> previous.rowIds
                        else -> terminalRowIds(rows, previous.rows, previous.rowIds)
                    },
                )
            }
        }
    }

    data class WindowKey(val node: String, val device: String, val terminal: String, val epoch: ULong)

    internal enum class ResumeIssue {
        Missing,
        WriterChanged,
        InputRegressed,
        AttachUnconfirmed,
    }

    data class TerminalTarget(
        val node: String,
        val account: String,
        val profile: String,
        val terminal: String,
        val request: String,
        val epoch: ULong,
    ) {
        internal fun matchesTerminal(status: MobileTerminalStatus): Boolean =
            node == status.nodeId && account == status.account && profile == status.profile &&
                terminal == status.terminalId && request == status.requestId

        internal fun matches(status: MobileTerminalStatus): Boolean =
            epoch == status.writerEpoch && matchesTerminal(status)
    }
    data class ResumeTarget(
        val key: WindowKey,
        val sourceScope: String,
        val recoveryScope: String,
        val requestId: String,
        val account: String,
        val profile: String,
        val zoom: TerminalZoomResume,
        val ownerScope: String,
        val ownerReset: Long,
        val rejectedResize: TerminalResize? = null,
        val partialInput: MobileTerminalPartialInput? = null,
        val confirmedInputOffset: ULong = 0uL,
    ) {
        internal fun belongsTo(owner: String, reset: Long, device: String): Boolean =
            owner == ownerScope && reset == ownerReset && device == key.device

        internal fun matchesTerminal(status: MobileTerminalStatus): Boolean =
            matchesDirectoryKey(status) &&
                status.requestId == requestId && status.account == account && status.profile == profile

        internal fun matchesDirectoryKey(status: MobileTerminalStatus): Boolean =
            status.nodeId == key.node && status.terminalId == key.terminal

        internal fun directoryIssue(status: MobileTerminalStatus): ResumeIssue? = when {
            !matchesTerminal(status) -> ResumeIssue.Missing
            status.writerEpoch != key.epoch -> ResumeIssue.WriterChanged
            status.inputOffset < confirmedInputOffset -> ResumeIssue.InputRegressed
            else -> null
        }

        internal fun sameSource(source: String, binding: String): Boolean =
            source == sourceScope && binding == recoveryScope

        internal fun acceptsAttachment(status: MobileTerminalStatus, device: String, source: String, binding: String): Boolean =
            sameSource(source, binding) && device == key.device && status.phase == MobileTerminalPhase.ATTACHED &&
                key.epoch != ULong.MAX_VALUE && status.writerEpoch == key.epoch + 1uL &&
                matchesTerminal(status) && status.inputOffset >= confirmedInputOffset
    }

    class Tab internal constructor(val number: Int, key: WindowKey, internal val source: Source, internal var window: MobileTerminalWindow?, status: MobileTerminalStatus) {
        var key by mutableStateOf(key)
            private set
        var replayThrough by mutableStateOf(window?.replayThrough() ?: status.outputEnd)
            private set
        internal var receiptTarget by mutableStateOf(status.terminalTarget())
            private set
        var status by mutableStateOf(status)
            internal set
        var zoomPercent by mutableStateOf(TerminalDefaultZoom)
        var displayedZoomPercent by mutableStateOf(TerminalDefaultZoom)
        var pendingResize by mutableStateOf<PendingTerminalResize?>(null)
            internal set
        var rejectedResize by mutableStateOf<TerminalResize?>(null)
            internal set
        var screen by mutableStateOf<Screen?>(null)
            internal set
        var notice by mutableStateOf<Int?>(null)
            internal set
        /** Set once the user asked to end this session. */
        internal var end by mutableStateOf<TerminalEnd?>(null)
        internal var inputRejectionNotice by mutableStateOf<Int?>(null)
        internal var inputRejectionExpiry: Job? = null
        internal var observedPartialInput: MobileTerminalPartialInput? = null
        internal var partialInput by mutableStateOf<MobileTerminalPartialInput?>(null)
        internal var partialInputExpiry: Job? = null
        internal var previousPartialInput by mutableStateOf<MobileTerminalPartialInput?>(null)
        val displayedNotice: Int? get() = notice ?: inputRejectionNotice ?: rejectedResize?.let {
            R.string.shell_retained
        }
        internal var observer: Job? = null

        /** Follows a planned connection renewal: the same terminal under its next writer. */
        internal fun renewWriter(next: MobileTerminalStatus): Boolean {
            if (next.phase != MobileTerminalPhase.ATTACHED || next.writerEpoch <= receiptTarget.epoch ||
                !receiptTarget.matchesTerminal(next)
            ) return false
            replayThrough = window?.replayThrough() ?: return false
            receiptTarget = next.terminalTarget()
            key = key.copy(epoch = next.writerEpoch)
            return true
        }
    }

    init {
        scope.launch {
            access.states.collect { if (!access.current()) close() }
        }
        scope.launch {
            access.pinChanges.collect {
                known.toList().filter { !access.current(it.pin) }.forEach(::retire)
                try {
                    val available = access.sources()
                    if (authorized()) {
                        pins = available
                        removeClosedTabs()
                        prepareFirstSource()
                        resolveLaunchHost()
                    }
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    if (authorized()) {
                        notice = R.string.shell_read_error
                        launch?.takeIf { it.pin == null }?.let { failLaunch(it, R.string.shell_read_error) }
                    }
                }
            }
        }
    }

    private fun authorized() = !isClosed && access.current()
    private fun foreground() = presentation.presenter != null && authorized()
    private fun visible() = presenting && foreground()
    private fun pinnedSourceCurrent(source: Source) =
        !isClosed && !source.retired && access.current(source.pin)
    private fun live(source: Source) = pinnedSourceCurrent(source) && source.native.isCurrent()
    private fun selectedCurrent(source: Source) = selected === source && live(source)
    private fun current(source: Source) = visible() && selectedCurrent(source)

    fun matches(anchor: PinnedOnionAnchor) = authorized() && access.anchor == anchor

    private fun prepareFirstSource() {
        if (!foreground() || selected != null) return
        val resumePin = pins.firstOrNull { it.chatgptGatewayScope() == resumeTarget?.sourceScope }
        (resumePin ?: pins.firstOrNull())?.let { selectSource(it, continuingResume = resumePin != null) }
    }

    fun resumePresentation(owner: Any, focused: Boolean) {
        if (!authorized()) return
        if (presentation.presenter !== owner) {
            presentation.presenter?.let(::pausePresentation)
            presentation.bind(owner)
            prepareFirstSource()
            if (resumeTarget != null && !busy) resumeFromDirectory()
        }
        setWindowFocus(owner, focused)
    }

    fun setWindowFocus(owner: Any, focused: Boolean) {
        if (!presentation.focus(owner, focused)) return
        if (focused && visible()) active?.let(::bindWriter) else blur()
    }

    fun pausePresentation(owner: Any) {
        if (!presentation.release(owner)) return
        navigationEpoch++
        blur()
        cancelOperation()
        resumeRetry?.cancel()
        resumeRetry = null
        dismissOpen()
        dismissEnd()
        dismissTabEnd()
        dismissTabMenu()
        val started = launch?.takeIf { it.starting }
        if (started == null) cancelLaunch()
        else {
            // The host may already have opened it.
            started.job?.cancel()
            failLaunch(started, R.string.shell_outcome_unknown)
        }
    }

    fun present(target: ResumeTarget?): Boolean {
        if (!foreground()) return false
        presenting = true
        cancelResume()
        resumeTarget = target?.takeIf {
            it.belongsTo(resumeOwnerScope, access.anchor.reset, access.anchor.device)
        }
        resumeTarget?.let {
            val pin = pins.firstOrNull { pin -> pin.chatgptGatewayScope() == it.sourceScope }
            if (pin != null && !busy) {
                if (selectedPin !== pin) selectSource(pin, continuingResume = true) else refresh()
            }
        }
        return true
    }

    fun resumeTarget(): ResumeTarget? =
        resumeTarget ?: closedTarget ?: tabs.filter { it.end == null }.let { kept ->
            kept.firstOrNull { it === active } ?: kept.lastOrNull { it.window != null } ?: kept.lastOrNull()
        }?.let(::captureResume)

    private fun recoverable(tab: Tab): Boolean =
        tab.window == null && tab.status.phase == MobileTerminalPhase.UNKNOWN && access.current(tab.source.pin)

    private fun replacingTab(target: ResumeTarget?): Tab? =
        target?.let { resume ->
            tabs.firstOrNull {
                recoverable(it) && it.key == resume.key && resume.matchesTerminal(it.status) &&
                    resume.sameSource(it.source.pin.chatgptGatewayScope(), it.source.recoveryScope)
            }
        }

    private fun reconnectPin(tab: Tab): ServerProfile? {
        if (active !== tab || !visible() || busy || tab.end != null || !recoverable(tab)) return null
        return pinFor(tab)
    }

    fun canReconnect(tab: Tab): Boolean = reconnectPin(tab) != null

    fun reconnect(tab: Tab) {
        val pin = reconnectPin(tab) ?: return
        val target = captureResume(tab) ?: return
        showSources()
        resumeTarget = target
        if (selected?.takeIf(::selectedCurrent)?.pin === pin) refresh()
        else selectSource(pin, continuingResume = true)
    }

    private fun captureResume(tab: Tab): ResumeTarget? {
        // Never reattach a session that the user asked to end.
        if (tab.end != null) return null
        val status = tab.status
        if (status.phase != MobileTerminalPhase.ATTACHED && status.phase != MobileTerminalPhase.UNKNOWN) return null
        return ResumeTarget(
            tab.key, tab.source.pin.chatgptGatewayScope(), tab.source.recoveryScope, status.requestId,
            status.account, status.profile,
            TerminalZoomResume(tab.zoomPercent, tab.displayedZoomPercent, tab.pendingResize?.intent),
            resumeOwnerScope, access.anchor.reset, tab.rejectedResize,
            tab.partialInput?.takeIf { it.laterInputUnconfirmed } ?: tab.previousPartialInput,
            status.inputOffset,
        )
    }

    private fun cancelResume() {
        resumeIssue = null
        resumeTarget = null
        replacementAttempt = null
        pendingReplacement = null
        resumeRetries = 0
        resumeRetry?.cancel()
        resumeRetry = null
    }

    private fun retryResume(source: Source, target: ResumeTarget, lastIssue: ResumeIssue? = null) {
        if (!current(source) || resumeTarget !== target || resumeRetry != null) return
        val waitMillis = terminalResumeRetryDelay(resumeRetries)
        if (waitMillis == null) {
            cancelResume()
            resumeIssue = lastIssue
            if (lastIssue == null) notice = R.string.shell_reconnect
            return
        }
        resumeRetries++
        resumeRetry = source.scope.launch {
            delay(waitMillis)
            resumeRetry = null
            if (resumeTarget === target && current(source)) refresh()
        }
    }

    private fun resumeFromDirectory() {
        val target = resumeTarget ?: return
        if (!visible() || busy) return
        if (continueCarrierReplacement()) return
        val pin = pins.firstOrNull { it.chatgptGatewayScope() == target.sourceScope }
        if (pin == null) {
            cancelResume()
            return
        }
        if (selectedPin !== pin) {
            selectSource(pin, continuingResume = true)
            return
        }
        val source = selected ?: return
        if (!selectedCurrent(source)) return
        if (!target.sameSource(source.pin.chatgptGatewayScope(), source.recoveryScope)) {
            cancelResume()
            resumeIssue = ResumeIssue.Missing
            return
        }
        val matching = choices.firstOrNull { it.source === source && target.matchesDirectoryKey(it.status) }
        if (matching == null) {
            retryResume(source, target, lastIssue = ResumeIssue.Missing)
            return
        }
        val status = matching.status
        val issue = target.directoryIssue(status)
        if (issue != null) {
            cancelResume()
            if (issue != ResumeIssue.Missing) observed = status
            resumeIssue = issue
            return
        }
        when (matching.status.phase) {
            MobileTerminalPhase.DETACHED -> attach(matching, target)
            MobileTerminalPhase.ATTACHED -> retryResume(matching.source, target)
            else -> {
                cancelResume()
                observed = matching.status
            }
        }
    }

    fun hide() {
        val shouldRefresh = tabs.isNotEmpty() || pendingOperation != null || launch?.starting == true
        presenting = false
        showSources()
        dismissOpen()
        dismissEnd()
        dismissTabEnd()
        dismissTabMenu()
        cancelLaunch()
        tabs.forEach(::scrub)
        tabs = emptyList()
        if (shouldRefresh) refresh()
    }

    fun selectSource(pin: ServerProfile) = selectSource(pin, continuingResume = false)

    private fun selectSource(pin: ServerProfile, continuingResume: Boolean) {
        if (!foreground() || busy || pins.none { it === pin } || !access.current(pin)) return
        if (!continuingResume) cancelResume()
        moveToSources()
        clearDirectory()
        receipts = emptyList()
        selected = try {
            sourceFor(pin) ?: return
        } catch (error: Exception) {
            notice = terminalIssue(error)
            null
        }
        selected?.takeUnless(::live)?.let(::retire)
        refresh()
    }

    /** The live source of this pin, opened if needed. */
    private fun sourceFor(pin: ServerProfile): Source? {
        known.firstOrNull { it.pin === pin && live(it) }?.let { return it }
        val native = access.openTerminal(pin) ?: return null
        val lease = access.lease(pin, native::retire)
        if (lease == null) {
            native.retire()
            native.close()
            return null
        }
        return Source(pin, native, lease, scope).also { source ->
            known.add(source)
            source.scope.launch {
                native.awaitRetired()
                if (!isClosed) retire(source)
            }
        }
    }

    /** The current pin of this tab's host. The one it was opened with can be replaced meanwhile. */
    private fun pinFor(tab: Tab): ServerProfile? {
        val sourceScope = tab.source.pin.chatgptGatewayScope()
        return pins.firstOrNull { it.chatgptGatewayScope() == sourceScope && access.current(it) }
    }

    fun showSources() {
        cancelResume()
        moveToSources()
    }

    private fun moveToSources() {
        cancelOperation()
        navigationEpoch++
        blur()
        active = null
        removeClosedTabs()
    }

    fun refresh() {
        val source = selected ?: return
        if (!foreground() || !selectedCurrent(source) || busy) return
        resumeRetry?.cancel()
        resumeRetry = null
        clearDirectory()
        notice = null
        resumeIssue = null
        busy = true
        source.scope.launch {
            var refreshed = false
            try {
                val receiptIssue = try {
                    refreshReceipts(source)
                    null
                } catch (error: MobileTerminalException.Storage) {
                    if (selectedCurrent(source)) receipts = emptyList()
                    terminalIssue(error)
                }
                if (!loadDirectory(source)) return@launch
                if (receiptIssue != null) notice = receiptIssue
                refreshed = true
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (selectedCurrent(source)) {
                    notice = terminalIssue(error)
                    resumeTarget?.let { target ->
                        if (target.sourceScope == source.pin.chatgptGatewayScope()) {
                            if (error.isTerminalResumeRetryable()) retryResume(source, target) else cancelResume()
                        }
                    }
                }
            } finally {
                if (selectedCurrent(source)) {
                    busy = false
                    val target = resumeTarget
                    if (pendingReplacement != null || refreshed ||
                        (target != null && target.sourceScope != source.pin.chatgptGatewayScope())
                    ) {
                        resumeFromDirectory()
                    }
                }
            }
        }
    }

    private suspend fun loadDirectory(source: Source, view: Long? = null): Boolean {
        fun acceptsDirectory(): Boolean =
            selectedCurrent(source) && (view == null || (presenting && navigationEpoch == view))

        if (!acceptsDirectory()) return false
        val directory = source.native.directory()
        if (!acceptsDirectory()) {
            directory.close()
            return false
        }
        source.directory = directory
        profiles = directory.profiles()
        choices = directory.choices().map { Choice(source, it, it.observed()) }
        return true
    }

    private suspend fun refreshReceipts(source: Source) {
        val saved = source.native.receipts()
        if (selectedCurrent(source)) receipts = saved
    }

    fun requestOpen(profile: MobileTerminalProfile, grid: TerminalGrid, folder: String? = null) {
        val source = selected ?: return
        val directory = source.directory ?: return
        if (!current(source) || busy || !hasTabRoom || profiles.none { it === profile }) return
        cancelResume()
        dismissOpen()
        try {
            val native = directory.prepare(profile, grid, folder)
            try {
                plan = Plan(source, profile, native, native.receipt())
            } catch (error: Exception) {
                native.close()
                throw error
            }
        } catch (error: Exception) {
            notice = terminalIssue(error)
        }
    }

    fun updateOpenViewport(expected: Plan, grid: TerminalGrid) {
        if (plan === expected && current(expected.source) && !expected.grid.matchesOpenViewport(grid)) {
            requestOpen(expected.profile, grid, expected.receipt.startDirectory)
        }
    }

    fun dismissOpen(expected: Plan? = null) {
        if (expected != null && plan !== expected) return
        plan?.native?.close()
        plan = null
    }

    fun open(approved: Plan, viewport: TerminalGrid?) {
        val source = approved.source
        if (plan !== approved || !approved.grid.matchesOpenViewport(viewport) || !current(source) || busy || !hasTabRoom) return
        val view = navigationEpoch
        plan = null
        operation(source, { terminalStartIssue(it, attachedInApp()) }, opening = approved.profile) {
            try {
                approved.native.use {
                    val started = it.start()
                    val newWindow = started.window
                    if (newWindow == null) {
                        if (current(source)) observed = started.status
                    } else adopt(source, newWindow, view)
                }
            } finally {
                if (current(source)) refreshReceipts(source)
            }
        }
    }

    fun attach(choice: Choice) = attach(choice, resume = null)

    private fun attach(choice: Choice, resume: ResumeTarget?) {
        if (!ownsChoice(choice) || busy || choice.status.phase != MobileTerminalPhase.DETACHED) return
        if (!hasTabRoom && replacingTab(resume) == null) return
        if (resume == null) cancelResume()
        val view = navigationEpoch
        operation(choice.source) {
            val adopted = try {
                adopt(choice.source, choice.native.attach(), view, resume)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (resume == null && (error is MobileTerminalException.Unknown || error is MobileTerminalException.Stale)) {
                    reviewManualAttach(choice, view)
                    return@operation
                }
                if (resume != null && resumeTarget === resume) {
                    if (error.isTerminalResumeRetryable() || error is MobileTerminalException.Stale) {
                        retryResume(choice.source, resume)
                    } else {
                        cancelResume()
                    }
                }
                throw error
            }
            if (resume != null && resumeTarget === resume) {
                if (adopted) cancelResume() else retryResume(choice.source, resume)
            } else if (resume == null && !adopted) {
                reviewManualAttach(choice, view)
            }
        }
    }

    private suspend fun reviewManualAttach(choice: Choice, view: Long) {
        if (!ownsChoice(choice) || navigationEpoch != view) return
        val source = choice.source
        val target = choice.status.terminalTarget()
        clearDirectory()
        resumeIssue = ResumeIssue.AttachUnconfirmed
        if (!loadDirectory(source, view)) return
        val status = choices.firstOrNull { it.source === source && target.matchesTerminal(it.status) }?.status
        observed = status
        resumeIssue = when {
            status == null -> ResumeIssue.Missing
            status.writerEpoch != target.epoch -> ResumeIssue.WriterChanged
            status.inputOffset < choice.status.inputOffset -> ResumeIssue.InputRegressed
            else -> ResumeIssue.AttachUnconfirmed
        }
    }

    fun lookup(choice: Choice) {
        if (!ownsChoice(choice) || busy) return
        cancelResume()
        operation(choice.source) {
            val result = choice.native.lookup()
            if (ownsChoice(choice)) observed = result
        }
    }

    fun requestEnd(choice: Choice) {
        if (ownsChoice(choice) && !busy) {
            cancelResume()
            ending = choice
        }
    }

    fun dismissEnd() { ending = null }

    fun end(choice: Choice) {
        if (ending !== choice || !ownsChoice(choice) || busy) return
        ending = null
        operation(choice.source) {
            val result = choice.native.closeRemote()
            if (ownsChoice(choice)) observed = result
        }
    }

    private fun ownsChoice(choice: Choice) = current(choice.source) && choices.any { it === choice }

    private fun operation(
        source: Source,
        issue: (Exception) -> Int = ::terminalIssue,
        opening: MobileTerminalProfile? = null,
        work: suspend () -> Unit,
    ) {
        if (!current(source) || busy) return
        openingProfile = opening
        busy = true
        notice = null
        observed = null
        val operationId = Any()
        pendingOperationId = operationId
        val job = source.scope.launch(start = CoroutineStart.LAZY) {
            try {
                work()
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (current(source)) notice = issue(error)
            } finally {
                if (pendingOperationId === operationId) {
                    pendingOperationId = null
                    pendingOperation = null
                    openingProfile = null
                    if (current(source)) {
                        busy = false
                        continueCarrierReplacement()
                    }
                }
            }
        }
        pendingOperation = job
        job.start()
    }

    private fun cancelOperation() {
        val cancelled = pendingOperation ?: return
        pendingOperation = null
        pendingOperationId = null
        openingProfile = null
        busy = false
        cancelled.cancel()
    }

    private suspend fun adopt(
        source: Source,
        window: MobileTerminalWindow,
        view: Long,
        resume: ResumeTarget? = null,
        launched: Launch? = null,
    ): Boolean {
        // The host of a launch need not be the selected source.
        fun accepts() = if (launched == null) current(source) && navigationEpoch == view
            else visible() && live(source) && launch === launched
        var adopted = false
        var unownedFrame: MobileTerminalFrame? = null
        try {
            val frame = window.nextFrame(0uL) ?: return false
            unownedFrame = frame
            val decoded = withContext(Dispatchers.Default) { decodeFrame(frame) }
            if (!accepts()) return false
            val status = decoded.status
            if (resume != null && !resume.acceptsAttachment(
                    status, access.anchor.device, source.pin.chatgptGatewayScope(), source.recoveryScope,
                )
            ) {
                return false
            }
            val previous = replacingTab(resume)
            if (tabs.size >= TerminalMaxTabs && previous == null) return false
            val key = WindowKey(status.nodeId, access.anchor.device, status.terminalId, status.writerEpoch)
            if (tabs.any { tab -> tab.key == key }) return false
            val tab = Tab(previous?.number ?: ++nextTab, key, source, window, status).also {
                if (resume != null) {
                    it.zoomPercent = resume.zoom.targetPercent
                    it.displayedZoomPercent = resume.zoom.displayedAt(TerminalGrid(status.rows, status.cols))
                    it.rejectedResize = resume.rejectedResize
                    it.previousPartialInput = resume.partialInput
                }
            }
            applyFrame(tab, decoded)
            if (previous == null) tabs = tabs + tab
            else {
                scrub(previous)
                tabs = tabs.map { existing -> if (existing === previous) tab else existing }
            }
            adopted = true
            // Whoever changed to another tab during a launch stays there. A focus change would also
            // void an open or attach that was started meanwhile.
            if (launched == null || (pendingOperation == null && (navigationEpoch == view || active == null))) {
                focusTab(tab)
            }
            // Enter the observer's cleanup scope even if its parent was cancelled.
            tab.observer = source.scope.launch(start = CoroutineStart.UNDISPATCHED) {
                observe(tab, window, frame, decoded.screen)
            }
            unownedFrame = null
        } finally {
            unownedFrame?.close()
            if (!adopted) {
                window.stopTerminal()
                window.close()
            }
        }
        return adopted
    }

    private suspend fun observe(
        tab: Tab,
        window: MobileTerminalWindow,
        initial: MobileTerminalFrame,
        initialScreen: Screen?,
    ) {
        var baseline = initial
        try {
            // The native diff and its row/style decoding can be large after a
            // resize or while output is streaming. Only commit UI state on Main.
            withContext(Dispatchers.Default) {
                var after = baseline.revision()
                var previousScreen = initialScreen
                while (true) {
                    val frame = window.nextFrame(after) ?: break
                    var retained = false
                    try {
                        after = frame.revision()
                        val decoded = decodeFrame(frame, baseline, previousScreen)
                        val stillAttached = withContext(Dispatchers.Main.immediate) commit@{
                            if (tab.window !== window || !live(tab.source)) return@commit false
                            applyFrame(tab, decoded)
                            decoded.status.phase == MobileTerminalPhase.ATTACHED
                        }
                        if (!stillAttached) break
                        val previous = baseline
                        baseline = frame
                        previousScreen = decoded.screen
                        retained = true
                        previous.close()
                    } finally {
                        if (!retained) frame.close()
                    }
                }
            }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (tab.window === window) tab.notice = terminalIssue(error)
        } finally {
            baseline.close()
            if (tab.window === window) {
                if (tab.status.phase == MobileTerminalPhase.ATTACHED) tab.status = tab.status.copy(phase = MobileTerminalPhase.UNKNOWN)
                if (active === tab) blur()
                tab.screen = null
                tab.window = null
                window.stopTerminal()
                window.close()
                removeClosedTabs()
            }
        }
    }

    private data class DecodedFrame(
        val status: MobileTerminalStatus,
        val notice: Int?,
        val partialInput: MobileTerminalPartialInput?,
        val resizeReceipt: MobileTerminalResizeReceipt?,
        val screen: Screen?,
    )

    private fun decodeFrame(
        frame: MobileTerminalFrame,
        baseline: MobileTerminalFrame? = null,
        previousScreen: Screen? = null,
    ): DecodedFrame {
        val status = frame.status()
        val screen = if (status.phase == MobileTerminalPhase.ATTACHED) {
            frame.screenUpdateSince(baseline.takeIf { previousScreen != null })
                ?.let { Screen.applyUpdate(it, previousScreen) }
        } else null
        return DecodedFrame(
            status, frame.streamIssue()?.label(), frame.partialInput(), frame.resizeReceipt(), screen,
        )
    }

    private fun applyFrame(tab: Tab, frame: DecodedFrame) {
        val status = frame.status
        if (status.inputOffset > tab.status.inputOffset) tab.previousPartialInput = null
        val renewed = tab.renewWriter(status)
        tab.status = status
        tab.notice = frame.notice
        applyPartialInput(tab, frame.partialInput)
        val resize = tab.pendingResize
        val receipt = frame.resizeReceipt
        if (resize != null && receipt != null) {
            val completion = resize.completion(receipt.request, TerminalGrid(receipt.rows, receipt.cols), receipt.accepted)
            when (completion) {
                TerminalResizeCompletion.Applied -> tab.displayedZoomPercent = resize.intent.zoomPercent
                TerminalResizeCompletion.Refused -> tab.rejectedResize = resize.intent
                TerminalResizeCompletion.Discarded, null -> Unit
            }
            if (completion != null) tab.pendingResize = null
        }
        tab.screen = frame.screen
        if (renewed && active === tab && visible()) {
            blur()
            bindWriter(tab)
        }
    }

    private fun applyPartialInput(tab: Tab, receipt: MobileTerminalPartialInput?) {
        if (tab.observedPartialInput == receipt) return
        tab.observedPartialInput = receipt
        tab.partialInputExpiry?.cancel()
        tab.partialInputExpiry = null
        tab.partialInput = receipt
        if (receipt != null && !receipt.laterInputUnconfirmed) {
            tab.partialInputExpiry = tab.source.scope.launch {
                delay(TerminalInputNoticeMillis)
                if (tab.partialInput == receipt) {
                    tab.partialInput = null
                    tab.partialInputExpiry = null
                }
            }
        }
    }

    fun focus(tab: Tab) {
        if (!visible() || tabs.none { it === tab } || !access.current(tab.source.pin)) return
        cancelResume()
        cancelOperation()
        focusTab(tab)
    }

    private fun focusTab(tab: Tab) {
        if (!visible() || tabs.none { it === tab }) return
        navigationEpoch++
        blur()
        active = tab
        removeClosedTabs()
        bindWriter(tab)
    }

    private fun bindWriter(tab: Tab) {
        if (!presentation.focused || tab.end != null) return
        if (!live(tab.source) || tab.status.phase != MobileTerminalPhase.ATTACHED) return
        val epoch = tab.status.writerEpoch
        val lease = tab.window?.focusWriter(epoch) ?: return
        writer = input.focus(tab, epoch, lease)
    }

    fun displayed(ticket: RemoteTerminalInputGate.Ticket<Tab>, exact: MobileTerminalStatus) {
        val tab = ticket.window
        if (!visible() || !presentation.focused || writer !== ticket || active !== tab || !live(tab.source) ||
            !tab.receiptTarget.matches(exact) || !tab.receiptTarget.matches(tab.status) ||
            exact.phase != MobileTerminalPhase.ATTACHED || tab.status.phase != MobileTerminalPhase.ATTACHED
        ) return
        if (tab.window?.acknowledgeDisplay(ticket.lease, ticket.epoch, exact.requestId, exact.outputEnd) == true &&
            input.displayed(ticket)
        ) {
            inputReady = true
        }
    }

    fun displayedTarget(ticket: RemoteTerminalInputGate.Ticket<Tab>): TerminalTarget? {
        val tab = ticket.window
        return tab.receiptTarget.takeIf {
            permits(ticket) && tab.window != null && tab.status.phase == MobileTerminalPhase.ATTACHED &&
                it.matches(tab.status)
        }
    }

    fun send(ticket: RemoteTerminalInputGate.Ticket<Tab>, bytes: ByteArray): Boolean {
        try {
            if (!permits(ticket)) return false
            val accepted = ticket.window.window?.sendTerminalInput(ticket.lease, ticket.epoch, bytes) == true
            if (!accepted) reportInputRejection(ticket, R.string.shell_input_queue)
            return accepted
        } finally {
            bytes.fill(0)
        }
    }

    fun sendCursorKey(ticket: RemoteTerminalInputGate.Ticket<Tab>, key: MobileTerminalCursorKey): Boolean {
        if (!permits(ticket)) return false
        val accepted = ticket.window.window?.sendTerminalCursorKey(ticket.lease, ticket.epoch, key) == true
        if (!accepted) reportInputRejection(ticket, R.string.shell_input_discarded)
        return accepted
    }

    fun paste(ticket: RemoteTerminalInputGate.Ticket<Tab>, text: String): Boolean {
        if (text.isEmpty() || !permits(ticket)) return false
        val bytes = remoteTerminalInput(text)
        if (bytes == null) {
            reportInputRejection(ticket, R.string.shell_paste_limit)
            return false
        }
        try {
            val accepted = ticket.window.window?.pasteTerminalInput(ticket.lease, ticket.epoch, bytes) == true
            if (!accepted) {
                reportInputRejection(ticket, R.string.shell_paste_refused)
            }
            return accepted
        } finally {
            bytes.fill(0)
        }
    }

    private fun reportInputRejection(ticket: RemoteTerminalInputGate.Ticket<Tab>, message: Int) {
        if (!permits(ticket)) return
        val tab = ticket.window
        // Native frames report other events and can arrive before this warning is drawn.
        tab.inputRejectionNotice = message
        tab.inputRejectionExpiry?.cancel()
        tab.inputRejectionExpiry = tab.source.scope.launch {
            delay(TerminalInputNoticeMillis)
            if (writer === ticket) {
                tab.inputRejectionNotice = null
                tab.inputRejectionExpiry = null
            }
        }
    }

    fun reportImeCompositionRejected(ticket: RemoteTerminalInputGate.Ticket<Tab>, message: Int) {
        reportInputRejection(ticket, message)
    }

    suspend fun resize(
        ticket: RemoteTerminalInputGate.Ticket<Tab>,
        resize: TerminalResize,
        stillCurrent: () -> Boolean,
    ) {
        val tab = ticket.window
        val window = tab.window ?: return
        val (rows, cols) = resize.grid
        fun current() = stillCurrent() && tab.window === window && permits(ticket) && tab.pendingResize == null
        val finished = withTimeoutOrNull(TerminalResizeAdmissionMillis) {
            while (current()) {
                currentCoroutineContext().ensureActive()
                val displayed = TerminalGrid(tab.status.rows, tab.status.cols)
                if (!resize.needsUpdate(displayed, tab.rejectedResize)) break
                if (resize.grid == displayed) {
                    tab.rejectedResize = null
                    break
                }
                val request = window.resizeTerminal(ticket.lease, ticket.epoch, rows, cols)
                if (request != null) {
                    tab.pendingResize = PendingTerminalResize(request, resize)
                    tab.rejectedResize = null
                    break
                }
                // This wait can be cancelled because it never submits a resize.
                if (!window.waitForResizeCapacity(ticket.lease, ticket.epoch, rows, cols)) return@withTimeoutOrNull false
            }
            true
        }
        if (finished != true && current()) {
            tab.rejectedResize = resize
            reportInputRejection(ticket, R.string.shell_resize_busy)
        }
    }

    fun scroll(ticket: RemoteTerminalInputGate.Ticket<Tab>, displayEpoch: ULong, delta: Short, row: UShort, col: UShort) {
        if (permits(ticket) && ticket.window.screen?.displayEpoch == displayEpoch) {
            ticket.window.window?.scrollTerminal(ticket.lease, ticket.epoch, displayEpoch, delta, row, col)
        }
    }

    fun canRead(tab: Tab): Boolean =
        visible() && active === tab && live(tab.source) && tab.window?.canReadScreen() == true

    fun canSelectText(ticket: RemoteTerminalInputGate.Ticket<Tab>?): Boolean =
        ticket != null && permits(ticket) && ticket.window.window?.canReadScreen() == true

    /** Copies the retained text once. Null if the terminal closed or its text changed owner meanwhile. */
    suspend fun readText(ticket: RemoteTerminalInputGate.Ticket<Tab>): TerminalFrozenText? {
        val tab = ticket.window
        val window = tab.window ?: return null
        if (!canSelectText(ticket)) return null
        val text = withContext(Dispatchers.Default) {
            var frozen: ULong? = null
            try {
                readTerminalText { from, snapshot ->
                    window.terminalText(from, TerminalTextPageRows, snapshot)?.also {
                        if (snapshot == null) frozen = it.epoch
                    }
                }
            } catch (error: CancellationException) {
                // A subclass of the exception below.
                throw error
            } catch (_: IllegalStateException) {
                // The native window was closed in parallel.
                null
            } finally {
                try {
                    frozen?.let(window::releaseTerminalText)
                } catch (_: IllegalStateException) {
                    // Closing the window already dropped the frozen text.
                }
            }
        }
        return text?.takeIf { tab.window === window && canSelectText(ticket) }
    }

    fun reportSelectionUnavailable(ticket: RemoteTerminalInputGate.Ticket<Tab>) {
        reportInputRejection(ticket, R.string.terminal_selection_unavailable)
    }

    fun copyText(tab: Tab): String? {
        val screen = tab.screen ?: return null
        if (!canRead(tab) || tab.window?.canReadSelection(screen.displayEpoch) != true) return null
        return screen.rows.joinToString("\n") { it.text.trimEnd() }
            .takeIf { canRead(tab) && tab.window?.canReadSelection(screen.displayEpoch) == true }
    }

    // The Rust writer checks the native source lifetime and exact lease before queueing.
    private fun permits(ticket: RemoteTerminalInputGate.Ticket<Tab>) =
        visible() && presentation.focused && active === ticket.window && writer === ticket && inputReady &&
            input.permits(ticket) && pinnedSourceCurrent(ticket.window.source)

    private fun blur() {
        val retired = writer
        writer = null
        inputReady = false
        if (retired != null) {
            retired.window.inputRejectionExpiry?.cancel()
            retired.window.inputRejectionExpiry = null
            retired.window.inputRejectionNotice = null
            // Only the native worker knows whether a queued resize was sent.
            // Retain its ticket until the original tab gets the exact receipt.
            input.clear(retired)
            retired.window.window?.blurWriter(retired.lease)
        }
    }

    fun detach(tab: Tab) {
        if (!visible() || active !== tab || !live(tab.source)) return
        if (tab.window?.detachTerminal() == true) blur()
        else tab.notice = R.string.shell_detach_busy
    }

    fun disconnect(tab: Tab) {
        if (!visible() || tabs.none { it === tab }) return
        if (active === tab) showSources()
        scrub(tab)
        tabs = tabs.filterNot { it === tab }
    }

    /** Ends the session of this tab. Nothing tells whether a program runs in it, so only an ended one needs no confirmation. */
    fun requestTabEnd(tab: Tab) {
        if (!visible() || tabs.none { it === tab } || tab.end === TerminalEnd.Running) return
        if (terminalEnded(tab.status.phase)) closeTab(tab) else endingTab = tab
    }

    fun dismissTabEnd() { endingTab = null }

    fun endTab(tab: Tab) {
        if (endingTab !== tab || !visible()) return
        endingTab = null
        runTabEnd(tab)
    }

    fun retryTabEnd(tab: Tab) {
        if (!visible() || tab.end == null || tab.end === TerminalEnd.Running) return
        runTabEnd(tab)
    }

    /** Closes only the view. The session keeps whatever state it has. */
    fun closeTabView(tab: Tab) {
        if (!visible() || tab.end == null || tab.end === TerminalEnd.Running) return
        closeTab(tab)
    }

    private fun runTabEnd(tab: Tab) {
        if (tabs.none { it === tab } || tab.end === TerminalEnd.Running) return
        // It can end by itself while the confirmation or an unconfirmed result is shown.
        if (terminalEnded(tab.status.phase)) {
            closeTab(tab)
            return
        }
        cancelResume()
        if (active === tab) blur()
        val window = tab.window
        val earlier = tab.end as? TerminalEnd.Unconfirmed
        tab.end = TerminalEnd.Running
        // Not the source's scope: a source that retires meanwhile must still give a result.
        scope.launch(start = CoroutineStart.UNDISPATCHED) {
            val next = try {
                if (window != null) {
                    val result = window.endRemote()
                    tab.status = result.status
                    terminalEndResult(result.confirmed)
                } else endListed(tab)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                terminalEndFailure(error, earlier)
            }
            finishTabEnd(tab, next)
        }
    }

    /** Without its window the terminal is found in a fresh list. That list is the state query before at most one close. */
    private suspend fun endListed(tab: Tab): TerminalEnd? {
        val source = pinFor(tab)?.let(::sourceFor) ?: throw MobileTerminalException.SourceChanged()
        if (source.recoveryScope != tab.source.recoveryScope) throw MobileTerminalException.IdentityChanged()
        val directory = source.native.directory()
        val listed = directory.choices()
        try {
            val choice = listed.firstOrNull { tab.receiptTarget.matchesTerminal(it.observed()) }
                ?: return TerminalEnd.Unconfirmed(R.string.remote_terminal_resume_missing)
            val observed = choice.observed()
            tab.status = observed
            if (terminalEnded(observed.phase)) return null
            val status = choice.closeRemote()
            tab.status = status
            return terminalEndResult(terminalEnded(status.phase))
        } finally {
            listed.forEach { it.close() }
            directory.close()
        }
    }

    private fun finishTabEnd(tab: Tab, next: TerminalEnd?) {
        when {
            next == null -> closeTab(tab)
            tabs.any { it === tab } -> tab.end = next
            authorized() -> notice = R.string.terminal_tab_end_unconfirmed
        }
    }

    private fun closeTab(tab: Tab) {
        if (tabs.none { it === tab }) return
        val wasActive = active === tab
        val next = if (wasActive) terminalNeighbour(tabs, tab) else null
        if (endingTab === tab) dismissTabEnd()
        if (tabMenu === tab) dismissTabMenu()
        if (wasActive) blur()
        scrub(tab)
        tabs = tabs.filterNot { it === tab }
        if (!wasActive) return
        navigationEpoch++
        active = next
        if (next != null) bindWriter(next) else if (visible()) refresh()
    }

    fun showTabMenu(tab: Tab) {
        if (visible() && tabs.any { it === tab }) tabMenu = tab
    }

    fun dismissTabMenu() { tabMenu = null }

    /** Opens another session. While one is on its way, a second tap only shows its progress. */
    fun requestNew() {
        val running = launch
        if (running != null) running.detail = true
        else if (begin(Launch(null))) resolveLaunchHost()
    }

    /** Opens a new session with the host, profile and start folder of this one. */
    fun duplicate(tab: Tab) {
        if (!visible() || tabs.none { it === tab }) return
        val next = Launch.duplicate(tab.status)
        if (!begin(next) || next.failure != null) return
        val pin = pinFor(tab)
        if (pin == null) failLaunch(next, R.string.shell_source_changed) else chooseHost(next, pin)
    }

    /**
     * Opens a session in this folder of the host with this server node id. False if this view is
     * not shown or another session is still being opened. A failure is shown in the terminal.
     */
    fun openIn(sourceId: String, directory: String): Boolean {
        if (!begin(Launch(directory, sourceId))) return false
        resolveLaunchHost()
        return true
    }

    private fun begin(next: Launch): Boolean {
        if (!visible()) return false
        // Two quick taps open one session.
        if (launch?.let { it.failure == null } == true) return false
        cancelLaunch()
        launch = next
        if (!hasTabRoom || attachedInApp() >= TerminalMaxTabs) failLaunch(next, R.string.shell_limit)
        else cancelResume()
        return true
    }

    /** Runs again when the pins arrive. Several hosts without a wish wait for the user. */
    private fun resolveLaunchHost() {
        val pending = launch?.takeIf { it.pin == null && it.failure == null } ?: return
        if (pins.isEmpty()) return
        if (pending.sourceId == null) {
            pins.singleOrNull()?.let { chooseHost(pending, it) }
            return
        }
        val pin = pins.singleOrNull { it.serverNodeId == pending.sourceId }
        if (pin == null) failLaunch(pending, R.string.terminal_tab_host_missing) else chooseHost(pending, pin)
    }

    fun chooseHost(expected: Launch, pin: ServerProfile, fromPicker: Boolean = false) {
        if (launch !== expected || expected.pin != null || expected.failure != null || !visible()) return
        if (pins.none { it === pin } || !access.current(pin)) {
            failLaunch(expected, R.string.shell_source_changed)
            return
        }
        if (!expected.selectHost(pin, fromPicker)) return
        expected.job = scope.launch {
            try {
                val source = sourceFor(pin) ?: throw MobileTerminalException.SourceChanged()
                // Its own listing: the one of the Sources view closes with every refresh.
                val listing = source.native.directory()
                if (launch !== expected) {
                    listing.close()
                    return@launch
                }
                expected.source = source
                expected.listing = listing
                if (expected.directory != null && !listing.supportsDirectory()) {
                    throw MobileTerminalException.UpdateRequired()
                }
                val offered = terminalLaunchProfiles(listing.profiles(), expected.wanted)
                expected.profiles = offered
                if (offered.isEmpty()) {
                    failLaunch(
                        expected,
                        if (expected.wanted != null) R.string.shell_profile_changed else R.string.terminal_tab_no_profile,
                    )
                } else {
                    expected.profile = offered.singleOrNull()
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                failLaunch(expected, terminalIssue(error))
            }
        }
    }

    fun chooseProfile(expected: Launch, profile: MobileTerminalProfile) {
        if (launch === expected) expected.selectProfile(profile)
    }

    /** Starts a resolved launch. An uncertain start is reported and never repeated. */
    fun startLaunch(expected: Launch, grid: TerminalGrid) {
        if (launch !== expected || !visible() || pendingOperation != null || expected.starting) return
        val source = expected.source ?: return
        val listing = expected.listing ?: return
        val profile = expected.profile ?: return
        if (tabs.size >= TerminalMaxTabs) {
            failLaunch(expected, R.string.shell_limit)
            return
        }
        if (!expected.claimStart()) return
        val view = navigationEpoch
        expected.job = scope.launch {
            try {
                val opened = listing.prepare(profile, grid, expected.directory).use {
                    val window = it.start().window
                    window != null && adopt(source, window, view, launched = expected)
                }
                if (opened) releaseLaunch(expected) else failLaunch(expected, R.string.shell_outcome_unknown)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                failLaunch(expected, terminalStartIssue(error, attachedInApp()))
            }
            try {
                if (selectedCurrent(source)) refreshReceipts(source)
            } catch (error: Exception) {
                // The next refresh reads the receipts again and reports the reason.
                if (error is CancellationException) throw error
            }
        }
    }

    fun dismissLaunch(expected: Launch) {
        if (launch !== expected) return
        if (expected.starting) expected.detail = false else cancelLaunch()
    }

    private fun failLaunch(expected: Launch, issue: Int) {
        if (launch !== expected) return
        expected.failure = issue
        expected.starting = false
        closeListing(expected)
    }

    private fun releaseLaunch(expected: Launch) {
        closeListing(expected)
        if (launch === expected) launch = null
    }

    private fun cancelLaunch() {
        val cancelled = launch ?: return
        cancelled.job?.cancel()
        releaseLaunch(cancelled)
    }

    private fun closeListing(expected: Launch) {
        expected.listing?.close()
        expected.listing = null
    }

    private fun removeClosedTabs() {
        if (active?.let { !access.current(it.source.pin) } == true) {
            blur()
            active = null
        }
        tabs = tabs.filter {
            it === active || it.window != null || recoverable(it) ||
                // The result of a requested end is still shown.
                (it.end != null && access.current(it.source.pin))
        }
        if (tabs.none { it === endingTab }) dismissTabEnd()
        if (tabs.none { it === tabMenu }) dismissTabMenu()
    }

    private fun scrub(tab: Tab, retainRecovery: Boolean = false) {
        val unfinishedInput = if (retainRecovery) {
            tab.partialInput?.takeIf { it.laterInputUnconfirmed } ?: tab.previousPartialInput
        } else null
        val link = tab.window
        tab.window = null
        tab.screen = null
        applyPartialInput(tab, null)
        tab.previousPartialInput = unfinishedInput
        if (tab.status.phase == MobileTerminalPhase.ATTACHED) tab.status = tab.status.copy(phase = MobileTerminalPhase.UNKNOWN)
        link?.stopTerminal()
        tab.observer?.cancel()
        link?.close()
    }

    private fun clearDirectory() {
        dismissOpen()
        dismissEnd()
        choices.forEach { it.native.close() }
        choices = emptyList()
        profiles = emptyList()
        observed = null
        selected?.directory?.close()
        selected?.directory = null
    }

    private fun retire(source: Source) {
        if (source.retired) return
        val wasSelected = selected === source
        val activeTab = active?.takeIf { it.source === source }
        val waitingOnDirectory = pendingReplacement?.takeIf {
            wasSelected && activeTab == null && it.directorySource === source &&
                it.view == navigationEpoch && resumeTarget === it.target &&
                isPresented && (!access.current() || access.current(it.pin))
        }
        val target = if (isPresented && (wasSelected || activeTab != null) &&
            (!access.current() || access.current(source.pin))
        ) {
            resumeTarget?.takeIf { it.sourceScope == source.pin.chatgptGatewayScope() }
                ?: activeTab?.let(::captureResume)
        } else null
        val alreadyAttempted = target != null && replacementAttempt === target
        source.retired = true
        if (activeTab != null) blur()
        if (wasSelected) {
            cancelResume()
            cancelOperation()
            clearDirectory()
            selected = null
            receipts = emptyList()
            busy = false
            notice = R.string.shell_source_changed
        }
        source.native.retire()
        source.lease.close()
        val retainRecovery = access.current(source.pin)
        tabs.filter { it.source === source }.forEach { scrub(it, retainRecovery) }
        removeClosedTabs()
        source.scope.cancel()
        source.native.close()
        known.remove(source)
        if (waitingOnDirectory != null) {
            resumeTarget = waitingOnDirectory.target
            replaceRetiredCarrier(waitingOnDirectory.pin, waitingOnDirectory.target)
        } else if (target != null) {
            if (!wasSelected) cancelResume()
            resumeTarget = target
            if (alreadyAttempted) replacementAttempt = target
            replaceRetiredCarrier(source.pin, target)
        }
    }

    private fun replaceRetiredCarrier(pin: ServerProfile, target: ResumeTarget) {
        if (!visible() || !access.current(pin) || replacementAttempt === target ||
            pendingReplacement?.target === target
        ) return
        pendingReplacement = CarrierReplacement(pin, target, navigationEpoch, selected)
        scope.launch {
            yield()
            continueCarrierReplacement()
        }
    }

    private fun continueCarrierReplacement(): Boolean {
        val replacement = pendingReplacement ?: return false
        if (resumeTarget !== replacement.target || navigationEpoch != replacement.view ||
            selected !== replacement.directorySource || !visible() || !access.current(replacement.pin) ||
            pins.none { it === replacement.pin }
        ) {
            pendingReplacement = null
        } else if (!busy) {
            pendingReplacement = null
            replacementAttempt = replacement.target
            selectSource(replacement.pin, continuingResume = true)
        }
        return true
    }

    fun close() {
        if (isClosed) return
        closedTarget = resumeTarget()
        isClosed = true
        presentation.presenter?.let(presentation::release)
        cancelLaunch()
        showSources()
        known.toList().forEach(::retire)
        tabs = emptyList()
        scope.cancel()
        onClosed(this)
    }
}

private fun Exception.isTerminalResumeRetryable(): Boolean =
    this is MobileTerminalException.Busy ||
        this is MobileTerminalException.Unavailable ||
        this is MobileTerminalException.Unknown

internal fun MobileTerminalStreamIssue.label() = when (this) {
    MobileTerminalStreamIssue.DENIED -> R.string.shell_stream_denied
    MobileTerminalStreamIssue.INPUT_UNCONFIRMED -> R.string.shell_input_unconfirmed
    MobileTerminalStreamIssue.ENDED -> R.string.shell_stream_ended
    MobileTerminalStreamIssue.INPUT_REFUSED -> R.string.shell_input_refused
    MobileTerminalStreamIssue.PASTE_LIMIT -> R.string.shell_paste_limit
    MobileTerminalStreamIssue.PASTE_TERMINATOR -> R.string.shell_paste_terminator
}

private fun terminalIssue(error: Exception): Int = when (error) {
    is MobileTerminalException.OnionRequired -> R.string.shell_onion_required
    is MobileTerminalException.IdentityChanged -> R.string.shell_identity_changed
    is MobileTerminalException.SourceChanged -> R.string.shell_selection_changed
    is MobileTerminalException.GrantRequired -> R.string.shell_grant_required
    is MobileTerminalException.ProfileChanged -> R.string.shell_profile_changed
    is MobileTerminalException.Invalid -> R.string.shell_invalid
    is MobileTerminalException.Stale -> R.string.shell_stale
    is MobileTerminalException.Busy -> R.string.shell_busy
    is MobileTerminalException.Storage -> R.string.shell_storage
    is MobileTerminalException.Unknown -> R.string.shell_outcome_unknown
    is MobileTerminalException.DirectoryUnavailable -> R.string.shell_directory_unavailable
    is MobileTerminalException.UpdateRequired -> R.string.shell_update_required
    else -> R.string.shell_unavailable
}
