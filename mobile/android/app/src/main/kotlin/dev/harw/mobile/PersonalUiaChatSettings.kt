package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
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
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.math.BigDecimal
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileChatSettingsBudget
import uniffi.harw_mobile_ffi.MobileChatSettingsBudgetRow
import uniffi.harw_mobile_ffi.MobileChatSettingsChange as Change
import uniffi.harw_mobile_ffi.MobileChatSettingsCommand as Command
import uniffi.harw_mobile_ffi.MobileChatSettingsDisclosure
import uniffi.harw_mobile_ffi.MobileChatSettingsDisclosureKind as DisclosureKind
import uniffi.harw_mobile_ffi.MobileChatSettingsPage
import uniffi.harw_mobile_ffi.MobileChatSettingsPurpose as Purpose
import uniffi.harw_mobile_ffi.MobileChatSettingsRefusal as Refusal
import uniffi.harw_mobile_ffi.MobileChatSettingsResource as Resource
import uniffi.harw_mobile_ffi.MobileChatSettingsRestriction as Restriction
import uniffi.harw_mobile_ffi.MobileChatSettingsResult as Result
import uniffi.harw_mobile_ffi.MobileChatSettingsRoute as Route
import uniffi.harw_mobile_ffi.MobileChatSettingsWorkingContext as WorkingContext
import uniffi.harw_mobile_ffi.MobileChatToolClass
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaChatSettingsSlot = PersonalUiaSlot(management = { PersonalUiaChatSettings(it) })

/** One answer with the time before its request. It owns the review of its reply. */
private class AssistantSettingsPage(val reply: MobileChatSettingsPage, private val started: Long) {
    val view get() = reply.result as? Result.View
    /** The change was possibly stored. Asking for its outcome never expires. */
    val sent get() = reply.status == Status.UNCONFIRMED

    fun remaining() =
        remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
    fun close() { reply.review?.close() }
}

/** One change with the words it was chosen by. */
private class ChatSettingsWish(val change: Change, val title: Int, val value: @Composable () -> String)

/** The settings with more than two values. */
private enum class ChatSettingsPick { WORKER, REFLECTION, PURPOSE, RESTRICTION }

private class ChatSettingsWindow {
    var view by mutableStateOf<AssistantSettingsPage?>(null)
    var pick by mutableStateOf<ChatSettingsPick?>(null)
    var wish by mutableStateOf<ChatSettingsWish?>(null)
    var review by mutableStateOf<AssistantSettingsPage?>(null)
    /** A confirmed change without an answer. */
    var attempt by mutableStateOf<AssistantSettingsPage?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    /** Revision for the text of a stored change. */
    var revision by mutableStateOf<ULong?>(null)

    fun show(text: Int?, stored: ULong? = null) {
        notice = text
        revision = stored
    }

    fun dropView() {
        view?.close()
        view = null
        pick = null
    }

    fun dropReview() {
        review?.close()
        review = null
    }

    fun dropAttempt() {
        attempt?.close()
        attempt = null
    }

    /** Drops every page whose time has ended. Returns the wait until the next look. */
    fun expire(): Long {
        if (view?.live() == false) {
            dropView()
            if (running == null && review == null && attempt == null) show(R.string.uia_chat_settings_expired)
        }
        if (review?.live() == false) {
            dropReview()
            show(R.string.uia_chat_settings_review_expired)
        }
        if (attempt?.let { !it.sent && !it.live() } == true) {
            dropAttempt()
            show(R.string.uia_chat_settings_review_expired)
        }
        return listOfNotNull(view, review, attempt?.takeUnless { it.sent })
            .minOfOrNull { it.remaining() }?.coerceIn(1L, 1_000L) ?: 1_000L
    }

    fun clear() {
        running?.cancel()
        running = null
        dropView()
        dropReview()
        dropAttempt()
        wish = null
    }
}

/** Limits and models of the conversation. No saved state, automatic retry or
 * background refresh: after each change the owner reloads the settings. */
