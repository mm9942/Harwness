package dev.harw.mobile

import android.app.Activity
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.hardware.biometrics.BiometricManager
import android.hardware.biometrics.BiometricPrompt
import android.os.Build
import android.os.CancellationSignal
import android.os.SystemClock
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.RequiresApi
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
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
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.math.BigDecimal
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeKind as NoticeKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobilePolicyBudget as Budget
import uniffi.harw_mobile_ffi.MobilePolicyCommand as Command
import uniffi.harw_mobile_ffi.MobilePolicyDeletion as Deletion
import uniffi.harw_mobile_ffi.MobilePolicyDifference as Difference
import uniffi.harw_mobile_ffi.MobilePolicyMode as Mode
import uniffi.harw_mobile_ffi.MobilePolicyPage
import uniffi.harw_mobile_ffi.MobilePolicyResearch as Research
import uniffi.harw_mobile_ffi.MobilePolicyResource as Resource
import uniffi.harw_mobile_ffi.MobilePolicyResult as Result
import uniffi.harw_mobile_ffi.MobilePolicySettings as Settings
import uniffi.harw_mobile_ffi.MobilePolicySource as Source
import uniffi.harw_mobile_ffi.MobilePolicyState as State
import uniffi.harw_mobile_ffi.MobilePolicyUsage as Usage

internal val personalUiaPolicySlot = PersonalUiaSlot(management = { PersonalUiaPolicy(it) })

// Commands for the server. They are the same in every language.
private const val PolicyServer = "harw uia policy --device <DEVICE> --instance <INSTANCE>"
private const val PolicyRestrict = "$PolicyServer share --access restrict"
private const val PolicyManage = "$PolicyServer share --access manage"
private const val PolicyReset = "$PolicyServer set --reset-unreadable"

private const val PolicyMaxDays = 3650uL

/** One of the four lists. Null adds no restriction, an empty list allows nothing. */
internal enum class PolicyList(
    val title: Int, val hint: Int, val rows: Int, val bytes: Int, val of: (Settings) -> List<String>?,
) {
    TOPICS(R.string.uia_policy_topics, R.string.uia_policy_entry_topic, 32, 64, { it.topics }),
    SOURCES(R.string.uia_policy_sources, R.string.uia_policy_entry_source, 32, 253, { it.sources }),
    PROJECTS(R.string.uia_policy_projects, R.string.uia_policy_entry_project, 16, 192, { it.projects }),
    SESSIONS(R.string.uia_policy_sessions, R.string.uia_policy_entry_session, 32, 192, { it.sessions }),
}

/** The order of a list means nothing, so the same rows are no change. */
private fun <T> settledRows(next: List<T>?, base: List<T>?): List<T>? =
    if (next != null && base != null && next.size == base.size && next.toSet() == base.toSet()) base else next

/** The wishes of the owner since one read. They live only in the open window. */
internal class PolicyDraft(val base: Settings, wishes: Settings = base) {
    val wanted = wishes.copy(
        topics = settledRows(wishes.topics, base.topics),
        sources = settledRows(wishes.sources, base.sources),
        projects = settledRows(wishes.projects, base.projects),
        sessions = settledRows(wishes.sessions, base.sessions),
        quietNotices = settledRows(wishes.quietNotices, base.quietNotices).orEmpty(),
    )
    val changed get() = wanted != base

    fun with(wishes: Settings) = PolicyDraft(base, wishes)

    fun withRows(list: PolicyList, rows: List<String>?) = with(when (list) {
        PolicyList.TOPICS -> wanted.copy(topics = rows)
        PolicyList.SOURCES -> wanted.copy(sources = rows)
        PolicyList.PROJECTS -> wanted.copy(projects = rows)
        PolicyList.SESSIONS -> wanted.copy(sessions = rows)
    })

    /** A field the owner did not touch takes the new value, an edited one stays. */
    fun rebase(next: Settings): PolicyDraft {
        fun <T> pick(of: (Settings) -> T): T = if (of(wanted) == of(base)) of(next) else of(wanted)
        return PolicyDraft(next, Settings(
            background = pick { it.background },
            memoryCapture = pick { it.memoryCapture },
            research = pick { it.research },
            topics = pick { it.topics },
            sources = pick { it.sources },
            projects = pick { it.projects },
            sessions = pick { it.sessions },
            budget = Budget(
                modelCalls = pick { it.budget.modelCalls },
                tokens = pick { it.budget.tokens },
                costMicroUsd = pick { it.budget.costMicroUsd },
                wallSeconds = pick { it.budget.wallSeconds },
                webRequests = pick { it.budget.webRequests },
                wakes = pick { it.budget.wakes },
                concurrent = pick { it.budget.concurrent },
            ),
            researchDays = pick { it.researchDays },
            noticeDays = pick { it.noticeDays },
            quietNotices = pick { it.quietNotices },
        ))
    }
}

/** What one text field changes. */
internal sealed interface PolicyField {
    data class Row(val list: PolicyList) : PolicyField
    data class Limit(val resource: Resource) : PolicyField
    data object ResearchDays : PolicyField
    data object NoticeDays : PolicyField
}

/** A readable number. A null value is no limit, and a missing number is a wrong input. */
internal data class PolicyNumber(val value: ULong?)

