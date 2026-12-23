package dev.harw.mobile

import android.content.ContentResolver
import android.net.Uri
import android.os.SystemClock
import androidx.activity.compose.LocalActivityResultRegistryOwner
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContract
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilterChip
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
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.time.LocalDate
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.runInterruptible
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonaAge as Age
import uniffi.harw_mobile_ffi.MobilePersonaAnniversary as Anniversary
import uniffi.harw_mobile_ffi.MobilePersonaCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonaDifference as Difference
import uniffi.harw_mobile_ffi.MobilePersonaDocument as Document
import uniffi.harw_mobile_ffi.MobilePersonaEdit as Edit
import uniffi.harw_mobile_ffi.MobilePersonaField as Field
import uniffi.harw_mobile_ffi.MobilePersonaInitiative as Initiative
import uniffi.harw_mobile_ffi.MobilePersonaLeapDay as LeapDay
import uniffi.harw_mobile_ffi.MobilePersonaLearnedDifference as LearnedDifference
import uniffi.harw_mobile_ffi.MobilePersonaLearnedValue as LearnedValue
import uniffi.harw_mobile_ffi.MobilePersonaLearningMode as LearningMode
import uniffi.harw_mobile_ffi.MobilePersonaLearningRule as LearningRule
import uniffi.harw_mobile_ffi.MobilePersonaMonthDay
import uniffi.harw_mobile_ffi.MobilePersonaOrigin as Origin
import uniffi.harw_mobile_ffi.MobilePersonaPage
import uniffi.harw_mobile_ffi.MobilePersonaRefusal as Refusal
import uniffi.harw_mobile_ffi.MobilePersonaResult as Result
import uniffi.harw_mobile_ffi.MobilePersonaReview
import uniffi.harw_mobile_ffi.MobilePersonaRevision as Revision
import uniffi.harw_mobile_ffi.MobilePersonaRow as FieldRow
import uniffi.harw_mobile_ffi.MobilePersonaSource as Source
import uniffi.harw_mobile_ffi.MobilePersonaValue as Value
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaPersonaEditorSlot = PersonalUiaSlot(management = { PersonalUiaPersonaEditor(it) })

private const val PersonaFileLifetimeMs = 5 * 60 * 1000L
private const val PersonaFileBytes = 28 * 1024

/** The platform file dialog ends the visit. Only the chosen URI may survive
 * it, bound to the exact UIA. No text, bytes or unsaved change is kept here. */
private class PersonaFileTicket(
    private val selection: MobilePersonalUiaSelection,
    /** The document to import. Null means an export. */
    val document: Document?,
) : AutoCloseable {
    private var expires = SystemClock.elapsedRealtime() + PersonaFileLifetimeMs
    private var closed = false
    var uri by mutableStateOf<Uri?>(null)
        private set

    fun remaining() = (expires - SystemClock.elapsedRealtime()).coerceAtLeast(0)

    fun choose(chosen: Uri): Boolean {
        if (closed || remaining() == 0L) return false
        expires = SystemClock.elapsedRealtime() + PersonaFileLifetimeMs
        uri = chosen
        return true
    }

    /** Slot and access are both new after the dialog, so only the reference counts. */
    fun matches(entry: PersonalUiaEntry) = !closed && remaining() > 0L &&
        runCatching { selection.sameReference(entry.reference) }.getOrDefault(false)

    override fun close() {
        if (!closed) {
            closed = true
            uri = null
            selection.close()
        }
    }
}

/** At most one choice in the memory of this process. */
private object PersonaFiles {
    var ticket by mutableStateOf<PersonaFileTicket?>(null)
        private set

    fun begin(next: PersonaFileTicket) {
        ticket?.close()
        ticket = next
    }

    fun finish(export: Boolean, uri: Uri?, app: String) {
        val pending = ticket?.takeIf { (it.document == null) == export } ?: return
        if (uri?.scheme != "content" || !personalDocumentProviderAllowed(uri.authority, app) || !pending.choose(uri)) {
            clear(pending)
        }
    }

    fun clear(expected: PersonaFileTicket) {
        if (ticket === expected) ticket = null
        expected.close()
    }
}

/** A result that arrives while the visit is gone waits in the registry until
 * the same key is registered again. */
@Composable
private fun <I> rememberPersonaFile(
    key: String, contract: ActivityResultContract<I, Uri?>, receive: (Uri?) -> Unit,
): ActivityResultLauncher<I>? {
    val registry = checkNotNull(LocalActivityResultRegistryOwner.current).activityResultRegistry
    val callback by rememberUpdatedState(receive)
    var launcher by remember(key, registry) { mutableStateOf<ActivityResultLauncher<I>?>(null) }
    DisposableEffect(key, registry) {
        val registered = registry.register(key, contract) { uri -> callback(uri) }
        launcher = registered
        onDispose { registered.unregister() }
    }
    return launcher
}

/** One answer with the time before its request. It owns the review of the next step. */
private class PersonaPage(val reply: MobilePersonaPage, private val started: Long) {
    val view get() = reply.result as? Result.View
    /** The change possibly reached the server. Its retry never expires. */
    val sent get() = reply.status == Status.UNCONFIRMED

    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
    fun close() { reply.review?.close() }
}

private class PersonaNotice(val text: Int, val field: Field? = null)

private enum class PersonaAgeMode(val label: Int) {
    NONE(R.string.uia_persona_editor_age_none),
    FIXED(R.string.uia_persona_editor_age_fixed),
    BIRTH(R.string.uia_persona_editor_age_birth),
    ANCHOR(R.string.uia_persona_editor_age_anchor),
}

/** The input for one general row. The checks only guide, the server decides. */
private class PersonaForm(row: FieldRow, val revision: ULong, draft: Edit?) {
    val field = row.field
    val owned = row.origin == Origin.OWNER
    val drafted = draft != null
    private val start = draft?.value ?: row.value
    var text by mutableStateOf(when (start) {
        is Value.Text -> start.text
        is Value.Labels -> start.labels.joinToString("\n")
        else -> ""
    })
    var initiative by mutableStateOf((start as? Value.Initiative)?.initiative)
    var anniversary by mutableStateOf((start as? Value.Anniversary)?.anniversary)

    private val age = (start as? Value.Age)?.age
    private val born = age as? Age.BirthDate
    private val anchored = age as? Age.Anchored
    var mode by mutableStateOf(when (age) {
        null -> null
        Age.Unspecified -> PersonaAgeMode.NONE
        is Age.Fixed -> PersonaAgeMode.FIXED
        is Age.BirthDate -> PersonaAgeMode.BIRTH
        is Age.Anchored -> PersonaAgeMode.ANCHOR
    })
    var years by mutableStateOf(((age as? Age.Fixed)?.years ?: anchored?.years)?.toString().orEmpty())
    var birthDate by mutableStateOf(born?.birthDate.orEmpty())
    var asOf by mutableStateOf(anchored?.asOf.orEmpty())
    var birthday by mutableStateOf(anchored?.birthday?.let(::personaMonthDayText).orEmpty())
    var zone by mutableStateOf(born?.timeZone ?: anchored?.timeZone ?: ZoneId.systemDefault().id)
    var leapDay by mutableStateOf(born?.leapDay ?: anchored?.leapDay ?: LeapDay.FEBRUARY)

    /** The day of other years matters only for a 29 February. */
    val leaps get() = when (mode) {
        PersonaAgeMode.BIRTH -> personaLeaps(birthDate, "")
        PersonaAgeMode.ANCHOR -> personaLeaps(asOf, birthday)
        else -> false
    }

