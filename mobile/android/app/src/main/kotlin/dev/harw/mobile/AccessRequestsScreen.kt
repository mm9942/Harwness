package dev.harw.mobile

import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.icu.text.MeasureFormat
import android.icu.util.Measure
import android.icu.util.MeasureUnit
import android.provider.Settings
import androidx.activity.compose.BackHandler
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.time.DateTimeException
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileDeviceAccessAsk
import uniffi.harw_mobile_ffi.MobileDeviceAccessAssistant
import uniffi.harw_mobile_ffi.MobileDeviceAccessChoice
import uniffi.harw_mobile_ffi.MobileDeviceAccessDecidedBy
import uniffi.harw_mobile_ffi.MobileDeviceAccessDecision
import uniffi.harw_mobile_ffi.MobileDeviceAccessEnd
import uniffi.harw_mobile_ffi.MobileDeviceAccessFailure
import uniffi.harw_mobile_ffi.MobileDeviceAccessKind
import uniffi.harw_mobile_ffi.MobileDeviceAccessPage
import uniffi.harw_mobile_ffi.MobileDeviceAccessRequest
import uniffi.harw_mobile_ffi.MobileDeviceAccessReview
import uniffi.harw_mobile_ffi.MobileDeviceAccessRight
import uniffi.harw_mobile_ffi.MobileDeviceAccessState
import uniffi.harw_mobile_ffi.MobileDeviceAccessTerm
import uniffi.harw_mobile_ffi.MobileTier

private const val AccessReloadMs = 30_000L
private const val AccessDaySeconds = 86_400L

/** Title and decision for the platform's own prompt, then what [AccessAuthentication] gets. */
internal typealias AccessConfirm =
    (title: String, label: String, onAbandoned: () -> Unit, result: (String?) -> Unit) -> Unit

// Rules without any view

/** Rights that are useless without others. The server refuses them alone. */
private fun neededRights(right: MobileDeviceAccessRight): Set<MobileDeviceAccessRight> = when (right) {
    MobileDeviceAccessRight.SEND_MESSAGE -> setOf(MobileDeviceAccessRight.READ_CONVERSATION)
    MobileDeviceAccessRight.CONFIGURE,
    MobileDeviceAccessRight.MANAGE_DEVICES,
    -> setOf(MobileDeviceAccessRight.READ_CONVERSATION, MobileDeviceAccessRight.SEND_MESSAGE)
    MobileDeviceAccessRight.DELEGATE_TASKS,
    MobileDeviceAccessRight.STEER_TASKS,
    MobileDeviceAccessRight.CANCEL_TASKS,
    -> setOf(
        MobileDeviceAccessRight.READ_CONVERSATION, MobileDeviceAccessRight.SEND_MESSAGE,
        MobileDeviceAccessRight.OBSERVE_ACTIVITY,
    )
    MobileDeviceAccessRight.DISCOVER,
    MobileDeviceAccessRight.READ_CONVERSATION,
    MobileDeviceAccessRight.OBSERVE_ACTIVITY,
    MobileDeviceAccessRight.MANAGE_MEMORY,
    MobileDeviceAccessRight.MANAGE_TRIGGERS,
    MobileDeviceAccessRight.READ_PERSONA_REVISION,
    MobileDeviceAccessRight.MANAGE_LIFECYCLE,
    -> emptySet()
}

/** Never adds a right that is not in [shown]. Removing a right also removes what depends on it. */
internal fun toggleAccessRight(
    chosen: Set<MobileDeviceAccessRight>, right: MobileDeviceAccessRight, shown: List<MobileDeviceAccessRight>,
): Set<MobileDeviceAccessRight> = when (right) {
    MobileDeviceAccessRight.DISCOVER -> chosen
    in chosen -> chosen.filterTo(mutableSetOf()) { it != right && right !in neededRights(it) }
    else -> {
        val added = neededRights(right) + right
        if (shown.containsAll(added)) chosen + added else chosen
    }
}

internal enum class AccessReviewField { Term, Role, Approvals, Assistant, Right }

internal sealed interface AccessValue {
    /** The device has nothing yet. */
    data object New : AccessValue
    /** The server cannot describe the present access as an approval. */
    data object Unknown : AccessValue
    data object None : AccessValue
    data class Lasts(val term: MobileDeviceAccessTerm) : AccessValue
    data class Until(val end: MobileDeviceAccessEnd) : AccessValue
    data class Tier(val role: MobileTier) : AccessValue
    data class Flag(val on: Boolean) : AccessValue
    data class Assistant(val name: String, val instance: String) : AccessValue
}

/** [changed] is null when the present value is not known. */
internal data class AccessReviewRow(
    val field: AccessReviewField,
    val before: AccessValue,
    val after: AccessValue,
    val changed: Boolean?,
    val right: MobileDeviceAccessRight? = null,
)

