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
import androidx.compose.ui.text.input.KeyboardType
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
import uniffi.harw_mobile_ffi.MobileLearningNoteAction as NoteAction
import uniffi.harw_mobile_ffi.MobileLearningNoteAssertion as Assertion
import uniffi.harw_mobile_ffi.MobileLearningNoteEffect as NoteEffect
import uniffi.harw_mobile_ffi.MobileLearningNoteField as NoteField
import uniffi.harw_mobile_ffi.MobileLearningNoteMode as NoteMode
import uniffi.harw_mobile_ffi.MobileLearningNoteRefusal as NoteRefusal
import uniffi.harw_mobile_ffi.MobileLearningNoteSource as NoteSource
import uniffi.harw_mobile_ffi.MobileLearningNoteState as NoteState
import uniffi.harw_mobile_ffi.MobileLearningNoteSubject as NoteSubject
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
private const val LearningReasonChars = 200

/** Limits of one automatic mode, as on the server. */
private val LearningModeNotes = 1..64
private val LearningModeDays = 1..90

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
    val text get() = learningLine(wording, LearningNoteChars)
}

/** The trimmed text, or null if the server would not accept it as one plain line. */
internal fun learningLine(text: String, max: Int): String? = text.trim().takeIf { line ->
    line.isNotEmpty() && line.codePointCount(0, line.length) <= max && line.none {
        it.isISOControl() || it == '\u061c' || it in '\u200e'..'\u200f' || it in '\u2028'..'\u202e' ||
            it in '\u2066'..'\u206f'
    }
}

private enum class LearningNoteKind { ACCEPT, ADD, REPLACE, AUTOMATIC }

/** The open choices of one note change. [page] shows the note or its field. It
 * belongs to the page below, so the draft never closes it. */
private class LearningNoteDraft(
    val kind: LearningNoteKind, val index: UInt, val page: LearningPage, val field: String, val note: Note?,
    /** Longest text that this field takes. */
    val limit: Int,
    val title: Int, typed: Pair<String, String>?,
) {
    var text by mutableStateOf(typed?.first ?: note?.text.orEmpty())
    var reason by mutableStateOf(typed?.second.orEmpty())
    /** Null keeps the stored value. Only an accepted note has one. */
    var forModel by mutableStateOf<Boolean?>(if (kind == LearningNoteKind.ACCEPT) null else false)
    /** Null keeps the stored value or uses the one of the field. */
    var sensitivity by mutableStateOf<Sensitivity?>(null)
    var budget by mutableStateOf("10")
    var days by mutableStateOf("30")

    val written get() = kind == LearningNoteKind.ADD || kind == LearningNoteKind.REPLACE
    /** A sensitive note never goes to the model. */
    val conflict get() = forModel == true && sensitivity == Sensitivity.SENSITIVE
    val validText get() = learningLine(text, limit)
    val validReason get() = learningLine(reason, LearningReasonChars)
    val validBudget get() = learningCount(budget, LearningModeNotes)
    val validDays get() = learningCount(days, LearningModeDays)

    /** Null while something is missing or does not fit. */
    fun command(): Command? {
        if (conflict) return null
        val model = forModel == true
        return when (kind) {
            LearningNoteKind.ACCEPT -> Command.AcceptNote(index, forModel, sensitivity)
            LearningNoteKind.ADD, LearningNoteKind.REPLACE -> {
                val text = validText ?: return null
                val reason = validReason ?: return null
                if (kind == LearningNoteKind.ADD) Command.AddNote(index, text, reason, model, sensitivity)
                else Command.ReplaceNote(index, text, reason, model, sensitivity)
            }
            LearningNoteKind.AUTOMATIC -> {
                val budget = validBudget ?: return null
                val days = validDays ?: return null
                Command.AutomaticNotes(index, budget, days, model, sensitivity)
            }
        }
    }
}

private fun learningCount(text: String, range: IntRange): UShort? =
    text.trim().toIntOrNull()?.takeIf { it in range }?.toUShort()

