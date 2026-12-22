package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.security.SecureRandom
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.util.Locale
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.Domain
import uniffi.harw_mobile_ffi.MobileEndpoint
import uniffi.harw_mobile_ffi.MobileEndpointApprovalKind
import uniffi.harw_mobile_ffi.MobileEndpointCapabilities
import uniffi.harw_mobile_ffi.MobileEndpointCertainty
import uniffi.harw_mobile_ffi.MobileEndpointDestination
import uniffi.harw_mobile_ffi.MobileEndpointEvent
import uniffi.harw_mobile_ffi.MobileEndpointFeature
import uniffi.harw_mobile_ffi.MobileEndpointInspection
import uniffi.harw_mobile_ffi.MobileEndpointMark
import uniffi.harw_mobile_ffi.MobileEndpointOperation as Action
import uniffi.harw_mobile_ffi.MobileEndpointOwner
import uniffi.harw_mobile_ffi.MobileEndpointPresence
import uniffi.harw_mobile_ffi.MobileEndpointProvider
import uniffi.harw_mobile_ffi.MobileEndpointPurpose
import uniffi.harw_mobile_ffi.MobileEndpointReply
import uniffi.harw_mobile_ffi.MobileEndpointReview
import uniffi.harw_mobile_ffi.MobileEndpointSensitivity
import uniffi.harw_mobile_ffi.MobileEndpointStage
import uniffi.harw_mobile_ffi.MobileEndpointStatus as Status
import uniffi.harw_mobile_ffi.MobileEndpointVisit
import uniffi.harw_mobile_ffi.MobileEndpointWork

@Composable
internal fun EndpointDisclosureBar(access: EndpointAccess) {
    val disclosure by access.disclosure.collectAsState()
    val active = disclosure ?: return
    Surface(color = MaterialTheme.colorScheme.tertiaryContainer) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    stringResource(
                        R.string.endpoint_active, active.node, stringResource(active.domain.diagnosticLabel),
                        active.activity.remainingSecs.toString(), active.activity.captures.toString(),
                        active.activity.subscriptions.toString(),
                    ),
                    style = MaterialTheme.typography.bodySmall,
                )
                if (active.activity.purposes.isNotEmpty()) {
                    Text(
                        stringResource(
                            R.string.endpoint_purposes, endpointNames(active.activity.purposes.map { it.endpointLabel }),
                        ),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
            Column(horizontalAlignment = Alignment.End) {
                if (active.activity.captures > 0u) {
                    TextButton(onClick = access::stopCaptures) { Text(stringResource(R.string.endpoint_stop_recordings)) }
                }
                TextButton(onClick = access::stopSharing) { Text(stringResource(R.string.endpoint_revoke)) }
            }
        }
    }
}

