package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.State
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.time.Instant
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileLearnedField as Field
import uniffi.harw_mobile_ffi.MobileLearnedPreference as Preference
import uniffi.harw_mobile_ffi.MobileLearningActivityReason as Reason
import uniffi.harw_mobile_ffi.MobileLearningActivityRow as ActivityRow
import uniffi.harw_mobile_ffi.MobileLearningActivityState as Progress
import uniffi.harw_mobile_ffi.MobileLearningChange as Change
import uniffi.harw_mobile_ffi.MobileLearningCommand as Command
import uniffi.harw_mobile_ffi.MobileLearningConfidence as Confidence
import uniffi.harw_mobile_ffi.MobileLearningCopy as SharedCopy
import uniffi.harw_mobile_ffi.MobileLearningCopyState as CopyState
import uniffi.harw_mobile_ffi.MobileLearningDestination as Destination
import uniffi.harw_mobile_ffi.MobileLearningEvidence as Evidence
import uniffi.harw_mobile_ffi.MobileLearningFieldRow as FieldRow
import uniffi.harw_mobile_ffi.MobileLearningMode as Mode
import uniffi.harw_mobile_ffi.MobileLearningNote as Note
import uniffi.harw_mobile_ffi.MobileLearningNoteAssertion as Assertion
import uniffi.harw_mobile_ffi.MobileLearningNoteSource as NoteSource
import uniffi.harw_mobile_ffi.MobileLearningNoteState as NoteState
import uniffi.harw_mobile_ffi.MobileLearningPage
import uniffi.harw_mobile_ffi.MobileLearningPolicy as Policy
import uniffi.harw_mobile_ffi.MobileLearningReader as Reader
import uniffi.harw_mobile_ffi.MobileLearningRefusal as Refusal
import uniffi.harw_mobile_ffi.MobileLearningResult as Result
import uniffi.harw_mobile_ffi.MobileLearningReview
import uniffi.harw_mobile_ffi.MobileLearningRow as Row
import uniffi.harw_mobile_ffi.MobileLearningSource as Source
import uniffi.harw_mobile_ffi.MobilePersonaLearnedValue as LearnedValue
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileSensitivity as Sensitivity
import uniffi.harw_mobile_ffi.MobileSharedMemoryState as ReaderState

internal val personalUiaLearningSlot = PersonalUiaSlot(management = { PersonalUiaLearningPane(it) })

// Offered steps to a narrower permission. The server decides again.
private val LearningChecks = listOf(1, 2, 4, 8, 16, 32)
private val LearningIntervals = listOf(3_600, 21_600, 86_400)
private val LearningEnds = listOf(3_600, 86_400, 604_800, 2_592_000)

/** Longest text of a note, as on the server. */
private const val LearningNoteChars = 400

private val StyleValues =
    listOf(LearnedValue.CONCISE, LearnedValue.DETAILED, LearnedValue.CONVERSATIONAL, LearnedValue.FORMAL)
private val InterestValues =
    listOf(LearnedValue.MUSIC, LearnedValue.SCIENCE, LearnedValue.LITERATURE, LearnedValue.ART)

/** One answer with the time before its request. It owns the review of the next step. */
private class LearningPage(val reply: MobileLearningPage, private val started: Long) {
    val view get() = reply.result as? Result.View
    /** The change possibly reached the server. Its retry never expires. */
    val sent get() = reply.status == Status.UNCONFIRMED

    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
    fun close() { reply.review?.close() }
}

/** One lesson on its way to a shared space. [page] names the possible spaces. */
private class LearningShare(val note: Note, val index: UInt, val page: LearningPage, wording: String) {
    var wording by mutableStateOf(wording)

    /** Null if the server would not accept this text. */
    val text get() = wording.trim().takeIf { text ->
        text.isNotEmpty() && text.codePointCount(0, text.length) <= LearningNoteChars && text.none { it.isISOControl() }
    }
}

/** What the one dialog shows. A later layer lies above the earlier ones. */
private enum class LearningPlace { OVERVIEW, DETAIL, ACTIVITY, NOTES, COPIES, SHARE, APPLIED, ATTEMPT, REVIEW }

/** [thread] is the conversation whose switch is shown. Null is the main one. */
private class LearningWindow(val thread: String?) {
    var view by mutableStateOf<LearningPage?>(null)
    /** Position of the opened row on exactly this view. */
    var detail by mutableStateOf<Int?>(null)
    /** The pages read so far. The last one is shown, and going back removes it. */
    var activity by mutableStateOf<List<LearningPage>>(emptyList())
    /** The same for the notes. A share refers to the page that shows its note. */
    var notes by mutableStateOf<List<LearningPage>>(emptyList())
    var copies by mutableStateOf<List<LearningPage>>(emptyList())
    var share by mutableStateOf<LearningShare?>(null)
    /** Edited wordings by the text of their note, kept while this window is open. */
    private val wordings = mutableMapOf<String, String>()
    var applied by mutableStateOf<LearningPage?>(null)
    /** A confirmed change without an answer. */
    var attempt by mutableStateOf<LearningPage?>(null)
    var review by mutableStateOf<LearningPage?>(null)
    var running by mutableStateOf<Job?>(null)
    /** Set while a write must not be left alone: what to say if it is interrupted. */
    var interrupted by mutableStateOf<Int?>(null)
    var notice by mutableStateOf<Int?>(null)
    /** The wanted choice of a confirmed change to this conversation. Null for any other change. */
    var switched: Boolean? = null

    val place get() = when {
        review != null -> LearningPlace.REVIEW
        attempt != null -> LearningPlace.ATTEMPT
        applied != null -> LearningPlace.APPLIED
        share != null -> LearningPlace.SHARE
        copies.isNotEmpty() -> LearningPlace.COPIES
        notes.isNotEmpty() -> LearningPlace.NOTES
        activity.isNotEmpty() -> LearningPlace.ACTIVITY
        detail != null -> LearningPlace.DETAIL
        else -> LearningPlace.OVERVIEW
    }

    fun say(text: Int) { notice = text }

    fun dropView() {
        detail = null
        view?.close()
        view = null
    }

    fun dropActivity() {
        activity.forEach { it.close() }
        activity = emptyList()
    }

    fun dropNotes() {
        notes.forEach { it.close() }
        notes = emptyList()
    }

    fun dropCopies() {
        copies.forEach { it.close() }
        copies = emptyList()
    }

    fun openShare(note: Note, index: UInt, page: LearningPage) {
        dropShare()
        share = LearningShare(note, index, page, wordings[note.text] ?: note.text)
    }

    fun dropShare() {
        share?.let {
            wordings[it.note.text] = it.wording
            it.page.close()
        }
        share = null
    }

    fun dropApplied() {
        applied?.close()
        applied = null
    }

    fun dropAttempt() {
        attempt?.close()
        attempt = null
    }

    fun dropReview() {
        review?.close()
        review = null
    }

    /** Back to the overview. */
    fun restart() {
        dropReview()
        dropAttempt()
        dropApplied()
        dropPages()
        detail = null
    }

    /** Every list above the overview. */
    fun dropPages() {
        dropShare()
        dropCopies()
        dropNotes()
        dropActivity()
    }

    /** The outcome of a change is open and cannot be looked up here. */
    fun unknown() {
        dropView()
        dropPages()
        say(R.string.uia_learning_control_uncertain_reload)
    }