@Composable
private fun PersonalUiaChatSettings(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<ChatSettingsWindow?>(null) }
    // An older coordinator is noticed only on the first read.
    var unsupported by remember(access, entry.slot, entry.reference) { mutableStateOf(false) }
    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val open = active?.let { it.writing || it.attempt?.sent == true } == true
                close()
                if (open) latest.onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    fun ready(window: ChatSettingsWindow) =
        active === window && window.running == null && latest.current() && latest.idle()

    /** An answer without a page to continue with. None of them stored anything. */
    fun answered(window: ChatSettingsWindow, page: AssistantSettingsPage, expired: Int) {
        when (val status = page.reply.status) {
            Status.READY -> when (val result = page.reply.result) {
                Result.Unchanged -> window.show(R.string.uia_chat_settings_unchanged)
                is Result.Refused -> window.show(result.reason.chatSettingsLabel())
                Result.Changed -> {
                    window.dropView()
                    window.show(R.string.uia_chat_settings_conflict)
                }
                Result.Protected -> {
                    window.dropView()
                    window.show(R.string.uia_chat_settings_read_only)
                }
                is Result.View, is Result.Review, is Result.Applied, null ->
                    window.show(R.string.uia_management_unavailable)
            }
            Status.REFRESH_REQUIRED -> {
                window.dropView()
                window.show(expired)
            }
            Status.DENIED -> window.show(R.string.uia_chat_settings_denied)
            Status.UNSUPPORTED -> {
                unsupported = true
                window.dropView()
                window.show(R.string.uia_chat_settings_unsupported)
            }
            else -> window.show(managementNotice(status, null))
        }
    }

    fun load(window: ChatSettingsWindow) {
        if (!ready(window)) return
        window.dropView()
        window.dropReview()
        window.dropAttempt()
        window.show(null)
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var unused: AssistantSettingsPage? = null
            try {
                val page = access.chatSettings(entry, Command.Load, null)?.let { AssistantSettingsPage(it, started) }
                unused = page
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                val status = page?.reply?.status
                when {
                    page == null -> window.show(R.string.uia_management_unavailable)
                    status == Status.REVOKED || status == Status.REFRESH_REQUIRED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    page.view == null -> answered(window, page, R.string.uia_chat_settings_expired)
                    !page.live() -> window.show(R.string.uia_chat_settings_expired)
                    else -> {
                        window.view = page
                        unused = null
                    }
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.show(R.string.uia_management_unavailable)
            } finally {
                unused?.close()
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    // Stores nothing. The page of the settings stays for another choice.
    fun preview(window: ChatSettingsWindow, wish: ChatSettingsWish) {
        if (!ready(window) || window.review != null || window.attempt != null) return
        val review = window.view?.takeIf { it.live() }?.reply?.review ?: return
        window.show(null)
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var unused: AssistantSettingsPage? = null
            try {
                val page = access.chatSettings(entry, Command.Preview(wish.change), review)
                    ?.let { AssistantSettingsPage(it, started) }
                unused = page
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                when {
                    page == null -> window.show(R.string.uia_management_unavailable)
                    page.reply.result !is Result.Review ->
                        answered(window, page, R.string.uia_chat_settings_expired)
                    !page.live() -> window.show(R.string.uia_chat_settings_review_expired)
                    else -> {
                        window.pick = null
                        window.wish = wish
                        window.review = page
                        unused = null
                    }
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.show(R.string.uia_management_unavailable)
            } finally {
                unused?.close()
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    // Sends once. Only the owner can send the same request again.
    fun apply(window: ChatSettingsWindow, page: AssistantSettingsPage) {
        val again = page === window.attempt
        if (!ready(window) || !latest.canChange() || (!again && page !== window.review)) return
        if (!page.sent && !page.live()) return
        val review = page.reply.review ?: return
        // The job owns the page now and closes it after the call has returned.
        if (again) window.attempt = null else window.review = null
        window.show(null)
        window.writing = true
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var unused: AssistantSettingsPage? = null
            try {
                val next = access.chatSettings(entry, if (again) Command.Retry else Command.Confirm, review)
                    ?.let { AssistantSettingsPage(it, started) }
                unused = next
                ensureActive()
                if (active !== window) return@launch
                val result = next?.reply?.result
                when {
                    next == null -> {
                        window.dropView()
                        window.show(R.string.uia_chat_settings_uncertain_reload)
                    }
                    // The request stays open with exactly its content.
                    next.reply.review != null && (next.sent || next.reply.status == Status.UNAVAILABLE) -> {
                        window.dropView()
                        window.attempt = next
                        unused = null
                    }
                    next.reply.status == Status.READY && result is Result.Applied -> {
                        window.dropView()
                        window.show(
                            if (result.replayed) R.string.uia_chat_settings_replayed
                            else R.string.uia_chat_settings_applied,
                            result.revision,
                        )
                    }
                    // A refused confirmation is no longer usable, so nothing was sent.
                    next.reply.status != Status.READY && !next.sent ->
                        answered(window, next, R.string.uia_chat_settings_review_expired)
                    next.reply.status == Status.READY && result != null &&
                        result !is Result.View && result !is Result.Review ->
                        answered(window, next, R.string.uia_chat_settings_review_expired)
                    else -> {
                        window.dropView()
                        window.show(R.string.uia_chat_settings_uncertain_reload)
                    }
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) {
                    window.dropView()
                    window.show(R.string.uia_chat_settings_uncertain_reload)
                }
            } finally {
                page.close()
                unused?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    if (unsupported && active == null) return
    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = ChatSettingsWindow()
            active = window
            load(window)
        }
    }) { Text(stringResource(R.string.uia_chat_settings_title)) }
    val window = active ?: return
    if (!props.current()) return
    LaunchedEffect(window) {
        while (true) delay(window.expire())
    }
    val asked = window.attempt ?: window.review
    fun dismiss() {
        when {
            window.writing -> Unit
            window.attempt != null -> {
                val sent = window.attempt?.sent == true
                window.dropAttempt()
                if (sent) window.show(R.string.uia_chat_settings_uncertain_reload)
            }
            window.review != null -> window.dropReview()
            window.pick != null -> window.pick = null
            else -> close()
        }
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_chat_settings_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_chat_settings_working else R.string.uia_management_check,
                    ))
                    return@Column
                }
                val wish = window.wish
                if (asked != null && wish != null) {
                    ChatSettingsQuestion(wish, asked, again = window.attempt != null)
                    if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    return@Column
                }
                window.notice?.let { notice ->
                    val revision = window.revision
                    Text(
                        if (revision == null) stringResource(notice)
                        else stringResource(notice, revision.toString()),
                    )
                }
                val enabled = props.idle()
                window.view?.let { page ->
                    val content = page.view ?: return@let
                    // A reader has no review and is offered no change.
                    val onWish: ((ChatSettingsWish) -> Unit)? =
                        if (content.writable && page.reply.review != null) { wish -> preview(window, wish) } else null
                    val pick = window.pick
                    if (pick != null && onWish != null) {
                        ChatSettingsChoices(content, pick, enabled, onWish)
                        return@Column
                    }
                    val policy = access.offeredFunctions().contains(MobilePersonalUiaFunction.POLICY)
                    ChatSettingsFacts(content, policy, enabled, onWish) { window.pick = it }
                }
                OutlinedButton(enabled = enabled, onClick = { load(window) }) {
                    Text(stringResource(R.string.uia_chat_settings_reload))
                }
            }
        },
        confirmButton = {
            if (asked != null) TextButton(
                enabled = window.running == null && props.idle() && props.canChange(),
                onClick = { apply(window, asked) },
            ) {
                Text(stringResource(
                    if (window.attempt != null) R.string.uia_chat_settings_again else R.string.uia_chat_settings_apply,
                ))
            }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = ::dismiss) {
                Text(stringResource(
                    if (asked != null || window.pick != null) R.string.directory_cancel else R.string.review_close,
                ))
            }
        },
    )
}