@Composable
internal fun EndpointDialog(connection: HarwConnection, onClose: () -> Unit) {
    val state by connection.state.collectAsState()
    val source = state.endpointAnchor()
    val access = connection.endpointAccess
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var visit by remember(source) { mutableStateOf<MobileEndpointVisit?>(null) }
    var lookupStarted by remember(source) { mutableStateOf(0L) }
    var invitation by remember(source) { mutableStateOf<ULong?>(null) }
    var endpoints by remember(source) { mutableStateOf<List<MobileEndpoint>?>(null) }
    var truncated by remember(source) { mutableStateOf(false) }
    var selected by remember(source) { mutableStateOf<MobileEndpoint?>(null) }
    var failed by remember(source) { mutableStateOf(false) }
    val active by access.disclosure.collectAsState()
    val scope = rememberCoroutineScope()
    var working by remember(source) { mutableStateOf(false) }
    fun resumed() = lifecycle.currentState == Lifecycle.State.RESUMED
    fun current(open: MobileEndpointVisit) = resumed() && source != null && access.current(open, source)

    DisposableEffect(access, source, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                access.suspendAll()
                onClose()
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            visit?.let(access::closeViewer)
        }
    }
    suspend fun refresh(open: MobileEndpointVisit) {
        working = true
        failed = false
        try {
            lookupStarted = SystemClock.elapsedRealtime()
            val found = open.directory()
            if (current(open)) {
                endpoints = found.endpoints
                truncated = found.truncated
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            endpoints = null
            failed = true
        } finally {
            working = false
        }
    }
    LaunchedEffect(access, source) {
        if (source != null && resumed()) {
            try {
                val opened = access.open(source)
                if (opened == null || !current(opened)) {
                    opened?.let(access::closeViewer)
                    failed = true
                } else {
                    visit = opened
                    refresh(opened)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                failed = true
            }
        }
    }
    LaunchedEffect(invitation) {
        val issued = invitation ?: return@LaunchedEffect
        delay(120_000L)
        if (invitation == issued) invitation = null
    }
    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
        onDismissRequest = onClose,
        title = { Text(stringResource(R.string.endpoint_title)) },
        text = {
            Column(
                Modifier.heightIn(max = 540.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                val open = visit
                val choice = selected
                val rows = endpoints
                when {
                    source == null -> Text(stringResource(R.string.endpoint_offline))
                    failed -> Text(stringResource(R.string.endpoint_unavailable))
                    open == null || rows == null -> Text(stringResource(R.string.harw_diagnostics_refreshing))
                    choice != null -> key(choice) {
                        EndpointReader(open, choice, state, access.captures, lookupStarted, { current(open) }) {
                            selected = null
                            scope.launch { refresh(open) }
                        }
                    }
                    else -> {
                        Text(stringResource(R.string.endpoint_summary))
                        if (rows.isEmpty()) Text(stringResource(R.string.endpoint_empty))
                        for (row in rows) {
                            TextButton(enabled = !working && row.readable, onClick = { if (row.readable) selected = row }) {
                                EndpointLabel(row)
                            }
                            if (!row.readable) {
                                Text(stringResource(R.string.endpoint_status_only), style = MaterialTheme.typography.bodySmall)
                            }
                        }
                        if (truncated) Text(stringResource(R.string.endpoint_truncated))
                        TextButton(enabled = !working, onClick = { scope.launch { refresh(open) } }) {
                            Text(stringResource(R.string.harw_diagnostics_refresh))
                        }
                        val code = invitation
                        if (code != null) {
                            Text(stringResource(R.string.endpoint_invitation_code, code.toString()))
                        } else TextButton(enabled = !working, onClick = {
                            if (!current(open) || working) return@TextButton
                            working = true
                            scope.launch {
                                try {
                                    val issued = open.invite()
                                    if (current(open)) invitation = issued
                                } catch (cancelled: CancellationException) {
                                    throw cancelled
                                } catch (_: Exception) {
                                    failed = true
                                } finally {
                                    working = false
                                }
                            }
                        }) { Text(stringResource(R.string.endpoint_invitation_request)) }
                        if (active == null) {
                            EndpointOffer(access, open, source, !working, onClose)
                        } else {
                            EndpointDisclosureBar(access)
                        }
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = onClose) { Text(stringResource(R.string.harw_diagnostics_close)) } },
    )
}

@Composable
private fun EndpointLabel(endpoint: MobileEndpoint) {
    val presence = endpoint.presence
    val observed = endpoint.observedAtMs
    Column {
        Text(stringResource(
            R.string.endpoint_label, endpoint.node,
            stringResource(if (endpoint.android) R.string.endpoint_phone else R.string.endpoint_server),
            stringResource(endpoint.domain.diagnosticLabel), endpoint.runtimeEpoch.toString(),
            endpoint.grantRevision.toString(), endpoint.remainingSecs.toString(),
            endpoint.tenant, endpoint.routeEpoch.toString(),
        ))
        // Both come together from a v2 server. A v1 row shows nothing extra.
        if (presence != null && observed != null) {
            val locale = LocalConfiguration.current.locales[0]
            Text(stringResource(
                R.string.endpoint_detail,
                endpoint.device ?: stringResource(R.string.endpoint_device_server),
                endpoint.owner.orEmpty(), endpoint.issuer.orEmpty(), endpoint.protocol?.toString().orEmpty(),
                endpointNames(endpoint.features.map { it.endpointLabel }),
            ))
            Text(stringResource(
                R.string.endpoint_presence, stringResource(presence.endpointLabel),
                endpointObservedTime(observed, locale, ZoneId.systemDefault()),
            ))
        }
    }
}

@Composable
private fun endpointNames(labels: List<Int>): String =
    if (labels.isEmpty()) stringResource(R.string.endpoint_none)
    else labels.map { stringResource(it) }.joinToString(", ")

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointOffer(
    access: EndpointAccess, visit: MobileEndpointVisit, anchor: PinnedOnionAnchor,
    enabled: Boolean, onShared: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var code by remember { mutableStateOf("") }
    var review by remember { mutableStateOf<MobileEndpointReview?>(null) }
    var domain by remember { mutableStateOf(Domain.STREAM) }
    var subscribe by remember { mutableStateOf(true) }
    var trace by remember { mutableStateOf(false) }
    var minutes by remember { mutableStateOf(DefaultEndpointShareMinutes) }
    var working by remember { mutableStateOf(false) }
    var failed by remember { mutableStateOf(false) }
    val exact = review
    val ready = !working && enabled
    Text(stringResource(R.string.endpoint_offer), style = MaterialTheme.typography.titleSmall)
    if (exact == null) {
        Text(stringResource(R.string.endpoint_invitation_hint))
        OutlinedTextField(
            value = code, onValueChange = { next ->
                if (next.length <= 16 && next.all { it in '0'..'9' }) code = next
            },
            enabled = ready, singleLine = true,
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword),
            visualTransformation = PasswordVisualTransformation(),
            label = { Text(stringResource(R.string.endpoint_code)) },
        )
        TextButton(enabled = ready && endpointInvitation(code) != null, onClick = {
            val invitation = endpointInvitation(code) ?: return@TextButton
            code = ""
            working = true
            failed = false
            scope.launch {
                try {
                    val candidate = visit.review(invitation)
                    if (access.current(visit, anchor)) review = candidate
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    failed = true
                } finally {
                    working = false
                }
            }
        }) { Text(stringResource(R.string.endpoint_review)) }
    } else {
        Text(stringResource(
            R.string.endpoint_identity, exact.device, exact.node,
            exact.membershipRevision.toString(), exact.keyFingerprint, exact.tenant,
        ))
        Text(stringResource(R.string.endpoint_consent))
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for (choice in Domain.entries) {
                FilterChip(
                    selected = domain == choice, enabled = ready, onClick = { domain = choice },
                    label = { Text(stringResource(choice.diagnosticLabel)) },
                )
            }
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = subscribe, enabled = ready, onCheckedChange = { subscribe = it })
            Text(stringResource(R.string.endpoint_subscribe_consent))
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = trace, enabled = ready, onCheckedChange = { trace = it })
            Text(stringResource(R.string.endpoint_capture_consent))
        }
        Text(stringResource(R.string.endpoint_deadline), style = MaterialTheme.typography.titleSmall)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for (choice in EndpointShareMinutes) {
                FilterChip(
                    selected = minutes == choice, enabled = ready, onClick = { minutes = choice },
                    label = { Text(stringResource(R.string.endpoint_deadline_minutes, choice.toString())) },
                )
            }
        }
        EndpointShareEnd(minutes)
        TextButton(enabled = ready, onClick = {
            if (!access.current(visit, anchor)) return@TextButton
            working = true
            scope.launch {
                try {
                    val shared = access.share(
                        visit = visit, anchor = anchor, reviewer = exact, domain = domain,
                        allowSubscribe = subscribe, allowCapture = trace, minutes = minutes,
                    )
                    if (shared) onShared() else failed = true
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    failed = true
                } finally {
                    working = false
                    review = null
                    subscribe = true
                    trace = false
                    minutes = DefaultEndpointShareMinutes
                }
            }
        }) { Text(stringResource(R.string.endpoint_confirm, minutes.toString())) }
    }
    if (failed) Text(stringResource(R.string.endpoint_unavailable), color = MaterialTheme.colorScheme.error)
}