    /** Drops every value whose time has ended. Returns the wait until the next look. */
    fun expire(): Long {
        val shown = place
        if (view?.live() == false) {
            dropView()
            if (running == null && (shown == LearningPlace.OVERVIEW || shown == LearningPlace.DETAIL)) {
                say(R.string.uia_learning_control_expired)
            }
        }
        if (activity.lastOrNull()?.live() == false) {
            dropActivity()
            if (running == null && shown == LearningPlace.ACTIVITY) say(R.string.uia_learning_control_expired)
        }
        if (share?.page?.live() == false) {
            dropShare()
            if (running == null && shown == LearningPlace.SHARE) say(R.string.uia_learning_control_expired)
        }
        if (copies.lastOrNull()?.live() == false) {
            dropCopies()
            if (running == null && shown == LearningPlace.COPIES) say(R.string.uia_learning_control_expired)
        }
        if (notes.lastOrNull()?.live() == false) {
            dropNotes()
            if (running == null && shown == LearningPlace.NOTES) say(R.string.uia_learning_control_expired)
        }
        if (review?.live() == false) {
            dropReview()
            say(R.string.uia_learning_control_review_expired)
        }
        if (attempt?.let { !it.sent && !it.live() } == true) {
            dropAttempt()
            say(R.string.uia_learning_control_review_expired)
        }
        return listOfNotNull(
            view, activity.lastOrNull(), notes.lastOrNull(), copies.lastOrNull(), share?.page,
            review, attempt?.takeUnless { it.sent },
        ).minOfOrNull { it.remaining() }?.coerceIn(1L, 1_000L) ?: 1_000L
    }

    fun clear() {
        running?.cancel()
        running = null
        dropView()
        restart()
    }
}

/** All steps of one visit. Nothing is saved, repeated or refreshed on its own. */
private class LearningControl(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val jobs: CoroutineScope,
    private val latest: State<PersonalUiaSlotProps>,
) {
    var window by mutableStateOf<LearningWindow?>(null)
        private set
    private val props get() = latest.value

    private fun here(window: LearningWindow) = window.thread == access.thread

    private fun ready(window: LearningWindow) =
        this.window === window && window.running == null && here(window) && props.current() && props.idle()

    fun open(): LearningWindow? {
        if (window != null || !props.current() || !props.idle()) return null
        props.onProtect()
        return LearningWindow(access.thread).also { window = it }
    }

    fun close() {
        val closed = window ?: return
        window = null
        closed.clear()
    }

    fun pause() {
        val window = window ?: return
        val notice = window.interrupted
            ?: if (window.attempt?.sent == true) R.string.uia_management_unconfirmed else null
        close()
        if (notice != null) props.onRetire(notice)
    }

    /** Closes a window whose conversation is no longer shown. */
    fun leave() {
        if (window?.let { !here(it) } == true) pause()
    }

    /** Always exactly one step back. A running change cannot be left. */
    fun back(window: LearningWindow) {
        if (this.window !== window || window.interrupted != null) return
        val running = window.running
        if (running != null) {
            window.running = null
            running.cancel()
            if (window.place == LearningPlace.OVERVIEW && window.view == null) close()
            return
        }
        window.notice = null
        when (window.place) {
            LearningPlace.REVIEW -> window.dropReview()
            LearningPlace.ATTEMPT -> {
                val sent = window.attempt?.sent == true
                window.dropAttempt()
                if (sent) window.unknown()
            }
            LearningPlace.APPLIED -> {
                window.dropApplied()
                load(window)
            }
            LearningPlace.ACTIVITY -> {
                window.activity.lastOrNull()?.close()
                window.activity = window.activity.dropLast(1)
            }
            LearningPlace.SHARE -> window.dropShare()
            LearningPlace.COPIES -> {
                window.copies.lastOrNull()?.close()
                window.copies = window.copies.dropLast(1)
            }
            LearningPlace.NOTES -> {
                window.notes.lastOrNull()?.close()
                window.notes = window.notes.dropLast(1)
            }
            LearningPlace.DETAIL -> window.detail = null
            LearningPlace.OVERVIEW -> close()
        }
    }

    private fun start(window: LearningWindow, interrupted: Int? = null, work: suspend () -> Unit) {
        if (!ready(window)) return
        window.notice = null
        window.interrupted = interrupted
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            val self = coroutineContext.job
            try {
                work()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (this@LearningControl.window === window) {
                    if (window.interrupted != null) window.unknown()
                    else window.say(R.string.uia_management_unavailable)
                }
            } finally {
                // Going back can already have started another job.
                if (window.running == null || window.running === self) {
                    window.running = null
                    window.interrupted = null
                }
            }
        }
        if (job.isActive) window.running = job
    }

    /** One read or preview. Null means that nothing was verified. */
    private suspend fun ask(window: LearningWindow, command: Command, review: MobileLearningReview?): LearningPage? {
        if (!here(window) || !props.current() || !props.idle()) return null
        val started = SystemClock.elapsedRealtime()
        val reply = access.learningControl(entry, command, review) ?: return null
        if (this.window !== window || !here(window) || !props.current() || !currentCoroutineContext().isActive) {
            reply.review?.close()
            throw CancellationException("Closed")
        }
        return LearningPage(reply, started)
    }

    private suspend fun read(window: LearningWindow) {
        window.dropView()
        val page = ask(window, Command.Load(window.thread), null)
        if (page == null) {
            window.say(R.string.uia_management_unavailable)
            return
        }
        var kept = false
        try {
            when (val status = page.reply.status) {
                Status.READY -> when {
                    page.view == null -> window.say(R.string.uia_management_unavailable)
                    !page.live() -> window.say(R.string.uia_learning_control_expired)
                    else -> {
                        window.view = page
                        kept = true
                    }
                }
                Status.REVOKED, Status.REFRESH_REQUIRED -> {
                    close()
                    props.onRetire(managementNotice(status, null))
                }
                else -> missing(window, status)
            }
        } finally {
            if (!kept) page.close()
        }
    }

    private fun missing(window: LearningWindow, status: Status) = window.say(when (status) {
        Status.REFRESH_REQUIRED -> {
            window.dropView()
            window.dropPages()
            R.string.uia_learning_control_expired
        }
        Status.DENIED -> R.string.uia_learning_control_denied
        Status.UNSUPPORTED -> R.string.uia_learning_control_unsupported
        else -> managementNotice(status, null)
    })

    /** Every answer without a page to show. [switched] is as in the window. */
    private suspend fun answered(window: LearningWindow, result: Result?, switched: Boolean?) {
        when (result) {
            Result.Unchanged -> window.say(
                if (switched == false) R.string.uia_learning_control_nothing_left
                else R.string.uia_persona_editor_unchanged,
            )
            is Result.Refused -> {
                // The shown spaces and copies are out of date then.
                if (result.reason == Refusal.NO_DESTINATION || result.reason == Refusal.DESTINATION_CHANGED) {
                    window.dropShare()
                    window.dropCopies()
                }
                window.say(learningRefusal(result.reason, window.thread != null, switched))
            }
            Result.Changed -> {
                window.restart()
                read(window)
                if (window.view != null) window.say(R.string.uia_learning_control_conflict)
            }
            // The new view says that this device can only read.
            Result.Protected -> {
                window.restart()
                read(window)
            }
            is Result.View, is Result.Activity, is Result.Review, is Result.Applied, is Result.Notes,
            is Result.Sharing, is Result.ShareReview, is Result.Shared, null ->
                window.say(R.string.uia_management_unavailable)
        }
    }

    fun load(window: LearningWindow) = start(window) { read(window) }

    /** Asks the server what exactly this change would do. It changes nothing.
     * [shown] is the page that offered the change. */
    fun preview(window: LearningWindow, command: Command, shown: LearningPage? = window.view) = start(window) {
        val from = shown?.takeIf { it.live() }
        if (from == null) {
            missing(window, Status.REFRESH_REQUIRED)
            return@start
        }
        val page = ask(window, command, from.reply.review)
        if (page == null) {
            window.say(R.string.uia_management_unavailable)
            return@start
        }
        var kept = false
        try {
            val result = page.reply.result
            when {
                page.reply.status != Status.READY -> missing(window, page.reply.status)
                result !is Result.Review && result !is Result.ShareReview ->
                    answered(window, result, (command as? Command.Remember)?.remember)
                !page.live() -> window.say(R.string.uia_learning_control_review_expired)
                else -> {
                    window.review = page
                    kept = true
                }
            }
        } finally {
            if (!kept) page.close()
        }
    }

    fun activity(window: LearningWindow, older: Boolean) = start(window) {
        val from = (if (older) window.activity.lastOrNull() else window.view) ?: return@start
        val page = ask(window, if (older) Command.More else Command.Activity, from.reply.review)
        if (page == null) {
            window.say(R.string.uia_management_unavailable)
            return@start
        }
        var kept = false
        try {
            when {
                page.reply.status != Status.READY -> missing(window, page.reply.status)
                page.reply.result !is Result.Activity -> answered(window, page.reply.result, null)
                !page.live() -> missing(window, Status.REFRESH_REQUIRED)
                else -> {
                    window.activity += page
                    kept = true
                }
            }
        } finally {
            if (!kept) page.close()
        }
    }

    /** One read of a list that a server can lack or cannot answer now. Neither
     * may look like an empty list. True from [keep] keeps the page. */
    private fun follow(
        window: LearningWindow, from: LearningPage?, command: Command, unavailable: Int, keep: (LearningPage) -> Boolean,
    ) = start(window) {
        if (from == null) return@start
        val page = ask(window, command, from.reply.review)
        if (page == null) {
            window.say(unavailable)
            return@start
        }
        var kept = false
        try {
            val status = page.reply.status
            when {
                status == Status.DENIED || (status == Status.REFRESH_REQUIRED && !from.live()) -> missing(window, status)
                status != Status.READY -> window.say(unavailable)
                page.reply.result == Result.Changed -> answered(window, Result.Changed, null)
                !page.live() -> missing(window, Status.REFRESH_REQUIRED)
                keep(page) -> kept = true
                else -> window.say(unavailable)
            }
        } finally {
            if (!kept) page.close()
        }
    }

    fun notes(window: LearningWindow, more: Boolean) = follow(
        window, if (more) window.notes.lastOrNull() else window.view, if (more) Command.MoreNotes else Command.Notes,
        R.string.uia_learning_control_notes_unavailable,
    ) { page ->
        (page.reply.result is Result.Notes).also { if (it) window.notes += page }
    }

    fun copies(window: LearningWindow, more: Boolean) = follow(
        window, if (more) window.copies.lastOrNull() else window.view, if (more) Command.MoreCopies else Command.Sharing,
        R.string.uia_learning_control_copies_unavailable,
    ) { page ->
        (page.reply.result is Result.Sharing).also { if (it) window.copies += page }
    }

    /** Reads the possible spaces for one note of the shown page. */
    fun share(window: LearningWindow, index: Int) {
        val from = window.notes.lastOrNull() ?: return
        val note = (from.reply.result as? Result.Notes)?.rows?.getOrNull(index)?.takeIf { it.shareable } ?: return
        follow(window, from, Command.Sharing, R.string.uia_learning_control_copies_unavailable) { page ->
            (page.reply.result is Result.Sharing).also { if (it) window.openShare(note, index.toUInt(), page) }
        }
    }

    /** Sends the reviewed change once. [again] repeats the identical request,
     * which the server never applies twice. */
    fun send(window: LearningWindow, again: Boolean) {
        if (!ready(window) || !props.canChange()) return
        val page = (if (again) window.attempt else window.review) ?: return
        if (!page.live() && !page.sent) return
        if (!again) {
            window.switched = when (val review = page.reply.result) {
                is Result.Review -> (review.change as? Change.Remember)?.remember
                is Result.ShareReview -> null
                else -> return
            }
        }
        start(window, R.string.uia_management_unconfirmed) {
            // The page is used up now and closed after the call has returned.
            if (again) window.attempt = null else window.review = null
            var next: LearningPage? = null
            try {
                val started = SystemClock.elapsedRealtime()
                val command = if (again) Command.Retry else Command.Confirm
                next = access.learningControl(entry, command, page.reply.review)?.let { LearningPage(it, started) }
                currentCoroutineContext().ensureActive()
                // After a switch the outcome is only reported as open.
                if (this.window === window && !here(window)) pause()
                if (this.window === window && settle(window, next)) next = null
            } finally {
                page.close()
                next?.close()
            }
        }
    }

    /** True if the window keeps the page. */
    private suspend fun settle(window: LearningWindow, page: LearningPage?): Boolean {
        // The answer is here. What follows is only a read.
        window.interrupted = null
        if (page == null) {
            window.unknown()
            return false
        }
        val result = page.reply.result
        when (val status = page.reply.status) {
            Status.READY -> when (result) {
                is Result.Applied, is Result.Shared -> {
                    window.restart()
                    window.dropView()
                    window.applied = page
                    return true
                }
                Result.Unchanged, is Result.Refused, Result.Changed, Result.Protected ->
                    answered(window, result, window.switched)
                is Result.View, is Result.Activity, is Result.Review, is Result.Notes, is Result.Sharing,
                is Result.ShareReview, null -> window.unknown()
            }
            Status.UNCONFIRMED -> {
                if (page.reply.review == null) window.unknown()
                else {
                    window.attempt = page
                    return true
                }
            }
            // The connection failed, so nothing was sent.
            Status.UNAVAILABLE -> {
                if (page.reply.review == null) window.say(R.string.uia_persona_editor_not_sent)
                else {
                    window.attempt = page
                    return true
                }
            }
            Status.REFRESH_REQUIRED -> window.say(R.string.uia_learning_control_review_expired)
            Status.DENIED, Status.UNSUPPORTED -> missing(window, status)
            Status.REVOKED, Status.BUSY, Status.APPLIED -> window.unknown()
        }
        return false
    }
}