/** Every value of an approval beside the present one. Empty for a refusal, which changes nothing. */
internal fun accessReviewRows(review: MobileDeviceAccessReview): List<AccessReviewRow> {
    val after = (review.after as? MobileDeviceAccessChoice.Approve)?.approval ?: return emptyList()
    val request = review.request
    val before = review.before
    val missing = if (request.kind == MobileDeviceAccessKind.JOIN) AccessValue.New else AccessValue.Unknown
    fun row(field: AccessReviewField, old: AccessValue, new: AccessValue, right: MobileDeviceAccessRight? = null) =
        AccessReviewRow(
            field, old, new,
            changed = when (old) {
                AccessValue.Unknown -> null
                AccessValue.New -> true
                else -> old != new
            },
            right = right,
        )

    val untilRevoked = after.term == MobileDeviceAccessTerm.UntilRevoked
    val oldEnd = request.currentEnd
    val rows = mutableListOf(
        // A new duration starts now, so only "until revoked" can stay the same.
        AccessReviewRow(
            AccessReviewField.Term,
            before = oldEnd?.let { AccessValue.Until(it) } ?: before?.let { AccessValue.Lasts(it.term) } ?: missing,
            after = AccessValue.Lasts(after.term),
            changed = when {
                oldEnd != null -> !(untilRevoked && oldEnd == MobileDeviceAccessEnd.UntilRevoked)
                before != null -> before.term != after.term
                missing == AccessValue.New -> true
                else -> null
            },
        ),
    )
    // The request knows the present role even when the rest cannot be described.
    val oldRole = (before?.role ?: request.currentRole)?.let { AccessValue.Tier(it) } ?: missing
    // Without a role in the approval the device keeps the one it has.
    rows += row(AccessReviewField.Role, oldRole, after.role?.let { AccessValue.Tier(it) } ?: oldRole)
    rows += row(
        AccessReviewField.Approvals,
        before?.let { AccessValue.Flag(it.approvals) } ?: missing, AccessValue.Flag(after.approvals),
    )
    val oldAssistant = before?.assistant
    val newAssistant = after.assistant
    fun assistant(value: MobileDeviceAccessAssistant?) =
        value?.let { AccessValue.Assistant(it.name, it.instance) } ?: AccessValue.None
    // A described role request says nothing about an assistant access that may exist besides it.
    val besides = if (before != null && oldAssistant == null) AccessValue.Unknown else missing
    rows += row(
        AccessReviewField.Assistant,
        oldAssistant?.let(::assistant) ?: besides, assistant(newAssistant),
    )
    if (newAssistant != null) {
        val rights = (oldAssistant?.permissions.orEmpty() + newAssistant.permissions +
            request.assistant?.permissions.orEmpty()).distinct().sorted()
        for (right in rights) rows += row(
            AccessReviewField.Right,
            oldAssistant?.let { AccessValue.Flag(right in it.permissions) } ?: besides,
            AccessValue.Flag(right in newAssistant.permissions), right,
        )
    }
    return rows
}

internal data class AccessDeviceAssistant(val instance: String, val name: String, val end: MobileDeviceAccessEnd)

internal data class AccessDevice(
    val node: String,
    val device: String,
    val label: String,
    val role: MobileTier?,
    /** Null when no request says it. */
    val roleEnd: MobileDeviceAccessEnd?,
    val assistants: List<AccessDeviceAssistant>,
)

private fun MobileDeviceAccessRequest.appliedApproval() = decision?.takeIf { state == MobileDeviceAccessState.APPLIED }
    ?.let { it.choice as? MobileDeviceAccessChoice.Approve }?.approval

/**
 * The server has no list of devices. This is what the requests say, newest first: an approval that was
 * carried out, or the access a device had when it asked.
 */
internal fun accessDevices(requests: List<MobileDeviceAccessRequest>): List<AccessDevice> =
    requests.groupBy { it.node }.mapNotNull { (node, all) ->
        val rows = all.sortedByDescending { row ->
            row.decision?.takeIf { row.appliedApproval() != null }?.atUnix ?: row.createdUnix
        }
        var role: Pair<MobileTier, MobileDeviceAccessEnd?>? = null
        val assistants = LinkedHashMap<String, AccessDeviceAssistant>()
        for (row in rows) {
            val approval = row.appliedApproval()
            val given = approval?.role
            val present = row.currentRole
            if (role == null) role = when {
                given != null -> given to row.decision?.end
                present != null -> present to row.currentEnd.takeIf {
                    row.kind == MobileDeviceAccessKind.ROLE || row.assistant == null
                }
                else -> null
            }
            val granted = approval?.assistant
            val grantedEnd = row.decision?.end
            val shown = row.assistant
            val shownEnd = row.currentEnd
            if (granted != null && grantedEnd != null) {
                assistants.putIfAbsent(granted.instance, AccessDeviceAssistant(granted.instance, granted.name, grantedEnd))
            } else if (shown != null && shownEnd != null && row.kind != MobileDeviceAccessKind.ROLE) {
                assistants.putIfAbsent(shown.instance, AccessDeviceAssistant(shown.instance, shown.name, shownEnd))
            }
        }
        val newest = rows.first()
        if (role == null && assistants.isEmpty()) null
        else AccessDevice(node, newest.device, newest.label, role?.first, role?.second, assistants.values.toList())
    }

internal enum class AccessAskKind(@StringRes val text: Int) {
    Chat(R.string.device_access_ask_chat),
    Extend(R.string.device_access_ask_extend),
    LongerRole(R.string.device_access_ask_role_longer),
    Role(R.string.device_access_ask_role),
}

internal data class AccessAskOption(
    val kind: AccessAskKind,
    val ask: MobileDeviceAccessAsk,
    val name: String? = null,
    val role: MobileTier? = null,
    val rights: List<MobileDeviceAccessRight> = emptyList(),
)

private val ChatRights = listOf(
    MobileDeviceAccessRight.DISCOVER, MobileDeviceAccessRight.READ_CONVERSATION, MobileDeviceAccessRight.SEND_MESSAGE,
)