/** The lease starts on confirmation, so the shown end moves with the clock. */
@Composable
private fun EndpointShareEnd(minutes: Int) {
    var now by remember { mutableStateOf(System.currentTimeMillis()) }
    LaunchedEffect(Unit) {
        while (true) {
            delay(1_000L)
            now = System.currentTimeMillis()
        }
    }
    val locale = LocalConfiguration.current.locales[0]
    Text(stringResource(
        R.string.endpoint_deadline_end, endpointShareEnd(minutes, now, locale, ZoneId.systemDefault()),
    ))
}

private val EndpointPurposes = listOf(
    MobileEndpointPurpose.STALLED, MobileEndpointPurpose.SLOW,
    MobileEndpointPurpose.CONNECTION, MobileEndpointPurpose.OTHER,
)

private fun diagnosticId(): ULong = SecureRandom().nextLong().toULong().coerceAtLeast(1uL)

internal fun endpointPage(
    previous: List<MobileEndpointEvent>, page: MobileEndpointReply,
): List<MobileEndpointEvent> {
    val retained = if (page.gap) emptyList() else previous
    return (retained + page.events).takeLast(48)
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointReader(
    visit: MobileEndpointVisit, endpoint: MobileEndpoint, state: WorkspaceState,
    receipts: EndpointCaptureReceipts, lookupStarted: Long,
    current: () -> Boolean, onBack: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var working by remember { mutableStateOf(false) }
    var cursor by remember { mutableStateOf(0uL) }
    var events by remember { mutableStateOf(emptyList<MobileEndpointEvent>()) }
    var capture by remember { mutableStateOf(receipts.id(endpoint, SystemClock.elapsedRealtime())) }
    var subscription by remember { mutableStateOf<ULong?>(null) }
    var following by remember { mutableStateOf(false) }
    var last by remember { mutableStateOf<MobileEndpointReply?>(null) }
    // Kept apart, because every page of the live view replaces the last reply.
    var inspection by remember { mutableStateOf<MobileEndpointInspection?>(null) }
    var status by remember { mutableStateOf<Status?>(null) }
    var capabilities by remember { mutableStateOf<MobileEndpointCapabilities?>(null) }
    // A recording states its purpose and limits only from protocol 2 on.
    val limited = (endpoint.protocol ?: 1u.toUShort()) >= 2u.toUShort()
    var purpose by remember { mutableStateOf(MobileEndpointPurpose.OTHER) }
    var confirm by remember { mutableStateOf(false) }
    var inspect by remember { mutableStateOf<String?>(null) }
    var coverageGap by remember { mutableStateOf(false) }
    var captureSeconds by remember { mutableStateOf<UShort?>(null) }
    val sessions = state.sessions.takeIf {
        !endpoint.android && state.profile?.serverNodeId == endpoint.node &&
            state.sessionsLoaded && state.sessionSummariesGeneration == state.generation
    }.orEmpty()
    var duration by remember { mutableStateOf(endpointDuration(endpoint.remainingSecs, lookupStarted, SystemClock.elapsedRealtime())) }
    var approvedDuration by remember { mutableStateOf(0u.toUShort()) }
    LaunchedEffect(endpoint, lookupStarted) {
        while (duration > 0u.toUShort() && current()) {
            delay(1_000L)
            duration = endpointDuration(endpoint.remainingSecs, lookupStarted, SystemClock.elapsedRealtime())
        }
    }
    suspend fun perform(action: Action) {
        if (working || !current()) return
        val fresh = endpointDuration(endpoint.remainingSecs, lookupStarted, SystemClock.elapsedRealtime())
        if ((action == Action.START_CAPTURE || action == Action.SUBSCRIBE) && fresh == 0u.toUShort()) {
            status = Status.UNAVAILABLE
            return
        }
        val limits = capabilities.takeIf { limited && action == Action.START_CAPTURE }
        if (limited && action == Action.START_CAPTURE && limits == null) return
        val id = when (action) {
            Action.SUBSCRIBE -> diagnosticId().also { subscription = it }
            Action.NEXT, Action.UNSUBSCRIBE -> subscription ?: return
            Action.START_CAPTURE -> {
                val key = diagnosticId()
                if (capture != null || !receipts.reserve(endpoint, key, SystemClock.elapsedRealtime())) return
                capture = key
                key
            }
            Action.STOP_CAPTURE, Action.CAPTURE_STATUS -> capture ?: return
            else -> 0uL
        }
        working = true
        try {
            val session = inspect?.takeIf { id -> sessions.any { it.sessionId == id } }
            val seconds = if (action == Action.START_CAPTURE) minOf(fresh, approvedDuration) else fresh
            val answer = if (limits != null) {
                visit.capture(endpoint, id, seconds, purpose, limits.maxEvents, limits.maxBytes)
            } else {
                visit.query(endpoint, action, id, cursor, seconds, session)
            }
            if (!current()) return
            status = answer.status
            answer.capabilities?.let { capabilities = it }
            if (action == Action.INSPECT) inspection = answer.inspection
            if (answer.status == Status.UNAVAILABLE || answer.status == Status.UNCONFIRMED) {
                inspection = null
                events = emptyList()
                following = false
            }
            last = answer
            when (action) {
                Action.SNAPSHOT, Action.SUBSCRIBE, Action.NEXT -> {
                    answer.cursor?.let {
                        coverageGap = coverageGap || answer.gap
                        events = endpointPage(events, answer)
                        cursor = it
                    }
                    if (action != Action.SNAPSHOT) {
                        following = answer.status == Status.READY || (action == Action.NEXT && answer.status == Status.BUSY)
                        if (!following && answer.status != Status.UNCONFIRMED) subscription = null
                    }
                }
                Action.UNSUBSCRIBE -> {
                    following = false
                    if (answer.status == Status.UNSUBSCRIBED || answer.status == Status.UNAVAILABLE) subscription = null
                }
                Action.START_CAPTURE, Action.CAPTURE_STATUS, Action.STOP_CAPTURE -> {
                    if (answer.status == Status.CAPTURING) captureSeconds = answer.remainingSecs
                    if (answer.status in setOf(Status.STOPPED, Status.EXPIRED, Status.EXHAUSTED) ||
                        action == Action.START_CAPTURE && answer.status in setOf(Status.BUSY, Status.CONFLICT, Status.UNAVAILABLE)
                    ) {
                        receipts.resolved(endpoint, id)
                        capture = null
                        captureSeconds = null
                    }
                }
                else -> Unit
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            last = null
            inspection = null
            events = emptyList()
            status = Status.UNCONFIRMED
            following = false
        } finally {
            working = false
        }
    }
    fun run(action: Action) {
        if (!working) scope.launch { perform(action) }
    }
    LaunchedEffect(endpoint) {
        // Only a v2 server knows this read. The status below stays visible.
        if (endpoint.presence != null) perform(Action.CAPABILITIES)
        perform(if (capture == null) Action.STATUS else Action.CAPTURE_STATUS)
    }
    LaunchedEffect(subscription, following) {
        while (subscription != null && following && current()) {
            delay(1_500)
            if (following && !working) perform(Action.NEXT)
        }
    }
    EndpointLabel(endpoint)
    capabilities?.let { granted ->
        val rights = granted.rights
        Text(stringResource(R.string.endpoint_rights, endpointNames(listOfNotNull(
            R.string.endpoint_right_read.takeIf { rights.read },
            R.string.endpoint_right_subscribe.takeIf { rights.subscribe },
            R.string.endpoint_right_capture.takeIf { rights.capture },
            R.string.endpoint_right_export.takeIf { rights.export },
            R.string.endpoint_right_action.takeIf { rights.action },
        ))))
        granted.sensitivity?.let {
            Text(stringResource(R.string.endpoint_data, stringResource(it.endpointLabel)))
        }
        if (granted.destinations.isNotEmpty()) {
            Text(stringResource(
                R.string.endpoint_destinations, endpointNames(granted.destinations.map { it.endpointLabel }),
            ))
        }
        EndpointBudget(granted)
    }
    Text(stringResource(R.string.endpoint_limits))
    status?.let { Text(stringResource(it.endpointLabel)) }
    last?.let { reply ->
        reply.captures?.let {
            Text(stringResource(R.string.endpoint_counts, it.toString(), reply.subscriptions.toString()))
        }
        if (reply.captures != null || reply.session != null || reply.inspection != null) {
            Text(reply.lastEventAgeMs?.let { stringResource(R.string.endpoint_age, it.toString()) }
                ?: stringResource(R.string.endpoint_unknown_age))
        }
        reply.session?.let { Text(stringResource(homeStateLabel(it))) }
        reply.dropped?.let { Text(stringResource(R.string.endpoint_cursor, cursor.toString(), it.toString())) }
    }
    inspection?.let { EndpointInspection(it) }
    if (coverageGap) Text(stringResource(R.string.endpoint_gap), color = MaterialTheme.colorScheme.error)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        TextButton(enabled = !working, onClick = {
            if (!working) scope.launch {
                if (limited && capabilities == null) perform(Action.CAPABILITIES)
                perform(Action.STATUS)
            }
        }) {
            Text(stringResource(R.string.endpoint_status))
        }
        TextButton(enabled = !working && !following, onClick = { run(Action.SNAPSHOT) }) {
            Text(stringResource(R.string.endpoint_snapshot))
        }
        if (subscription == null) {
            if (endpoint.rights?.subscribe != false) {
                TextButton(enabled = !working && duration > 0u.toUShort(), onClick = { run(Action.SUBSCRIBE) }) {
                    Text(stringResource(R.string.endpoint_follow))
                }
            }
        } else {
            TextButton(enabled = !working, onClick = { run(Action.UNSUBSCRIBE) }) {
                Text(stringResource(R.string.endpoint_unfollow))
            }
        }
    }
    if (endpoint.allowCapture) {
        if (capture == null) {
            TextButton(
                enabled = !working && duration > 0u.toUShort() && (!limited || capabilities != null),
                onClick = { approvedDuration = duration; confirm = true },
            ) {
                Text(stringResource(R.string.endpoint_start_capture))
            }
        } else {
            captureSeconds?.let { Text(stringResource(R.string.endpoint_capture_time, it.toString())) }
            FlowRow {
                TextButton(enabled = !working, onClick = { run(Action.CAPTURE_STATUS) }) {
                    Text(stringResource(R.string.endpoint_capture_status))
                }
                TextButton(enabled = !working, onClick = { run(Action.STOP_CAPTURE) }) {
                    Text(stringResource(R.string.endpoint_stop_capture))
                }
            }
        }
    }
    if (sessions.isNotEmpty()) {
        Text(stringResource(R.string.endpoint_inspect))
        Column(Modifier.heightIn(max = 124.dp).verticalScroll(rememberScrollState())) {
            for (session in sessions) {
                TextButton(enabled = !working, onClick = {
                    inspect = session.sessionId
                    run(Action.INSPECT)
                }) { Text(session.sessionId) }
            }
        }
    }
    TextButton(enabled = !working && subscription == null && capture == null, onClick = onBack) {
        Text(stringResource(R.string.endpoint_devices))
    }
    for (event in events.asReversed()) {
        Text(stringResource(
            R.string.endpoint_event, event.sequence.toString(), event.elapsedMs.toString(),
            stringResource(event.stage.endpointLabel),
        ), style = MaterialTheme.typography.bodySmall)
    }
    if (confirm) AlertDialog(
        onDismissRequest = { confirm = false },
        title = { Text(stringResource(R.string.endpoint_start_capture)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(
                    R.string.endpoint_trace_review, endpoint.node, stringResource(endpoint.domain.diagnosticLabel),
                    approvedDuration.toString(),
                ))
                if (limited) {
                    Text(stringResource(R.string.endpoint_purpose_choice), style = MaterialTheme.typography.titleSmall)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        for (choice in EndpointPurposes) {
                            FilterChip(
                                selected = purpose == choice, onClick = { purpose = choice },
                                label = { Text(stringResource(choice.endpointLabel)) },
                            )
                        }
                    }
                    capabilities?.let { EndpointBudget(it) }
                }
            }
        },
        confirmButton = {
            TextButton(enabled = !working, onClick = {
                confirm = false
                run(Action.START_CAPTURE)
            }) { Text(stringResource(R.string.endpoint_start_capture)) }
        },
        dismissButton = {
            TextButton(onClick = { confirm = false }) { Text(stringResource(R.string.harw_diagnostics_close)) }
        },
    )
}