/** Every change is previewed first and then confirmed once. A new permission
 * to learn is given only on the server, so the app just shows its command. */
@Composable
private fun PersonalUiaLearningPane(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest = rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val control = remember(access, entry.slot, entry.reference) { LearningControl(access, entry, jobs, latest) }
    DisposableEffect(control, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) control.pause()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            control.close()
        }
    }
    OutlinedButton(enabled = props.idle() && control.window == null, onClick = {
        control.open()?.let { control.load(it) }
    }) { Text(stringResource(R.string.uia_learning_control_title)) }
    val thread = access.thread
    LaunchedEffect(control, thread) { control.leave() }
    val window = control.window?.takeIf { it.thread == thread } ?: return
    if (!props.current()) return
    LearningDialog(props, control, window)
}

@Composable
private fun LearningDialog(props: PersonalUiaSlotProps, control: LearningControl, window: LearningWindow) {
    LaunchedEffect(window) {
        while (true) delay(window.expire())
    }
    val place = window.place
    val running = window.running != null
    val enabled = !running && props.idle()
    val scroll = remember(window, place) { ScrollState(0) }
    AlertDialog(
        onDismissRequest = { control.back(window) },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = {
            Text(stringResource(when (place) {
                LearningPlace.REVIEW -> R.string.uia_persona_editor_review_title
                LearningPlace.ACTIVITY -> R.string.uia_learning_control_activity
                LearningPlace.NOTES -> R.string.uia_learning_control_notes
                LearningPlace.COPIES -> R.string.uia_learning_control_copies
                LearningPlace.SHARE -> R.string.uia_learning_control_share
                LearningPlace.OVERVIEW, LearningPlace.DETAIL, LearningPlace.APPLIED, LearningPlace.ATTEMPT ->
                    R.string.uia_learning_control_title
            }))
        },
        text = {
            Column(Modifier.verticalScroll(scroll), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (running) {
                    val saving = window.interrupted != null
                    Text(stringResource(if (saving) R.string.uia_persona_editor_saving else R.string.uia_management_check))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                when (place) {
                    LearningPlace.REVIEW -> {
                        when (val review = window.review?.reply?.result) {
                            is Result.Review -> LearningReviewed(review)
                            is Result.ShareReview -> LearningShareReviewed(review)
                            else -> Unit
                        }
                        if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    }
                    LearningPlace.ATTEMPT -> {
                        val sent = window.attempt?.sent == true
                        Text(stringResource(
                            if (sent) R.string.uia_learning_control_uncertain else R.string.uia_persona_editor_not_sent,
                        ))
                        if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    }
                    LearningPlace.APPLIED ->
                        when (val applied = window.applied?.reply?.result) {
                            is Result.Applied -> LearningApplied(applied)
                            is Result.Shared -> LearningShared(applied)
                            else -> Unit
                        }
                    LearningPlace.ACTIVITY -> LearningActivity(window, enabled) { control.activity(window, older = true) }
                    LearningPlace.NOTES -> LearningNotes(
                        window, enabled, onShare = { control.share(window, it) },
                        onMore = { control.notes(window, more = true) },
                    )
                    LearningPlace.COPIES -> LearningCopies(
                        window, enabled, onRemove = { control.preview(window, it, window.copies.lastOrNull()) },
                        onMore = { control.copies(window, more = true) },
                    )
                    LearningPlace.SHARE -> window.share?.takeIf { it.page.live() }?.let { share ->
                        LearningShareStep(share, enabled) { control.preview(window, it, share.page) }
                    }
                    LearningPlace.DETAIL -> LearningDetail(window, enabled) { control.preview(window, it) }
                    LearningPlace.OVERVIEW -> LearningOverview(control, window, enabled)
                }
            }
        },
        confirmButton = {
            when (place) {
                LearningPlace.REVIEW -> TextButton(
                    enabled = enabled && props.canChange(), onClick = { control.send(window, again = false) },
                ) {
                    val review = window.review?.reply?.result
                    Text(stringResource(when {
                        review is Result.ShareReview && review.shares -> R.string.uia_learning_control_share_confirm
                        review is Result.ShareReview -> R.string.uia_learning_control_copy_remove
                        review is Result.Review && review.narrows -> R.string.uia_learning_control_apply
                        else -> R.string.uia_learning_control_apply_exact
                    }))
                }
                LearningPlace.ATTEMPT -> TextButton(
                    enabled = enabled && props.canChange(), onClick = { control.send(window, again = true) },
                ) { Text(stringResource(R.string.uia_persona_editor_retry)) }
                LearningPlace.OVERVIEW, LearningPlace.DETAIL, LearningPlace.ACTIVITY, LearningPlace.NOTES,
                LearningPlace.COPIES, LearningPlace.SHARE, LearningPlace.APPLIED -> Unit
            }
        },
        dismissButton = {
            TextButton(enabled = window.interrupted == null, onClick = { control.back(window) }) {
                Text(stringResource(
                    if (place == LearningPlace.OVERVIEW) R.string.review_close else R.string.uia_persona_editor_back,
                ))
            }
        },
    )
}

@Composable
private fun LearningOverview(control: LearningControl, window: LearningWindow, enabled: Boolean) {
    val view = window.view?.takeIf { it.live() }?.view
    if (view != null) {
        val change: (Command) -> Unit = { control.preview(window, it) }
        LearningConversation(view, window.thread, enabled, change)
        HorizontalDivider()
        LearningSwitch(view, enabled, change)
        if (!view.writable) Text(stringResource(R.string.uia_learning_control_read_only))
        // A value whose field the server did not describe is still shown.
        (view.fields.map { it.field } + view.rows.map { it.field }).distinct().forEach { field ->
            HorizontalDivider()
            LearningField(field, view, enabled, change) {
                window.notice = null
                window.detail = it
            }
        }
        HorizontalDivider()
        Text(stringResource(R.string.uia_learning_control_grant_hint), style = MaterialTheme.typography.bodySmall)
        SelectionContainer {
            Text(
                stringResource(R.string.uia_learning_control_command),
                style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace,
            )
        }
        OutlinedButton(enabled = enabled, onClick = { control.activity(window, older = false) }) {
            Text(stringResource(R.string.uia_learning_control_activity))
        }
        LearningAction(R.string.uia_learning_control_notes, enabled) { control.notes(window, more = false) }
        LearningAction(R.string.uia_learning_control_copies, enabled) { control.copies(window, more = false) }
    } else if (window.notice == null) {
        Text(stringResource(R.string.uia_learning_control_expired))
    }
    OutlinedButton(enabled = enabled, onClick = { control.load(window) }) {
        Text(stringResource(R.string.uia_persona_editor_reload))
    }
}

/** An unknown choice is never shown as included. */
@Composable
private fun LearningConversation(
    view: Result.View, thread: String?, enabled: Boolean, onChange: (Command) -> Unit,
) {
    val remembered = view.remembered
    Text(stringResource(R.string.uia_learning_control_conversation), style = MaterialTheme.typography.titleSmall)
    if (isPersonalUiaProjectThread(thread)) {
        Text(stringResource(R.string.uia_learning_control_conversation_project))
        return
    }
    Text(stringResource(when (remembered) {
        true -> R.string.uia_learning_control_conversation_included
        false -> R.string.uia_learning_control_conversation_excluded
        null -> R.string.uia_learning_control_conversation_unknown
    }))
    if (thread != null && remembered == null) {
        Text(stringResource(R.string.uia_learning_control_named_unknown), style = MaterialTheme.typography.bodySmall)
    }
    Text(
        stringResource(
            if (remembered == false) R.string.uia_learning_control_excluded_hint
            else R.string.uia_learning_control_exclude_hint,
        ),
        style = MaterialTheme.typography.bodySmall,
    )
    if (!view.writable) return
    if (remembered == false) {
        LearningAction(R.string.uia_learning_control_include, enabled) { onChange(Command.Remember(true)) }
        LearningAction(R.string.uia_learning_control_check_deletion, enabled) { onChange(Command.Remember(false)) }
    } else {
        LearningAction(R.string.uia_learning_control_exclude, enabled) { onChange(Command.Remember(false)) }
    }
}

@Composable
private fun LearningSwitch(view: Result.View, enabled: Boolean, onChange: (Command) -> Unit) {
    Text(stringResource(
        if (view.paused) R.string.uia_learning_control_paused else R.string.uia_learning_control_active,
    ))
    if (view.pending.toInt() == 0) Text(stringResource(R.string.uia_learning_control_pending_none))
    else {
        Text(stringResource(R.string.uia_learning_control_pending, view.pending.toString()))
        Text(stringResource(R.string.uia_learning_control_pending_where, stringResource(R.string.owner_learning)))
    }
    if (!view.writable) return
    if (view.paused) LearningAction(R.string.uia_learning_control_resume, enabled) { onChange(Command.Resume) }
    else LearningAction(R.string.uia_learning_control_pause, enabled) { onChange(Command.Pause) }
}

@Composable
private fun LearningAction(label: Int, enabled: Boolean, onClick: () -> Unit) {
    OutlinedButton(enabled = enabled, onClick = onClick) { Text(stringResource(label)) }
}

@Composable
private fun LearningField(
    field: Field, view: Result.View, enabled: Boolean, onChange: (Command) -> Unit, onOpen: (Int) -> Unit,
) {
    Text(stringResource(field.learningLabel()), style = MaterialTheme.typography.titleMedium)
    val row = view.fields.firstOrNull { it.field == field }
    if (row != null) {
        LearningFieldFacts(row)
        if (view.writable) {
            if (row.pinned) LearningAction(R.string.uia_learning_control_unpin, enabled) { onChange(Command.Unpin(field)) }
            else LearningAction(R.string.uia_learning_control_pin, enabled) { onChange(Command.Pin(field)) }
        }
    }
    view.rows.forEachIndexed { index, slot ->
        if (slot.field == field) LearningSlot(slot, enabled) { onOpen(index) }
    }
}

@Composable
private fun LearningFieldFacts(row: FieldRow) {
    Text(
        stringResource(R.string.uia_learning_control_ceiling, stringResource(row.ceiling.learningLabel())),
        style = MaterialTheme.typography.bodySmall,
    )
    if (row.ownerSet) Text(stringResource(R.string.uia_learning_control_owner_set))
    if (row.pinned) Text(stringResource(R.string.uia_learning_control_pinned))
}

/** A slot without anything to tell takes a single line. */
@Composable
private fun LearningSlot(row: Row, enabled: Boolean, onOpen: () -> Unit) {
    val scope = stringResource(scopeLabel(row.scope))
    val learned = row.learned
    if (row.mode == Mode.MANUAL && row.policy == null && learned == null && row.lastCheck == null && !row.incomplete) {
        Text("$scope · ${stringResource(R.string.uia_learning_control_quiet)}")
        return
    }
    Text(scope, style = MaterialTheme.typography.titleSmall)
    LearningMode(row)
    LearningValue(learned)
    TextButton(enabled = enabled, onClick = onOpen) { Text(stringResource(R.string.uia_learning_control_open)) }
}

@Composable
private fun LearningMode(row: Row) {
    val mode = stringResource(row.mode?.learningLabel() ?: R.string.uia_learning_control_mode_unknown)
    Text(stringResource(R.string.uia_learning_control_mode, mode))
    if (row.policy?.expired == true) Text(stringResource(R.string.uia_learning_control_policy_expired))
}

@Composable
private fun LearningValue(learned: Preference?) {
    Text(
        if (learned == null) stringResource(R.string.uia_learning_control_learned_none)
        else stringResource(R.string.uia_learning_control_learned, stringResource(learned.value.learningLabel())),
    )
}

@Composable
private fun LearningDetail(window: LearningWindow, enabled: Boolean, onChange: (Command) -> Unit) {
    val index = window.detail ?: return
    val view = window.view?.takeIf { it.live() }?.view ?: return
    val row = view.rows.getOrNull(index) ?: return
    val position = index.toUInt()
    Text(
        "${stringResource(row.field.learningLabel())} · ${stringResource(scopeLabel(row.scope))}",
        style = MaterialTheme.typography.titleSmall,
    )
    LearningMode(row)
    row.policy?.let { LearningPolicy(it) }
    val checked = row.lastCheck
    Text(
        if (checked == null) stringResource(R.string.uia_learning_control_last_check_none)
        else stringResource(R.string.uia_learning_control_last_check, personalUiaTimestamp(checked)),
    )
    if (row.incomplete) Text(stringResource(R.string.uia_learning_control_incomplete))
    HorizontalDivider()
    val learned = row.learned
    LearningValue(learned)
    if (learned != null) {
        LearningFacts(learned)
        if (row.correctable) {
            Text(stringResource(R.string.uia_learning_control_correct), style = MaterialTheme.typography.titleSmall)
            row.field.learningChoices().filter { it != learned.value }.forEach { value ->
                LearningAction(value.learningLabel(), enabled) { onChange(Command.Correct(position, value)) }
            }
        } else {
            Text(stringResource(R.string.uia_learning_control_not_correctable), style = MaterialTheme.typography.bodySmall)
        }
        if (view.writable) {
            LearningAction(R.string.uia_learning_control_forget, enabled) { onChange(Command.Forget(position)) }
        }
    }
    if (view.writable && row.mode != null && row.mode != Mode.MANUAL) {
        LearningAction(R.string.uia_learning_control_manual, enabled) { onChange(Command.Manual(position)) }
    }
    val policy = row.policy
    if (row.limitable && policy != null) LearningLimits(position, policy, view.checkedAt, enabled, onChange)
}

/** What the current permission allows. */
@Composable
private fun LearningPolicy(policy: Policy) {
    policy.sources.forEach {
        Text(stringResource(R.string.uia_learning_control_source, stringResource(it.learningLabel())))
    }
    Text(stringResource(R.string.uia_learning_control_interval, learningDuration(policy.intervalSeconds.toLong())))
    Text(stringResource(R.string.uia_learning_control_remaining, policy.remaining.toString()))
    Text(
        if (personalUiaGrantPermanent(policy.expiresAt)) stringResource(R.string.uia_grant_permanent)
        else learningEnd(policy.expiresAt),
    )
    Text(stringResource(
        if (policy.allowModel) R.string.uia_learning_control_model_yes else R.string.uia_learning_control_model_no,
    ))
    Text(stringResource(
        if (policy.allowRemoteReview) R.string.uia_learning_control_remote_yes
        else R.string.uia_learning_control_remote_no,
    ))
}

/** Where the value comes from. Nothing unknown gets a friendlier name. */
@Composable
private fun LearningFacts(learned: Preference) {
    Text(stringResource(
        if (learned.explicit) R.string.uia_learning_control_explicit else R.string.uia_learning_control_derived,
    ))
    Text(learningEvidence(learned.evidence))
    Text(stringResource(
        R.string.uia_learning_control_sensitivity, stringResource(learned.sensitivity.learningLabel()),
    ))
    val end = learned.validUntil
    Text(
        if (end == null) stringResource(R.string.uia_learning_control_value_open)
        else stringResource(R.string.uia_learning_control_value_until, personalUiaTimestamp(end)),
    )
}

/** Each choice changes one limit and leads to its review. */
@Composable
private fun LearningLimits(
    index: UInt, policy: Policy, checkedAt: String, enabled: Boolean, onChange: (Command) -> Unit,
) {
    val checks = LearningChecks.filter { it < policy.remaining.toInt() }
    val intervals = LearningIntervals.filter { it.toUInt() > policy.intervalSeconds }
    val ends = LearningEnds.filter { learningEndsBefore(checkedAt, it, policy.expiresAt) }
    if (checks.isEmpty() && intervals.isEmpty() && ends.isEmpty()) return
    HorizontalDivider()
    Text(stringResource(R.string.uia_learning_control_limits), style = MaterialTheme.typography.titleSmall)
    checks.forEach { count ->
        OutlinedButton(enabled = enabled, onClick = {
            onChange(Command.Limit(index, count.toUShort(), null, null))
        }) { Text(stringResource(R.string.uia_learning_control_remaining, count.toString())) }
    }
    intervals.forEach { seconds ->
        OutlinedButton(enabled = enabled, onClick = {
            onChange(Command.Limit(index, null, seconds.toUInt(), null))
        }) { Text(stringResource(R.string.uia_learning_control_interval, learningDuration(seconds.toLong()))) }
    }
    ends.forEach { seconds ->
        OutlinedButton(enabled = enabled, onClick = {
            onChange(Command.Limit(index, null, null, seconds.toUInt()))
        }) { Text(stringResource(R.string.uia_learning_control_ends_in, learningDuration(seconds.toLong()))) }
    }
}

/** False for anything unreadable, so that no wider end is ever offered. */
private fun learningEndsBefore(checkedAt: String, seconds: Int, expiresAt: String): Boolean = runCatching {
    Instant.parse(checkedAt).plusSeconds(seconds.toLong()).isBefore(Instant.parse(expiresAt))
}.getOrDefault(false)

/** The whole effect, before anything can be confirmed. */
@Composable
private fun LearningReviewed(review: Result.Review) {
    val change = review.change
    Text(learningSubject(change), style = MaterialTheme.typography.titleSmall)
    when (change) {
        is Change.Limit -> {
            Text(stringResource(R.string.uia_learning_control_effect_limit))
            if (change.remaining != change.remainingBefore) LearningChanged(
                stringResource(R.string.uia_learning_control_remaining, change.remainingBefore.toString()),
                stringResource(R.string.uia_learning_control_remaining, change.remaining.toString()),
            )
            if (change.intervalSeconds != change.intervalBefore) LearningChanged(
                stringResource(R.string.uia_learning_control_interval, learningDuration(change.intervalBefore.toLong())),
                stringResource(R.string.uia_learning_control_interval, learningDuration(change.intervalSeconds.toLong())),
            )
            if (change.expiresAt != change.expiresBefore) {
                LearningChanged(learningEnd(change.expiresBefore), learningEnd(change.expiresAt))
            }
        }
        is Change.Manual -> {
            change.value?.let {
                Text(stringResource(R.string.uia_learning_control_learned, stringResource(it.learningLabel())))
            }
            Text(stringResource(R.string.uia_learning_control_effect_manual))
        }
        Change.Pause -> Text(stringResource(R.string.uia_learning_control_effect_pause))
        Change.Resume -> Text(stringResource(R.string.uia_learning_control_effect_resume))
        is Change.Pin -> Text(stringResource(R.string.uia_learning_control_effect_pin))
        is Change.Unpin -> Text(stringResource(R.string.uia_learning_control_effect_unpin))
        is Change.Correct -> {
            LearningChanged(
                stringResource(change.before.learningLabel()), stringResource(change.after.learningLabel()),
            )
            Text(stringResource(R.string.uia_learning_control_effect_correct))
        }
        is Change.Forget -> {
            Text(stringResource(R.string.uia_learning_control_learned, stringResource(change.value.learningLabel())))
            Text(stringResource(R.string.uia_learning_control_effect_forget))
        }
        is Change.Remember ->
            if (change.remember) Text(stringResource(R.string.uia_learning_control_effect_include))
            else Text(stringResource(R.string.uia_learning_control_effect_exclude, review.discards.toString()))
    }
    // The text about the exclusion already names this number.
    if (review.discards.toInt() > 0 && change != Change.Remember(false)) {
        Text(stringResource(R.string.uia_learning_control_discards, review.discards.toString()))
    }
    if (review.valuesRemoved.toInt() > 0) {
        Text(stringResource(R.string.uia_learning_control_values_removed, review.valuesRemoved.toString()))
    }
}

@Composable
private fun LearningChanged(before: String, after: String) {
    Text(stringResource(R.string.uia_persona_editor_before, before))
    Text(stringResource(R.string.uia_persona_editor_after, after))
}

@Composable
private fun learningSubject(change: Change): String = when (change) {
    is Change.Limit -> learningSubject(R.string.uia_learning_control_limits, change.field, scopeLabel(change.scope))
    is Change.Manual -> learningSubject(R.string.uia_learning_control_manual, change.field, scopeLabel(change.scope))
    Change.Pause -> stringResource(R.string.uia_learning_control_pause)
    Change.Resume -> stringResource(R.string.uia_learning_control_resume)
    is Change.Pin -> learningSubject(R.string.uia_learning_control_pin, change.field, null)
    is Change.Unpin -> learningSubject(R.string.uia_learning_control_unpin, change.field, null)
    is Change.Correct -> learningSubject(R.string.uia_learning_control_correct, change.field, scopeLabel(change.scope))
    is Change.Forget -> learningSubject(R.string.uia_learning_control_forget, change.field, scopeLabel(change.scope))
    is Change.Remember -> stringResource(
        if (change.remember) R.string.uia_learning_control_include else R.string.uia_learning_control_exclude,
    )
}

@Composable
private fun learningSubject(action: Int, field: Field, scope: Int?): String = listOfNotNull(
    stringResource(action), stringResource(field.learningLabel()), scope?.let { stringResource(it) },
).joinToString(" · ")

@Composable
private fun LearningApplied(result: Result.Applied) {
    Text(stringResource(
        if (result.replayed) R.string.uia_learning_control_applied_before else R.string.uia_learning_control_applied,
    ))
    LearningReceipt(result.receipt)
}

@Composable
private fun LearningReceipt(receipt: String) {
    Text(
        stringResource(R.string.uia_persona_editor_receipt, receipt),
        style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace,
    )
}

@Composable
private fun LearningActivity(window: LearningWindow, enabled: Boolean, onOlder: () -> Unit) {
    val page = window.activity.lastOrNull()?.takeIf { it.live() }?.reply?.result as? Result.Activity ?: return
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_learning_control_activity_empty))
    page.rows.forEach { row ->
        HorizontalDivider()
        LearningCheck(row)
    }
    if (page.more) OutlinedButton(enabled = enabled, onClick = onOlder) {
        Text(stringResource(R.string.uia_learning_control_activity_older))
    }
}