    /** Null while the input is incomplete. */
    fun value(): Value? = when (field) {
        Field.PRONOUNS, Field.TRAITS, Field.INTERESTS -> Value.Labels(personaEntries(text))
        Field.AGE -> age()?.let { Value.Age(it) }
        Field.INITIATIVE -> initiative?.let { Value.Initiative(it) }
        Field.ANNIVERSARY -> anniversary?.let { Value.Anniversary(it) }
        else -> personaLine(text).takeIf { it.isNotEmpty() }?.let { Value.Text(it) }
    }

    private fun age(): Age? {
        val years = years.trim().toUShortOrNull()
        val zone = zone.trim()
        return when (mode) {
            null -> null
            PersonaAgeMode.NONE -> Age.Unspecified
            PersonaAgeMode.FIXED -> years?.let { Age.Fixed(it) }
            PersonaAgeMode.BIRTH -> birthDate.trim().takeIf { personaDateValid(it) && zone.isNotEmpty() }
                ?.let { Age.BirthDate(it, zone, leapDay) }
            PersonaAgeMode.ANCHOR -> {
                val day = personaMonthDay(birthday)
                val date = asOf.trim()
                if (years == null || !personaDateValid(date) || zone.isEmpty() ||
                    (day == null && birthday.isNotBlank())) null
                else Age.Anchored(years, date, day, zone, leapDay)
            }
        }
    }
}

private enum class PersonaRuleChoice(val label: Int) {
    FOLLOW(R.string.uia_persona_editor_learning_follow),
    OFF(R.string.uia_persona_editor_learning_off),
    PROPOSALS(R.string.uia_persona_editor_learning_proposals),
    AUTOMATIC(R.string.uia_persona_editor_learning_automatic),
}

/** The choice on the learning page. It starts from the current one. */
private class PersonaRule(learning: Result.Learning) {
    val selectable = learning.selectable
    /** A definition that forbids learning leaves nothing else to choose. */
    val choices = listOfNotNull(
        PersonaRuleChoice.FOLLOW, PersonaRuleChoice.OFF, PersonaRuleChoice.PROPOSALS.takeIf { learning.enabled },
        PersonaRuleChoice.AUTOMATIC.takeIf { learning.enabled && learning.selectable.isNotEmpty() },
    )
    var choice by mutableStateOf(when (learning.chosen?.mode) {
        null -> PersonaRuleChoice.FOLLOW
        LearningMode.OFF -> PersonaRuleChoice.OFF
        LearningMode.PROPOSALS -> PersonaRuleChoice.PROPOSALS
        LearningMode.AUTOMATIC -> PersonaRuleChoice.AUTOMATIC
    })
    var fields by mutableStateOf(
        learning.chosen?.automaticFields.orEmpty().filter { it in learning.selectable }.toSet(),
    )

    /** Null while the choice is incomplete or not offered here. */
    fun command(): Command? = if (choice !in choices) null else when (choice) {
        PersonaRuleChoice.FOLLOW -> Command.ChooseLearning(null)
        PersonaRuleChoice.OFF -> Command.ChooseLearning(LearningRule(LearningMode.OFF, emptyList()))
        PersonaRuleChoice.PROPOSALS -> Command.ChooseLearning(LearningRule(LearningMode.PROPOSALS, emptyList()))
        PersonaRuleChoice.AUTOMATIC -> selectable.filter { it in fields }.takeIf { it.isNotEmpty() }
            ?.let { Command.ChooseLearning(LearningRule(LearningMode.AUTOMATIC, it)) }
    }
}

/** One entry per line. An empty list is a value of its own: none on purpose. */
internal fun personaEntries(text: String): List<String> =
    text.lines().map { it.trim() }.filter { it.isNotEmpty() }.distinct()

/** The server stores a text without line breaks. */
internal fun personaLine(text: String): String = text.trim().replace(Regex("\\s*[\\r\\n]+\\s*"), " ")

internal fun personaDateValid(text: String): Boolean =
    text.length == 10 && runCatching { LocalDate.parse(text) }.isSuccess

/** Null for a day that no year has, also while the input is empty. */
internal fun personaMonthDay(text: String): MobilePersonaMonthDay? =
    runCatching { java.time.MonthDay.parse("--${text.trim()}") }.getOrNull()
        ?.let { MobilePersonaMonthDay(it.monthValue.toUByte(), it.dayOfMonth.toUByte()) }

private fun personaMonthDayText(day: MobilePersonaMonthDay) =
    "${day.month.toString().padStart(2, '0')}-${day.day.toString().padStart(2, '0')}"

/** Without a birthday the date itself is the birthday. */
internal fun personaLeaps(date: String, birthday: String): Boolean =
    if (birthday.isBlank()) date.trim().endsWith("-02-29") else birthday.trim() == "02-29"

/** What the one dialog shows. A later layer lies above the earlier ones. */
private enum class PersonaPlace { OVERVIEW, HISTORY, LEARNING, FORM, APPLIED, ATTEMPT, REVIEW, SOURCES, ASK }

private class PersonaWindow {
    var view by mutableStateOf<PersonaPage?>(null)
    /** The pages read so far. The last one is shown, and going back removes it. */
    var history by mutableStateOf<List<PersonaPage>>(emptyList())
    var learning by mutableStateOf<PersonaPage?>(null)
    /** The choice on exactly this learning page. */
    var rule by mutableStateOf<PersonaRule?>(null)
    var form by mutableStateOf<PersonaForm?>(null)
    var applied by mutableStateOf<PersonaPage?>(null)
    var undoable by mutableStateOf(false)
    /** A confirmed change without an answer. */
    var attempt by mutableStateOf<PersonaPage?>(null)
    var review by mutableStateOf<PersonaPage?>(null)
    var choosing by mutableStateOf(false)
    var asking by mutableStateOf(false)

    var drafts by mutableStateOf<Map<Field, Edit>>(emptyMap())
    /** The revision that the drafts started from. */
    var base: ULong? = null
    /** The version read of a server without the editor. */
    var legacy by mutableStateOf<PersonalUiaPersonaCheck?>(null)
    var running by mutableStateOf<Job?>(null)
    /** Set while a write must not be left alone: what to say if it is interrupted. */
    var interrupted by mutableStateOf<Int?>(null)
    var notice by mutableStateOf<PersonaNotice?>(null)
    /** The confirmed change makes a new name visible. */
    var sharing = false
    /** The visit still carries the earlier name. */
    var renamed = false

    val place get() = when {
        asking -> PersonaPlace.ASK
        choosing -> PersonaPlace.SOURCES
        review != null -> PersonaPlace.REVIEW
        attempt != null -> PersonaPlace.ATTEMPT
        applied != null -> PersonaPlace.APPLIED
        form != null -> PersonaPlace.FORM
        learning != null -> PersonaPlace.LEARNING
        history.isNotEmpty() -> PersonaPlace.HISTORY
        else -> PersonaPlace.OVERVIEW
    }

    fun say(text: Int) { notice = PersonaNotice(text) }

    fun dropView() {
        view?.close()
        view = null
    }

    fun dropHistory() {
        history.forEach { it.close() }
        history = emptyList()
    }

    fun dropLearning() {
        learning?.close()
        learning = null
        rule = null
    }

    fun dropApplied() {
        applied?.close()
        applied = null
        undoable = false
    }

    fun dropAttempt() {
        attempt?.close()
        attempt = null
    }

    fun dropReview() {
        review?.close()
        review = null
    }