internal fun policyNumber(text: String, field: PolicyField): PolicyNumber? {
    val entry = text.trim()
    if (entry.isEmpty()) return PolicyNumber(null)
    if (field == PolicyField.Limit(Resource.COST_MICRO_USD)) return policyMicroUsd(entry)?.let { PolicyNumber(it) }
    // The parser alone would also accept a sign.
    val value = entry.takeIf { digits -> digits.all { it in '0'..'9' } }?.toULongOrNull() ?: return null
    val fits = when (field) {
        PolicyField.ResearchDays, PolicyField.NoticeDays -> value in 1uL..PolicyMaxDays
        is PolicyField.Limit -> when (field.resource) {
            Resource.MODEL_CALLS, Resource.WEB_REQUESTS, Resource.WAKES -> value <= UInt.MAX_VALUE.toULong()
            Resource.CONCURRENT -> value <= UShort.MAX_VALUE.toULong()
            Resource.TOKENS, Resource.WALL_SECONDS, Resource.COST_MICRO_USD -> true
        }
        is PolicyField.Row -> false
    }
    return if (fits) PolicyNumber(value) else null
}

/** Exact, so more than six decimals are refused and never rounded. */
private fun policyMicroUsd(text: String): ULong? {
    if (!Regex("[0-9]{1,14}([.,][0-9]{1,6})?").matches(text)) return null
    return BigDecimal(text.replace(',', '.')).movePointRight(6).toBigIntegerExact().toString().toULongOrNull()
}

private fun policyUsd(value: ULong): String {
    val exact = BigDecimal(value.toString()).movePointLeft(6).stripTrailingZeros()
    return (if (exact.scale() < 2) exact.setScale(2) else exact).toPlainString()
}

internal fun policyAmount(resource: Resource, value: ULong): String = when (resource) {
    Resource.COST_MICRO_USD -> "${policyUsd(value)} USD"
    Resource.WALL_SECONDS -> "$value s"
    Resource.MODEL_CALLS, Resource.TOKENS, Resource.WEB_REQUESTS, Resource.WAKES, Resource.CONCURRENT ->
        value.toString()
}

/** Null is a wrong input. The core checks the complete settings again. */
internal fun policyRow(text: String, list: PolicyList, rows: List<String>): String? {
    val entry = text.trim().let { if (list == PolicyList.SOURCES) it.lowercase() else it }
    return entry.takeIf {
        it.isNotEmpty() && it.encodeToByteArray().size <= list.bytes && it.none(Char::isISOControl) &&
            it !in rows && rows.size < list.rows &&
            (list != PolicyList.SOURCES || (Regex("[a-z0-9]([a-z0-9.-]*[a-z0-9])?").matches(it) && ".." !in it))
    }
}

private fun Budget.limit(resource: Resource): ULong? = when (resource) {
    Resource.MODEL_CALLS -> modelCalls?.toULong()
    Resource.TOKENS -> tokens
    Resource.COST_MICRO_USD -> costMicroUsd
    Resource.WALL_SECONDS -> wallSeconds
    Resource.WEB_REQUESTS -> webRequests?.toULong()
    Resource.WAKES -> wakes?.toULong()
    Resource.CONCURRENT -> concurrent?.toULong()
}

/** Only for a value which [policyNumber] accepted for this resource. */
private fun Budget.with(resource: Resource, value: ULong?): Budget = when (resource) {
    Resource.MODEL_CALLS -> copy(modelCalls = value?.toUInt())
    Resource.TOKENS -> copy(tokens = value)
    Resource.COST_MICRO_USD -> copy(costMicroUsd = value)
    Resource.WALL_SECONDS -> copy(wallSeconds = value)
    Resource.WEB_REQUESTS -> copy(webRequests = value?.toUInt())
    Resource.WAKES -> copy(wakes = value?.toUInt())
    Resource.CONCURRENT -> copy(concurrent = value?.toUShort())
}

/** One answer with the time before its request. It owns the review of the next step. */
private class PolicyPage(val reply: MobilePolicyPage, private val started: Long) {
    val view get() = reply.result as? Result.View
    val review get() = reply.result as? Result.Review

    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
    fun close() { reply.review?.close() }
}

private class PolicyWindow {
    var page by mutableStateOf<PolicyPage?>(null)
    /** What [page] was read as. A refused draft gets a new page for the same view. */
    var view by mutableStateOf<Result.View?>(null)
    /** Survives an expired page, a conflict and a pause. */
    var draft by mutableStateOf<PolicyDraft?>(null)
    var editable by mutableStateOf(false)
    var field by mutableStateOf<PolicyField?>(null)
    var text by mutableStateOf("")
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    /** What became of the last step, and why there is no current page. */
    var notice by mutableStateOf<Int?>(null)
    var problem by mutableStateOf<Int?>(null)
    /** A command for the server that belongs to the text above. */
    var server by mutableStateOf<String?>(null)
    /** Already translated text of the device check. */
    var checkError by mutableStateOf<String?>(null)
    var leaving by mutableStateOf(false)

    val unsent get() = editable && draft?.changed == true

    fun drop() {
        page?.close()
        page = null
        view = null
    }

    fun say(text: Int?, command: String? = null) {
        notice = text
        server = command
        problem = null
        checkError = null
    }

    fun edit(next: PolicyField?, start: String = "") {
        field = next
        text = start
    }
}