/** Whether the command changes a note or a note field. */
private fun Command.changesNotes(): Boolean = when (this) {
    is Command.AcceptNote, is Command.RejectNote, is Command.RemoveNote, is Command.ReplaceNote, is Command.AddNote,
    is Command.AutomaticNotes, is Command.StopAutomaticNotes -> true
    else -> false
}

/** What the one dialog shows. A later layer lies above the earlier ones. */
private enum class LearningPlace {
    OVERVIEW, DETAIL, ACTIVITY, FIELDS, NOTES, COPIES, SHARE, NOTE, APPLIED, ATTEMPT, REVIEW
}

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
    /** The note fields with their automatic modes. */
    var fields by mutableStateOf<LearningPage?>(null)
    /** Longest text by field name, as far as the server reported it. */
    var limits: Map<String, Int> = emptyMap()
    /** A note change that is not previewed yet. It refers to the notes or the fields. */
    var draft by mutableStateOf<LearningNoteDraft?>(null)
        private set
    /** Typed text and reason, kept while this window is open. A new note is named
     * by its field, another one by the text that it replaces. */
    private val typed = mutableMapOf<Pair<LearningNoteKind, String>, Pair<String, String>>()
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
    /** The confirmed change concerns a note or a note field. */
    var noted = false

    val place get() = when {
        review != null -> LearningPlace.REVIEW
        attempt != null -> LearningPlace.ATTEMPT
        applied != null -> LearningPlace.APPLIED
        draft != null -> LearningPlace.NOTE
        share != null -> LearningPlace.SHARE
        copies.isNotEmpty() -> LearningPlace.COPIES
        notes.isNotEmpty() -> LearningPlace.NOTES
        fields != null -> LearningPlace.FIELDS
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

    fun dropFields() {
        fields?.close()
        fields = null
    }

    fun openDraft(
        kind: LearningNoteKind, index: Int, page: LearningPage, field: String, note: Note?, title: Int,
    ) {
        dropDraft()
        notice = null
        val limit = minOf(limits[field] ?: LearningNoteChars, LearningNoteChars)
        draft = LearningNoteDraft(
            kind, index.toUInt(), page, field, note, limit, title, typed[kind to (note?.text ?: field)],
        )
    }

    /** The page below stays open. */
    fun dropDraft() {
        draft?.let { if (it.written) typed[it.kind to (it.note?.text ?: it.field)] = it.text to it.reason }
        draft = null
    }

    /** After a note change the typed text has done its work. */
    fun forgetTyped() = typed.clear()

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
        dropDraft()
        dropShare()
        dropCopies()
        dropNotes()
        dropFields()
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
        // Its page is dropped below.
        draft?.takeIf { !it.page.live() }?.let {
            dropDraft()
            if (running == null && shown == LearningPlace.NOTE) say(
                if (it.written) R.string.uia_learning_control_note_draft_expired
                else R.string.uia_learning_control_expired,
            )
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
        if (fields?.live() == false) {
            dropFields()
            if (running == null && shown == LearningPlace.FIELDS) say(R.string.uia_learning_control_expired)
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
            view, activity.lastOrNull(), fields, notes.lastOrNull(), copies.lastOrNull(), share?.page,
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
            LearningPlace.NOTE -> window.dropDraft()
            LearningPlace.FIELDS -> window.dropFields()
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

    /** Every answer without a page to show. [switched] and [noted] are as in the window. */
    private suspend fun answered(
        window: LearningWindow, result: Result?, switched: Boolean?, noted: Boolean = false,
    ) {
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
                window.say(
                    if (noted) learningNoteRefusal(result.reason)
                    else learningRefusal(result.reason, window.thread != null, switched),
                )
            }
            is Result.NoteRefused -> window.say(result.reason.learningLabel())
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
            is Result.Sharing, is Result.ShareReview, is Result.Shared, is Result.NoteFields, is Result.NoteReview,
            null -> window.say(R.string.uia_management_unavailable)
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
                result !is Result.Review && result !is Result.ShareReview && result !is Result.NoteReview ->
                    answered(window, result, (command as? Command.Remember)?.remember, command.changesNotes())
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
        if (from != null) followed(window, from, command, unavailable, keep)
    }

    private suspend fun followed(
        window: LearningWindow, from: LearningPage, command: Command, unavailable: Int, keep: (LearningPage) -> Boolean,
    ) {
        val page = ask(window, command, from.reply.review)
        if (page == null) {
            window.say(unavailable)
            return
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

    /** Only a server that knows the note fields can change notes. Without them
     * the notes stay readable. Both are reads, and nothing is repeated. */
    fun notes(window: LearningWindow, more: Boolean) = start(window) {
        val unavailable = R.string.uia_learning_control_notes_unavailable
        val keep: (LearningPage) -> Boolean = { page ->
            (page.reply.result is Result.Notes).also { if (it) window.notes += page }
        }
        if (more) {
            window.notes.lastOrNull()?.let { followed(window, it, Command.MoreNotes, unavailable, keep) }
            return@start
        }
        val view = window.view ?: return@start
        val fields = ask(window, Command.NoteFields, view.reply.review)
        try {
            val known = fields?.takeIf {
                it.reply.status == Status.READY && it.live() && it.reply.result is Result.NoteFields
            }
            if (known != null) learnLimits(window, known)
            followed(window, known ?: view, Command.Notes, unavailable, keep)
        } finally {
            fields?.close()
        }
    }

    fun fields(window: LearningWindow) = follow(
        window, window.view, Command.NoteFields, R.string.uia_learning_control_fields_unavailable,
    ) { page ->
        (page.reply.result is Result.NoteFields).also {
            if (it) {
                learnLimits(window, page)
                window.dropFields()
                window.fields = page
            }
        }
    }

    private fun learnLimits(window: LearningWindow, page: LearningPage) {
        val rows = (page.reply.result as? Result.NoteFields)?.rows ?: return
        window.limits = rows.associate { it.field to it.maxChars.toInt() }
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
            val review = page.reply.result
            window.switched = when (review) {
                is Result.Review -> (review.change as? Change.Remember)?.remember
                is Result.ShareReview, is Result.NoteReview -> null
                else -> return
            }
            window.noted = review is Result.NoteReview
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
                    if (window.noted) window.forgetTyped()
                    window.applied = page
                    return true
                }
                Result.Unchanged, is Result.Refused, Result.Changed, Result.Protected, is Result.NoteRefused ->
                    answered(window, result, window.switched, window.noted)
                is Result.View, is Result.Activity, is Result.Review, is Result.Notes, is Result.Sharing,
                is Result.ShareReview, is Result.NoteFields, is Result.NoteReview, null -> window.unknown()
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
 * to learn values is given only on the server, so the app just shows its command. */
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
                LearningPlace.FIELDS -> R.string.uia_learning_control_fields
                LearningPlace.NOTES -> R.string.uia_learning_control_notes
                LearningPlace.NOTE -> window.draft?.title ?: R.string.uia_learning_control_notes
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
                            is Result.NoteReview -> LearningNoteReviewed(review)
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
                    LearningPlace.FIELDS -> LearningNoteFields(window, enabled) {
                        control.preview(window, it, window.fields)
                    }
                    LearningPlace.NOTES -> LearningNotes(
                        window, enabled, onShare = { control.share(window, it) },
                        onChange = { control.preview(window, it, window.notes.lastOrNull()) },
                        onMore = { control.notes(window, more = true) },
                    )
                    LearningPlace.NOTE -> window.draft?.takeIf { it.page.live() }?.let { LearningNoteStep(it, enabled) }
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
                        review is Result.NoteReview && review.narrows -> R.string.uia_learning_control_apply
                        else -> R.string.uia_learning_control_apply_exact
                    }))
                }
                LearningPlace.ATTEMPT -> TextButton(
                    enabled = enabled && props.canChange(), onClick = { control.send(window, again = true) },
                ) { Text(stringResource(R.string.uia_persona_editor_retry)) }
                LearningPlace.NOTE -> window.draft?.let { draft ->
                    val command = draft.command()
                    TextButton(enabled = enabled && command != null, onClick = {
                        if (command != null) control.preview(window, command, draft.page)
                    }) { Text(stringResource(R.string.uia_learning_control_note_check)) }
                }
                LearningPlace.OVERVIEW, LearningPlace.DETAIL, LearningPlace.ACTIVITY, LearningPlace.FIELDS,
                LearningPlace.NOTES, LearningPlace.COPIES, LearningPlace.SHARE, LearningPlace.APPLIED -> Unit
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
        LearningAction(R.string.uia_learning_control_fields, enabled) { control.fields(window) }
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
private fun LearningNotes(
    window: LearningWindow, enabled: Boolean, onShare: (Int) -> Unit, onChange: (Command) -> Unit, onMore: () -> Unit,
) {
    val shown = window.notes.lastOrNull()?.takeIf { it.live() } ?: return
    val page = shown.reply.result as? Result.Notes ?: return
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_learning_control_notes_empty))
    else Text(stringResource(R.string.uia_learning_control_notes_hint), style = MaterialTheme.typography.bodySmall)
    if (!page.manageable) Text(stringResource(R.string.uia_learning_control_notes_change_unavailable))
    if (page.rows.any { it.state == NoteState.ACTIVE && it.automatic == null }) {
        Text(stringResource(R.string.uia_learning_control_notes_automatic_unknown))
    }
    page.rows.forEachIndexed { index, note ->
        HorizontalDivider()
        LearningNote(note)
        if (note.changeable) LearningNoteActions(note, index, enabled, onChange) { kind, title ->
            window.openDraft(kind, index, shown, note.field, note, title)
        }
        if (note.shareable) LearningAction(R.string.uia_learning_control_share, enabled) { onShare(index) }
    }
    if (page.more) LearningAction(R.string.uia_learning_control_notes_more, enabled, onMore)
}