    /** Back to the overview. An unsaved change stays. */
    fun restart() {
        dropReview()
        dropAttempt()
        dropApplied()
        dropLearning()
        dropHistory()
        form = null
    }

    /** The outcome of a change is open and cannot be looked up here. */
    fun unknown() {
        dropView()
        dropLearning()
        dropHistory()
        say(R.string.uia_persona_editor_uncertain_reload)
    }

    fun keep(form: PersonaForm, edit: Edit?) {
        if (drafts.isEmpty()) base = form.revision
        drafts = if (edit == null) drafts - form.field else drafts + (form.field to edit)
        this.form = null
    }

    /** Drops every value whose time has ended, but no unsaved change and no
     * open form. Returns the wait until the next look. */
    fun expire(): Long {
        val shown = place
        if (view?.live() == false) {
            dropView()
            if (running == null && (shown == PersonaPlace.OVERVIEW || shown == PersonaPlace.FORM)) {
                say(R.string.uia_persona_editor_expired)
            }
        }
        if (history.lastOrNull()?.live() == false) {
            dropHistory()
            if (running == null && shown == PersonaPlace.HISTORY) say(R.string.uia_persona_editor_expired)
        }
        if (learning?.live() == false) {
            dropLearning()
            if (running == null && shown == PersonaPlace.LEARNING) say(R.string.uia_persona_editor_expired)
        }
        if (undoable && applied?.live() != true) undoable = false
        if (review?.live() == false) {
            dropReview()
            say(R.string.uia_persona_editor_review_expired)
        }
        if (attempt?.let { !it.sent && !it.live() } == true) {
            dropAttempt()
            say(R.string.uia_persona_editor_review_expired)
        }
        return listOfNotNull(
            view, history.lastOrNull(), learning, review, attempt?.takeUnless { it.sent },
            applied?.takeIf { undoable },
        ).minOfOrNull { it.remaining() }?.coerceIn(1L, 1_000L) ?: 1_000L
    }

    fun clear() {
        running?.cancel()
        running = null
        legacy?.clear()
        dropView()
        restart()
        drafts = emptyMap()
    }
}