/** At most one window with at most one request. No saved state, automatic retry
 * or background refresh. Only a finished step reads the rules once more. */
private class PolicySession(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val jobs: CoroutineScope,
    private val check: PolicyOwnerCheck,
    private val latest: () -> PersonalUiaSlotProps,
) {
    var active by mutableStateOf<PolicyWindow?>(null)
        private set
    /** An older coordinator is noticed only on the first read. */
    var unsupported by mutableStateOf(false)
        private set

    fun open() {
        if (!latest().idle() || !latest().current() || active != null) return
        latest().onProtect()
        val window = PolicyWindow()
        active = window
        send(window, Command.Inspect)
    }

    fun close() {
        val window = active ?: return
        active = null
        check.cancel()
        window.running?.cancel()
        window.drop()
    }

    fun ready(window: PolicyWindow) =
        active === window && window.running == null && !check.busy && latest().current() && latest().idle()

    /** Stopping needs neither a current page nor a free chat draft. */
    fun send(window: PolicyWindow, command: Command) {
        if (!ready(window)) return
        val writing = command == Command.Pause || command is Command.Confirm
        if (command is Command.Confirm && !latest().canChange()) return
        val page = window.page
        val review = page?.takeIf { command != Command.Inspect && it.live() }?.reply?.review
        if (review == null && command != Command.Inspect && command != Command.Pause) return
        window.page = null
        window.writing = writing
        window.say(null)
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: PolicyPage? = null
            suspend fun ask(command: Command, again: Boolean): Boolean {
                val started = SystemClock.elapsedRealtime()
                val answer = access.policy(entry, command, review.takeUnless { again })
                    ?.let { PolicyPage(it, started) }
                pending = answer
                ensureActive()
                if (active !== window || !latest().current()) return false
                val next = settle(window, command, answer)
                if (window.page === answer) pending = null
                return next
            }
            try {
                if (ask(command, again = false)) {
                    window.writing = false
                    pending?.close()
                    pending = null
                    ask(Command.Inspect, again = true)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) {
                    window.drop()
                    if (window.writing) window.say(R.string.uia_policy_uncertain)
                    else window.problem = R.string.uia_management_unavailable
                }
            } finally {
                pending?.close()
                page?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    /** Whether the rules have to be read once more. Nothing is sent again. */
    private fun settle(window: PolicyWindow, command: Command, page: PolicyPage?): Boolean {
        val writing = command == Command.Pause || command is Command.Confirm
        val reading = command == Command.Inspect || command == Command.Pause
        fun lost(): Boolean {
            window.drop()
            if (writing) window.say(R.string.uia_policy_uncertain)
            else window.problem = R.string.uia_management_unavailable
            return false
        }
        val status = page?.reply?.status ?: return lost()
        if (status != Status.READY) {
            when {
                // The visit itself has ended, so there is nothing to come back to.
                reading && (status == Status.REVOKED || status == Status.REFRESH_REQUIRED) -> {
                    close()
                    latest().onRetire(managementNotice(status, null))
                }
                status == Status.UNCONFIRMED -> return lost()
                else -> {
                    window.drop()
                    when (status) {
                        Status.UNSUPPORTED -> {
                            unsupported = true
                            window.editable = false
                            window.problem = R.string.uia_policy_unsupported
                        }
                        Status.DENIED -> {
                            window.editable = false
                            window.problem = R.string.uia_policy_not_released
                            window.server = PolicyRestrict
                        }
                        // The page ended before anything was sent.
                        Status.REVOKED, Status.REFRESH_REQUIRED -> window.problem = R.string.uia_policy_expired
                        else -> window.problem = managementNotice(status, null)
                    }
                }
            }
            return false
        }
        // The server answered after all, for example after loading again.
        unsupported = false
        when (val result = page.reply.result) {
            is Result.View -> {
                if (!page.live()) {
                    window.drop()
                    window.problem = R.string.uia_policy_expired
                    return false
                }
                val settings = result.settings
                window.page = page
                window.view = result
                window.editable = result.writable && settings != null && page.reply.review != null
                if (settings != null) window.draft = window.draft?.rebase(settings) ?: PolicyDraft(settings)
                return false
            }
            is Result.Review -> {
                if (page.live() && page.reply.review != null) window.page = page
                else {
                    window.drop()
                    window.problem = R.string.uia_policy_expired
                }
                return false
            }
            is Result.Applied -> {
                if (command == Command.Pause) window.say(R.string.uia_policy_paused_done)
                else window.say(R.string.uia_policy_applied)
            }
            Result.Unchanged, Result.Invalid -> {
                // Refused on this device. The page stays for a corrected draft.
                if (page.reply.review != null) {
                    window.page = page
                    window.say(
                        if (result == Result.Invalid) R.string.uia_policy_invalid else R.string.uia_policy_unchanged,
                    )
                    return false
                }
                window.say(R.string.uia_policy_already_paused)
            }
            Result.Conflict -> window.say(R.string.uia_policy_conflict)
            Result.Protected -> {
                if (command == Command.Pause) window.say(R.string.uia_policy_protected, PolicyRestrict)
                else window.say(R.string.uia_policy_not_manage, PolicyManage)
            }
            null -> return lost()
        }
        return true
    }

    /** Sends the previewed change once. A change that allows more first asks the
     * device owner, and the answer counts only for exactly this page. */
    fun confirm(window: PolicyWindow, page: PolicyPage) {
        if (!ready(window) || !latest().canChange() || window.page !== page || !page.live()) return
        if (page.review?.relaxes != true) {
            send(window, Command.Confirm(authenticated = false))
            return
        }
        window.checkError = null
        check.start { error ->
            if (active !== window) return@start
            when {
                window.page !== page || !page.live() || !latest().current() -> {
                    window.drop()
                    window.problem = R.string.uia_policy_expired
                }
                error == null -> send(window, Command.Confirm(authenticated = true))
                error != STEPUP_CANCELED_TEXT -> window.checkError = error
            }
        }
    }
}

/** Asks Android for the device owner. Nothing is remembered: every start needs a
 * new confirmation. A null result means success. */
private class PolicyOwnerCheck(private val context: Context) {
    private class Request(val result: (String?) -> Unit) { val signal = CancellationSignal() }

    private var pending by mutableStateOf<Request?>(null)
    /** Android 9 and 10 answer even after a cancellation. That answer must not count for a later page. */
    private var awaiting by mutableStateOf(false)
    var launch: ((Intent) -> Unit)? = null
    val busy get() = pending != null || awaiting

    fun start(result: (String?) -> Unit) {
        if (busy) return
        val request = Request(result)
        pending = request
        try {
            if (Build.VERSION.SDK_INT >= 30) askPrompt(request) else askCredential(request)
        } catch (_: Exception) {
            awaiting = false
            finish(request, context.getString(R.string.consent_step_up_start_failed))
        }
    }

    fun cancel() {
        val request = pending ?: return
        pending = null
        request.signal.cancel()
    }

    fun answered(confirmed: Boolean) {
        if (!awaiting) return
        awaiting = false
        finish(pending ?: return, if (confirmed) null else STEPUP_CANCELED_TEXT)
    }

    private fun finish(request: Request, error: String?) {
        if (pending !== request) return
        pending = null
        request.result(error)
    }

    @RequiresApi(30)
    private fun askPrompt(request: Request) {
        val authenticators = BiometricManager.Authenticators.BIOMETRIC_STRONG or
            BiometricManager.Authenticators.DEVICE_CREDENTIAL
        val biometrics = context.getSystemService(BiometricManager::class.java)
        if (biometrics?.canAuthenticate(authenticators) != BiometricManager.BIOMETRIC_SUCCESS) {
            finish(request, context.getString(R.string.consent_step_up_no_secure_lock))
            return
        }
        BiometricPrompt.Builder(context)
            .setTitle(context.getString(R.string.consent_step_up_prompt_title))
            .setSubtitle(context.getString(R.string.uia_policy_title))
            .setAllowedAuthenticators(authenticators)
            .setConfirmationRequired(true)
            .build()
            .authenticate(request.signal, context.mainExecutor, object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) =
                    finish(request, null)

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) = finish(
                    request,
                    stepUpAuthError(errorCode, errString.toString()) {
                        context.getString(R.string.consent_step_up_auth_error, it)
                    },
                )
            })
    }

    @Suppress("DEPRECATION") // The device-credential intent is the platform API on Android 9 and 10.
    private fun askCredential(request: Request) {
        val intent = context.getSystemService(KeyguardManager::class.java)?.takeIf { it.isDeviceSecure }
            ?.createConfirmDeviceCredentialIntent(
                context.getString(R.string.consent_step_up_prompt_title), context.getString(R.string.uia_policy_title),
            )
        val launch = launch
        if (intent == null || launch == null) {
            finish(request, context.getString(R.string.consent_step_up_no_secure_lock))
        } else {
            awaiting = true
            launch(intent)
        }
    }
}