/** What this phone can sensibly ask for. An owner device keeps its role until revoked. */
internal fun accessAskOptions(page: MobileDeviceAccessPage): List<AccessAskOption> = buildList {
    if (page.ownAssistants.isEmpty()) {
        add(AccessAskOption(AccessAskKind.Chat, MobileDeviceAccessAsk.Assistant(null, ChatRights), rights = ChatRights))
    }
    for (own in page.ownAssistants) if (own.end is MobileDeviceAccessEnd.At) {
        val assistant = own.assistant
        add(
            AccessAskOption(
                AccessAskKind.Extend, MobileDeviceAccessAsk.Assistant(assistant.instance, assistant.permissions),
                name = assistant.name, rights = assistant.permissions,
            ),
        )
    }
    if (page.ownRole == MobileTier.OWNER) return@buildList
    if (page.ownRoleEnd is MobileDeviceAccessEnd.At) {
        add(AccessAskOption(AccessAskKind.LongerRole, MobileDeviceAccessAsk.Role(page.ownRole), role = page.ownRole))
    }
    for (role in AddDeviceRoles) if (role != page.ownRole) {
        add(AccessAskOption(AccessAskKind.Role, MobileDeviceAccessAsk.Role(role), role = role))
    }
}

// Texts

@StringRes
internal fun accessKindText(kind: MobileDeviceAccessKind): Int = when (kind) {
    MobileDeviceAccessKind.RENEWAL -> R.string.device_access_kind_renewal
    MobileDeviceAccessKind.ACCESS -> R.string.device_access_kind_access
    MobileDeviceAccessKind.ROLE -> R.string.device_access_kind_role
    MobileDeviceAccessKind.JOIN -> R.string.device_access_kind_join
}

@StringRes
internal fun accessStateText(state: MobileDeviceAccessState): Int = when (state) {
    MobileDeviceAccessState.OPEN -> R.string.device_access_state_open
    MobileDeviceAccessState.APPLYING -> R.string.device_access_state_applying
    MobileDeviceAccessState.APPLIED -> R.string.device_access_state_applied
    MobileDeviceAccessState.REFUSED -> R.string.device_access_state_refused
    MobileDeviceAccessState.SUPERSEDED -> R.string.device_access_state_superseded
    MobileDeviceAccessState.LAPSED -> R.string.device_access_state_lapsed
    MobileDeviceAccessState.FAILED -> R.string.device_access_state_failed
}

@StringRes
internal fun accessRightText(right: MobileDeviceAccessRight): Int = when (right) {
    MobileDeviceAccessRight.DISCOVER -> R.string.device_access_right_discover
    MobileDeviceAccessRight.READ_CONVERSATION -> R.string.device_access_right_read
    MobileDeviceAccessRight.SEND_MESSAGE -> R.string.device_access_right_send
    MobileDeviceAccessRight.CONFIGURE -> R.string.device_access_right_configure
    MobileDeviceAccessRight.OBSERVE_ACTIVITY -> R.string.device_access_right_observe
    MobileDeviceAccessRight.STEER_TASKS -> R.string.device_access_right_steer
    MobileDeviceAccessRight.DELEGATE_TASKS -> R.string.device_access_right_delegate
    MobileDeviceAccessRight.CANCEL_TASKS -> R.string.device_access_right_cancel
    MobileDeviceAccessRight.MANAGE_MEMORY -> R.string.device_access_right_memory
    MobileDeviceAccessRight.MANAGE_DEVICES -> R.string.device_access_right_devices
    MobileDeviceAccessRight.MANAGE_TRIGGERS -> R.string.device_access_right_triggers
    MobileDeviceAccessRight.READ_PERSONA_REVISION -> R.string.device_access_right_persona
    MobileDeviceAccessRight.MANAGE_LIFECYCLE -> R.string.device_access_right_lifecycle
}

@StringRes
internal fun accessFailureText(failure: MobileDeviceAccessFailure): Int = when (failure) {
    MobileDeviceAccessFailure.SUBJECT_CHANGED -> R.string.device_access_failure_changed
    MobileDeviceAccessFailure.REVOKED -> R.string.device_access_failure_revoked
    MobileDeviceAccessFailure.RESTART_REQUIRED -> R.string.device_access_failure_restart
    MobileDeviceAccessFailure.STORAGE -> R.string.device_access_failure_storage
    MobileDeviceAccessFailure.INTERNAL -> R.string.device_access_failure_internal
}

@StringRes
private fun accessFieldText(field: AccessReviewField): Int = when (field) {
    AccessReviewField.Term -> R.string.device_access_end
    AccessReviewField.Role -> R.string.device_access_role
    AccessReviewField.Approvals -> R.string.device_access_approvals_label
    AccessReviewField.Assistant -> R.string.device_access_assistant
    AccessReviewField.Right -> R.string.device_access_rights
}

@StringRes
private fun accessRoleNote(role: MobileTier): Int = when (role) {
    MobileTier.OBSERVER -> R.string.device_join_role_observer
    MobileTier.OPERATOR -> R.string.device_join_role_operator
    MobileTier.MAINTAINER -> R.string.device_join_role_maintainer
    MobileTier.OWNER -> R.string.device_access_owner_term
}

internal fun accessTermText(term: MobileDeviceAccessTerm, locale: Locale, untilRevoked: String): String {
    val seconds = when (term) {
        is MobileDeviceAccessTerm.Seconds -> term.secs.toLong()
        is MobileDeviceAccessTerm.UntilRevoked -> return untilRevoked
    }
    val parts = listOf(
        seconds / AccessDaySeconds to MeasureUnit.DAY,
        seconds % AccessDaySeconds / 3600 to MeasureUnit.HOUR,
        seconds % 3600 / 60 to MeasureUnit.MINUTE,
        seconds % 60 to MeasureUnit.SECOND,
    ).filter { it.first > 0 }.map { (amount, unit) -> Measure(amount, unit) }
    return MeasureFormat.getInstance(locale, MeasureFormat.FormatWidth.WIDE).formatMeasures(*parts.toTypedArray())
}