@Composable
private fun LearningCheck(row: ActivityRow) {
    val state = stringResource(row.state.learningLabel())
    val reason = row.reason?.let { stringResource(it.learningLabel()) }
    Text(if (reason == null) state else "$state · $reason", style = MaterialTheme.typography.titleSmall)
    Text("${stringResource(row.field.learningLabel())} · ${stringResource(scopeLabel(row.scope))}")
    val time = row.checkedAt
    Text(
        if (time == null) stringResource(R.string.uia_persona_editor_time_unknown) else personalUiaTimestamp(time),
        style = MaterialTheme.typography.bodySmall,
    )
    Text(learningEvidence(row.evidence), style = MaterialTheme.typography.bodySmall)
    // Only a completed check moves the version.
    if (row.state == Progress.COMPLETED) {
        Text(stringResource(R.string.uia_learning_control_versions, row.before.toString(), row.after.toString()))
    }
    row.receipt?.let { LearningReceipt(it) }
}

/** One page of the short notes. A guess and a waiting proposal are named as such. */
@Composable
private fun LearningNotes(window: LearningWindow, enabled: Boolean, onShare: (Int) -> Unit, onMore: () -> Unit) {
    val page = window.notes.lastOrNull()?.takeIf { it.live() }?.reply?.result as? Result.Notes ?: return
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_learning_control_notes_empty))
    else Text(stringResource(R.string.uia_learning_control_notes_hint), style = MaterialTheme.typography.bodySmall)
    page.rows.forEachIndexed { index, note ->
        HorizontalDivider()
        LearningNote(note)
        if (note.shareable) LearningAction(R.string.uia_learning_control_share, enabled) { onShare(index) }
    }
    if (page.more) LearningAction(R.string.uia_learning_control_notes_more, enabled, onMore)
}

