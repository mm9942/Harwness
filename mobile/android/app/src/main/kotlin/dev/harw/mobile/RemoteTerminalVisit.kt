package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileTerminalChoice
import uniffi.harw_mobile_ffi.MobileTerminalDirectory
import uniffi.harw_mobile_ffi.MobileTerminalException
import uniffi.harw_mobile_ffi.MobileTerminalFrame
import uniffi.harw_mobile_ffi.MobileTerminalOpen
import uniffi.harw_mobile_ffi.MobileTerminalPhase
import uniffi.harw_mobile_ffi.MobileTerminalProfile
import uniffi.harw_mobile_ffi.MobileTerminalReceipt
import uniffi.harw_mobile_ffi.MobileTerminalSource
import uniffi.harw_mobile_ffi.MobileTerminalStatus
import uniffi.harw_mobile_ffi.MobileTerminalStyle
import uniffi.harw_mobile_ffi.MobileTerminalWindow
import uniffi.harw_mobile_ffi.ServerProfile

/** Foreground terminal directory and up to four displayed client windows. */
internal class RemoteTerminalVisit(
    parent: CoroutineScope,
    private val access: PinnedOnionAccess,
    private val foreground: () -> Boolean,
    private val exit: () -> Unit,
) {
    private val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
    private val known = mutableListOf<Source>()
    private val input = RemoteTerminalInputGate<Tab>()
    private var closed = false
    private var presenting = false
    private var nextTab = 0
    private var navigationEpoch = 0L
    private var pendingOperation: Job? = null
    private var pendingOperationId: Any? = null
    private var selected by mutableStateOf<Source?>(null)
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
    var notice by mutableStateOf<String?>(null)
        private set
    var busy by mutableStateOf(false)
        private set
    var plan by mutableStateOf<Plan?>(null)
        private set
    var ending by mutableStateOf<Choice?>(null)
        private set
    var observed by mutableStateOf<MobileTerminalStatus?>(null)
        private set
    var receipts by mutableStateOf<List<MobileTerminalReceipt>>(emptyList())
        private set
    var profiles by mutableStateOf<List<MobileTerminalProfile>>(emptyList())
        private set
    var choices by mutableStateOf<List<Choice>>(emptyList())
        private set

    internal class Source(val pin: ServerProfile, val native: MobileTerminalSource, val lease: AutoCloseable, parent: CoroutineScope) {
        val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
        var retired = false
        var directory: MobileTerminalDirectory? = null
    }

    class Plan internal constructor(internal val source: Source, internal val native: MobileTerminalOpen, val receipt: MobileTerminalReceipt)
    class Choice internal constructor(internal val source: Source, internal val native: MobileTerminalChoice, val status: MobileTerminalStatus)
    class Row(val text: String, val styles: List<MobileTerminalStyle>)
    class Screen(val rows: List<Row>, val scrollback: UShort, val applicationCursor: Boolean)

    data class WindowKey(val node: String, val device: String, val terminal: String, val epoch: ULong)

    class Tab internal constructor(val number: Int, val key: WindowKey, internal val source: Source, internal var window: MobileTerminalWindow?, status: MobileTerminalStatus) {
        var status by mutableStateOf(status)
            internal set
        var screen by mutableStateOf<Screen?>(null)
            internal set
        var notice by mutableStateOf<String?>(null)
            internal set
        internal var observer: Job? = null
    }

    init {
        scope.launch {
            access.states.collect { if (!access.current() && !closed) exit() }
        }
        scope.launch {
            access.pinChanges.collect {
                known.toList().filter { !access.current(it.pin) }.forEach(::retire)
                try {
                    val available = access.sources()
                    if (authorized()) {
                        pins = available
                        if (selected == null) available.firstOrNull()?.let(::selectSource)
                    }
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    if (authorized()) notice = "The pinned sources could not be read."
                }
            }
        }
    }

    private fun authorized() = !closed && foreground() && access.current()
    private fun visible() = presenting && authorized()
    private fun live(source: Source) = authorized() && !source.retired && access.current(source.pin) && source.native.isCurrent()
    private fun selectedCurrent(source: Source) = selected === source && live(source)
    private fun current(source: Source) = presenting && selectedCurrent(source)

    fun matches(anchor: PinnedOnionAnchor) = authorized() && access.anchor == anchor

    fun present(): Boolean {
        if (!authorized()) return false
        presenting = true
        return true
    }

    fun hide() {
        val shouldRefresh = tabs.isNotEmpty() || pendingOperation != null
        presenting = false
        showSources()
        dismissOpen()
        dismissEnd()
        tabs.forEach(::scrub)
        tabs = emptyList()
        if (shouldRefresh) refresh()
    }

    fun selectSource(pin: ServerProfile) {
        if (!authorized() || busy || pins.none { it === pin } || !access.current(pin)) return
        showSources()
        clearDirectory()
        receipts = emptyList()
        selected = try {
            known.firstOrNull { it.pin === pin && live(it) } ?: run {
                val native = access.openTerminal(pin) ?: return
                val lease = access.lease(pin, native::retire)
                if (lease == null) {
                    native.retire()
                    native.close()
                    return
                }
                Source(pin, native, lease, scope).also { source ->
                    known.add(source)
                    source.scope.launch {
                        native.awaitRetired()
                        if (!closed) retire(source)
                    }
                }
            }
        } catch (error: Exception) {
            notice = terminalIssue(error)
            null
        }
        selected?.takeUnless(::live)?.let(::retire)
        refresh()
    }

    fun showSources() {
        cancelOperation()
        navigationEpoch++
        blur()
        active = null
        removeClosedTabs()
    }

    fun refresh() {
        val source = selected ?: return
        if (!selectedCurrent(source) || busy) return
        clearDirectory()
        notice = null
        busy = true
        source.scope.launch {
            try {
                refreshReceipts(source)
                val directory = source.native.directory()
                if (!selectedCurrent(source)) {
                    directory.close()
                    return@launch
                }
                source.directory = directory
                profiles = directory.profiles()
                choices = directory.choices().map { Choice(source, it, it.observed()) }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (selectedCurrent(source)) notice = terminalIssue(error)
            } finally {
                if (selectedCurrent(source)) busy = false
            }
        }
    }

    private suspend fun refreshReceipts(source: Source) {
        val saved = source.native.receipts()
        if (selectedCurrent(source)) receipts = saved
    }

    fun requestOpen(profile: MobileTerminalProfile, rows: UShort, cols: UShort) {
        val source = selected ?: return
        val directory = source.directory ?: return
        if (!current(source) || busy || tabs.size >= 4 || profiles.none { it === profile }) return
        dismissOpen()
        try {
            val native = directory.prepareOpen(profile.id, rows, cols)
            plan = Plan(source, native, native.receipt())
        } catch (error: Exception) {
            notice = terminalIssue(error)
        }
    }

    fun dismissOpen() {
        plan?.native?.close()
        plan = null
    }

    fun open(approved: Plan) {
        val source = approved.source
        if (plan !== approved || !current(source) || busy || tabs.size >= 4) return
        val view = navigationEpoch
        plan = null
        operation(source) {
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

    fun attach(choice: Choice) {
        if (!ownsChoice(choice) || busy || tabs.size >= 4 || choice.status.phase != MobileTerminalPhase.DETACHED) return
        val offset = tabs.lastOrNull {
            it.source === choice.source && it.status.terminalId == choice.status.terminalId &&
                it.status.requestId == choice.status.requestId
        }?.status?.outputEnd?.takeIf { it <= choice.status.outputEnd }
        val view = navigationEpoch
        operation(choice.source) { adopt(choice.source, choice.native.attach(offset), view) }
    }

    fun lookup(choice: Choice) {
        if (!ownsChoice(choice) || busy) return
        operation(choice.source) {
            val result = choice.native.lookup()
            if (ownsChoice(choice)) observed = result
        }
    }

    fun requestEnd(choice: Choice) {
        if (ownsChoice(choice) && !busy) ending = choice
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

    private fun operation(source: Source, work: suspend () -> Unit) {
        if (!current(source) || busy) return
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
                if (current(source)) notice = terminalIssue(error)
            } finally {
                if (pendingOperationId === operationId) {
                    pendingOperationId = null
                    pendingOperation = null
                    if (current(source)) busy = false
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
        busy = false
        cancelled.cancel()
    }

    private suspend fun adopt(source: Source, window: MobileTerminalWindow, view: Long) {
        var adopted = false
        try {
            val frame = window.nextFrame(0uL) ?: return
            frame.use {
                if (!current(source) || tabs.size >= 4 || navigationEpoch != view) return
                val status = it.status()
                val key = WindowKey(status.nodeId, access.anchor.device, status.terminalId, status.writerEpoch)
                if (tabs.any { tab -> tab.key == key }) return
                val tab = Tab(++nextTab, key, source, window, status)
                applyFrame(tab, it)
                tabs = tabs + tab
                adopted = true
                focusTab(tab)
                val revision = it.revision()
                tab.observer = source.scope.launch { observe(tab, window, revision) }
            }
        } finally {
            if (!adopted) {
                window.stopTerminal()
                window.close()
            }
        }
    }

    private suspend fun observe(tab: Tab, window: MobileTerminalWindow, revision: ULong) {
        var after = revision
        try {
            while (tab.window === window && live(tab.source)) {
                val frame = window.nextFrame(after) ?: break
                frame.use {
                    if (tab.window !== window || !live(tab.source)) return
                    after = it.revision()
                    applyFrame(tab, it)
                    if (tab.status.phase != MobileTerminalPhase.ATTACHED) break
                }
            }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (tab.window === window) tab.notice = terminalIssue(error)
        } finally {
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

    private fun applyFrame(tab: Tab, frame: MobileTerminalFrame) {
        tab.status = frame.status()
        tab.notice = frame.notice()
        tab.screen = if (tab.status.phase == MobileTerminalPhase.ATTACHED) {
            val rows = frame.lines().mapIndexed { index, text -> Row(text, frame.styles(index.toUShort())) }
            Screen(rows, frame.scrollback(), frame.applicationCursor())
        } else null
    }

    fun focus(tab: Tab) {
        cancelOperation()
        focusTab(tab)
    }

    private fun focusTab(tab: Tab) {
        if (!visible() || tabs.none { it === tab }) return
        navigationEpoch++
        blur()
        active = tab
        removeClosedTabs()
        if (!live(tab.source) || tab.status.phase != MobileTerminalPhase.ATTACHED) return
        val epoch = tab.status.writerEpoch
        val lease = tab.window?.focusWriter(epoch) ?: return
        writer = input.focus(tab, epoch, lease)
    }

    fun displayed(ticket: RemoteTerminalInputGate.Ticket<Tab>, exact: MobileTerminalStatus) {
        val tab = ticket.window
        if (writer !== ticket || active !== tab || !live(tab.source) || tab.status.writerEpoch != exact.writerEpoch ||
            tab.status.requestId != exact.requestId || tab.key.node != exact.nodeId ||
            tab.key.terminal != exact.terminalId || tab.status.account != exact.account ||
            tab.status.profile != exact.profile || exact.phase != MobileTerminalPhase.ATTACHED) return
        if (tab.window?.acknowledgeDisplay(ticket.lease, ticket.epoch, exact.requestId) == true && input.displayed(ticket)) {
            inputReady = true
        }
    }

    fun send(ticket: RemoteTerminalInputGate.Ticket<Tab>, bytes: ByteArray) {
        try {
            if (!permits(ticket)) return
            if (ticket.window.window?.sendTerminalInput(ticket.lease, ticket.epoch, bytes) != true) {
                ticket.window.notice = "Input was discarded. Wait until the terminal is ready."
            }
        } finally {
            bytes.fill(0)
        }
    }

    fun resize(ticket: RemoteTerminalInputGate.Ticket<Tab>, rows: UShort, cols: UShort) {
        val tab = ticket.window
        if (permits(ticket) && (tab.status.rows != rows || tab.status.cols != cols)) {
            if (tab.window?.resizeTerminal(ticket.lease, ticket.epoch, rows, cols) != true) {
                tab.notice = "Resize is busy. Change the terminal size again to retry."
            }
        }
    }

    fun scroll(ticket: RemoteTerminalInputGate.Ticket<Tab>, delta: Short) {
        if (permits(ticket)) ticket.window.window?.scrollTerminal(ticket.lease, ticket.epoch, delta)
    }

    fun canRead(tab: Tab): Boolean =
        active === tab && live(tab.source) && tab.window?.canReadScreen() == true

    fun copyText(tab: Tab): String? =
        if (canRead(tab)) {
            tab.screen?.rows?.joinToString("\n") { it.text.trimEnd() }
        }
        else null

    private fun permits(ticket: RemoteTerminalInputGate.Ticket<Tab>) =
        visible() && active === ticket.window && writer === ticket && inputReady && input.permits(ticket) && live(ticket.window.source)

    private fun blur() {
        val retired = writer
        writer = null
        inputReady = false
        if (retired != null) {
            input.clear(retired)
            retired.window.window?.blurWriter(retired.lease)
        }
    }

    fun detach(tab: Tab) {
        if (active !== tab || !live(tab.source)) return
        if (tab.window?.detachTerminal() == true) blur()
        else tab.notice = "Detach is busy. Wait before requesting it again."
    }

    fun disconnect(tab: Tab) {
        if (tabs.none { it === tab }) return
        if (active === tab) showSources()
        scrub(tab)
        tabs = tabs.filterNot { it === tab }
    }

    private fun removeClosedTabs() {
        tabs = tabs.filter { it === active || it.window != null }
    }

    private fun scrub(tab: Tab) {
        val link = tab.window
        tab.window = null
        tab.screen = null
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
        source.retired = true
        if (active?.source === source) blur()
        if (selected === source) {
            cancelOperation()
            clearDirectory()
            selected = null
            receipts = emptyList()
            busy = false
            notice = "The terminal source changed. Select the original source to recover saved receipts."
        }
        source.native.retire()
        source.lease.close()
        tabs.filter { it.source === source }.forEach(::scrub)
        removeClosedTabs()
        source.scope.cancel()
        source.native.close()
        known.remove(source)
    }

    fun close() {
        if (closed) return
        closed = true
        showSources()
        known.toList().forEach(::retire)
        tabs = emptyList()
        scope.cancel()
    }
}

private fun terminalIssue(error: Exception): String = when (error) {
    is MobileTerminalException.OnionRequired -> "A current pinned Onion connection is required."
    is MobileTerminalException.IdentityChanged -> "The pinned node or enrolled identity changed."
    is MobileTerminalException.SourceChanged -> "The selected source changed."
    is MobileTerminalException.GrantRequired -> "This source requires a separate terminal grant."
    is MobileTerminalException.ProfileChanged -> "The terminal profile changed. Refresh and review it."
    is MobileTerminalException.Invalid -> "The terminal request is invalid."
    is MobileTerminalException.Stale -> "The generation changed. Refresh before choosing a terminal."
    is MobileTerminalException.Busy -> "The terminal service is busy."
    is MobileTerminalException.Storage -> "The terminal receipt could not be saved or read."
    is MobileTerminalException.Unknown -> "The outcome is unknown. Refresh the original source and check the receipt."
    else -> "The terminal service is unavailable."
}