/** Null for a time that no calendar can show. */
internal fun accessTimeText(unix: Long, locale: Locale, zone: ZoneId): String? = try {
    DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.SHORT).withLocale(locale)
        .format(Instant.ofEpochSecond(unix).atZone(zone))
} catch (_: DateTimeException) {
    null
}

@Composable
internal fun accessTime(unix: Long): String =
    accessTimeText(unix, LocalConfiguration.current.locales[0], ZoneId.systemDefault())
        ?: stringResource(R.string.device_access_end_unknown)

/** The end of this phone's access, once the server has refused it because of that. */
@Composable
internal fun rememberAccessEnd(state: WorkspaceState): Long? {
    val context = LocalContext.current
    var end by remember { mutableStateOf<Long?>(null) }
    LaunchedEffect(context, state.phase, state.profileVisit(), state.deviceNodeId) {
        end = null
        end = withContext(Dispatchers.IO) { knownAccessEnd(context, state) }
    }
    return end
}

@Composable
private fun accessTerm(term: MobileDeviceAccessTerm): String = accessTermText(
    term, LocalConfiguration.current.locales[0], stringResource(R.string.device_join_until_revoked),
)

@Composable
private fun accessEnd(end: MobileDeviceAccessEnd?): String = when (end) {
    null -> stringResource(R.string.device_access_end_unknown)
    is MobileDeviceAccessEnd.UntilRevoked -> stringResource(R.string.device_join_until_revoked)
    is MobileDeviceAccessEnd.At -> {
        val time = accessTime(end.unix)
        if (end.unix <= System.currentTimeMillis() / 1000L) stringResource(R.string.device_access_role_ended, time) else time
    }
}

@Composable
private fun yesNo(value: Boolean): String =
    stringResource(if (value) R.string.device_access_yes else R.string.device_access_no)

@Composable
private fun accessValue(value: AccessValue): String = when (value) {
    AccessValue.New -> stringResource(R.string.device_access_before_new)
    AccessValue.Unknown -> stringResource(R.string.device_access_before_unknown)
    AccessValue.None -> stringResource(R.string.device_access_none)
    is AccessValue.Lasts -> accessTerm(value.term)
    is AccessValue.Until -> accessEnd(value.end)
    is AccessValue.Tier -> stringResource(value.role.workspaceLabel())
    is AccessValue.Flag -> yesNo(value.on)
    is AccessValue.Assistant -> value.name + "\n" + value.instance
}

@Composable
private fun deviceName(request: MobileDeviceAccessRequest): String =
    shownDeviceName(request.label).ifEmpty { request.device }

@Composable
private fun AccessNoteText(note: AccessNote) {
    Column(
        Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        note.literal?.let { StatusMessage(it, error = note.error) }
        for (text in note.texts) StatusMessage(stringResource(text), error = note.error)
    }
}

@Composable
private fun AccessWorking(@StringRes text: Int) {
    Column(Modifier.semantics { liveRegion = LiveRegionMode.Polite }) { JoinWorking(text) }
}

@Composable
private fun AccessHeading(@StringRes text: Int) {
    Text(
        stringResource(text), Modifier.semantics { heading() },
        style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold,
    )
}

@Composable
private fun AccessCard(onClick: (() -> Unit)? = null, content: @Composable () -> Unit) {
    val inside: @Composable () -> Unit = {
        Column(Modifier.fillMaxWidth().padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) { content() }
    }
    val shape = RoundedCornerShape(14.dp)
    val color = MaterialTheme.colorScheme.surfaceContainer
    if (onClick == null) Surface(Modifier.fillMaxWidth(), shape = shape, color = color, content = inside)
    else Surface(onClick = onClick, modifier = Modifier.fillMaxWidth(), shape = shape, color = color, content = inside)
}

// The screen

/**
 * Device requests of the connected server. Nothing is decided by one tap: the exact effect is shown first,
 * and [confirm] asks for biometrics or the screen lock.
 */
@Composable
internal fun AccessRequestsScreen(
    model: AccessRequestsModel,
    connection: HarwConnection,
    confirm: AccessConfirm,
    ready: suspend () -> Boolean,
    onClose: () -> Unit,
    onConnect: () -> Unit,
) {
    val state by connection.state.collectAsState()
    val list by model.list.collectAsState()
    val detail by model.detail.collectAsState()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val adding by model.adding.collectAsState()
    val visit = state.profileVisit()

    LaunchedEffect(model, visit, state.profile, state.online, state.generation) {
        model.checkSource()
        if (!state.online) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            model.reload()
            while (true) {
                delay(AccessReloadMs)
                model.reload(force = false)
            }
        }
    }
    fun back() {
        if (adding) model.showAdding(false) else if (!model.back()) onClose()
    }
    BackHandler(onBack = ::back)

    if (adding) {
        // Brings its own header and scrolling.
        AddDeviceFlow(
            connection, onClose = { model.showAdding(false) },
            onProposed = { id, approval ->
                // A notice opened just now goes first. The new request stays in the list.
                if (model.adding.value) {
                    model.showAdding(false)
                    model.proposed(id, approval)
                }
            },
        )
        return
    }
    val open = detail
    val reviewed = when (val step = open?.step) {
        is AccessStep.Reviewed -> step.review
        is AccessStep.Confirming -> step.review
        else -> null
    }
    val title = when {
        reviewed != null -> R.string.device_access_review_title
        open != null -> R.string.device_access_detail_title
        else -> R.string.device_access_entry_devices
    }
    // Kept here, so that going back from the review finds the same choice.
    val request = open?.request
    var selection by remember(request?.id, request?.revision) { mutableStateOf(request?.let(::accessSelection)) }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(stringResource(title), onBack = ::back) {}
        key(open?.id, reviewed != null) {
            Column(
                Modifier.weight(1f).fillMaxWidth().verticalScroll(rememberScrollState())
                    .padding(horizontal = pageInset, vertical = 16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                if (!state.online) AccessOffline(state, onConnect)
                when {
                    open == null -> AccessListView(model, state, list, confirm, ready, onAdd = { model.showAdding(true) })
                    reviewed != null -> AccessReviewView(model, open, reviewed, confirm, ready)
                    else -> AccessDetailView(
                        model, open,
                        blocked = when (val current = list) {
                            AccessList.Loading -> R.string.device_access_loading
                            is AccessList.Failed -> current.text
                            is AccessList.Ready -> if (current.page.owner) null else R.string.device_access_not_owner
                        },
                        ownNode = state.deviceNodeId,
                        selection = selection, onSelect = { selection = it },
                    )
                }
            }
        }
    }
}