@Composable
private fun LearningNote(note: Note) {
    val small = MaterialTheme.typography.bodySmall
    val state = stringResource(note.state.learningLabel())
    Text("${learningNoteField(note.field)} · $state", style = MaterialTheme.typography.titleSmall)
    Text(note.text)
    Text(stringResource(note.assertion.learningLabel()))
    Text(stringResource(R.string.uia_learning_control_note_reason, note.reason), style = small)
    Text(learningNoteSources(note.sources), style = small)
    val scope = stringResource(scopeLabel(note.scope))
    val project = note.project
    Text(
        if (project == null) scope
        else "$scope · ${stringResource(R.string.uia_learning_control_note_project, project)}",
        style = small,
    )
    val confidence = stringResource(note.confidence?.learningLabel() ?: R.string.uia_learning_control_confidence_unknown)
    Text(stringResource(R.string.uia_learning_control_note_confidence, confidence), style = small)
    val observed = note.observedAt
    Text(stringResource(
        R.string.uia_learning_control_note_observed,
        if (observed == null) stringResource(R.string.uia_persona_editor_time_unknown) else personalUiaTimestamp(observed),
    ), style = small)
    val end = note.validUntil
    Text(when {
        end == null -> stringResource(R.string.uia_learning_control_note_open_end)
        note.expired -> stringResource(R.string.uia_learning_control_note_expired, personalUiaTimestamp(end))
        else -> stringResource(R.string.uia_learning_control_note_until, personalUiaTimestamp(end))
    }, style = small)
    Text(stringResource(
        R.string.uia_learning_control_sensitivity, stringResource(note.sensitivity.learningLabel()),
    ), style = small)
    Text(stringResource(
        if (note.forModel) R.string.uia_learning_control_note_model else R.string.uia_learning_control_note_owner_only,
    ), style = small)
}