/** The previewed change, or the same change without an answer. */
@Composable
private fun ChatSettingsQuestion(wish: ChatSettingsWish, page: AssistantSettingsPage, again: Boolean) {
    if (again) Text(stringResource(
        if (page.sent) R.string.uia_chat_settings_uncertain else R.string.uia_chat_settings_not_sent,
    ))
    Text(stringResource(wish.title), style = MaterialTheme.typography.titleSmall)
    Text(wish.value())
    when (wish.change) {
        is Change.WorkerRoute -> Text(stringResource(R.string.uia_chat_settings_worker_note))
        is Change.ReflectionRoute -> Text(stringResource(R.string.uia_chat_settings_reflection_note))
        is Change.RevokeDisclosure -> Text(stringResource(R.string.uia_chat_settings_revoke_note))
        is Change.Tool -> if (wish.change.enabled) Text(stringResource(R.string.uia_chat_settings_tool_note))
        else -> Unit
    }
    val ending = (page.reply.result as? Result.Review)?.invalidates?.toInt() ?: 0
    if (ending > 0) Text(stringResource(R.string.uia_chat_settings_invalidates, ending))
}

@Composable
private fun ChatSettingsFacts(
    view: Result.View, policy: Boolean, enabled: Boolean, onWish: ((ChatSettingsWish) -> Unit)?,
    onPick: (ChatSettingsPick) -> Unit,
) {
    Text(stringResource(R.string.uia_chat_settings_limits), style = MaterialTheme.typography.titleSmall)
    ChatSettingsLimits(view.budget)
    if (policy) Text(stringResource(R.string.uia_chat_settings_policy))
    @Composable
    fun Setting(title: Int, value: String, pick: ChatSettingsPick) {
        HorizontalDivider()
        Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
        Text(value)
        if (onWish != null) TextButton(enabled = enabled, onClick = { onPick(pick) }) {
            Text(stringResource(R.string.uia_chat_settings_change))
        }
    }
    Setting(R.string.uia_chat_settings_worker, view.worker.chatSettingsText(), ChatSettingsPick.WORKER)
    Setting(R.string.uia_chat_settings_reflection, view.reflection.chatSettingsText(), ChatSettingsPick.REFLECTION)
    Setting(
        R.string.uia_chat_settings_purpose, stringResource(view.defaultPurpose.chatSettingsLabel()),
        ChatSettingsPick.PURPOSE,
    )
    Setting(
        R.string.uia_chat_settings_restriction, stringResource(view.restriction.chatSettingsLabel()),
        ChatSettingsPick.RESTRICTION,
    )
    HorizontalDivider()
    Text(stringResource(R.string.uia_chat_settings_context), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(view.workingContext.chatSettingsLabel()))
    // A missing approval is no switch.
    if (onWish != null && view.workingContext != WorkingContext.NOT_GRANTED) {
        val on = view.workingContext != WorkingContext.ON
        val label = if (on) R.string.uia_chat_settings_context_on else R.string.uia_chat_settings_context_off
        TextButton(enabled = enabled, onClick = {
            onWish(ChatSettingsWish(Change.WorkingContext(on), R.string.uia_chat_settings_context) {
                stringResource(label)
            })
        }) {
            Text(stringResource(
                if (on) R.string.uia_chat_settings_turn_on else R.string.uia_chat_settings_turn_off,
            ))
        }
    }
    HorizontalDivider()
    val tools = view.tools
    if (tools == null) Text(stringResource(R.string.uia_chat_settings_tools_unknown))
    tools?.forEach { tool ->
        val name = tool.kind.chatSettingsLabel()
        val on = !tool.enabled
        val label = if (on) R.string.uia_chat_settings_context_on else R.string.uia_chat_settings_context_off
        Text(stringResource(name), style = MaterialTheme.typography.titleSmall)
        Text(stringResource(
            if (tool.enabled) R.string.uia_chat_settings_context_on else R.string.uia_chat_settings_context_off,
        ))
        if (onWish != null) TextButton(enabled = enabled, onClick = {
            onWish(ChatSettingsWish(Change.Tool(tool.kind, on), name) { stringResource(label) })
        }) {
            Text(stringResource(
                if (on) R.string.uia_chat_settings_turn_on else R.string.uia_chat_settings_turn_off,
            ))
        }
    }
    HorizontalDivider()
    Text(stringResource(R.string.uia_chat_settings_disclosures), style = MaterialTheme.typography.titleSmall)
    if (view.disclosures.isEmpty()) Text(stringResource(R.string.uia_chat_settings_no_disclosures))
    view.disclosures.forEachIndexed { index, row ->
        ChatSettingsDisclosureFacts(row)
        if (onWish != null) TextButton(enabled = enabled, onClick = {
            onWish(ChatSettingsWish(Change.RevokeDisclosure(index.toUInt()), R.string.uia_chat_settings_revoke) {
                stringResource(row.kind.chatSettingsLabel())
            })
        }) { Text(stringResource(R.string.uia_chat_settings_revoke)) }
    }
    if (!view.writable) {
        HorizontalDivider()
        Text(stringResource(R.string.uia_chat_settings_read_only))
    }
}