@Composable
private fun AccessOffline(state: WorkspaceState, onConnect: () -> Unit) {
    if (state.hasConnection || state.setupPending) {
        AccessWorking(if (state.setupPending) R.string.device_access_loading else R.string.notification_connecting)
        return
    }
    StatusMessage(stringResource(R.string.device_access_offline))
    state.setupError?.let { StatusMessage(it, error = true) }
    val ended = rememberAccessEnd(state)
    if (ended != null) StatusMessage(stringResource(R.string.device_access_ended, accessTime(ended)), error = true)
    else state.detail?.let { StatusMessage(it, error = true) }
    Button(onClick = onConnect, enabled = state.canSetUp && state.profileReady && !state.stopping) {
        Text(stringResource(R.string.device_access_connect))
    }
}

@Composable
private fun AccessListView(
    model: AccessRequestsModel,
    state: WorkspaceState,
    list: AccessList,
    confirm: AccessConfirm,
    ready: suspend () -> Boolean,
    onAdd: () -> Unit,
) {
    val note by model.note.collectAsState()
    val refreshing by model.refreshing.collectAsState()
    note?.let { AccessNoteText(it) }
    // Rows of an earlier connection could be mistaken for the present state.
    if (!state.online) return
    when (list) {
        AccessList.Loading -> AccessWorking(R.string.device_access_loading)
        is AccessList.Failed -> {
            Column(Modifier.semantics { liveRegion = LiveRegionMode.Polite }) {
                StatusMessage(stringResource(list.text), error = true)
            }
            OutlinedButton(onClick = { model.reload() }, enabled = !refreshing) {
                Text(stringResource(R.string.connection_setup_retry))
            }
        }
        is AccessList.Ready -> {
            if (!list.complete) StatusMessage(stringResource(R.string.device_access_incomplete), error = true)
            if (list.page.owner) OwnerList(model, list.page, confirm, ready, onAdd) else OwnAccess(model, list.page)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                if (!list.complete) OutlinedButton(onClick = model::more, enabled = !refreshing) {
                    Text(stringResource(R.string.device_access_more))
                }
                OutlinedButton(onClick = { model.reload() }, enabled = !refreshing) {
                    Text(stringResource(R.string.device_access_refresh))
                }
            }
        }
    }
}

@Composable
private fun OwnerList(
    model: AccessRequestsModel,
    page: MobileDeviceAccessPage,
    confirm: AccessConfirm,
    ready: suspend () -> Boolean,
    onAdd: () -> Unit,
) {
    val (open, decided) = page.requests.partition {
        it.state == MobileDeviceAccessState.OPEN || it.state == MobileDeviceAccessState.APPLYING
    }
    Button(onClick = onAdd) { Text(stringResource(R.string.device_access_add)) }
    NoticesOff()
    StatusMessage(stringResource(R.string.device_access_background_note))

    AccessHeading(R.string.device_access_open_heading)
    if (open.isEmpty()) Text(stringResource(R.string.device_access_empty), style = MaterialTheme.typography.bodyMedium)
    for (request in open) RequestCard(request) { model.open(request.id) }

    AccessHeading(R.string.device_access_devices_heading)
    val devices = remember(page) { accessDevices(page.requests) }
    if (devices.isEmpty()) Text(stringResource(R.string.device_access_no_devices), style = MaterialTheme.typography.bodyMedium)
    for (device in devices) DeviceCard(device)
    StatusMessage(stringResource(R.string.device_access_devices_note))

    DefaultTerms(model, page, confirm, ready)

    AccessHeading(R.string.device_access_decided_heading)
    if (decided.isEmpty()) Text(stringResource(R.string.device_access_no_decisions), style = MaterialTheme.typography.bodyMedium)
    for (request in decided) RequestCard(request) { model.open(request.id) }
}

@Composable
private fun NoticesOff() {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var available by remember { mutableStateOf(true) }
    LaunchedEffect(context, lifecycle) {
        val manager = context.getSystemService(NotificationManager::class.java) ?: return@LaunchedEffect
        installAccessRequestChannel(context.harwDisplayContext(), manager)
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) { available = accessNotificationsAvailable(manager) }
    }
    if (available) return
    StatusMessage(stringResource(R.string.device_access_notices_off), error = true)
    OutlinedButton(onClick = { openNoticeSettings(context) }) {
        Text(stringResource(R.string.device_access_notices_settings))
    }
}

private fun openNoticeSettings(context: Context) {
    try {
        context.startActivity(
            Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, context.packageName),
        )
    } catch (_: Exception) {
        // The hint stays visible.
    }
}