/** What can follow for one note. An expired one can only be taken away or replaced. */
@Composable
private fun LearningNoteActions(
    note: Note, index: Int, enabled: Boolean, onChange: (Command) -> Unit, onOpen: (LearningNoteKind, Int) -> Unit,
) {
    val waiting = note.state == NoteState.PROPOSED
    val accept = when {
        waiting -> R.string.uia_learning_control_note_accept
        note.automatic == true -> R.string.uia_learning_control_note_keep
        else -> R.string.uia_learning_control_note_release
    }
    if (!note.expired) LearningAction(accept, enabled) { onOpen(LearningNoteKind.ACCEPT, accept) }
    if (waiting) LearningAction(R.string.uia_learning_control_note_reject, enabled) {
        onChange(Command.RejectNote(index.toUInt()))
    } else LearningAction(R.string.uia_learning_control_note_remove, enabled) {
        onChange(Command.RemoveNote(index.toUInt()))
    }
    val replace = R.string.uia_learning_control_note_replace
    LearningAction(replace, enabled) { onOpen(LearningNoteKind.REPLACE, replace) }
}

/** The limits of every note field and whether notes are taken over there. */
@Composable
private fun LearningNoteFields(window: LearningWindow, enabled: Boolean, onChange: (Command) -> Unit) {
    val shown = window.fields?.takeIf { it.live() } ?: return
    val page = shown.reply.result as? Result.NoteFields ?: return
    if (!page.writable) Text(stringResource(R.string.uia_learning_control_read_only))
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_learning_control_fields_empty))
    page.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        LearningNoteFieldFacts(row)
        if (page.writable) LearningNoteFieldActions(row, index, enabled, onChange) { kind, title ->
            window.openDraft(kind, index, shown, row.field, null, title)
        }
    }
}