@Composable
private fun learningNoteSources(sources: List<NoteSource>): String = stringResource(
    R.string.uia_learning_control_note_source, sources.map { stringResource(it.learningLabel()) }.joinToString(", "),
)

/** The wording and the space of one share. Nothing leaves before its review. */
@Composable
private fun LearningShareStep(share: LearningShare, enabled: Boolean, onPreview: (Command) -> Unit) {
    val sharing = share.page.reply.result as? Result.Sharing ?: return
    Text(share.note.text)
    if (sharing.destinations.isEmpty()) {
        Text(stringResource(R.string.uia_learning_control_share_none))
        return
    }
    Text(stringResource(R.string.uia_learning_control_share_hint), style = MaterialTheme.typography.bodySmall)
    val text = share.text
    OutlinedTextField(
        value = share.wording, onValueChange = { share.wording = it.replace('\n', ' ') },
        enabled = enabled, minLines = 3, maxLines = 10,
        label = { Text(stringResource(R.string.uia_learning_control_share_wording)) }, isError = text == null,
        modifier = Modifier.fillMaxWidth(), keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (text == null) {
        Text(stringResource(R.string.uia_learning_control_share_wording_rule, LearningNoteChars.toString()))
    }
    sharing.destinations.forEachIndexed { index, destination ->
        HorizontalDivider()
        LearningDestination(destination)
        LearningAction(R.string.uia_learning_control_share_review, enabled && text != null) {
            onPreview(Command.Share(share.index, index.toUInt(), text.takeIf { it != share.note.text }))
        }
    }
}

/** A space together with the assistants that receive what is in it. */
@Composable
private fun LearningDestination(destination: Destination) {
    Text(destination.space, style = MaterialTheme.typography.titleSmall)
    val names = destination.readers.joinToString(", ")
    val others = destination.readerCount.toInt() - destination.readers.size
    Text(when {
        destination.readerCount.toInt() == 0 -> stringResource(R.string.uia_learning_control_share_readers_none)
        others > 0 -> stringResource(R.string.uia_learning_control_share_readers_more, names, others.toString())
        else -> stringResource(R.string.uia_learning_control_share_readers, names)
    })
    LearningShareEnd(destination.until)
}

@Composable
private fun LearningShareEnd(until: String?) {
    Text(
        if (until == null) stringResource(R.string.uia_learning_control_share_until_open)
        else stringResource(R.string.uia_learning_control_share_until, personalUiaTimestamp(until)),
        style = MaterialTheme.typography.bodySmall,
    )
}

/** Exactly what leaves and who receives it, or what is taken back. */
@Composable
private fun LearningShareReviewed(review: Result.ShareReview) {
    Text(
        stringResource(
            if (review.shares) R.string.uia_learning_control_share_exact else R.string.uia_learning_control_copy_remove_exact,
        ),
        style = MaterialTheme.typography.titleSmall,
    )
    Text(review.text ?: stringResource(R.string.uia_learning_control_copy_unreadable))
    HorizontalDivider()
    Text(stringResource(R.string.uia_learning_control_share_space, review.space))
    if (review.readers.isEmpty()) Text(stringResource(R.string.uia_learning_control_share_readers_none))
    else {
        Text(stringResource(R.string.uia_learning_control_share_receivers), style = MaterialTheme.typography.titleSmall)
        review.readers.forEach { LearningReceiver(it) }
    }
    HorizontalDivider()
    if (!review.shares) {
        Text(stringResource(R.string.uia_learning_control_copy_remove_effect))
        return
    }
    if (review.replaces) Text(stringResource(R.string.uia_learning_control_share_replaces))
    if (review.duplicate) Text(stringResource(R.string.uia_learning_control_share_duplicate))
    Text(learningNoteSources(review.sources))
    LearningShareEnd(review.until)
    Text(stringResource(R.string.uia_learning_control_share_later))
    Text(stringResource(R.string.uia_learning_control_share_not_sent))
    Text(stringResource(R.string.uia_learning_control_share_revocable))
}

@Composable
private fun LearningReceiver(reader: Reader) {
    Text("${reader.instance} · ${stringResource(reader.state.learningLabel())}")
    val provider = reader.provider
    val model = reader.model
    Text(
        if (provider == null || model == null) stringResource(R.string.uia_learning_control_share_route_unknown)
        else stringResource(R.string.shared_memory_route, provider, model),
        style = MaterialTheme.typography.bodySmall,
    )
}

@Composable
private fun LearningShared(result: Result.Shared) {
    Text(stringResource(when {
        result.replayed -> R.string.uia_learning_control_applied_before
        result.shares -> R.string.uia_learning_control_share_done
        else -> R.string.uia_learning_control_copy_removed
    }))
    LearningReceipt(result.receipt)
}

@Composable
private fun LearningCopies(
    window: LearningWindow, enabled: Boolean, onRemove: (Command) -> Unit, onMore: () -> Unit,
) {
    val page = window.copies.lastOrNull()?.takeIf { it.live() }?.reply?.result as? Result.Sharing ?: return
    if (page.copies.isEmpty()) Text(stringResource(R.string.uia_learning_control_copies_empty))
    page.copies.forEachIndexed { index, copy ->
        HorizontalDivider()
        LearningCopy(copy)
        if (copy.removable) LearningAction(R.string.uia_learning_control_copy_remove, enabled) {
            onRemove(Command.Unshare(index.toUInt()))
        }
    }
    if (page.more) LearningAction(R.string.uia_learning_control_copies_more, enabled, onMore)
}

@Composable
private fun LearningCopy(copy: SharedCopy) {
    Text(stringResource(R.string.uia_learning_control_share_space, copy.space), style = MaterialTheme.typography.titleSmall)
    Text(copy.text ?: stringResource(R.string.uia_learning_control_copy_unreadable))
    Text(personalUiaTimestamp(copy.updated), style = MaterialTheme.typography.bodySmall)
    when (copy.state) {
        CopyState.CURRENT -> Unit
        CopyState.SOURCE_CHANGED -> Text(stringResource(R.string.uia_learning_control_copy_changed))
    }
}

/** The kind and time of the evidence only, never its text. */
@Composable
private fun learningEvidence(evidence: Evidence?): String {
    if (evidence == null) return stringResource(R.string.uia_learning_control_evidence_none)
    val time = evidence.observedAt
    return stringResource(
        R.string.uia_learning_control_evidence, stringResource(evidence.source.learningLabel()),
        if (time == null) stringResource(R.string.uia_persona_editor_time_unknown) else personalUiaTimestamp(time),
    )
}

@Composable
private fun learningEnd(expiresAt: String): String = stringResource(
    R.string.uia_learning_control_end,
    if (personalUiaGrantPermanent(expiresAt)) stringResource(R.string.uia_learning_control_end_open)
    else personalUiaTimestamp(expiresAt),
)

/** A unit that divides the time exactly. */
@Composable
private fun learningDuration(seconds: Long): String = when {
    seconds > 86_400 && seconds % 86_400 == 0L ->
        stringResource(R.string.uia_learning_control_days, (seconds / 86_400).toString())
    seconds >= 3_600 && seconds % 3_600 == 0L ->
        stringResource(R.string.uia_learning_control_hours, (seconds / 3_600).toString())
    seconds >= 60 && seconds % 60 == 0L ->
        stringResource(R.string.uia_learning_control_minutes, (seconds / 60).toString())
    else -> stringResource(R.string.uia_learning_control_seconds, seconds.toString())
}

/** A device can never correct what comes from verified work. */
private fun Field.learningChoices(): List<LearnedValue> = when (this) {
    Field.COMMUNICATION_STYLE -> StyleValues
    Field.INTERESTS -> InterestValues
    Field.SELF_DESCRIPTION, Field.WORKING_STYLE -> emptyList()
}

private fun Field.learningLabel(): Int = when (this) {
    Field.COMMUNICATION_STYLE -> R.string.uia_persona_style
    Field.INTERESTS -> R.string.uia_persona_interests
    Field.SELF_DESCRIPTION -> R.string.uia_persona_editor_self_description
    Field.WORKING_STYLE -> R.string.uia_persona_editor_working_style
}

private fun Mode.learningLabel(): Int = when (this) {
    Mode.MANUAL -> R.string.uia_learning_control_mode_manual
    Mode.PROPOSE -> R.string.uia_learning_control_mode_propose
    Mode.AUTOMATIC -> R.string.uia_learning_control_mode_automatic
}

private fun Source.learningLabel(): Int = when (this) {
    Source.OWNER_MESSAGES -> R.string.uia_learning_control_source_messages
    Source.VERIFIED_WORK -> R.string.uia_learning_control_source_work
}

private fun Sensitivity.learningLabel(): Int = when (this) {
    Sensitivity.UNSPECIFIED -> R.string.uia_learning_control_sensitivity_unknown
    Sensitivity.NORMAL -> R.string.uia_learning_control_sensitivity_normal
    Sensitivity.SENSITIVE -> R.string.uia_learning_control_sensitivity_sensitive
}

private fun Progress.learningLabel(): Int = when (this) {
    Progress.RUNNING -> R.string.uia_learning_control_state_running
    Progress.COMPLETED -> R.string.uia_learning_control_state_completed
    Progress.NO_CHANGE -> R.string.uia_learning_control_state_no_change
    Progress.BLOCKED -> R.string.uia_learning_control_state_blocked
    Progress.FAILED -> R.string.uia_learning_control_state_failed
}

private fun Reason.learningLabel(): Int = when (this) {
    Reason.REJECTED -> R.string.uia_learning_control_reason_rejected
    Reason.INCONCLUSIVE -> R.string.uia_learning_control_reason_inconclusive
    Reason.MODEL_DECLINED -> R.string.uia_learning_control_reason_declined
    Reason.MODEL_UNAVAILABLE -> R.string.uia_learning_control_reason_unavailable
    Reason.BUDGET_USED -> R.string.uia_learning_control_reason_budget
    Reason.EXPIRED -> R.string.uia_learning_control_reason_expired
    Reason.PINNED -> R.string.uia_learning_control_reason_pinned
    Reason.NOT_REMEMBERED -> R.string.uia_learning_control_reason_excluded
}

/** An older server refuses the switch of every named conversation. */
internal fun learningRefusal(reason: Refusal, named: Boolean, switched: Boolean?): Int =
    if (reason == Refusal.NOT_SUPPORTED && named && switched != null) R.string.uia_learning_control_named_refused
    else reason.learningLabel()

private fun Refusal.learningLabel(): Int = when (this) {
    Refusal.NOT_PERMITTED -> R.string.uia_learning_control_refused_permission
    Refusal.OWNER_SET -> R.string.uia_learning_control_refused_owner
    Refusal.PINNED -> R.string.uia_learning_control_refused_pinned
    Refusal.PAUSED -> R.string.uia_learning_control_refused_paused
    Refusal.OUTSIDE_TIME -> R.string.uia_learning_control_refused_time
    Refusal.NOT_SUPPORTED -> R.string.uia_persona_editor_refused_unsupported
    Refusal.NOT_SHAREABLE -> R.string.uia_learning_control_refused_not_shareable
    Refusal.SOURCE_EXCLUDED -> R.string.uia_learning_control_refused_source_excluded
    Refusal.NO_DESTINATION -> R.string.uia_learning_control_refused_no_destination
    Refusal.DESTINATION_CHANGED -> R.string.uia_learning_control_refused_destination_changed
}

private fun NoteState.learningLabel(): Int = when (this) {
    NoteState.PROPOSED -> R.string.uia_learning_control_note_proposed
    NoteState.ACTIVE -> R.string.uia_learning_control_note_active
}

private fun Assertion.learningLabel(): Int = when (this) {
    Assertion.STATED -> R.string.uia_learning_control_note_stated
    Assertion.OBSERVED -> R.string.uia_learning_control_note_observed_fact
    Assertion.GUESS -> R.string.uia_learning_control_note_guess
}

private fun NoteSource.learningLabel(): Int = when (this) {
    NoteSource.OWNER_ENTRY -> R.string.uia_learning_control_note_source_entry
    NoteSource.OWNER_MESSAGE -> R.string.uia_learning_control_note_source_message
    NoteSource.VERIFIED_WORK -> R.string.uia_learning_control_note_source_work
}

private fun Confidence.learningLabel(): Int = when (this) {
    Confidence.LOW -> R.string.uia_learning_control_confidence_low
    Confidence.MEDIUM -> R.string.uia_learning_control_confidence_medium
    Confidence.HIGH -> R.string.uia_learning_control_confidence_high
}

private fun ReaderState.learningLabel(): Int = when (this) {
    ReaderState.ACTIVE -> R.string.shared_memory_active
    ReaderState.EXPIRED -> R.string.shared_memory_expired
    ReaderState.PAUSED -> R.string.shared_memory_paused
    ReaderState.UNAVAILABLE -> R.string.shared_memory_unavailable
    ReaderState.MODEL_CHANGED -> R.string.shared_memory_model_changed
}

/** A field of the owner has no translation and keeps its own name. */
@Composable
private fun learningNoteField(field: String): String = when (field) {
    "personality_profile" -> R.string.uia_learning_control_field_personality
    "identity_narrative" -> R.string.uia_learning_control_field_identity
    "user_understanding" -> R.string.uia_learning_control_field_user
    "strengths" -> R.string.uia_learning_control_field_strengths
    "limitations" -> R.string.uia_learning_control_field_limitations
    "lessons_learned" -> R.string.uia_learning_control_field_lessons
    "development_goals" -> R.string.uia_learning_control_field_goals
    "open_questions" -> R.string.uia_learning_control_field_questions
    "current_focus" -> R.string.uia_learning_control_field_focus
    "shared_history" -> R.string.uia_learning_control_field_history
    "cooperation_preferences" -> R.string.uia_learning_control_field_cooperation
    else -> null
}?.let { stringResource(it) } ?: field

private fun LearnedValue.learningLabel(): Int = when (this) {
    LearnedValue.CONCISE -> R.string.owner_value_concise
    LearnedValue.DETAILED -> R.string.owner_value_detailed
    LearnedValue.CONVERSATIONAL -> R.string.owner_value_conversational
    LearnedValue.FORMAL -> R.string.owner_value_formal
    LearnedValue.MUSIC -> R.string.owner_value_music
    LearnedValue.SCIENCE -> R.string.owner_value_science
    LearnedValue.LITERATURE -> R.string.owner_value_literature
    LearnedValue.ART -> R.string.owner_value_art
    LearnedValue.VERIFIED_CHECKPOINT -> R.string.uia_persona_editor_learned_checkpoint
    LearnedValue.EVIDENCE_FIRST -> R.string.uia_persona_editor_learned_evidence
    LearnedValue.ATTEMPT_AWARE -> R.string.uia_persona_editor_learned_attempt
}