@Composable
private fun RequestCard(request: MobileDeviceAccessRequest, onOpen: () -> Unit) {
    AccessCard(onClick = onOpen) {
        Text(deviceName(request), style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
        Text(stringResource(accessKindText(request.kind)), style = MaterialTheme.typography.bodyMedium)
        JoinDetail(stringResource(R.string.device_access_state), stringResource(accessStateText(request.state)))
        val decision = request.decision
        if (decision == null) JoinDetail(stringResource(R.string.device_access_created), accessTime(request.createdUnix))
        else JoinDetail(stringResource(R.string.device_access_decided), accessTime(decision.atUnix))
    }
}

@Composable
private fun DeviceCard(device: AccessDevice) {
    AccessCard {
        Text(
            shownDeviceName(device.label).ifEmpty { device.device },
            style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold,
        )
        JoinDetail(stringResource(R.string.device_join_device_id), device.device, mono = true)
        device.role?.let { role ->
            JoinDetail(stringResource(R.string.device_access_role), stringResource(role.workspaceLabel()))
            JoinDetail(stringResource(R.string.device_access_end), accessEnd(device.roleEnd))
        }
        for (assistant in device.assistants) {
            JoinDetail(stringResource(R.string.device_access_assistant), assistant.name)
            JoinDetail(stringResource(R.string.device_access_assistant_end), accessEnd(assistant.end))
        }
    }
}

@Composable
private fun TermChips(
    terms: List<MobileDeviceAccessTerm>, chosen: MobileDeviceAccessTerm, enabled: Boolean,
    onChoose: (MobileDeviceAccessTerm) -> Unit,
) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        for (term in terms) FilterChip(
            selected = term == chosen, enabled = enabled, onClick = { onChoose(term) },
            label = { Text(accessTerm(term)) },
        )
    }
}

@Composable
private fun DefaultTerms(
    model: AccessRequestsModel, page: MobileDeviceAccessPage, confirm: AccessConfirm, ready: suspend () -> Boolean,
) {
    val changing by model.changingDefault.collectAsState()
    var editing by remember { mutableStateOf<MobileTier?>(null) }
    AccessHeading(R.string.device_access_defaults_heading)
    for (role in AddDeviceRoles) {
        val term = page.defaults.firstOrNull { it.role == role }?.term
        Row(
            Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                JoinDetail(
                    stringResource(role.workspaceLabel()),
                    term?.let { accessTerm(it) } ?: stringResource(R.string.device_access_end_unknown),
                )
            }
            OutlinedButton(onClick = { editing = role }, enabled = !changing) {
                Text(stringResource(R.string.device_access_default_change))
            }
        }
    }
    Text(stringResource(R.string.device_access_owner_term), style = MaterialTheme.typography.bodySmall)
    if (changing) AccessWorking(R.string.device_access_sending)

    val role = editing ?: return
    val present = addDeviceDefault(page.defaults, role)
    var chosen by remember(role) { mutableStateOf(present) }
    val title = stringResource(R.string.device_access_default_title)
    val label = stringResource(role.workspaceLabel()) + ": " + accessTerm(chosen)
    AlertDialog(
        onDismissRequest = { editing = null },
        title = { Text(title) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(stringResource(role.workspaceLabel()), style = MaterialTheme.typography.titleSmall)
                TermChips(addDeviceTerms(present), chosen, enabled = true) { chosen = it }
            }
        },
        confirmButton = {
            Button(onClick = {
                editing = null
                model.changeDefault(page, role, chosen, ready) { onAbandoned, result ->
                    confirm(title, label, onAbandoned, result)
                }
            }) { Text(stringResource(R.string.device_access_default_confirm)) }
        },
        dismissButton = {
            TextButton(onClick = { editing = null }) { Text(stringResource(android.R.string.cancel)) }
        },
    )
}

@Composable
private fun OwnAccess(model: AccessRequestsModel, page: MobileDeviceAccessPage) {
    val asking by model.asking.collectAsState()
    var chosen by remember { mutableStateOf<AccessAskOption?>(null) }
    StatusMessage(stringResource(R.string.device_access_not_owner))
    AccessHeading(R.string.device_access_own_heading)
    AccessCard {
        JoinDetail(stringResource(R.string.device_access_own_role), stringResource(page.ownRole.workspaceLabel()))
        JoinDetail(stringResource(R.string.device_access_own_end), accessEnd(page.ownRoleEnd))
    }
    for (own in page.ownAssistants) AccessCard {
        JoinDetail(stringResource(R.string.device_access_assistant), own.assistant.name)
        RightsList(own.assistant.permissions)
        JoinDetail(stringResource(R.string.device_access_end), accessEnd(own.end))
    }

    AccessHeading(R.string.device_access_ask)
    for (option in accessAskOptions(page)) {
        OutlinedButton(onClick = { chosen = option }, enabled = asking == AccessAsking.Ready) { Text(askText(option)) }
    }
    if (asking == AccessAsking.Sending) AccessWorking(R.string.device_access_sending)

    AccessHeading(R.string.device_access_own_requests)
    if (page.requests.isEmpty()) {
        Text(stringResource(R.string.device_access_own_empty), style = MaterialTheme.typography.bodyMedium)
    }
    for (request in page.requests) RequestCard(request) { model.open(request.id) }

    val option = chosen ?: return
    AlertDialog(
        onDismissRequest = { chosen = null },
        title = { Text(askText(option)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                option.role?.let { Text(stringResource(accessRoleNote(it))) }
                if (option.rights.isNotEmpty()) RightsList(option.rights)
            }
        },
        confirmButton = {
            Button(onClick = {
                chosen = null
                model.ask(option.ask)
            }) { Text(stringResource(R.string.device_access_ask_send)) }
        },
        dismissButton = {
            TextButton(onClick = { chosen = null }) { Text(stringResource(android.R.string.cancel)) }
        },
    )
}