@Composable
private fun LearningNoteFieldFacts(row: NoteField) {
    val small = MaterialTheme.typography.bodySmall
    Text(learningNoteField(row.field), style = MaterialTheme.typography.titleMedium)
    val subject = stringResource(row.subject.learningLabel())
    Text(
        if (row.builtIn) subject else "$subject · ${stringResource(R.string.uia_learning_control_field_own)}",
        style = small,
    )
    Text(
        stringResource(R.string.uia_learning_control_field_used, row.used.toString(), row.maxEntries.toString()),
        style = small,
    )
    Text(stringResource(R.string.uia_learning_control_field_length, row.maxChars.toString()), style = small)
    val days = row.maxDays
    Text(
        if (days == null) stringResource(R.string.uia_learning_control_field_days_open)
        else stringResource(R.string.uia_learning_control_field_days, days.toString()),
        style = small,
    )
    Text(stringResource(
        R.string.uia_learning_control_sensitivity, stringResource(row.sensitivity.learningLabel()),
    ), style = small)
    Text(stringResource(
        if (row.proposals) R.string.uia_learning_control_field_proposals_yes
        else R.string.uia_learning_control_field_proposals_no,
    ))
    val mode = row.automatic
    if (mode == null) Text(stringResource(R.string.uia_learning_control_automatic_off))
    else {
        LearningNoteModeFacts(mode)
        Text(stringResource(learningNoteEffect(mode.forModel, mode.sensitivity, project = null).learningLabel()))
    }
}