/** Rules for the background work. Stopping applies at once. Every other change is
 * collected here, previewed together and confirmed once. */
@Composable
private fun PersonalUiaPolicy(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val check = remember(access, entry.slot, entry.reference, context) { PolicyOwnerCheck(context) }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) {
        check.answered(it.resultCode == Activity.RESULT_OK)
    }
    check.launch = { launcher.launch(it) }
    val session = remember(access, entry.slot, entry.reference, check) {
        PolicySession(access, entry, jobs, check) { latest }
    }
    DisposableEffect(session, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            // The question of Android itself can pause the app. Its answer checks the page again.
            if (event == Lifecycle.Event.ON_PAUSE && !check.busy) {
                val interrupted = session.active?.writing == true
                session.close()
                if (interrupted) latest.onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            session.close()
        }
    }
    if (session.unsupported && session.active == null) return
    OutlinedButton(enabled = props.idle() && session.active == null, onClick = session::open) {
        Text(stringResource(R.string.uia_policy_title))
    }
    val window = session.active ?: return
    if (!props.current()) return
    PolicyDialog(props, session, window, checking = check.busy)
}

@Composable
private fun PolicyDialog(
    props: PersonalUiaSlotProps, session: PolicySession, window: PolicyWindow, checking: Boolean,
) {
    val page = window.page
    LaunchedEffect(window, page) {
        while (page != null && window.page === page) {
            val remaining = page.remaining()
            if (remaining == 0L) {
                window.drop()
                window.problem = R.string.uia_policy_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val review = page?.review
    val busy = window.running != null || checking
    val enabled = props.idle() && !busy
    fun reload() = session.send(window, Command.Inspect)
    fun dismiss() {
        when {
            window.writing || checking -> Unit
            window.leaving -> window.leaving = false
            window.field != null -> window.edit(null)
            review != null && enabled -> reload()
            window.unsent -> window.leaving = true
            else -> session.close()
        }
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = {
            Text(stringResource(if (review == null) R.string.uia_policy_title else R.string.uia_policy_review_title))
        },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.leaving) {
                    Text(stringResource(R.string.uia_policy_leave))
                    return@Column
                }
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_policy_working else R.string.uia_management_check,
                    ))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                window.problem?.let { Text(stringResource(it)) }
                window.server?.let { PolicyCode(it) }
                window.checkError?.let { Text(it) }
                if (review != null) {
                    PolicyQuestion(review)
                    if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    return@Column
                }
                val field = window.field
                val draft = window.draft?.takeIf { window.editable }
                if (field != null && draft != null) {
                    PolicyEntry(window, draft, field)
                    return@Column
                }
                val view = window.view
                // Without a current page a stop is still offered, because it reads what it needs.
                val stoppable = if (view != null) window.editable && !view.paused else draft != null
                view?.let { PolicyFacts(it) }
                if (stoppable) OutlinedButton(enabled = enabled, onClick = { session.send(window, Command.Pause) }) {
                    Text(stringResource(R.string.uia_policy_pause))
                }
                if (view?.paused == true && window.editable) OutlinedButton(
                    enabled = enabled, onClick = { session.send(window, Command.PreviewResume) },
                ) { Text(stringResource(R.string.uia_policy_resume)) }
                view?.let { PolicyLimits(it) }
                val settings = draft?.wanted ?: view?.settings
                if (settings != null) PolicyWishes(window, settings, draft, enabled)
                view?.memoryDays?.let { Text(stringResource(R.string.uia_policy_memory_days, it.toString())) }
                if (view != null) {
                    HorizontalDivider()
                    policyNotes.forEach { Text(stringResource(it), style = MaterialTheme.typography.bodySmall) }
                }
                OutlinedButton(enabled = enabled, onClick = ::reload) {
                    Text(stringResource(R.string.uia_policy_reload))
                }
            }
        },
        confirmButton = {
            val field = window.field
            val draft = window.draft?.takeIf { window.editable }
            when {
                window.leaving -> TextButton(onClick = session::close) {
                    Text(stringResource(R.string.uia_notes_discard))
                }
                page != null && review != null -> TextButton(
                    enabled = enabled && props.canChange(), onClick = { session.confirm(window, page) },
                ) {
                    Text(stringResource(
                        if (review.relaxes) R.string.uia_policy_confirm_owner else R.string.uia_policy_confirm,
                    ))
                }
                field != null && draft != null -> {
                    val next = policyEntered(draft, field, window.text)
                    TextButton(enabled = !busy && next != null, onClick = {
                        next?.let {
                            window.draft = it
                            window.edit(null)
                        }
                    }) { Text(stringResource(R.string.uia_policy_entry_set)) }
                }
                draft?.changed == true && page?.offers(window) == true -> TextButton(
                    enabled = enabled, onClick = { session.send(window, Command.Preview(draft.wanted)) },
                ) { Text(stringResource(R.string.uia_policy_review)) }
            }
        },
        dismissButton = {
            TextButton(enabled = !window.writing && !checking, onClick = ::dismiss) {
                Text(stringResource(
                    if (window.leaving || window.field != null || review != null) R.string.directory_cancel
                    else R.string.review_close,
                ))
            }
        },
    )
}