@Composable
private fun askText(option: AccessAskOption): String {
    val argument = option.name ?: option.role?.let { stringResource(it.workspaceLabel()) }
    return if (argument == null) stringResource(option.kind.text) else stringResource(option.kind.text, argument)
}

@Composable
private fun RightsList(rights: List<MobileDeviceAccessRight>) {
    val names = rights.map { stringResource(accessRightText(it)) }
    JoinDetail(stringResource(R.string.device_access_rights), names.joinToString("\n") { "• $it" })
}

@Composable
private fun AccessDetailView(
    model: AccessRequestsModel,
    detail: AccessDetail,
    /** Why this phone cannot decide now. Null only for a confirmed owner device. */
    @StringRes blocked: Int?,
    ownNode: String?,
    selection: AccessSelection?,
    onSelect: (AccessSelection) -> Unit,
) {
    val owner = blocked == null
    detail.note?.let { AccessNoteText(it) }
    val request = detail.request
    if (request != null) {
        RequestFacts(request)
        request.decision?.let { DecisionFacts(it) }
    }
    val own = request != null && ownNode != null && (request.node == ownNode || request.device == ownNode)
    if (owner && !own) detail.code?.let { ServerCode(it) }
    when (detail.step) {
        AccessStep.Reading -> AccessWorking(
            if (request?.state == MobileDeviceAccessState.APPLYING) R.string.device_access_state_applying
            else R.string.device_access_loading,
        )
        AccessStep.Reviewing -> AccessWorking(R.string.device_access_reviewing)
        AccessStep.Sending -> AccessWorking(R.string.device_access_sending)
        AccessStep.Unknown -> CheckButton(model)
        AccessStep.Shown -> when {
            request == null || request.state == MobileDeviceAccessState.APPLYING ||
                detail.code == AccessServerCode.Unavailable && !own -> CheckButton(model)
            own && request.state == MobileDeviceAccessState.OPEN ->
                StatusMessage(stringResource(R.string.device_access_own_request))
            selection != null && accessDecidable(request, owner, ownNode) ->
                AccessChoices(request, selection, onSelect, onReview = model::review)
            blocked != null && request.state == MobileDeviceAccessState.OPEN -> StatusMessage(stringResource(blocked))
            else -> Unit
        }
        // Shown by the review itself.
        is AccessStep.Reviewed, is AccessStep.Confirming -> Unit
    }
}

@Composable
private fun CheckButton(model: AccessRequestsModel) {
    OutlinedButton(onClick = model::check) { Text(stringResource(R.string.device_access_check)) }
}

@Composable
private fun ServerCode(code: AccessServerCode) {
    when (code) {
        AccessServerCode.Loading -> AccessWorking(R.string.device_access_loading)
        is AccessServerCode.Ready -> ServerProfileCode(code.text)
        AccessServerCode.Unavailable -> StatusMessage(stringResource(R.string.device_access_server_code_unavailable))
        AccessServerCode.Failed -> StatusMessage(stringResource(R.string.device_access_server_code_failed), error = true)
    }
}