@Composable
private fun LearningNoteFieldActions(
    row: NoteField, index: Int, enabled: Boolean, onChange: (Command) -> Unit, onOpen: (LearningNoteKind, Int) -> Unit,
) {
    val add = R.string.uia_learning_control_note_add
    LearningAction(add, enabled) { onOpen(LearningNoteKind.ADD, add) }
    val running = row.automatic != null
    if (row.automaticAllowed) {
        val automatic = if (running) R.string.uia_learning_control_automatic_change
        else R.string.uia_learning_control_automatic_start
        LearningAction(automatic, enabled) { onOpen(LearningNoteKind.AUTOMATIC, automatic) }
    } else if (!running) {
        Text(
            stringResource(R.string.uia_learning_control_automatic_not_allowed),
            style = MaterialTheme.typography.bodySmall,
        )
    }
    if (running) LearningAction(R.string.uia_learning_control_automatic_stop, enabled) {
        onChange(Command.StopAutomaticNotes(index.toUInt()))
    }
}

/** Notes left, end and classification of an automatic mode. */
@Composable
private fun LearningNoteModeFacts(mode: NoteMode) {
    Text(stringResource(
        R.string.uia_learning_control_automatic_on, mode.remaining.toString(), personalUiaTimestamp(mode.expiresAt),
    ))
    Text(stringResource(
        R.string.uia_learning_control_sensitivity, stringResource(mode.sensitivity.learningLabel()),
    ), style = MaterialTheme.typography.bodySmall)
}