/** Every other value of one setting. A choice only asks for a preview. */
@Composable
private fun ChatSettingsChoices(
    view: Result.View, pick: ChatSettingsPick, enabled: Boolean, onWish: (ChatSettingsWish) -> Unit,
) {
    val title = when (pick) {
        ChatSettingsPick.WORKER -> R.string.uia_chat_settings_worker
        ChatSettingsPick.REFLECTION -> R.string.uia_chat_settings_reflection
        ChatSettingsPick.PURPOSE -> R.string.uia_chat_settings_purpose
        ChatSettingsPick.RESTRICTION -> R.string.uia_chat_settings_restriction
    }
    val wishes = when (pick) {
        ChatSettingsPick.WORKER, ChatSettingsPick.REFLECTION -> {
            val worker = pick == ChatSettingsPick.WORKER
            val now = if (worker) view.worker else view.reflection
            val follow: Pair<UInt?, Route> = null to Route.FollowAssistant
            (listOf(follow) + view.choices.mapIndexed { index, route -> index.toUInt() to route })
                .filter { it.second != now }
                .map { (index, route) ->
                    val change = if (worker) Change.WorkerRoute(index) else Change.ReflectionRoute(index)
                    ChatSettingsWish(change, title) { route.chatSettingsText() }
                }
        }
        // Only these are resolved for an ordinary message.
        ChatSettingsPick.PURPOSE -> listOf(
            null, Purpose.CONVERSE, Purpose.EXPLAIN, Purpose.EXPLORE_IDEA, Purpose.DRAFT, Purpose.PLAN,
        ).filter { it != view.defaultPurpose }.map { purpose ->
            ChatSettingsWish(Change.DefaultPurpose(purpose), title) { stringResource(purpose.chatSettingsLabel()) }
        }
        ChatSettingsPick.RESTRICTION -> listOf(
            null, Restriction.READ_ONLY, Restriction.NO_TOOLS, Restriction.DISCUSS_ONLY,
        ).filter { it != view.restriction }.map { restriction ->
            ChatSettingsWish(Change.Restriction(restriction), title) { stringResource(restriction.chatSettingsLabel()) }
        }
    }
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
    wishes.forEach { wish ->
        OutlinedButton(enabled = enabled, onClick = { onWish(wish) }) { Text(wish.value()) }
    }
}