/** Whether this page can still lead to a preview, also after a draft was refused on this device. */
private fun PolicyPage.offers(window: PolicyWindow): Boolean =
    window.view != null && review == null && reply.review != null

/** The draft with this entry, or null while the entry is wrong. A wrong entry never becomes zero or no limit. */
internal fun policyEntered(draft: PolicyDraft, field: PolicyField, text: String): PolicyDraft? {
    val wanted = draft.wanted
    if (field is PolicyField.Row) {
        val rows = field.list.of(wanted).orEmpty()
        return policyRow(text, field.list, rows)?.let { draft.withRows(field.list, rows + it) }
    }
    val number = policyNumber(text, field) ?: return null
    return draft.with(when (field) {
        is PolicyField.Limit -> wanted.copy(budget = wanted.budget.with(field.resource, number.value))
        PolicyField.ResearchDays -> wanted.copy(researchDays = number.value?.toUShort())
        PolicyField.NoticeDays -> wanted.copy(noticeDays = number.value?.toUShort())
        is PolicyField.Row -> return null
    })
}

private val policyNotes = listOf(
    R.string.uia_policy_note_foreground, R.string.uia_policy_note_pause, R.string.uia_policy_note_topics,
    R.string.uia_policy_note_projects, R.string.uia_policy_note_quiet, R.string.uia_policy_note_duration,
    R.string.uia_policy_note_memories,
)