/** The choices of one note change. Nothing is changed before its review. */
@Composable
private fun LearningNoteStep(draft: LearningNoteDraft, enabled: Boolean) {
    Text(learningNoteField(draft.field), style = MaterialTheme.typography.titleSmall)
    draft.note?.let { Text(it.text) }
    if (draft.written) {
        LearningLineInput(
            draft.text, R.string.uia_learning_control_note_text, draft.validText != null, draft.limit, enabled,
        ) { draft.text = it }
        LearningLineInput(
            draft.reason, R.string.uia_learning_control_note_why, draft.validReason != null, LearningReasonChars,
            enabled,
        ) { draft.reason = it }
    }
    if (draft.kind == LearningNoteKind.AUTOMATIC) {
        Text(stringResource(R.string.uia_learning_control_automatic_hint))
        LearningCountInput(
            draft.budget, R.string.uia_learning_control_automatic_budget, draft.validBudget != null, enabled,
        ) { draft.budget = it }
        LearningCountInput(
            draft.days, R.string.uia_learning_control_automatic_days, draft.validDays != null, enabled,
        ) { draft.days = it }
        if (draft.validBudget == null || draft.validDays == null) {
            Text(stringResource(R.string.uia_learning_control_automatic_limits))
        }
    }
    HorizontalDivider()
    val accepts = draft.kind == LearningNoteKind.ACCEPT
    Text(stringResource(R.string.uia_learning_control_choice_reader), style = MaterialTheme.typography.titleSmall)
    PersonaChoice(
        if (accepts) listOf(null, false, true) else listOf<Boolean?>(false, true), draft.forModel,
        { learningReaderLabel(it) },
    ) { draft.forModel = it }
    Text(stringResource(R.string.uia_learning_control_choice_sensitivity), style = MaterialTheme.typography.titleSmall)
    // The server never takes over sensitive notes on its own.
    val sensitive = Sensitivity.SENSITIVE.takeIf { draft.kind != LearningNoteKind.AUTOMATIC }
    PersonaChoice(
        listOf<Sensitivity?>(null) + listOfNotNull(Sensitivity.NORMAL, Sensitivity.UNSPECIFIED, sensitive),
        draft.sensitivity,
        {
            it?.learningLabel() ?: if (accepts) R.string.uia_learning_control_choice_keep
            else R.string.uia_learning_control_choice_field
        },
    ) { draft.sensitivity = it }
    if (draft.conflict) Text(stringResource(R.string.uia_learning_control_note_conflict_sensitive))
}

private fun learningReaderLabel(forModel: Boolean?): Int = when (forModel) {
    null -> R.string.uia_learning_control_choice_keep
    false -> R.string.uia_learning_control_choice_owner
    true -> R.string.uia_learning_control_choice_model
}

@Composable
private fun LearningLineInput(
    value: String, label: Int, valid: Boolean, max: Int, enabled: Boolean, onChange: (String) -> Unit,
) {
    OutlinedTextField(
        value = value, onValueChange = { onChange(it.replace('\n', ' ')) }, enabled = enabled, maxLines = 10,
        label = { Text(stringResource(label)) }, isError = !valid && value.isNotBlank(),
        modifier = Modifier.fillMaxWidth(), keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!valid) Text(
        stringResource(R.string.uia_learning_control_share_wording_rule, max.toString()),
        style = MaterialTheme.typography.bodySmall,
    )
}

@Composable
private fun LearningCountInput(
    value: String, label: Int, valid: Boolean, enabled: Boolean, onChange: (String) -> Unit,
) {
    OutlinedTextField(
        value = value, onValueChange = onChange, enabled = enabled, singleLine = true, isError = !valid,
        label = { Text(stringResource(label)) }, modifier = Modifier.fillMaxWidth(),
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
    )
}

/** The effect in the words of the server, with everything that it concerns. */
@Composable
private fun LearningNoteReviewed(review: Result.NoteReview) {
    val title = MaterialTheme.typography.titleSmall
    Text("${stringResource(review.action.learningLabel())} · ${learningNoteField(review.field)}", style = title)
    val stops = review.action == NoteAction.STOP_AUTOMATIC
    Text(stringResource(
        if (stops) R.string.uia_learning_control_effect_automatic_stop else review.effect.learningLabel(),
    ))
    review.mode?.let { LearningNoteModeFacts(it) }
    if (review.action == NoteAction.AUTOMATIC) Text(stringResource(R.string.uia_learning_control_automatic_hint))
    review.note?.let { note ->
        HorizontalDivider()
        Text(stringResource(
            if (review.effect == NoteEffect.REMOVED) R.string.uia_learning_control_note_removed
            else R.string.uia_learning_control_note_after,
        ), style = title)
        LearningNote(note)
    }
    review.replaces?.let { note ->
        HorizontalDivider()
        Text(stringResource(R.string.uia_learning_control_note_replaced), style = title)
        LearningNote(note)
    }
}