/** Read-only. The reason for waiting comes first, and all fields are always shown. */
@Composable
private fun EndpointInspection(inspection: MobileEndpointInspection) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(
            stringResource(
                R.string.endpoint_inspected, inspection.session, stringResource(inspection.owner.endpointLabel),
            ),
            style = MaterialTheme.typography.titleSmall,
        )
        EndpointFact(
            R.string.endpoint_fact_state,
            inspection.state?.let { stringResource(homeStateLabel(it)) }, inspection.stateMark,
        )
        val approval = inspection.approval
        EndpointFact(
            R.string.endpoint_fact_approval,
            when {
                // Without this check an unknown request would read as none.
                inspection.approvalMark.certainty == MobileEndpointCertainty.UNKNOWN -> null
                approval == null -> stringResource(R.string.endpoint_approval_none)
                else -> stringResource(
                    R.string.endpoint_approval, stringResource(approval.kind.endpointLabel), approval.id,
                )
            },
            inspection.approvalMark,
        )
        EndpointFact(
            R.string.endpoint_fact_workers, inspection.workers?.let { endpointWork(it) }, inspection.workersMark,
        )
        EndpointFact(R.string.endpoint_fact_jobs, inspection.jobs?.let { endpointWork(it) }, inspection.jobsMark)
        EndpointFact(
            R.string.endpoint_fact_stage,
            inspection.stage?.let { stringResource(it.endpointLabel) }, inspection.stageMark,
        )
        EndpointFact(
            R.string.endpoint_fact_provider_stage,
            inspection.providerStage?.let { stringResource(it.endpointLabel) }, inspection.providerStageMark,
        )
        EndpointFact(
            R.string.endpoint_fact_provider_class,
            inspection.providerClass?.let { stringResource(it.endpointLabel) }, inspection.providerClassMark,
        )
        EndpointFact(
            R.string.endpoint_fact_attached,
            inspection.attached?.let {
                stringResource(if (it) R.string.endpoint_attached_yes else R.string.endpoint_attached_no)
            },
            inspection.attachedMark,
        )
    }
}