@Composable
private fun PolicyCode(text: String) = SelectionContainer {
    Text(text, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
}

@Composable
private fun PolicyFacts(view: Result.View) {
    if (view.state == State.UNREADABLE) {
        Text(stringResource(R.string.uia_policy_unreadable))
        PolicyCode(PolicyReset)
    } else {
        Text(
            stringResource(if (view.paused) R.string.uia_policy_paused else R.string.uia_policy_running),
            style = MaterialTheme.typography.titleMedium,
        )
        if (!view.writable) {
            Text(stringResource(R.string.uia_policy_read_only))
            PolicyCode(PolicyRestrict)
            Text(stringResource(R.string.uia_policy_read_only_manage))
            PolicyCode(PolicyManage)
        }
    }
    Text(stringResource(when (view.workPaused) {
        true -> R.string.uia_policy_work_paused
        false -> R.string.uia_policy_work_running
        null -> R.string.uia_policy_work_unknown
    }))
    if (view.state == State.DEFAULT) Text(stringResource(R.string.uia_policy_default))
    val mode = stringResource(view.background.policyLabel())
    val source = view.backgroundSource
    Text(
        if (source == null) stringResource(R.string.uia_policy_effective, mode)
        else stringResource(R.string.uia_policy_effective_source, mode, stringResource(source.policyLabel())),
    )
    view.settings?.background?.takeIf { it != view.background }?.let {
        Text(stringResource(R.string.uia_policy_stored, stringResource(it.policyLabel())))
    }
}

/** Unknown is never zero, and no limit is not unknown. */
@Composable
private fun PolicyLimits(view: Result.View) {
    HorizontalDivider()
    Text(stringResource(R.string.uia_policy_usage), style = MaterialTheme.typography.titleSmall)
    if (view.usage.isEmpty()) Text(stringResource(R.string.uia_policy_usage_empty))
    view.usage.forEach { PolicyLimit(it) }
    Text(view.timeZone?.let { stringResource(R.string.uia_policy_zone, it) }
        ?: stringResource(R.string.uia_policy_zone_unknown))
    Text(view.resetsAt?.let { stringResource(R.string.uia_policy_resets, personalUiaTimestamp(it)) }
        ?: stringResource(R.string.uia_policy_resets_unknown))
}

@Composable
private fun PolicyLimit(row: Usage) {
    val unknown = stringResource(R.string.uia_policy_unknown)
    fun show(value: ULong?) = value?.let { policyAmount(row.resource, it) } ?: unknown
    val name = stringResource(row.resource.policyLabel())
    val source = row.limitSource?.let { stringResource(it.policyLabel()) } ?: unknown
    val limit = row.limit
    Text(
        if (limit == null) stringResource(R.string.uia_policy_unlimited, name, show(row.used), show(row.reserved))
        else stringResource(
            R.string.uia_policy_limited, name, policyAmount(row.resource, limit), source, show(row.used),
            show(row.reserved), show(row.remaining),
        ),
    )
}

/** The rules, with buttons only for a draft. A button changes nothing but that draft. */
@Composable
private fun PolicyWishes(window: PolicyWindow, settings: Settings, draft: PolicyDraft?, enabled: Boolean) {
    fun wish(next: Settings) { draft?.let { window.draft = it.with(next) } }
    HorizontalDivider()
    Text(stringResource(R.string.uia_policy_settings), style = MaterialTheme.typography.titleMedium)
    if (draft?.changed == true) {
        Text(stringResource(R.string.uia_policy_unsent))
        TextButton(enabled = enabled, onClick = { window.draft = PolicyDraft(draft.base) }) {
            Text(stringResource(R.string.uia_notes_discard))
        }
    }

    @Composable
    fun Heading(title: Int) = Text(stringResource(title), style = MaterialTheme.typography.titleSmall)

    @Composable
    fun Choice(label: String, change: () -> Unit) {
        if (draft != null) TextButton(enabled = enabled, onClick = change) { Text(label) }
    }

    Heading(R.string.uia_policy_background)
    Text(stringResource(settings.background.policyLabel()))
    Mode.entries.filter { it != settings.background }.forEach { mode ->
        Choice(stringResource(R.string.uia_policy_set, stringResource(mode.policyLabel()))) {
            wish(settings.copy(background = mode))
        }
    }
    Heading(R.string.uia_policy_research)
    Text(stringResource(settings.research.policyLabel()))
    Research.entries.filter { it != settings.research }.forEach { research ->
        Choice(stringResource(R.string.uia_policy_set, stringResource(research.policyLabel()))) {
            wish(settings.copy(research = research))
        }
    }
    Heading(R.string.uia_policy_memory)
    Text(stringResource(policySwitch(settings.memoryCapture)))
    Choice(stringResource(R.string.uia_policy_set, stringResource(policySwitch(!settings.memoryCapture)))) {
        wish(settings.copy(memoryCapture = !settings.memoryCapture))
    }
    PolicyList.entries.forEach { list ->
        Heading(list.title)
        val rows = list.of(settings)
        fun replace(next: List<String>?) { draft?.let { window.draft = it.withRows(list, next) } }
        if (rows.isNullOrEmpty()) Text(stringResource(policyRowsLabel(rows)))
        rows?.forEach { row ->
            Text(row)
            Choice(stringResource(R.string.uia_policy_remove, row)) { replace(rows.orEmpty() - row) }
        }
        if (draft != null && rows?.size == 1) Text(
            stringResource(R.string.uia_policy_last_row), style = MaterialTheme.typography.bodySmall,
        )
        if (rows == null || rows.size < list.rows) Choice(stringResource(R.string.uia_policy_add)) {
            window.edit(PolicyField.Row(list))
        }
        if (rows != null) Choice(stringResource(R.string.uia_policy_set, stringResource(R.string.uia_policy_any))) {
            replace(null)
        }
        if (rows == null || rows.isNotEmpty()) {
            Choice(stringResource(R.string.uia_policy_set, stringResource(R.string.uia_policy_none))) {
                replace(emptyList())
            }
        }
    }
    Heading(R.string.uia_policy_limits)
    Resource.entries.forEach { resource ->
        val limit = settings.budget.limit(resource)
        Text(stringResource(
            R.string.uia_policy_value, stringResource(resource.policyLabel()), policyLimitText(resource, limit),
        ))
        Choice(stringResource(R.string.uia_policy_change)) {
            window.edit(PolicyField.Limit(resource), limit?.let {
                if (resource == Resource.COST_MICRO_USD) policyUsd(it) else it.toString()
            }.orEmpty())
        }
    }
    Heading(R.string.uia_policy_retention)
    listOf(
        Triple(PolicyField.ResearchDays, R.string.uia_policy_research_days, settings.researchDays),
        Triple(PolicyField.NoticeDays, R.string.uia_policy_notice_days, settings.noticeDays),
    ).forEach { (field, title, days) ->
        Text(stringResource(R.string.uia_policy_value, stringResource(title), policyDaysText(days)))
        Choice(stringResource(R.string.uia_policy_change)) { window.edit(field, days?.toString().orEmpty()) }
    }
    Heading(R.string.uia_policy_quiet)
    // A security alert always arrives, so it is no choice.
    NoticeKind.entries.filter { it != NoticeKind.SECURITY }.forEach { kind ->
        val quiet = kind in settings.quietNotices
        Text(stringResource(
            R.string.uia_policy_value, stringResource(kind.policyLabel()),
            stringResource(if (quiet) R.string.uia_policy_silent else R.string.uia_policy_loud),
        ))
        Choice(stringResource(
            R.string.uia_policy_set,
            stringResource(if (quiet) R.string.uia_policy_loud else R.string.uia_policy_silent),
        )) {
            val kinds = settings.quietNotices
            wish(settings.copy(quietNotices = if (quiet) kinds - kind else kinds + kind))
        }
    }
}

@Composable
private fun PolicyEntry(window: PolicyWindow, draft: PolicyDraft, field: PolicyField) {
    val row = field as? PolicyField.Row
    val cost = field == PolicyField.Limit(Resource.COST_MICRO_USD)
    Text(
        stringResource(when (field) {
            is PolicyField.Row -> field.list.title
            is PolicyField.Limit -> field.resource.policyLabel()
            PolicyField.ResearchDays -> R.string.uia_policy_research_days
            PolicyField.NoticeDays -> R.string.uia_policy_notice_days
        }),
        style = MaterialTheme.typography.titleSmall,
    )
    // An empty number is a value of its own, an empty row is not.
    val wrong = policyEntered(draft, field, window.text) == null
    OutlinedTextField(
        window.text, { window.text = it },
        label = {
            Text(stringResource(when {
                row != null -> row.list.hint
                cost -> R.string.uia_policy_entry_cost
                field is PolicyField.Limit -> R.string.uia_policy_entry_number
                else -> R.string.uia_policy_entry_days
            }))
        },
        singleLine = true, isError = wrong && window.text.isNotBlank(),
        keyboardOptions = KeyboardOptions(
            autoCorrectEnabled = false,
            keyboardType = when {
                row != null -> KeyboardType.Text
                cost -> KeyboardType.Decimal
                else -> KeyboardType.Number
            },
        ),
    )
    if (wrong && window.text.isNotBlank()) Text(stringResource(R.string.uia_policy_entry_invalid))
    if (row != null && row.list.of(draft.wanted) == null) Text(stringResource(R.string.uia_policy_first_row))
}

/** Everything that changes. The server names in its own text only what allows more. */
@Composable
private fun PolicyQuestion(review: Result.Review) {
    review.differences.forEach { PolicyDifference(it) }
    review.deletes?.let { PolicyDeletes(it) }
    val stepUp = review.stepUp
    if (stepUp != null) {
        HorizontalDivider()
        Text(stringResource(R.string.uia_policy_relaxes))
        PolicyCode(stepUp.text)
    }
}

@Composable
private fun PolicyDifference(difference: Difference) {
    @Composable
    fun Row(title: Int, old: String, new: String) =
        Text(stringResource(R.string.uia_policy_difference, stringResource(title), old, new))

    @Composable
    fun <T> Rows(title: Int, old: List<T>?, new: List<T>?, name: @Composable (T) -> String) {
        if (old.isNullOrEmpty() || new.isNullOrEmpty()) {
            val any = stringResource(R.string.uia_policy_rows)
            Row(
                title, if (old.isNullOrEmpty()) stringResource(policyRowsLabel(old)) else any,
                if (new.isNullOrEmpty()) stringResource(policyRowsLabel(new)) else any,
            )
        } else Text(stringResource(title))
        (old.orEmpty() - new.orEmpty().toSet()).forEach { Text("− ${name(it)}") }
        (new.orEmpty() - old.orEmpty().toSet()).forEach { Text("+ ${name(it)}") }
    }
    when (difference) {
        is Difference.Paused -> Row(
            R.string.uia_policy_all_work, stringResource(policyPause(difference.old)),
            stringResource(policyPause(difference.new)),
        )
        is Difference.Background -> Row(
            R.string.uia_policy_background, stringResource(difference.old.policyLabel()),
            stringResource(difference.new.policyLabel()),
        )
        is Difference.MemoryCapture -> Row(
            R.string.uia_policy_memory, stringResource(policySwitch(difference.old)),
            stringResource(policySwitch(difference.new)),
        )
        is Difference.Research -> Row(
            R.string.uia_policy_research, stringResource(difference.old.policyLabel()),
            stringResource(difference.new.policyLabel()),
        )
        is Difference.Topics -> Rows(R.string.uia_policy_topics, difference.old, difference.new) { it }
        is Difference.Sources -> Rows(R.string.uia_policy_sources, difference.old, difference.new) { it }
        is Difference.Projects -> Rows(R.string.uia_policy_projects, difference.old, difference.new) { it }
        is Difference.Sessions -> Rows(R.string.uia_policy_sessions, difference.old, difference.new) { it }
        is Difference.Limit -> Row(
            difference.resource.policyLabel(), policyLimitText(difference.resource, difference.old),
            policyLimitText(difference.resource, difference.new),
        )
        is Difference.ResearchDays -> Row(
            R.string.uia_policy_research_days, policyDaysText(difference.old), policyDaysText(difference.new),
        )
        is Difference.NoticeDays -> Row(
            R.string.uia_policy_notice_days, policyDaysText(difference.old), policyDaysText(difference.new),
        )
        is Difference.QuietNotices -> {
            Text(stringResource(R.string.uia_policy_quiet))
            (difference.old - difference.new.toSet()).forEach { Text("− ${stringResource(it.policyLabel())}") }
            (difference.new - difference.old.toSet()).forEach { Text("+ ${stringResource(it.policyLabel())}") }
        }
    }
}

/** A count that was not made is no zero. */
@Composable
private fun PolicyDeletes(deletes: Deletion) {
    val unknown = stringResource(R.string.uia_policy_not_counted)
    Text(stringResource(
        R.string.uia_policy_deletes, deletes.research?.toString() ?: unknown, deletes.notices?.toString() ?: unknown,
        deletes.memories?.toString() ?: unknown,
    ))
}

@Composable
private fun policyLimitText(resource: Resource, limit: ULong?): String =
    limit?.let { policyAmount(resource, it) } ?: stringResource(R.string.uia_policy_no_limit)

@Composable
private fun policyDaysText(days: UShort?): String =
    days?.let { stringResource(R.string.uia_policy_days, it.toString()) }
        ?: stringResource(R.string.uia_policy_days_none)

private fun policySwitch(on: Boolean): Int = if (on) R.string.uia_policy_on else R.string.uia_policy_off

private fun policyPause(paused: Boolean): Int =
    if (paused) R.string.uia_policy_paused_word else R.string.uia_policy_running_word

/** Only for null or an empty list. */
private fun policyRowsLabel(rows: List<*>?): Int =
    if (rows == null) R.string.uia_policy_any else R.string.uia_policy_none

private fun Mode.policyLabel(): Int = when (this) {
    Mode.OFF -> R.string.uia_policy_off
    Mode.OBSERVE -> R.string.uia_policy_mode_observe
    Mode.APPROVED_WORK -> R.string.uia_policy_mode_approved
}

private fun Research.policyLabel(): Int = when (this) {
    Research.SUGGEST_ONLY -> R.string.uia_policy_research_suggest
    Research.AUTHORIZED -> R.string.uia_policy_research_authorized
}

private fun Source.policyLabel(): Int = when (this) {
    Source.POLICY -> R.string.uia_policy_source_policy
    Source.BUILT_IN -> R.string.uia_policy_source_built_in
    Source.GRANT -> R.string.uia_policy_source_grant
    Source.OWNER_POOL -> R.string.uia_policy_source_owner_pool
}

private fun Resource.policyLabel(): Int = when (this) {
    Resource.MODEL_CALLS -> R.string.uia_policy_model_calls
    Resource.TOKENS -> R.string.uia_policy_tokens
    Resource.COST_MICRO_USD -> R.string.uia_policy_cost
    Resource.WALL_SECONDS -> R.string.uia_policy_wall_seconds
    Resource.WEB_REQUESTS -> R.string.uia_policy_web_requests
    Resource.WAKES -> R.string.uia_policy_wakes
    Resource.CONCURRENT -> R.string.uia_policy_concurrent
}

private fun NoticeKind.policyLabel(): Int = when (this) {
    NoticeKind.REMINDER -> R.string.uia_notices_kind_reminder
    NoticeKind.RESEARCH -> R.string.uia_notices_kind_research
    NoticeKind.OUTREACH -> R.string.uia_notices_kind_outreach
    NoticeKind.WATCH -> R.string.uia_notices_kind_watch
    NoticeKind.BRIEFING -> R.string.uia_notices_kind_briefing
    NoticeKind.PROPOSAL -> R.string.uia_notices_kind_proposal
    NoticeKind.WORK -> R.string.uia_notices_kind_work
    NoticeKind.APPROVAL -> R.string.uia_notices_kind_approval
    NoticeKind.SECURITY -> R.string.uia_notices_kind_security
}