/** What a stored note does, decided in the order of the server. */
internal fun learningNoteEffect(forModel: Boolean, sensitivity: Sensitivity, project: String?): NoteEffect = when {
    !forModel -> NoteEffect.OWNER_ONLY
    sensitivity != Sensitivity.NORMAL -> NoteEffect.UNCLASSIFIED
    project != null -> NoteEffect.PROJECT
    else -> NoteEffect.WHEN_DISCLOSED
}

@Composable
private fun LearningNote(note: Note) {
    val small = MaterialTheme.typography.bodySmall
    val state = stringResource(note.state.learningLabel())
    Text("${learningNoteField(note.field)} · $state", style = MaterialTheme.typography.titleSmall)
    Text(note.text)
    if (note.automatic == true) Text(stringResource(R.string.uia_learning_control_note_automatic))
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
    Text(stringResource(when (val effect = learningNoteEffect(note.forModel, note.sensitivity, project)) {
        NoteEffect.OWNER_ONLY -> R.string.uia_learning_control_note_owner_only
        NoteEffect.WHEN_DISCLOSED -> R.string.uia_learning_control_note_model
        else -> effect.learningLabel()
    }), style = small)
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

/** The refusals that mean something else for a note than for a learned value. */
internal fun learningNoteRefusal(reason: Refusal): Int = when (reason) {
    Refusal.NOT_PERMITTED -> R.string.uia_learning_control_note_refused_rule
    Refusal.NOT_SUPPORTED -> R.string.uia_learning_control_note_refused_field
    Refusal.OUTSIDE_TIME -> R.string.uia_learning_control_note_refused_time
    else -> reason.learningLabel()
}

private fun NoteRefusal.learningLabel(): Int = when (this) {
    NoteRefusal.UNKNOWN_NOTE -> R.string.uia_learning_control_note_refused_unknown_note
    NoteRefusal.UNKNOWN_FIELD -> R.string.uia_learning_control_note_refused_unknown_field
    NoteRefusal.TEXT -> R.string.uia_learning_control_note_refused_text
    NoteRefusal.SCREENED -> R.string.uia_learning_control_note_refused_screened
    NoteRefusal.TERMS -> R.string.uia_learning_control_note_refused_terms
    NoteRefusal.NO_ROOM -> R.string.uia_learning_control_note_refused_no_room
    NoteRefusal.SOURCE_EXCLUDED -> R.string.uia_learning_control_note_refused_source
}

private fun NoteAction.learningLabel(): Int = when (this) {
    NoteAction.ACCEPT -> R.string.uia_learning_control_note_accept
    NoteAction.REJECT -> R.string.uia_learning_control_note_reject
    NoteAction.ADD -> R.string.uia_learning_control_note_add
    NoteAction.REMOVE -> R.string.uia_learning_control_note_remove
    NoteAction.AUTOMATIC -> R.string.uia_learning_control_automatic_start
    NoteAction.STOP_AUTOMATIC -> R.string.uia_learning_control_automatic_stop
}

private fun NoteEffect.learningLabel(): Int = when (this) {
    NoteEffect.REMOVED -> R.string.uia_learning_control_effect_removed
    NoteEffect.OWNER_ONLY -> R.string.uia_learning_control_effect_owner_only
    NoteEffect.UNCLASSIFIED -> R.string.uia_learning_control_effect_unclassified
    NoteEffect.PROJECT -> R.string.uia_learning_control_effect_project
    NoteEffect.WHEN_DISCLOSED -> R.string.uia_learning_control_effect_when_disclosed
}

private fun NoteSubject.learningLabel(): Int = when (this) {
    NoteSubject.ASSISTANT -> R.string.uia_learning_control_subject_assistant
    NoteSubject.USER -> R.string.uia_learning_control_subject_user
    NoteSubject.INTERACTION -> R.string.uia_learning_control_subject_interaction
}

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