@Composable
private fun ChatSettingsDisclosureFacts(row: MobileChatSettingsDisclosure) {
    Text(stringResource(row.kind.chatSettingsLabel()))
    if (row.purposes.isNotEmpty()) {
        Text(row.purposes.map { stringResource(it.chatSettingsLabel()) }.joinToString(", "))
    }
    row.route?.let { Text(it.chatSettingsText()) }
    val expires = row.expiresAt
    Text(
        if (expires == null) stringResource(R.string.uia_chat_settings_until_revoked)
        else stringResource(R.string.uia_chat_settings_until, personalUiaTimestamp(expires)),
    )
    if (!row.current) Text(stringResource(R.string.uia_chat_settings_outdated))
}

/** A missing budget is not an empty one, and unknown is never zero. */
@Composable
private fun ChatSettingsLimits(budget: MobileChatSettingsBudget?) {
    if (budget == null) {
        Text(stringResource(R.string.uia_chat_settings_no_budget))
        return
    }
    Text(stringResource(R.string.uia_chat_settings_before_start))
    budget.rows.forEach { ChatSettingsLimit(it, budget.currency) }
    val resets = budget.resetsAt
    Text(
        if (resets == null) stringResource(R.string.uia_chat_settings_resets_unknown)
        else stringResource(R.string.uia_chat_settings_resets, personalUiaTimestamp(resets)),
    )
}

@Composable
private fun ChatSettingsLimit(row: MobileChatSettingsBudgetRow, currency: String?) {
    val unknown = stringResource(R.string.uia_chat_settings_unknown)
    fun show(value: ULong?) = value?.let { chatSettingsAmount(row.resource, it, currency) } ?: unknown
    val name = stringResource(row.resource.chatSettingsLabel())
    Text(
        if (row.limit == null) stringResource(
            R.string.uia_chat_settings_unlimited, name, show(row.used), show(row.reserved),
        ) else stringResource(
            R.string.uia_chat_settings_limited, name, show(row.limit), show(row.used), show(row.reserved),
            show(row.remaining),
        ),
    )
}