/** A null [value] is unknown, never zero, no or none. */
@Composable
private fun EndpointFact(@StringRes label: Int, value: String?, mark: MobileEndpointMark) {
    val locale = LocalConfiguration.current.locales[0]
    Column {
        Text(stringResource(
            R.string.endpoint_fact, stringResource(label), value ?: stringResource(R.string.endpoint_value_unknown),
        ))
        Text(
            stringResource(
                mark.certainty.endpointLabel, endpointFactTime(mark.observedAtMs, locale, ZoneId.systemDefault()),
            ),
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun endpointWork(work: MobileEndpointWork): String = stringResource(
    R.string.endpoint_work, work.running.toString(), work.waiting.toString(),
    work.done.toString(), work.failed.toString(),
)

/** With the date, because an outdated value can be days old. The time is on the
 * source's clock. Never an age against the local clock. */
internal fun endpointFactTime(ms: ULong, locale: Locale, zone: ZoneId): String =
    DateTimeFormatter.ofLocalizedDateTime(FormatStyle.SHORT, FormatStyle.MEDIUM).withLocale(locale).withZone(zone)
        .format(Instant.ofEpochMilli(ms.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()))

/** The budget covers all recordings of the grant. Zero means that none is allowed. */
@Composable
private fun EndpointBudget(granted: MobileEndpointCapabilities) {
    if (granted.maxEvents > 0u) {
        Text(stringResource(R.string.endpoint_budget, granted.maxEvents.toString(), granted.maxBytes.toString()))
    }
}

private val MobileEndpointPurpose.endpointLabel: Int
    get() = when (this) {
        MobileEndpointPurpose.STALLED -> R.string.endpoint_purpose_stalled
        MobileEndpointPurpose.SLOW -> R.string.endpoint_purpose_slow
        MobileEndpointPurpose.CONNECTION -> R.string.endpoint_purpose_connection
        MobileEndpointPurpose.OTHER -> R.string.endpoint_purpose_other
        MobileEndpointPurpose.UNSTATED -> R.string.endpoint_purpose_unstated
    }

private val MobileEndpointDestination.endpointLabel: Int
    get() = when (this) {
        MobileEndpointDestination.VIEWER -> R.string.endpoint_destination_viewer
        MobileEndpointDestination.FILE -> R.string.endpoint_destination_file
    }

private val MobileEndpointSensitivity.endpointLabel: Int
    get() = when (this) {
        MobileEndpointSensitivity.STATUS -> R.string.endpoint_data_status
        MobileEndpointSensitivity.PROGRESS -> R.string.endpoint_data_progress
    }

private val Status.endpointLabel: Int
    get() = when (this) {
        Status.READY -> R.string.endpoint_reply_ready
        Status.UNSUBSCRIBED -> R.string.endpoint_reply_unsubscribed
        Status.CAPTURING -> R.string.endpoint_reply_capturing
        Status.STOPPED -> R.string.endpoint_reply_stopped
        Status.EXPIRED -> R.string.endpoint_reply_expired
        Status.EXHAUSTED -> R.string.endpoint_reply_exhausted
        Status.UNAVAILABLE -> R.string.endpoint_reply_unavailable
        Status.CONFLICT -> R.string.endpoint_reply_conflict
        Status.BUSY -> R.string.endpoint_reply_busy
        Status.UNCONFIRMED -> R.string.endpoint_reply_unconfirmed
    }

private val MobileEndpointPresence.endpointLabel: Int
    get() = when (this) {
        MobileEndpointPresence.REACHABLE -> R.string.endpoint_presence_reachable
        MobileEndpointPresence.STARTING -> R.string.endpoint_presence_starting
        MobileEndpointPresence.SUSPENDED -> R.string.endpoint_presence_suspended
        MobileEndpointPresence.OFFLINE -> R.string.endpoint_presence_offline
        MobileEndpointPresence.UNKNOWN -> R.string.endpoint_presence_unknown
    }

private val MobileEndpointFeature.endpointLabel: Int
    get() = when (this) {
        MobileEndpointFeature.SNAPSHOT -> R.string.endpoint_feature_snapshot
        MobileEndpointFeature.SUBSCRIBE -> R.string.endpoint_feature_subscribe
        MobileEndpointFeature.CAPTURE -> R.string.endpoint_feature_capture
        MobileEndpointFeature.INSPECT -> R.string.endpoint_feature_inspect
        MobileEndpointFeature.PRESENCE -> R.string.endpoint_feature_presence
    }

private val MobileEndpointCertainty.endpointLabel: Int
    get() = when (this) {
        MobileEndpointCertainty.KNOWN -> R.string.endpoint_known
        MobileEndpointCertainty.UNKNOWN -> R.string.endpoint_unknown
        MobileEndpointCertainty.PARTIAL -> R.string.endpoint_partial
        MobileEndpointCertainty.STALE -> R.string.endpoint_stale
    }

private val MobileEndpointOwner.endpointLabel: Int
    get() = when (this) {
        MobileEndpointOwner.SERVER -> R.string.endpoint_owner_server
        MobileEndpointOwner.DEVICE -> R.string.endpoint_owner_device
    }

private val MobileEndpointApprovalKind.endpointLabel: Int
    get() = when (this) {
        MobileEndpointApprovalKind.COMMAND -> R.string.endpoint_approval_command
        MobileEndpointApprovalKind.PATCH -> R.string.endpoint_approval_patch
        MobileEndpointApprovalKind.TOOL -> R.string.endpoint_approval_tool
        MobileEndpointApprovalKind.QUESTION -> R.string.endpoint_approval_question
    }

private val MobileEndpointProvider.endpointLabel: Int
    get() = when (this) {
        MobileEndpointProvider.LOCAL -> R.string.endpoint_provider_local
        MobileEndpointProvider.REMOTE -> R.string.endpoint_provider_remote
    }

private val MobileEndpointStage.endpointLabel: Int
    get() = when (this) {
        MobileEndpointStage.ATTACHED -> R.string.endpoint_stage_attached
        MobileEndpointStage.DETACHED -> R.string.endpoint_stage_detached
        MobileEndpointStage.TURN_STARTED -> R.string.endpoint_stage_turn_started
        MobileEndpointStage.TURN_COMPLETED -> R.string.endpoint_stage_turn_completed
        MobileEndpointStage.TURN_ABORTED -> R.string.endpoint_stage_turn_aborted
        MobileEndpointStage.TURN_FAILED -> R.string.endpoint_stage_turn_failed
        MobileEndpointStage.ANSWER_PROGRESS -> R.string.endpoint_stage_answer_progress
        MobileEndpointStage.REASONING_PROGRESS -> R.string.endpoint_stage_reasoning_progress
        MobileEndpointStage.REATTACH -> R.string.endpoint_stage_reattach
        MobileEndpointStage.REFRESH -> R.string.endpoint_stage_refresh
        MobileEndpointStage.END_OF_STREAM -> R.string.endpoint_stage_end_of_stream
        MobileEndpointStage.CONNECTION_ERROR -> R.string.endpoint_stage_connection_error
        MobileEndpointStage.PROTOCOL_ERROR -> R.string.endpoint_stage_protocol_error
        MobileEndpointStage.REVOKED -> R.string.endpoint_stage_revoked
        MobileEndpointStage.CONNECTING -> R.string.endpoint_stage_connecting
        MobileEndpointStage.CONNECTED -> R.string.endpoint_stage_connected
        MobileEndpointStage.CANCELLED -> R.string.endpoint_stage_cancelled
        MobileEndpointStage.DISCONNECTED -> R.string.endpoint_stage_disconnected
        MobileEndpointStage.WAITING_FOR_APPROVAL -> R.string.endpoint_stage_waiting_for_approval
        MobileEndpointStage.WAITING_FOR_CHILD -> R.string.endpoint_stage_waiting_for_child
        MobileEndpointStage.QUEUED -> R.string.endpoint_stage_queued
        MobileEndpointStage.IDLE -> R.string.endpoint_stage_idle
        MobileEndpointStage.PROVIDER_REQUEST_STARTED -> R.string.endpoint_stage_provider_request_started
        MobileEndpointStage.PROVIDER_FIRST_BYTE -> R.string.endpoint_stage_provider_first_byte
        MobileEndpointStage.PROVIDER_STREAM_FINISHED -> R.string.endpoint_stage_provider_stream_finished
    }