@Composable
private fun RequestFacts(request: MobileDeviceAccessRequest) {
    val name = shownDeviceName(request.label)
    if (name.isNotEmpty()) {
        JoinDetail(stringResource(R.string.device_join_device_name), name)
        Text(
            stringResource(R.string.device_join_device_name_note),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    JoinDetail(stringResource(R.string.device_join_device_id), request.device, mono = true)
    if (request.node != request.device) JoinDetail(stringResource(R.string.device_access_node), request.node, mono = true)
    KeyCodeText(request.keyCode)
    JoinDetail(stringResource(R.string.device_access_kind), stringResource(accessKindText(request.kind)))
    JoinDetail(stringResource(R.string.device_access_state), stringResource(accessStateText(request.state)))
    JoinDetail(
        stringResource(R.string.device_access_current_role),
        stringResource(request.currentRole?.workspaceLabel() ?: R.string.device_access_no_role),
    )
    request.requestedRole?.let {
        JoinDetail(stringResource(R.string.device_access_requested_role), stringResource(it.workspaceLabel()))
    }
    request.assistant?.let {
        JoinDetail(stringResource(R.string.device_access_assistant), it.name)
        JoinDetail(stringResource(R.string.device_access_instance), it.instance, mono = true)
        RightsList(it.permissions)
    }
    if (request.currentEnd != null || request.kind != MobileDeviceAccessKind.JOIN) {
        JoinDetail(stringResource(R.string.device_access_old_end), accessEnd(request.currentEnd))
    }
    JoinDetail(stringResource(R.string.device_access_proposed), accessTerm(request.proposed))
    Text(
        stringResource(
            if (request.needsMembership) R.string.device_access_membership_yes else R.string.device_access_membership_no,
        ),
        style = MaterialTheme.typography.bodyMedium,
    )
    JoinDetail(stringResource(R.string.device_access_created), accessTime(request.createdUnix))
    JoinDetail(stringResource(R.string.device_access_closes), accessTime(request.closesUnix))
}

@Composable
private fun DecisionFacts(decision: MobileDeviceAccessDecision) {
    val by = when (val who = decision.by) {
        is MobileDeviceAccessDecidedBy.Local -> stringResource(R.string.device_access_by_server)
        is MobileDeviceAccessDecidedBy.Admin -> stringResource(R.string.device_access_by_admin)
        is MobileDeviceAccessDecidedBy.Device -> stringResource(R.string.device_access_by_device, who.device)
    }
    AccessCard {
        JoinDetail(stringResource(R.string.device_access_decided), accessTime(decision.atUnix))
        Text(by, style = MaterialTheme.typography.bodyMedium)
        val approval = (decision.choice as? MobileDeviceAccessChoice.Approve)?.approval
        if (approval != null) {
            JoinDetail(stringResource(R.string.device_access_end), accessEnd(decision.end))
            approval.role?.let { JoinDetail(stringResource(R.string.device_access_role), stringResource(it.workspaceLabel())) }
            JoinDetail(stringResource(R.string.device_access_approvals_label), yesNo(approval.approvals))
            approval.assistant?.let {
                JoinDetail(stringResource(R.string.device_access_assistant), it.name)
                RightsList(it.permissions)
            }
        }
        decision.failure?.let { StatusMessage(stringResource(accessFailureText(it)), error = true) }
    }
}

@Composable
private fun AccessChoices(
    request: MobileDeviceAccessRequest,
    selection: AccessSelection,
    onSelect: (AccessSelection) -> Unit,
    onReview: (AccessSelection?) -> Unit,
) {
    val givesRole = request.kind == MobileDeviceAccessKind.ROLE || request.kind == MobileDeviceAccessKind.JOIN
    if (givesRole) {
        AccessHeading(R.string.device_access_requested_role)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            for (role in AddDeviceRoles) FilterChip(
                selected = role == selection.role, onClick = { onSelect(selection.copy(role = role)) },
                label = { Text(stringResource(role.workspaceLabel())) },
            )
        }
        selection.role?.let { Text(stringResource(accessRoleNote(it)), style = MaterialTheme.typography.bodyMedium) }
    }
    AccessHeading(R.string.device_access_proposed)
    if (ownerTermOnly(request)) StatusMessage(stringResource(R.string.device_access_owner_term))
    else TermChips(addDeviceTerms(request.proposed), selection.term, enabled = true) { onSelect(selection.copy(term = it)) }

    val assistant = request.assistant
    if (assistant != null) {
        if (request.kind == MobileDeviceAccessKind.ROLE) ChoiceLine(
            stringResource(R.string.device_access_with_assistant), selection.assistant, switch = true,
        ) { onSelect(selection.copy(assistant = it)) }
        if (selection.assistant) {
            AccessHeading(R.string.device_access_rights)
            for (right in assistant.permissions) ChoiceLine(
                stringResource(accessRightText(right)), right in selection.rights,
                enabled = right != MobileDeviceAccessRight.DISCOVER,
            ) { onSelect(selection.copy(rights = toggleAccessRight(selection.rights, right, assistant.permissions))) }
        }
    }
    FlowRow(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        OutlinedButton(onClick = { onReview(null) }) { Text(stringResource(R.string.device_access_review_refuse)) }
        Button(onClick = { onReview(selection) }, enabled = accessApproval(request, selection) != null) {
            Text(stringResource(R.string.device_access_review_approve))
        }
    }
}

/** The whole line is one control, so that a screen reader says its text and its state together. */
@Composable
private fun ChoiceLine(
    text: String, checked: Boolean, enabled: Boolean = true, switch: Boolean = false, onChange: (Boolean) -> Unit,
) {
    Row(
        Modifier.fillMaxWidth()
            .toggleable(checked, enabled = enabled, role = if (switch) Role.Switch else Role.Checkbox, onValueChange = onChange)
            .padding(vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        if (switch) Switch(checked, onCheckedChange = null, enabled = enabled)
        else Checkbox(checked, onCheckedChange = null, enabled = enabled)
        Text(text, Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
    }
}

/** Exactly what the server said it would do. */
@Composable
private fun AccessReviewView(
    model: AccessRequestsModel, detail: AccessDetail, reviewed: AccessReviewed,
    confirm: AccessConfirm, ready: suspend () -> Boolean,
) {
    val review = reviewed.shown
    val request = review.request
    val refusal = review.after is MobileDeviceAccessChoice.Refuse
    detail.note?.let { AccessNoteText(it) }
    Text(deviceName(request), style = MaterialTheme.typography.headlineSmall)
    JoinDetail(stringResource(R.string.device_join_device_id), request.device, mono = true)
    KeyCodeText(request.keyCode)
    JoinDetail(stringResource(R.string.device_access_kind), stringResource(accessKindText(request.kind)))
    if (refusal) StatusMessage(stringResource(R.string.device_access_refuse_effect))
    for (row in accessReviewRows(review)) ReviewRow(row)
    if (!refusal && request.needsMembership) StatusMessage(stringResource(R.string.device_access_membership_yes))

    val step = detail.step
    val button = stringResource(if (refusal) R.string.device_access_confirm_refuse else R.string.device_access_confirm_approve)
    val title = stringResource(R.string.device_access_auth_title)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        OutlinedButton(onClick = { model.back() }, enabled = step is AccessStep.Reviewed) {
            Text(stringResource(R.string.connection_setup_back))
        }
        Button(
            onClick = {
                if (step is AccessStep.Reviewed) model.decide(step, ready) { onAbandoned, result ->
                    confirm(title, button, onAbandoned, result)
                }
            },
            enabled = step is AccessStep.Reviewed,
        ) { Text(button) }
    }
}

@Composable
private fun ReviewRow(row: AccessReviewRow) {
    AccessCard {
        Text(
            stringResource(row.right?.let(::accessRightText) ?: accessFieldText(row.field)),
            style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold,
        )
        JoinDetail(stringResource(R.string.device_access_before), accessValue(row.before))
        JoinDetail(stringResource(R.string.device_access_after), accessValue(row.after))
        // A word and not only a colour.
        if (row.changed == true) Text(
            stringResource(R.string.device_access_changed),
            color = MaterialTheme.colorScheme.primary,
            style = MaterialTheme.typography.labelLarge,
        )
    }
}