/** All steps of one visit. Nothing is saved, repeated or refreshed on its own. */
private class PersonaEditor(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val jobs: CoroutineScope,
    private val latest: State<PersonalUiaSlotProps>,
    private val resolver: ContentResolver,
) {
    var window by mutableStateOf<PersonaWindow?>(null)
        private set
    private val props get() = latest.value

    fun ready(window: PersonaWindow) =
        this.window === window && window.running == null && props.current() && props.idle()

    fun open(): PersonaWindow? {
        if (window != null || !props.current() || !props.idle()) return null
        props.onProtect()
        return PersonaWindow().also { window = it }
    }

    fun close() {
        val closed = window ?: return
        window = null
        closed.clear()
    }

    /** Closed by the owner. A new name appears only on the next visit. */
    private fun finish(window: PersonaWindow) {
        close()
        if (window.renamed) props.onRetire(R.string.uia_persona_editor_renamed)
    }

    fun pause() {
        val window = window ?: return
        val notice = window.interrupted
            ?: if (window.attempt?.sent == true) R.string.uia_management_unconfirmed else null
        close()
        if (notice != null) props.onRetire(notice)
    }

    /** Always exactly one step back. A running change cannot be left. */
    fun back(window: PersonaWindow) {
        if (this.window !== window || window.interrupted != null) return
        val running = window.running
        if (running != null) {
            window.running = null
            running.cancel()
            if (window.place == PersonaPlace.OVERVIEW && window.view == null && window.drafts.isEmpty()) finish(window)
            return
        }
        window.notice = null
        when (window.place) {
            PersonaPlace.ASK -> window.asking = false
            PersonaPlace.SOURCES -> window.choosing = false
            PersonaPlace.REVIEW -> window.dropReview()
            PersonaPlace.ATTEMPT -> {
                val sent = window.attempt?.sent == true
                window.dropAttempt()
                if (sent) window.unknown()
            }
            PersonaPlace.APPLIED -> {
                window.dropApplied()
                load(window)
            }
            PersonaPlace.FORM -> window.form = null
            PersonaPlace.LEARNING -> window.dropLearning()
            PersonaPlace.HISTORY -> {
                window.history.lastOrNull()?.close()
                window.history = window.history.dropLast(1)
            }
            PersonaPlace.OVERVIEW -> if (window.drafts.isEmpty()) finish(window) else window.asking = true
        }
    }

    fun discardAndClose(window: PersonaWindow) {
        if (!ready(window)) return
        window.drafts = emptyMap()
        finish(window)
    }

    private fun start(window: PersonaWindow, interrupted: Int? = null, work: suspend () -> Unit) {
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
                if (this@PersonaEditor.window === window) {
                    if (window.interrupted == R.string.uia_management_unconfirmed) window.unknown()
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
    private suspend fun ask(window: PersonaWindow, command: Command, review: MobilePersonaReview?): PersonaPage? {
        if (!props.current() || !props.idle()) return null
        val started = SystemClock.elapsedRealtime()
        val reply = access.personaEditor(entry, command, review) ?: return null
        if (this.window !== window || !props.current() || !currentCoroutineContext().isActive) {
            reply.review?.close()
            throw CancellationException("Closed")
        }
        return PersonaPage(reply, started)
    }

    /** True if the current values were read and the drafts still start from them. */
    private suspend fun read(window: PersonaWindow): Boolean {
        window.dropView()
        val page = ask(window, Command.Load, null)
        if (page == null) {
            window.say(R.string.uia_management_unavailable)
            return false
        }
        var kept = false
        try {
            when (val status = page.reply.status) {
                Status.READY -> {
                    val view = page.view
                    if (view == null) {
                        window.say(R.string.uia_management_unavailable)
                    } else if (!page.live()) {
                        window.say(R.string.uia_persona_editor_expired)
                    } else {
                        window.view = page
                        kept = true
                        return follows(window, view)
                    }
                }
                Status.REVOKED, Status.REFRESH_REQUIRED -> {
                    close()
                    props.onRetire(managementNotice(status, null))
                }
                Status.UNSUPPORTED -> {
                    val check = PersonalUiaPersonaCheck()
                    window.legacy = check
                    check.read({ props.current() && this.window === window }) { access.personaRevision(entry) }
                }
                else -> missing(window, status)
            }
        } finally {
            if (!kept) page.close()
        }
        return false
    }

    /** After a change by someone else the owner first compares the drafts. */
    private fun follows(window: PersonaWindow, view: Result.View): Boolean {
        if (window.drafts.isEmpty() || window.base == view.revision) return true
        window.base = view.revision
        window.say(R.string.uia_persona_editor_conflict)
        return false
    }

    private fun missing(window: PersonaWindow, status: Status) = window.say(when (status) {
        Status.REFRESH_REQUIRED -> {
            window.dropView()
            window.dropLearning()
            window.dropHistory()
            R.string.uia_persona_editor_expired
        }
        Status.DENIED -> R.string.uia_persona_editor_denied
        Status.UNSUPPORTED -> R.string.uia_persona_editor_unsupported
        else -> managementNotice(status, null)
    })

    /** Every answer without a page to show. None of them stored anything. */
    private suspend fun answered(window: PersonaWindow, result: Result?) {
        when (result) {
            Result.Unchanged -> window.say(R.string.uia_persona_editor_unchanged)
            is Result.Refused -> window.notice = PersonaNotice(result.reason.personaLabel(), result.field)
            Result.Changed -> {
                window.restart()
                read(window)
                if (window.view != null) window.say(R.string.uia_persona_editor_conflict)
            }
            // The new view shows the command that allows changes.
            Result.Protected -> {
                window.restart()
                read(window)
            }
            else -> window.say(R.string.uia_management_unavailable)
        }
    }

    private suspend fun preview(window: PersonaWindow, command: Command, from: PersonaPage) {
        val page = ask(window, command, from.reply.review)
        if (page == null) {
            window.say(R.string.uia_management_unavailable)
            return
        }
        var kept = false
        try {
            val result = page.reply.result
            when {
                page.reply.status != Status.READY -> missing(window, page.reply.status)
                result !is Result.Review && result !is Result.LearningReview -> answered(window, result)
                !page.live() -> window.say(R.string.uia_persona_editor_review_expired)
                else -> {
                    window.notice = null
                    window.review = page
                    kept = true
                }
            }
        } finally {
            if (!kept) page.close()
        }
    }

    fun load(window: PersonaWindow) = start(window) { read(window) }

    fun previewDrafts(window: PersonaWindow) = start(window) {
        if (window.view?.live() != true && !read(window)) return@start
        val page = window.view ?: return@start
        val edits = window.drafts.values.toList()
        if (edits.isNotEmpty() && page.view?.let { follows(window, it) } == true) {
            preview(window, Command.Preview(edits), page)
        }
    }

    fun restore(window: PersonaWindow, index: Int) = start(window) {
        window.history.lastOrNull()?.let { preview(window, Command.Restore(index.toUInt()), it) }
    }

    fun undo(window: PersonaWindow) = start(window) {
        window.applied?.let { preview(window, Command.Undo, it) }
    }

    fun history(window: PersonaWindow, older: Boolean) = start(window) {
        val from = (if (older) window.history.lastOrNull() else window.view) ?: return@start
        val page = ask(window, if (older) Command.Older else Command.History, from.reply.review)
        if (page == null) {
            window.say(R.string.uia_management_unavailable)
            return@start
        }
        var kept = false
        try {
            when {
                page.reply.status != Status.READY -> missing(window, page.reply.status)
                page.reply.result !is Result.History -> answered(window, page.reply.result)
                !page.live() -> missing(window, Status.REFRESH_REQUIRED)
                else -> {
                    window.history += page
                    kept = true
                }
            }
        } finally {
            if (!kept) page.close()
        }
    }

    /** Reads the learning rule. A server that cannot answer says nothing about
     * it, least of all that learning is off. A saved rule would drop the drafts. */
    fun learning(window: PersonaWindow) = start(window) {
        val from = window.view?.takeIf { window.drafts.isEmpty() } ?: return@start
        val page = ask(window, Command.Learning, from.reply.review)
        if (page == null) {
            window.say(R.string.uia_persona_editor_learning_unavailable)
            return@start
        }
        var kept = false
        try {
            val status = page.reply.status
            val result = page.reply.result
            when {
                status == Status.DENIED || status == Status.REFRESH_REQUIRED -> missing(window, status)
                status != Status.READY || result !is Result.Learning ->
                    window.say(R.string.uia_persona_editor_learning_unavailable)
                !page.live() -> missing(window, Status.REFRESH_REQUIRED)
                else -> {
                    window.dropLearning()
                    window.rule = PersonaRule(result)
                    window.learning = page
                    kept = true
                }
            }
        } finally {
            if (!kept) page.close()
        }
    }

    fun previewRule(window: PersonaWindow) = start(window) {
        val command = window.rule?.command() ?: return@start
        window.learning?.let { preview(window, command, it) }
    }

    /** Sends the reviewed change once. [again] repeats the identical request,
     * which the server never stores twice. */
    fun send(window: PersonaWindow, again: Boolean) {
        if (!ready(window) || !props.canChange()) return
        val page = (if (again) window.attempt else window.review) ?: return
        if (!page.live() && !page.sent) return
        val command = if (again) Command.Retry else {
            window.sharing = when (val review = page.reply.result) {
                is Result.Review -> review.nameBecomesVisible
                is Result.LearningReview -> false
                else -> return
            }
            Command.Confirm(window.sharing)
        }
        start(window, R.string.uia_management_unconfirmed) {
            // The page is used up now and closed after the call has returned.
            if (again) window.attempt = null else window.review = null
            var next: PersonaPage? = null
            try {
                val started = SystemClock.elapsedRealtime()
                next = access.personaEditor(entry, command, page.reply.review)?.let { PersonaPage(it, started) }
                currentCoroutineContext().ensureActive()
                if (this.window === window && settle(window, next)) next = null
            } finally {
                page.close()
                next?.close()
            }
        }
    }

    /** True if the window keeps the page. */
    private suspend fun settle(window: PersonaWindow, page: PersonaPage?): Boolean {
        // The answer is here. What follows is only a read.
        window.interrupted = null
        if (page == null) {
            window.unknown()
            return false
        }
        val result = page.reply.result
        when (val status = page.reply.status) {
            Status.READY -> when (result) {
                is Result.Applied -> {
                    window.restart()
                    window.dropView()
                    window.drafts = emptyMap()
                    window.renamed = window.renamed || window.sharing
                    window.applied = page
                    window.undoable = page.reply.review != null && page.live()
                    return true
                }
                Result.Unchanged, is Result.Refused, Result.Changed, Result.Protected -> answered(window, result)
                else -> window.unknown()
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
            Status.REFRESH_REQUIRED -> window.say(R.string.uia_persona_editor_review_expired)
            Status.DENIED, Status.UNSUPPORTED -> missing(window, status)
            Status.REVOKED, Status.BUSY, Status.APPLIED -> window.unknown()
        }
        return false
    }

    /** Continues with a chosen file after the owner opened the same UIA again. */
    fun resume(ticket: PersonaFileTicket) {
        val uri = ticket.uri ?: return
        if (!ticket.matches(entry)) return
        val window = open() ?: return
        start(window) {
            try {
                val document = ticket.document
                if (document == null) exportFile(window, uri) else importFile(window, uri, document)
            } finally {
                PersonaFiles.clear(ticket)
            }
        }
    }

    private suspend fun exportFile(window: PersonaWindow, uri: Uri) {
        if (!read(window)) return
        val page = ask(window, Command.Export, window.view?.reply?.review)
        if (page == null) {
            window.say(R.string.uia_management_unavailable)
            return
        }
        page.close()
        if (page.reply.status != Status.READY) return missing(window, page.reply.status)
        val document = (page.reply.result as? Result.Exported)?.document
            ?: return answered(window, page.reply.result)
        window.interrupted = R.string.uia_persona_editor_export_failed
        val written = try {
            writeWorkReference(document, {
                withContext(Dispatchers.Main.immediate) { this@PersonaEditor.window === window && props.current() }
            }) { resolver.openOutputStream(uri, "wt") }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            false
        } finally {
            document.fill(0)
        }
        window.say(if (written) R.string.uia_persona_editor_exported else R.string.uia_persona_editor_export_failed)
    }

    private suspend fun importFile(window: PersonaWindow, uri: Uri, document: Document) {
        val bytes = try {
            withContext(Dispatchers.IO) {
                runInterruptible {
                    requireNotNull(resolver.openInputStream(uri)).use { readPersonalDocument(it, PersonaFileBytes) }
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        try {
            if (!read(window)) return
            val page = window.view ?: return
            when {
                bytes == null -> window.say(R.string.uia_persona_editor_file_failed)
                page.view?.releaseCommand == null -> preview(window, Command.Import(document, bytes), page)
            }
        } finally {
            bytes?.fill(0)
        }
    }
}

/** Every change is previewed first and then confirmed once. The right to edit
 * is given only on the server, so the app just shows its command. */
@Composable
private fun PersonalUiaPersonaEditor(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest = rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val context = LocalContext.current
    val app = context.packageName
    val editor = remember(access, entry.slot, entry.reference) {
        PersonaEditor(access, entry, jobs, latest, context.contentResolver)
    }
    DisposableEffect(editor, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) editor.pause()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            editor.close()
        }
    }
    val creator = rememberPersonaFile(
        "uia-persona-export", remember { ActivityResultContracts.CreateDocument("application/octet-stream") },
    ) { PersonaFiles.finish(export = true, it, app) }
    val opener = rememberPersonaFile(
        "uia-persona-import", remember { ActivityResultContracts.OpenDocument() },
    ) { PersonaFiles.finish(export = false, it, app) }

    fun choose(window: PersonaWindow, document: Document?) {
        if (!editor.ready(window) || window.drafts.isNotEmpty()) return
        val ticket = PersonaFileTicket(access.reference() ?: return, document)
        PersonaFiles.begin(ticket)
        try {
            if (document == null) checkNotNull(creator).launch("persona.toml")
            else checkNotNull(opener).launch(arrayOf("*/*"))
        } catch (_: Exception) {
            PersonaFiles.clear(ticket)
            window.choosing = false
            window.say(R.string.uia_persona_editor_file_failed)
        }
    }

    val ticket = PersonaFiles.ticket
    val chosen = ticket?.uri
    LaunchedEffect(ticket, chosen) {
        if (ticket != null && chosen != null) {
            delay(ticket.remaining())
            PersonaFiles.clear(ticket)
        }
    }
    val waiting = remember(ticket, chosen, entry.reference) { chosen != null && ticket?.matches(entry) == true }
    OutlinedButton(enabled = props.idle() && editor.window == null, onClick = {
        editor.open()?.let { editor.load(it) }
    }) { Text(stringResource(R.string.uia_persona_editor_title)) }
    if (ticket != null && waiting && editor.window == null) {
        Text(stringResource(R.string.uia_persona_editor_file_waiting), style = MaterialTheme.typography.bodyMedium)
        TextButton(enabled = props.idle(), onClick = { editor.resume(ticket) }) {
            Text(stringResource(R.string.uia_persona_editor_file_continue))
        }
        TextButton(onClick = { PersonaFiles.clear(ticket) }) {
            Text(stringResource(R.string.uia_persona_editor_file_discard))
        }
    }
    val window = editor.window ?: return
    if (!props.current()) return
    PersonaDialog(props, editor, window) { choose(window, it) }
}

@Composable
private fun PersonaDialog(
    props: PersonalUiaSlotProps, editor: PersonaEditor, window: PersonaWindow, onChoose: (Document?) -> Unit,
) {
    LaunchedEffect(window) {
        while (true) delay(window.expire())
    }
    val place = window.place
    val running = window.running != null
    val enabled = !running && props.idle()
    val form = window.form
    val scroll = remember(window, place) { ScrollState(0) }
    AlertDialog(
        onDismissRequest = { editor.back(window) },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = {
            Text(stringResource(when (place) {
                PersonaPlace.REVIEW -> R.string.uia_persona_editor_review_title
                PersonaPlace.HISTORY -> R.string.uia_persona_editor_history
                PersonaPlace.LEARNING -> R.string.uia_persona_editor_learning
                PersonaPlace.FORM -> form?.field?.personaLabel() ?: R.string.uia_persona_editor_title
                else -> R.string.uia_persona_editor_title
            }))
        },
        text = {
            Column(Modifier.verticalScroll(scroll), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (running) {
                    val saving = window.interrupted == R.string.uia_management_unconfirmed
                    Text(stringResource(if (saving) R.string.uia_persona_editor_saving else R.string.uia_management_check))
                    return@Column
                }
                window.notice?.let { PersonaNoticeText(it) }
                when (place) {
                    PersonaPlace.ASK -> Text(stringResource(R.string.uia_persona_editor_discard_ask))
                    PersonaPlace.SOURCES -> PersonaSources(enabled, onChoose)
                    PersonaPlace.REVIEW -> {
                        when (val review = window.review?.reply?.result) {
                            is Result.Review -> PersonaReviewed(review)
                            is Result.LearningReview -> PersonaRuleReviewed(review)
                            else -> Unit
                        }
                        if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    }
                    PersonaPlace.ATTEMPT -> {
                        val sent = window.attempt?.sent == true
                        Text(stringResource(
                            if (sent) R.string.uia_persona_editor_uncertain else R.string.uia_persona_editor_not_sent,
                        ))
                        if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    }
                    PersonaPlace.APPLIED -> {
                        (window.applied?.reply?.result as? Result.Applied)?.let { PersonaSaved(it) }
                        if (window.undoable) OutlinedButton(enabled = enabled, onClick = { editor.undo(window) }) {
                            Text(stringResource(R.string.uia_persona_editor_undo))
                        }
                    }
                    PersonaPlace.FORM -> if (form != null) PersonaFields(form, onReset = {
                        // Without an own value there is only the draft to take back.
                        window.keep(form, if (form.owned) Edit(form.field, null) else null)
                    })
                    PersonaPlace.LEARNING -> {
                        val learning = window.learning?.takeIf { it.live() }?.reply?.result as? Result.Learning
                        val rule = window.rule
                        if (learning != null && rule != null) PersonaRuleStep(learning, rule, enabled)
                    }
                    PersonaPlace.HISTORY -> PersonaVersions(
                        window, enabled,
                        onRestore = { editor.restore(window, it) }, onOlder = { editor.history(window, older = true) },
                    )
                    PersonaPlace.OVERVIEW -> PersonaOverview(editor, window, enabled, onExport = { onChoose(null) })
                }
            }
        },
        confirmButton = {
            when (place) {
                PersonaPlace.ASK -> TextButton(enabled = enabled, onClick = { editor.discardAndClose(window) }) {
                    Text(stringResource(R.string.uia_persona_editor_discard))
                }
                PersonaPlace.REVIEW -> TextButton(
                    enabled = enabled && props.canChange(), onClick = { editor.send(window, again = false) },
                ) { Text(stringResource(R.string.uia_persona_editor_save)) }
                PersonaPlace.ATTEMPT -> TextButton(
                    enabled = enabled && props.canChange(), onClick = { editor.send(window, again = true) },
                ) { Text(stringResource(R.string.uia_persona_editor_retry)) }
                PersonaPlace.FORM -> if (form != null) {
                    val value = form.value()
                    TextButton(enabled = enabled && value != null, onClick = {
                        if (value != null) window.keep(form, Edit(form.field, value))
                    }) { Text(stringResource(R.string.uia_persona_editor_keep)) }
                }
                PersonaPlace.LEARNING -> {
                    val learning = window.learning?.reply?.result as? Result.Learning
                    if (learning?.writable == true) TextButton(
                        enabled = enabled && window.rule?.command() != null, onClick = { editor.previewRule(window) },
                    ) { Text(stringResource(R.string.uia_persona_editor_learning_preview)) }
                }
                PersonaPlace.OVERVIEW -> {
                    if (window.drafts.isNotEmpty() && window.view?.view?.releaseCommand == null && window.legacy == null) {
                        TextButton(enabled = enabled, onClick = { editor.previewDrafts(window) }) {
                            Text(stringResource(R.string.uia_persona_editor_preview))
                        }
                    }
                }
                PersonaPlace.SOURCES, PersonaPlace.APPLIED, PersonaPlace.HISTORY -> Unit
            }
        },
        dismissButton = {
            TextButton(enabled = window.interrupted == null, onClick = { editor.back(window) }) {
                Text(stringResource(when (place) {
                    PersonaPlace.ASK -> R.string.directory_cancel
                    PersonaPlace.OVERVIEW -> R.string.review_close
                    else -> R.string.uia_persona_editor_back
                }))
            }
        },
    )
}

@Composable
private fun PersonaNoticeText(notice: PersonaNotice) {
    val text = stringResource(notice.text)
    val field = notice.field
    Text(
        if (field == null) text
        else stringResource(R.string.uia_persona_editor_refused_field, stringResource(field.personaLabel()), text),
    )
}

@Composable
private fun PersonaOverview(editor: PersonaEditor, window: PersonaWindow, enabled: Boolean, onExport: () -> Unit) {
    val legacy = window.legacy
    if (legacy != null) {
        Text(stringResource(R.string.uia_persona_editor_unsupported))
        PersonalUiaPersonaResult(legacy)
        return
    }
    val view = window.view?.takeIf { it.live() }?.view
    val drafts = window.drafts
    val writable = view != null && view.releaseCommand == null
    if (view == null) {
        if (window.notice == null) Text(stringResource(R.string.uia_persona_editor_expired))
        drafts.values.forEach { edit ->
            Text(stringResource(edit.field.personaLabel()), style = MaterialTheme.typography.titleSmall)
            PersonaDraft(edit)
        }
    } else {
        PersonaFacts(view)
        view.fields.forEach { row ->
            HorizontalDivider()
            // The draft belongs to the general value, never to a language.
            val draft = if (row.language == null) drafts[row.field] else null
            val editable = enabled && writable && row.language == null
            PersonaValue(row, draft, editable) {
                window.notice = null
                window.form = PersonaForm(row, view.revision, draft)
            }
        }
    }
    HorizontalDivider()
    if (drafts.isNotEmpty()) {
        OutlinedButton(enabled = enabled, onClick = {
            window.notice = null
            window.drafts = emptyMap()
        }) { Text(stringResource(R.string.uia_persona_editor_discard)) }
    }
    if (view != null) {
        // Reading the history leaves the drafts alone. The file dialog would end the visit and lose them.
        OutlinedButton(enabled = enabled, onClick = { editor.history(window, older = false) }) {
            Text(stringResource(R.string.uia_persona_editor_history))
        }
        val free = enabled && drafts.isEmpty()
        if (drafts.isNotEmpty()) PersonaDraftsFirst()
        OutlinedButton(enabled = free, onClick = { editor.learning(window) }) {
            Text(stringResource(R.string.uia_persona_editor_learning))
        }
        OutlinedButton(enabled = free, onClick = onExport) {
            Text(stringResource(R.string.uia_persona_editor_export))
        }
        Text(stringResource(R.string.uia_persona_editor_export_hint), style = MaterialTheme.typography.bodySmall)
        if (writable) OutlinedButton(enabled = free, onClick = {
            window.notice = null
            window.choosing = true
        }) { Text(stringResource(R.string.uia_persona_editor_import)) }
    }
    OutlinedButton(enabled = enabled, onClick = { editor.load(window) }) {
        Text(stringResource(R.string.uia_persona_editor_reload))
    }
}

@Composable
private fun PersonaDraftsFirst() {
    Text(stringResource(R.string.uia_persona_editor_drafts_first), style = MaterialTheme.typography.bodySmall)
}

@Composable
private fun PersonaFacts(view: Result.View) {
    Text(personaVersion(view.revision))
    // The creation of the UIA is a different fact than its age.
    val created = view.createdAt
    Text(
        if (created == null) stringResource(R.string.uia_persona_editor_created_unknown)
        else stringResource(R.string.uia_persona_editor_created, personalUiaTimestamp(created)),
    )
    view.ageYears?.let { Text(stringResource(R.string.uia_persona_editor_age_today, it.toString())) }
    view.nextAnniversary?.let { Text(stringResource(R.string.uia_persona_editor_next_anniversary, personaDate(it))) }
    view.releaseCommand?.let { command ->
        Text(stringResource(R.string.uia_persona_editor_read_only))
        SelectionContainer {
            Text(command, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
        }
    }
}

/** One general value, or one value that applies only to its own reply language. */
@Composable
private fun PersonaValue(row: FieldRow, draft: Edit?, editable: Boolean, onEdit: () -> Unit) {
    val language = row.language
    Column(Modifier.fillMaxWidth().clickable(enabled = editable, onClick = onEdit)) {
        Text(personaName(row.field, language), style = MaterialTheme.typography.titleSmall)
        row.value?.let { Text(personaText(it)) }
        Text(stringResource(row.origin.personaLabel()), style = MaterialTheme.typography.labelMedium)
        if (language != null) {
            Text(stringResource(R.string.uia_persona_editor_language_read_only), style = MaterialTheme.typography.bodySmall)
        }
        if (draft != null) PersonaDraft(draft)
    }
}

@Composable
private fun PersonaDraft(edit: Edit) {
    val text = edit.value?.let { personaText(it) } ?: stringResource(R.string.uia_persona_editor_use_installed)
    Text(stringResource(R.string.uia_persona_editor_your_change, text), color = MaterialTheme.colorScheme.primary)
}

@Composable
private fun PersonaSources(enabled: Boolean, onChoose: (Document?) -> Unit) {
    Text(stringResource(R.string.uia_persona_editor_import_choose))
    listOf(Document.TOML, Document.IDENTITY, Document.PERSONALITY, Document.USER).forEach { document ->
        OutlinedButton(enabled = enabled, onClick = { onChoose(document) }) {
            Text(stringResource(document.personaLabel()))
        }
    }
}

@Composable
private fun PersonaFields(form: PersonaForm, onReset: () -> Unit) {
    when (form.field) {
        Field.PRONOUNS, Field.TRAITS, Field.INTERESTS -> {
            PersonaInput(form.text, form.field.personaLabel(), single = false) { form.text = it }
            Text(stringResource(R.string.uia_persona_editor_lines), style = MaterialTheme.typography.bodySmall)
        }
        Field.AGE -> PersonaAgeFields(form)
        Field.INITIATIVE -> PersonaChoice(
            listOf(Initiative.REACTIVE, Initiative.PROACTIVE), form.initiative, { it.personaLabel() },
        ) { form.initiative = it }
        Field.ANNIVERSARY -> {
            PersonaChoice(
                listOf(Anniversary.OFF, Anniversary.NOTIFY), form.anniversary, { it.personaLabel() },
            ) { form.anniversary = it }
            Text(stringResource(R.string.uia_persona_editor_anniversary_hint), style = MaterialTheme.typography.bodySmall)
        }
        else -> {
            PersonaInput(form.text, form.field.personaLabel(), single = form.field != Field.SELF_DESCRIPTION) {
                form.text = it
            }
            if (form.field == Field.LANGUAGE) {
                Text(stringResource(R.string.uia_persona_language_hint), style = MaterialTheme.typography.bodySmall)
            }
        }
    }
    if (form.owned || form.drafted) TextButton(onClick = onReset) {
        Text(stringResource(R.string.uia_persona_editor_use_installed))
    }
}

@Composable
private fun PersonaAgeFields(form: PersonaForm) {
    PersonaChoice(PersonaAgeMode.entries, form.mode, { it.label }) { form.mode = it }
    val mode = form.mode
    if (mode == PersonaAgeMode.FIXED || mode == PersonaAgeMode.ANCHOR) {
        PersonaInput(form.years, R.string.uia_persona_editor_years) { form.years = it }
    }
    if (mode == PersonaAgeMode.BIRTH) {
        PersonaInput(form.birthDate, R.string.uia_persona_editor_birth_date) { form.birthDate = it }
    }
    if (mode == PersonaAgeMode.ANCHOR) {
        PersonaInput(form.asOf, R.string.uia_persona_editor_as_of) { form.asOf = it }
        PersonaInput(form.birthday, R.string.uia_persona_editor_birthday) { form.birthday = it }
    }
    if (mode == PersonaAgeMode.BIRTH || mode == PersonaAgeMode.ANCHOR) {
        PersonaInput(form.zone, R.string.schedule_zone) { form.zone = it }
    }
    if (form.leaps) PersonaChoice(
        listOf(LeapDay.FEBRUARY, LeapDay.MARCH), form.leapDay, { it.personaLabel() },
    ) { form.leapDay = it }
}

@Composable
private fun PersonaInput(value: String, label: Int, single: Boolean = true, onChange: (String) -> Unit) {
    OutlinedTextField(
        value = value, onValueChange = onChange, singleLine = single, minLines = if (single) 1 else 3,
        label = { Text(stringResource(label)) }, modifier = Modifier.fillMaxWidth(),
    )
}

@Composable
internal fun <T> PersonaChoice(choices: List<T>, selected: T?, label: (T) -> Int, onChoose: (T) -> Unit) {
    FlowRow(
        horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        choices.forEach { choice ->
            FilterChip(
                selected = choice == selected, onClick = { onChoose(choice) },
                label = { Text(stringResource(label(choice))) },
            )
        }
    }
}

/** What applies now and, for a device that may write, what can be chosen. */
@Composable
private fun PersonaRuleStep(learning: Result.Learning, rule: PersonaRule, enabled: Boolean) {
    Text(stringResource(R.string.uia_persona_editor_learning_hint), style = MaterialTheme.typography.bodySmall)
    val chosen = learning.chosen
    Text(stringResource(
        R.string.uia_persona_editor_learning_current,
        if (chosen == null) stringResource(R.string.uia_persona_editor_learning_follow) else personaRuleText(chosen),
    ))
    Text(stringResource(R.string.uia_persona_editor_learning_installed, personaRuleText(learning.inherited)))
    if (!learning.enabled) Text(stringResource(R.string.uia_persona_editor_learning_disabled))
    if (!learning.writable) {
        Text(stringResource(R.string.uia_learning_control_read_only))
        return
    }
    HorizontalDivider()
    PersonaChoice(rule.choices, rule.choice, { it.label }) { rule.choice = it }
    if (rule.choice == PersonaRuleChoice.AUTOMATIC && rule.choice in rule.choices) {
        PersonaRuleFields(rule, enabled)
        if (rule.fields.isEmpty()) Text(stringResource(R.string.uia_persona_editor_learning_fields_choose))
    }
    if (rule.choice == PersonaRuleChoice.OFF) Text(stringResource(R.string.uia_persona_editor_learning_off_ends))
    Text(stringResource(R.string.uia_persona_editor_learning_ends))
}

@Composable
private fun PersonaRuleFields(rule: PersonaRule, enabled: Boolean) {
    FlowRow(
        horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        rule.selectable.forEach { field ->
            val chosen = field in rule.fields
            FilterChip(
                selected = chosen, enabled = enabled,
                onClick = { rule.fields = if (chosen) rule.fields - field else rule.fields + field },
                label = { Text(stringResource(field.personaLabel())) },
            )
        }
    }
}

@Composable
private fun PersonaRuleReviewed(review: Result.LearningReview) {
    PersonaChange(
        stringResource(R.string.uia_persona_editor_learning),
        personaRuleText(review.previous), personaRuleText(review.next),
    )
    if (review.inherits) Text(stringResource(R.string.uia_persona_editor_learning_inherits))
    if (review.next.mode == LearningMode.OFF) Text(stringResource(R.string.uia_persona_editor_learning_off_ends))
    Text(stringResource(R.string.uia_persona_editor_learning_ends))
}

@Composable
private fun personaRuleText(rule: LearningRule): String = when (rule.mode) {
    LearningMode.OFF -> stringResource(R.string.uia_persona_editor_learning_off)
    LearningMode.PROPOSALS -> stringResource(R.string.uia_persona_editor_learning_proposals)
    LearningMode.AUTOMATIC -> {
        val fields = rule.automaticFields.map { stringResource(it.personaLabel()) }.joinToString(", ")
        "${stringResource(R.string.uia_persona_editor_learning_automatic)}: $fields"
    }
}

@Composable
private fun PersonaReviewed(review: Result.Review) {
    PersonaChanges(review.changes, review.learned)
    if (review.nameBecomesVisible) {
        Text(stringResource(R.string.uia_persona_editor_name_visible), color = MaterialTheme.colorScheme.error)
    }
    review.unmapped.forEach { part ->
        HorizontalDivider()
        Text(
            stringResource(R.string.uia_persona_editor_unmapped, stringResource(part.document.personaLabel())),
            style = MaterialTheme.typography.titleSmall,
        )
        Text(part.text, style = MaterialTheme.typography.bodySmall)
    }
    if (review.unmappedMore) Text(stringResource(R.string.uia_persona_editor_unmapped_more))
}

@Composable
internal fun PersonaChanges(
    changes: List<Difference>,
    learned: List<LearnedDifference>,
    missing: Int = R.string.uia_persona_editor_no_own_value,
) {
    changes.forEach { change ->
        val unset = stringResource(missing)
        PersonaChange(
            personaName(change.field, change.language),
            change.previous?.let { personaText(it) } ?: unset, change.current?.let { personaText(it) } ?: unset,
        )
    }
    learned.forEach { change ->
        val unset = stringResource(R.string.owner_unset)
        PersonaChange(
            stringResource(
                R.string.uia_persona_editor_learned_change,
                stringResource(change.field.personaLabel()), stringResource(scopeLabel(change.scope)),
            ),
            change.previous?.let { stringResource(it.personaLabel()) } ?: unset,
            change.current?.let { stringResource(it.personaLabel()) } ?: unset,
        )
    }
}

@Composable
private fun PersonaChange(name: String, before: String, after: String) {
    Column {
        Text(name, style = MaterialTheme.typography.titleSmall)
        Text(stringResource(R.string.uia_persona_editor_before, before))
        Text(stringResource(R.string.uia_persona_editor_after, after))
    }
}

@Composable
private fun PersonaSaved(result: Result.Applied) {
    Text(stringResource(
        if (result.replayed) R.string.uia_persona_editor_saved_before else R.string.uia_persona_editor_saved,
        result.revision.toString(),
    ))
    PersonaReceipt(result.receipt)
}

@Composable
private fun PersonaReceipt(receipt: String) {
    Text(
        stringResource(R.string.uia_persona_editor_receipt, receipt),
        style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace,
    )
}

@Composable
private fun PersonaVersions(window: PersonaWindow, enabled: Boolean, onRestore: (Int) -> Unit, onOlder: () -> Unit) {
    val page = window.history.lastOrNull()?.takeIf { it.live() }?.reply?.result as? Result.History ?: return
    // A saved restore would drop the drafts.
    val drafted = window.drafts.isNotEmpty()
    if (drafted && page.rows.any { it.restorable }) PersonaDraftsFirst()
    page.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        PersonaVersion(row)
        if (row.restorable) TextButton(enabled = enabled && !drafted, onClick = { onRestore(index) }) {
            Text(stringResource(R.string.uia_persona_editor_restore))
        }
    }
    if (page.more) OutlinedButton(enabled = enabled, onClick = onOlder) {
        Text(stringResource(R.string.uia_persona_editor_older))
    }
}

@Composable
private fun PersonaVersion(row: Revision) {
    Text(personaVersion(row.revision), style = MaterialTheme.typography.titleSmall)
    if (row.source != Source.INSTALLED) Text(stringResource(row.source.personaLabel()))
    val time = row.recordedAt
    Text(
        if (time == null) stringResource(R.string.uia_persona_editor_time_unknown) else personalUiaTimestamp(time),
        style = MaterialTheme.typography.bodySmall,
    )
    row.restored?.let { Text(stringResource(R.string.uia_persona_editor_restored, it.toString())) }
    PersonaChanges(row.changes, row.learned)
    if (row.learnedForgotten) Text(stringResource(R.string.uia_persona_editor_forgotten))
    row.receipt?.let { PersonaReceipt(it) }
}

/** Zero is the installed original, never an unknown version. */
@Composable
private fun personaVersion(revision: ULong): String =
    if (revision == 0uL) stringResource(R.string.personal_uia_persona_original)
    else stringResource(R.string.personal_uia_persona_version, revision.toString())

@Composable
private fun personaDate(text: String): String {
    val formatter = DateTimeFormatter.ofLocalizedDate(FormatStyle.LONG)
        .withLocale(LocalConfiguration.current.locales[0])
    return runCatching { formatter.format(LocalDate.parse(text)) }.getOrDefault(text)
}

@Composable
internal fun personaName(field: Field, language: String?): String {
    val name = stringResource(field.personaLabel())
    return if (language == null) name else stringResource(R.string.uia_persona_editor_field_language, name, language)
}

@Composable
internal fun personaText(value: Value): String = when (value) {
    is Value.Text -> value.text
    is Value.Labels ->
        if (value.labels.isEmpty()) stringResource(R.string.uia_persona_editor_none)
        else value.labels.joinToString(" · ")
    is Value.Age -> personaAge(value.age)
    is Value.Initiative -> stringResource(value.initiative.personaLabel())
    is Value.Anniversary -> stringResource(value.anniversary.personaLabel())
}

@Composable
private fun personaAge(age: Age): String = when (age) {
    Age.Unspecified -> stringResource(R.string.uia_persona_editor_age_none)
    is Age.Fixed -> "${stringResource(R.string.uia_persona_editor_age_fixed)} · ${age.years}"
    is Age.BirthDate -> listOfNotNull(
        stringResource(R.string.uia_persona_editor_age_birth), personaDate(age.birthDate), age.timeZone,
        if (personaLeaps(age.birthDate, "")) stringResource(age.leapDay.personaLabel()) else null,
    ).joinToString(" · ")
    is Age.Anchored -> {
        val birthday = age.birthday?.let(::personaMonthDayText)
        listOfNotNull(
            stringResource(R.string.uia_persona_editor_age_anchor), age.years.toString(), personaDate(age.asOf),
            birthday, age.timeZone,
            if (personaLeaps(age.asOf, birthday.orEmpty())) stringResource(age.leapDay.personaLabel()) else null,
        ).joinToString(" · ")
    }
}

private fun Field.personaLabel(): Int = when (this) {
    Field.NAME -> R.string.uia_persona_editor_name
    Field.SELF_DESCRIPTION -> R.string.uia_persona_editor_self_description
    Field.GENDER -> R.string.uia_persona_gender
    Field.PRONOUNS -> R.string.uia_persona_pronouns
    Field.FORM_OF_ADDRESS -> R.string.uia_persona_address
    Field.USER_FORM_OF_ADDRESS -> R.string.uia_persona_editor_user_address
    Field.LANGUAGE -> R.string.uia_persona_language
    Field.AGE -> R.string.uia_persona_age
    Field.TRAITS -> R.string.uia_persona_traits
    Field.HUMOR -> R.string.uia_persona_humor
    Field.COMMUNICATION_STYLE -> R.string.uia_persona_style
    Field.WORKING_STYLE -> R.string.uia_persona_editor_working_style
    Field.INTERESTS -> R.string.uia_persona_interests
    Field.RELATIONSHIP_STYLE -> R.string.uia_persona_relationship
    Field.INITIATIVE -> R.string.uia_persona_editor_initiative
    Field.ANNIVERSARY -> R.string.uia_persona_editor_anniversary
}

private fun Origin.personaLabel(): Int = when (this) {
    Origin.UNSET -> R.string.uia_persona_editor_origin_unset
    Origin.INHERITED -> R.string.uia_persona_editor_origin_inherited
    Origin.OWNER -> R.string.uia_persona_editor_origin_owner
    Origin.LEARNED -> R.string.uia_persona_editor_origin_learned
}

private fun Initiative.personaLabel(): Int = when (this) {
    Initiative.REACTIVE -> R.string.uia_persona_editor_reactive
    Initiative.PROACTIVE -> R.string.uia_persona_editor_proactive
}

private fun Anniversary.personaLabel(): Int = when (this) {
    Anniversary.OFF -> R.string.uia_persona_editor_anniversary_off
    Anniversary.NOTIFY -> R.string.uia_persona_editor_anniversary_notify
}

private fun LeapDay.personaLabel(): Int = when (this) {
    LeapDay.FEBRUARY -> R.string.uia_persona_editor_leap_february
    LeapDay.MARCH -> R.string.uia_persona_editor_leap_march
}

private fun Document.personaLabel(): Int = when (this) {
    Document.IDENTITY -> R.string.uia_persona_editor_document_identity
    Document.PERSONALITY -> R.string.uia_persona_editor_document_personality
    Document.USER -> R.string.uia_persona_editor_document_user
    Document.TOML -> R.string.uia_persona_editor_document_toml
}

private fun Source.personaLabel(): Int = when (this) {
    Source.INSTALLED -> R.string.uia_persona_editor_source_installed
    Source.OWNER_EDIT -> R.string.uia_persona_editor_source_owner
    Source.LEARNED -> R.string.uia_persona_editor_source_learned
    Source.LEARNED_REMOVED -> R.string.uia_persona_editor_source_learned_removed
    Source.RESTORE -> R.string.uia_persona_editor_source_restore
    Source.IMPORT -> R.string.uia_persona_editor_source_import
    Source.UNKNOWN -> R.string.uia_persona_editor_source_unknown
}

private fun Refusal.personaLabel(): Int = when (this) {
    Refusal.INVALID_VALUE -> R.string.uia_persona_editor_refused_value
    Refusal.PRIVATE_DATA -> R.string.uia_persona_editor_refused_private
    Refusal.LOOKS_LIKE_INSTRUCTION -> R.string.uia_persona_editor_refused_instruction
    Refusal.AGE_OUTSIDE_CALENDAR -> R.string.uia_persona_editor_refused_age
    Refusal.UNSUPPORTED_IMPORT -> R.string.uia_persona_editor_refused_import
    Refusal.NOT_SUPPORTED -> R.string.uia_persona_editor_refused_unsupported
    Refusal.TOO_LARGE -> R.string.uia_persona_editor_refused_large
}

private fun LearnedValue.personaLabel(): Int = when (this) {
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