/** The cost arrives in millionths. An unknown currency stays visible as such. */
internal fun chatSettingsAmount(resource: Resource, value: ULong, currency: String?): String = when (resource) {
    Resource.WALL_SECONDS -> "$value s"
    Resource.COST -> {
        val exact = BigDecimal(value.toString()).movePointLeft(6).stripTrailingZeros()
        "${(if (exact.scale() < 2) exact.setScale(2) else exact).toPlainString()} ${currency ?: "?"}"
    }
    Resource.TOKENS, Resource.WEB_REQUESTS, Resource.WAKES, Resource.CONCURRENCY -> value.toString()
}

@Composable
private fun Route.chatSettingsText(): String = when (this) {
    Route.FollowAssistant -> stringResource(R.string.uia_chat_settings_follow)
    is Route.Model -> stringResource(
        R.string.personal_uia_settings_choice, provider, model,
        effort ?: stringResource(R.string.personal_uia_settings_default),
    )
}

/** Null lets the rules of the coordinator choose. */
internal fun Purpose?.chatSettingsLabel(): Int = when (this) {
    null -> R.string.uia_chat_settings_purpose_auto
    Purpose.CONVERSE -> R.string.uia_chat_settings_purpose_converse
    Purpose.EXPLAIN -> R.string.uia_chat_settings_purpose_explain
    Purpose.EXPLORE_IDEA -> R.string.uia_chat_settings_purpose_explore
    Purpose.DRAFT -> R.string.uia_chat_settings_purpose_draft
    Purpose.PLAN -> R.string.uia_chat_settings_purpose_plan
    Purpose.RESEARCH, Purpose.RECALL, Purpose.EXECUTE, Purpose.FOLLOW_UP, Purpose.REFLECT, Purpose.REPORT, Purpose.SETUP ->
        R.string.uia_chat_settings_purpose_other
}

internal fun Restriction?.chatSettingsLabel(): Int = when (this) {
    null -> R.string.uia_chat_settings_restriction_none
    Restriction.READ_ONLY -> R.string.uia_chat_settings_restriction_read
    Restriction.NO_TOOLS -> R.string.uia_chat_settings_restriction_tools
    Restriction.DISCUSS_ONLY -> R.string.uia_chat_settings_restriction_discuss
}

internal fun WorkingContext.chatSettingsLabel(): Int = when (this) {
    WorkingContext.NOT_GRANTED -> R.string.uia_chat_settings_context_missing
    WorkingContext.OFF -> R.string.uia_chat_settings_context_off
    WorkingContext.ON -> R.string.uia_chat_settings_context_on
}

internal fun DisclosureKind.chatSettingsLabel(): Int = when (this) {
    DisclosureKind.PERSONA -> R.string.uia_chat_settings_kind_persona
    DisclosureKind.WORKING_CONTEXT -> R.string.uia_chat_settings_context
    DisclosureKind.MEMORY -> R.string.uia_chat_settings_kind_memory
}

internal fun Resource.chatSettingsLabel(): Int = when (this) {
    Resource.TOKENS -> R.string.uia_chat_settings_resource_tokens
    Resource.WALL_SECONDS -> R.string.uia_chat_settings_resource_time
    Resource.COST -> R.string.uia_chat_settings_resource_cost
    Resource.WEB_REQUESTS -> R.string.uia_chat_settings_resource_web
    Resource.WAKES -> R.string.uia_chat_settings_resource_wakes
    Resource.CONCURRENCY -> R.string.uia_chat_settings_resource_parallel
}

internal fun Refusal.chatSettingsLabel(): Int = when (this) {
    Refusal.CHOICE_NOT_OFFERED -> R.string.uia_chat_settings_refused_choice
    Refusal.NOT_GRANTED -> R.string.uia_chat_settings_refused_grant
    Refusal.NOT_SUPPORTED -> R.string.uia_chat_settings_refused_value
}

private fun MobileChatToolClass.chatSettingsLabel(): Int = when (this) {
    MobileChatToolClass.STATUS -> R.string.uia_chat_settings_tool_status
    MobileChatToolClass.SESSIONS -> R.string.uia_chat_settings_tool_sessions
    MobileChatToolClass.WEB -> R.string.uia_chat_settings_tool_web
    MobileChatToolClass.WORK -> R.string.uia_chat_settings_tool_work
    MobileChatToolClass.PROPOSALS -> R.string.uia_chat_settings_tool_proposals
    MobileChatToolClass.HOST_FILES -> R.string.uia_chat_settings_tool_host_files
    MobileChatToolClass.HOST_COMMANDS -> R.string.uia_chat_settings_tool_host_commands
}
