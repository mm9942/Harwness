package dev.harw.mobile

import androidx.annotation.PluralsRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.Badge
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SecondaryTabRow
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodAssignedIncident
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome
import uniffi.harw_mobile_ffi.MobileDodDispatcherGap
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodFeedRequest
import uniffi.harw_mobile_ffi.MobileDodHistoryCursor
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodQuery
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodQuestionCursor
import uniffi.harw_mobile_ffi.MobileDodRead
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileDodVerdictCursor

internal enum class HomeDestination { Local, Cloud, Dod }

internal sealed interface DodReadResult {
    data class Ready(
        val value: MobileDodRead,
        val observedAt: Long = android.os.SystemClock.elapsedRealtime(),
    ) : DodReadResult
    data object Unsupported : DodReadResult
    data object Unavailable : DodReadResult
    data object Busy : DodReadResult
}

@Composable
internal fun HomeDestinationSwitch(
    selected: HomeDestination, enabled: Boolean, pendingDodQuestions: UInt?, onSelect: (HomeDestination) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier = Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 5.dp),
        shape = RoundedCornerShape(15.dp),
        color = colors.surfaceContainer,
    ) {
        Row(
            Modifier.selectableGroup().padding(4.dp),
            horizontalArrangement = Arrangement.spacedBy(3.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            HomeDestination.entries.forEach { destination ->
                val label = when (destination) {
                    HomeDestination.Local -> stringResource(R.string.directory_local)
                    HomeDestination.Cloud -> stringResource(R.string.directory_cloud)
                    HomeDestination.Dod -> stringResource(R.string.dod_status_tab)
                }
                HarwSegment(
                    label, selected == destination, Modifier.weight(1f), enabled,
                    pendingQuestions = pendingDodQuestions.takeIf { destination == HomeDestination.Dod },
                ) { onSelect(destination) }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun HarwSegment(
    label: String,
    selected: Boolean,
    modifier: Modifier,
    enabled: Boolean = true,
    pendingQuestions: UInt? = null,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(11.dp),
        color = if (selected) colors.primaryContainer else colors.surfaceContainer,
        contentColor = if (selected) colors.onPrimaryContainer else colors.onSurfaceVariant,
    ) {
        Box(
            Modifier.selectable(selected, enabled = enabled, role = Role.Tab, onClick = onClick)
                .heightIn(min = 48.dp).padding(horizontal = 3.dp, vertical = 4.dp),
            contentAlignment = Alignment.Center,
        ) {
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(4.dp, Alignment.CenterHorizontally),
                itemVerticalAlignment = Alignment.CenterVertically,
            ) {
                Text(label, textAlign = TextAlign.Center, style = MaterialTheme.typography.labelLarge)
                if (pendingQuestions != null && pendingQuestions > 0u) DodQuestionBadge(pendingQuestions)
            }
        }
    }
}

@Composable
private fun DodQuestionBadge(count: UInt) {
    val description = pluralStringResource(
        R.plurals.dod_pending_question_count, count.coerceAtMost(Int.MAX_VALUE.toUInt()).toInt(), count.toString(),
    )
    Badge(Modifier.clearAndSetSemantics { contentDescription = description }) {
        Text(if (count > 99u) stringResource(R.string.dod_pending_question_overflow) else count.toString())
    }
}

internal enum class DodSection(val label: Int) {
    Overview(R.string.dod_status_overview),
    Sensors(R.string.dod_status_sensors),
    Findings(R.string.dod_status_findings),
    Incidents(R.string.dod_status_incidents),
    Decisions(R.string.dod_status_decisions),
    Inbox(R.string.dod_status_inbox),
}

private val DodSection.readsInbox: Boolean get() = this == DodSection.Overview || this == DodSection.Incidents ||
    this == DodSection.Decisions || this == DodSection.Inbox

private val DodSection.readsVerdicts: Boolean get() = this == DodSection.Decisions || this == DodSection.Incidents

/** Each page asks only for the parts it shows. */
internal fun dodPageQuery(
    section: DodSection, history: Boolean, findingAfter: MobileDodCursor?, journalAfter: MobileDodJournalCursor?,
    questionAfter: MobileDodQuestionCursor?, verdictBefore: MobileDodVerdictCursor?,
): MobileDodQuery = MobileDodQuery(
    includeVerdicts = section.readsVerdicts,
    feed = if (section == DodSection.Findings && history) MobileDodFeedRequest(findingAfter) else null,
    includeInbox = section.readsInbox,
    journalAfter = journalAfter.takeIf { section.readsVerdicts },
    questionAfter = questionAfter.takeIf { section == DodSection.Inbox },
    verdictBefore = verdictBefore.takeIf { section == DodSection.Decisions },
    includeAssignedDetails = section.readsInbox && section != DodSection.Decisions,
)

/** A missing part is an answer only when this read asked for it. */
internal fun MobileDodQuery.covers(section: DodSection): Boolean =
    (includeInbox || !section.readsInbox) && (includeVerdicts || !section.readsVerdicts)

internal data class DodPageRead(
    val scope: DodAlertScope, val query: MobileDodQuery, val ready: DodReadResult.Ready, val requestedAt: Long,
)

/** [fresh] only for the answer to the current visit of this page. A kept page is for reading, never for acting. */
internal data class DodShownRead(val page: DodPageRead, val fresh: Boolean) {
    val current: DodReadResult.Ready? get() = page.ready.takeIf { fresh }
}

/** A null [read] has not been answered yet. Only then an earlier page of the same scope stays visible. */
internal fun dodShownRead(
    scope: DodAlertScope?, active: DodAlertScope?, section: DodSection,
    read: DodReadResult?, kept: Map<DodSection, DodPageRead>,
): DodShownRead? {
    if (scope == null || scope != active) return null
    val own = kept[section]?.takeIf { it.scope == scope }
    return when (read) {
        is DodReadResult.Ready -> own?.takeIf { it.ready === read }?.let { DodShownRead(it, fresh = true) }
        null -> {
            // The page's own entry also keeps its scroll position valid.
            val page = own ?: kept.values.filter { it.scope == scope && it.query.covers(section) }
                .maxByOrNull { it.ready.observedAt }
            page?.let { DodShownRead(it, fresh = false) }
        }
        DodReadResult.Unavailable, DodReadResult.Unsupported, DodReadResult.Busy -> null
    }
}

/** An alert opens only on the answer to its own visit, never on a kept page. */
internal fun DodAlertDestination.opensOn(
    shown: DodShownRead?, snapshot: MobileDodSnapshot?, audit: DodDefenseAuditView, now: Long,
): Boolean {
    val ready = shown?.current ?: return false
    return snapshot != null && availableAt(snapshot, audit, now - ready.observedAt)
}

/** What every page gets. [nowUnix] continues the host's clock, so the two devices' wall clocks are never compared. */
internal data class DodPageContext(
    val snapshot: MobileDodSnapshot, val requestedAt: Long, val nowUnix: Long, val fresh: Boolean,
    val audit: DodDefenseAuditView, val openSection: (DodSection) -> Unit, val openFinding: (String) -> Unit,
)

/** The dispatcher says so itself. Without this field an older host leaves the state unknown. */
internal fun MobileDodSnapshot.dispatcherStopped(): Boolean = dispatcher?.state == "stopped"

internal fun dodSearchTerms(search: String): List<String> = search.split(' ', '\t', '\n').filter(String::isNotBlank)

internal fun dodTermsMatch(terms: List<String>, vararg fields: String?): Boolean =
    terms.all { term -> fields.any { field -> field?.contains(term, ignoreCase = true) == true } }

@Composable
internal fun DodScreen(
    connection: HarwConnection, state: WorkspaceState, authorization: ApprovalAuthorization,
    route: DodRoute, sections: DodSectionState, modifier: Modifier = Modifier,
    startLocal: (() -> Boolean)? = null, routeCurrent: () -> Boolean,
) {
    val scope = dodAlertScope(state)
    val destination = route.destination
    val linkedFinding = destination as? DodAlertDestination.Finding
    val linkedDispatch = destination as? DodAlertDestination.Dispatch
    val linkedGap = (destination as? DodAlertDestination.Coverage)?.target as? DodCoverageTarget.Gap
    var linkedTicket by remember(scope, route.visit) {
        mutableStateOf((destination as? DodAlertDestination.Question)?.ticket)
    }
    var handoff by remember(scope, route.visit) { mutableStateOf<MobileDodAssignedIncident?>(null) }
    var asking by remember(scope, route.visit) { mutableStateOf<MobileDodAssignedIncident?>(null) }
    var entered by remember(scope, route.visit) { mutableStateOf(destination == null) }
    // A linked alert is checked on its own page first, also after a rotation. Only then the kept tab is shown.
    fun liveSection() = if (destination == null || entered) sections.section else destination.section
    val section = liveSection()
    var sensorFilter by remember(scope, route.visit) { mutableStateOf<String?>(null) }
    var findingFilter by remember(scope, route.visit) { mutableStateOf(DodFindingFilter()) }
    var inboxSearch by remember(scope, route.visit) { mutableStateOf("") }
    var inboxFilter by remember(scope, route.visit) {
        mutableStateOf(if (linkedTicket != null) DodInboxFilter.Open else DodInboxFilter.All)
    }
    var questionAfter by remember(scope, route.visit) { mutableStateOf<MobileDodQuestionCursor?>(null) }
    var journalAfter by remember(scope, route.visit) { mutableStateOf(linkedDispatch?.after) }
    var verdictBefore by remember(scope, route.visit) { mutableStateOf<MobileDodVerdictCursor?>(null) }
    var incidentsBefore by remember(scope, route.visit) { mutableStateOf<MobileDodHistoryCursor?>(null) }
    // The list the reader is looking at. Display only: cards, answers and alerts use the current read.
    var heldIncidents by remember(scope, route.visit) { mutableStateOf<DodIncidentList?>(null) }
    var history by remember(scope, route.visit) { mutableStateOf(linkedFinding != null || linkedGap != null) }
    var findingAfter by remember(scope, route.visit) { mutableStateOf(linkedFinding?.after ?: linkedGap?.after) }
    var preferredReceipt by remember(scope, route.visit) { mutableStateOf<String?>(null) }
    var refresh by remember(route.visit) { mutableStateOf(0) }
    val fence = remember(
        scope, route.visit, section, findingAfter, history, journalAfter, questionAfter, verdictBefore, incidentsBefore, refresh,
    ) {
        DodReadFence(scope)
    }
    val currentFence by rememberUpdatedState(fence)
    val currentRoute by rememberUpdatedState(routeCurrent)
    // Null until this visit of the page has been answered.
    var read by remember(fence) { mutableStateOf<DodReadResult?>(null) }
    // Last answer per tab, in memory only. Another profile, server or link starts empty.
    var kept by remember(scope, route.visit) { mutableStateOf(emptyMap<DodSection, DodPageRead>()) }
    val pages = key(scope, route.visit) { rememberSaveableStateHolder() }
    var loading by remember(fence) { mutableStateOf(false) }
    var confirmationError by remember(fence) { mutableStateOf<String?>(null) }
    var checkingAnswer by remember(fence) { mutableStateOf(false) }
    val confirmationJobs = rememberCoroutineScope()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val context = LocalContext.current
    val keyguard = remember(context) { context.getSystemService(android.app.KeyguardManager::class.java) }
    fun unlocked() = lifecycle.currentState == Lifecycle.State.RESUMED &&
        keyguard?.isDeviceLocked == false && !keyguard.isKeyguardLocked
    var notificationMute by remember(context) { mutableStateOf<DodNotificationMute?>(null) }
    LaunchedEffect(context, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            notificationMute = readDodNotificationMute(context)
        }
    }
    // Dismissed warnings are display only. They never decide about an answer, an alert or a right.
    val noticeStore = remember(context) { DeviceStore(context.applicationContext) }
    val noticeCheckpoint = dodCheckpointScope(state)
    val noticeRevision by dodDismissalRevision.collectAsState()
    var dismissals by remember(noticeCheckpoint) { mutableStateOf<DodDismissals?>(null) }
    LaunchedEffect(noticeCheckpoint, noticeRevision) {
        dismissals = if (noticeCheckpoint == null) DodDismissals()
            else withContext(Dispatchers.IO) { noticeStore.readDodDismissals(noticeCheckpoint) }
    }
    var noticeOpen by remember(scope, route.visit) { mutableStateOf(false) }
    var noticeNotSaved by remember(scope, route.visit) { mutableStateOf(false) }
    val noticeJobs = rememberCoroutineScope()
    val shown = dodShownRead(scope, dodAlertScope(connection.state.value), section, read, kept)
    val incidents = if (section == DodSection.Incidents && shown != null) {
        val latest = dodIncidentList(shown.page.query, shown.page.ready.value)
        heldIncidents?.takeIf { it.place == latest?.place } ?: latest
    } else null
    // Answers, receipts, handoffs and alerts use only this. A kept page never gets there.
    val ready = shown?.current
    val snapshot = if (shown != null) shown.page.ready.value.snapshot.agedHealth(shown.page.ready.observedAt) else null
    val audit = if ((section == DodSection.Decisions || section == DodSection.Incidents) && snapshot != null && shown != null) {
        rememberDefenseAudit(snapshot, shown.page.requestedAt)
    } else DodDefenseAuditView(MobileDodDefenseAuditState.MISSING)
    val shownInbox = snapshot?.inbox
    val inboxCurrent = if (shown != null && shownInbox != null && snapshot != null) {
        currentSample(maxOf(snapshot.asOfUnix, shownInbox.asOfUnix), minOf(snapshot.asOfUnix, shownInbox.asOfUnix),
            shown.page.ready.observedAt)
    } else false
    val inbox = shownInbox.takeIf { ready != null }
    val actor = inbox?.answerScope
    val rawAnswerState by connection.dodAnswers.state.collectAsState()
    val answer = rawAnswerState.takeIf { it.scope == scope && it.recipient == actor && actor != null } ?: DodAnswerStatus()
    // For display only: unconfirmed answers stay visible while the page is read again.
    val shownActor = shownInbox?.answerScope
    val shownAnswer = rawAnswerState.takeIf { it.scope == scope && it.recipient == shownActor && shownActor != null }
        ?: DodAnswerStatus()
    val lookup = answer.receiptRequest(actor, preferredReceipt).takeIf { section == DodSection.Inbox }
    var receiptNotice by remember(fence, actor, lookup) { mutableStateOf<Int?>(null) }
    var help by remember(fence, shownActor, shownInbox?.ownerEpoch, state.sessionResetEpoch) {
        mutableStateOf<DodHelpTarget?>(null)
    }
    val selectedSection = section
    val selectedQuestion = questionAfter
    val selectedFinding = findingAfter
    val selectedJournal = journalAfter
    val selectedVerdict = verdictBefore
    val selectedIncidents = incidentsBefore
    val selectedHistory = history
    val selectedRefresh = refresh
    fun current() = fence.accepts(currentFence, dodAlertScope(connection.state.value), currentRoute()) &&
        liveSection() == selectedSection && questionAfter == selectedQuestion && findingAfter == selectedFinding &&
        journalAfter == selectedJournal && verdictBefore == selectedVerdict && incidentsBefore == selectedIncidents &&
        history == selectedHistory && refresh == selectedRefresh

    val query = remember(fence) {
        dodPageQuery(section, history, findingAfter, journalAfter, questionAfter, verdictBefore)
            .withIncidentHistory(section, incidentsBefore)
    }
    LaunchedEffect(fence) {
        if (scope == null) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (destination != null && !entered) read = DodReadResult.Unavailable
            while (current()) {
                if (destination != null && !entered && !unlocked()) {
                    read = DodReadResult.Unavailable
                    delay(1_000)
                    continue
                }
                loading = true
                val requestedAt = android.os.SystemClock.elapsedRealtime()
                val result = try { connection.readDod(scope, query) } finally { loading = false }
                if (!current()) break
                if (result != DodReadResult.Busy) {
                    // Include the round trip in the audit age. A busy read
                    // must not give an older snapshot a new starting time.

                    // Polling never moves the reader. New entries only announce themselves.
                    if (selectedSection == DodSection.Incidents) {
                        heldIncidents = (result as? DodReadResult.Ready)?.let {
                            dodHeldIncidents(heldIncidents, dodIncidentList(query, it.value))
                        }
                    }
                    // Written before the read, which is only shown with its own
                    // entry. A refused or failed read removes every kept page.
                    kept = if (result is DodReadResult.Ready) {
                        kept + (selectedSection to DodPageRead(scope, query, result, requestedAt))
                    } else emptyMap()
                    read = result
                }
                delay(if (result == DodReadResult.Busy) 1_000 else 15_000)
            }
        }
    }

    fun canAsk() = section == DodSection.Inbox && scope != null && ready != null && read === ready &&
        current() && unlocked() && !checkingAnswer && !authorization.busy && !answer.sending
    help?.let { target ->
        val facts = if (ready != null && shown != null && snapshot != null && section == DodSection.Inbox && scope != null &&
            target.listKey == dodHelpListKey(inboxSearch, inboxFilter)) {
            val age = (android.os.SystemClock.elapsedRealtime() - shown.page.requestedAt).coerceAtLeast(0L)
            dodHelpFacts(snapshot, target, questionAfter, snapshot.asOfUnix + age / 1000,
                ready.value.answerSupported && shownActor != null, shownAnswer)
        } else null
        if (facts == null) {
            LaunchedEffect(target) { if (help === target) help = null }
        } else key(target) {
            DodQuestionChat(facts, current = { help === target && canAsk() }, startLocal = startLocal) { help = null }
        }
    }

    // No tab change by swipe while the tabs are hidden or an answer is being confirmed or sent.
    val swipeReady = entered && help == null && handoff == null && !checkingAnswer && !authorization.busy &&
        !(rawAnswerState.scope == scope && rawAnswerState.sending)
    SideEffect { sections.swipeReady = swipeReady }
    DisposableEffect(sections) { onDispose { sections.swipeReady = false } }

    val notificationTicket = linkedTicket
    fun matchesAlert(): Boolean = destination != null && scope != null && scope == route.scope &&
        ready != null && read === ready && current() &&
        destination.opensOn(shown, snapshot, audit, android.os.SystemClock.elapsedRealtime())
    if (!entered && destination != null) {
        val accepted = unlocked() && matchesAlert()
        LaunchedEffect(fence, ready, accepted) {
            if (accepted && scope != null && unlocked() && matchesAlert()) {
                entered = true
                recordDodAlertOpened(context, scope, route)
            }
        }
        val text = if (loading || accepted) R.string.dod_status_loading else R.string.dod_alert_expired
        DodCard { Text(stringResource(text)) }
        return
    }

    // Every handoff waits for a new inbox read on this exact profile and link.
    // A changed grant or ticket never opens a replacement by finding ID.
    val pendingHandoff = handoff
    if (pendingHandoff != null) {
        val ticket = if (ready != null && current()) ready.value.snapshot.assignedTicket(
            pendingHandoff, android.os.SystemClock.elapsedRealtime() - ready.observedAt,
        ) else null
        LaunchedEffect(fence, ready, ticket) {
            if (ticket != null && ready != null && current() && handoff == pendingHandoff &&
                ready.value.snapshot.assignedTicket(
                    pendingHandoff, android.os.SystemClock.elapsedRealtime() - ready.observedAt,
                ) == ticket
            ) {
                linkedTicket = ticket
                handoff = null
            }
        }
        DodCard {
            Text(stringResource(if (loading || ticket != null) R.string.dod_status_loading else R.string.dod_assigned_stale))
            TextButton(onClick = {
                handoff = null
                linkedTicket = null
                sections.section = DodSection.Overview
            }) { Text(stringResource(R.string.common_back)) }
        }
        return
    }

    LaunchedEffect(fence, inbox, actor) {
        if (scope == null || !current() || inbox == null) return@LaunchedEffect
        connection.dodAnswers.bindRecipient(scope, actor)
    }

    // Reading the ordinary inbox cannot resolve or resubmit a stored decision.
    // Ask for the complete original request on a separate action visit. Keep
    // normal polling independent if that optional carrier is unavailable.
    LaunchedEffect(fence, ready?.observedAt, actor, lookup, rawAnswerState.binding) {
        if (scope == null || actor == null || lookup == null || ready == null ||
            !current() || !ready.value.answerSupported || inbox?.sourceCurrent != true
        ) return@LaunchedEffect
        fun sameRequest() = current() && read === ready &&
            connection.dodAnswers.recipientCurrent(scope, actor, answer.binding) &&
            connection.dodAnswers.state.value.receiptRequest(actor, lookup.requestId) == lookup
        if (!sameRequest()) return@LaunchedEffect
        val result = connection.dodAnswers.checkReceipt(scope, actor, lookup) { binding ->
            connection.readDodReceipt(scope, actor, binding, lookup)
        }
        if (!sameRequest()) return@LaunchedEffect
        when (result) {
            is DodAnswerResult.Accepted -> {
                val receipt = answer.exactReceipt(actor, listOf(result.receipt))
                if (receipt?.request == lookup) {
                    preferredReceipt = null
                    connection.dodAnswers.reconcile(scope, actor, receipt)
                }
            }
            DodAnswerResult.Unavailable -> receiptNotice = R.string.dod_receipt_unavailable
            DodAnswerResult.Unknown -> receiptNotice = R.string.dod_status_receipt_missing
        }
    }

    fun answerLabel(choice: MobileDodAnswer) = context.getString(dodAnswerLabel(choice))

    fun submit(question: MobileDodQuestion, choice: MobileDodAnswer) {
        if (scope == null || actor == null || !current() || !questionCurrent(ready, question.ticket) ||
            !answer.mayAnswer(question.ticket) || checkingAnswer || authorization.busy) return
        val node = state.profile?.serverNodeId ?: return
        val request = MobileDodAnswerRequest(java.util.UUID.randomUUID().toString(), question.ticket, choice)
        confirmationError = null
        authorization.confirm(
            "$node · ${answerLabel(choice)} · ${question.ticket.findingId}",
            title = context.getString(dodAnswerConfirmationTitle(choice)),
        ) { error ->
            if (!current()) return@confirm
            if (error != null) {
                confirmationError = error
                return@confirm
            }
            checkingAnswer = true
            confirmationJobs.launch {
                try {
                    val refreshed = connection.readDod(scope, MobileDodQuery(
                        includeVerdicts = false, feed = null, includeInbox = true,
                        journalAfter = null, questionAfter = questionAfter,
                        includeAssignedDetails = false,
                    )) as? DodReadResult.Ready
                    if (!current()) return@launch
                    if (!questionCurrent(refreshed, request.ticket) || refreshed?.value?.snapshot?.inbox?.answerScope != actor) {
                        confirmationError = context.getString(R.string.dod_status_revalidate_failed)
                    } else connection.dodAnswers.submit(scope, actor, request) {
                        current() && questionCurrent(ready, request.ticket) && questionCurrent(refreshed, request.ticket)
                    }
                } finally {
                    if (current()) checkingAnswer = false
                }
            }
        }
    }

    val allowOverview = route.scope == null && section == DodSection.Overview
    var overviewAccess by remember(route.visit, allowOverview, state.profileCatalog, state.generation,
        state.sessionResetEpoch, state.deviceNodeId) { mutableStateOf<DodOverviewAccess?>(null) }
    var overviewUnavailable by remember(route.visit, allowOverview, state.profileCatalog, state.generation,
        state.sessionResetEpoch, state.deviceNodeId) { mutableStateOf(false) }
    if (allowOverview) overviewAccess?.let { access ->
        DodMultiNodeOverview(access, currentRoute) {
            if (overviewAccess === access) overviewAccess = null
        }
    }
    var assignmentOpen by remember(route.visit, allowOverview) { mutableStateOf(false) }
    if (allowOverview && assignmentOpen) {
        DodAssistantAssignmentDialog(connection, onProtect = {}) { assignmentOpen = false }
    }
    asking?.let { finding ->
        DodAssistantAssignmentDialog(connection, onProtect = {}, finding = finding) { asking = null }
    }

    fun dismissNotice(states: List<DodSourceState>, now: Long) {
        noticeJobs.launch {
            val saved = noticeCheckpoint?.let { key ->
                withContext(Dispatchers.IO) {
                    noticeStore.saveDodDismissals(key, { dodCheckpointScope(connection.state.value) == key }) {
                        it.dismiss(states, now)
                    }
                }
            }
            if (saved != null) {
                dismissals = saved
                noticeOpen = false
            }
            noticeNotSaved = saved == null
        }
    }

    fun openFindings(sensor: String?, filter: DodFindingFilter) {
        sensorFilter = sensor
        findingFilter = filter
        history = false
        findingAfter = null
        pages.removeState(DodSection.Findings.name)
        sections.section = DodSection.Findings
    }
    val pending by dodPendingQuestions.collectAsState()
    val pendingQuestions = pending?.takeIf { it.scope == scope }?.count
    val waiting = scope != null && read == null

    Column(modifier.fillMaxWidth()) {
        DodScreenHeader(
            state.profile?.serverNodeId.takeIf { state.online }, state.online && !loading, section, pendingQuestions,
            onRefresh = { heldIncidents = null; refresh++ }, onSelection = { sections.section = it },
        )
        // Constant height, so the page below never jumps.
        Box(Modifier.fillMaxWidth().height(4.dp)) {
            if (waiting) {
                val description = stringResource(R.string.dod_status_loading)
                LinearProgressIndicator(Modifier.fillMaxWidth().semantics { contentDescription = description })
            }
        }
        // Every tab keeps its own scroll position. The page on screen is rebuilt
        // with its holder, so it never carries a position to another server or link.
        key(scope, route.visit) {
            pages.SaveableStateProvider(selectedSection.name) {
                LazyColumn(
                    // Another part of the incidents list starts at its top.
                    Modifier.weight(1f).fillMaxWidth(), state = key(incidents?.place) { rememberLazyListState() },
                    contentPadding = androidx.compose.foundation.layout.PaddingValues(top = 8.dp, bottom = 24.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    val reportedSensors = snapshot?.let { dodReportedSensors(it.health, it.sensors, it.sensorsTruncated) }
                        .takeIf { snapshot?.healthStale == false }
                    val notice: LazyListScope.() -> Unit = {
                        if (notificationMute != null || snapshot != null) item(key = "dod-notice") {
                            // The age of a page that is being reloaded is no new warning.
                            val source = if (ready != null) snapshot else shown?.page?.ready?.value?.snapshot
                            // The host's clock goes on, the phone's wall clock is never used.
                            val now = if (source != null && shown != null) source.asOfUnix +
                                (android.os.SystemClock.elapsedRealtime() - shown.page.requestedAt).coerceAtLeast(0L) / 1_000L
                            else 0L
                            // A page without an inbox keeps the last state of this visit.
                            val lastInbox = kept.values.filter { it.scope == scope && it.query.includeInbox }
                                .maxByOrNull { it.ready.observedAt }?.ready?.value?.snapshot?.inbox
                            val states = source?.let { dodSourceStates(it, now, lastInbox) }.orEmpty()
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                notificationMute?.let { DodNotificationMuteNotice(it) }
                                if (snapshot != null) DodPageNotice(
                                    snapshot, states, now, reportedSensors, dismissals, noticeOpen, noticeNotSaved,
                                    onOpen = { noticeOpen = true },
                                    onClose = { noticeOpen = false; noticeNotSaved = false },
                                    onDismiss = { dismissNotice(states, now) },
                                )
                            }
                        }
                    }
                    if (selectedSection != DodSection.Overview || snapshot == null || shown == null) notice()
                    if (snapshot == null || shown == null) {
                        item { DodUnavailable(state, read, loading || waiting) }
                    } else {
                        val focus = destination?.takeIf { matchesAlert() }
                        val answered = shown.page.ready
                        val asked = shown.page.query
                        val requestedAt = shown.page.requestedAt
                        // The overview says first whether everything is fine.
                        var assigned: (LazyListScope.() -> Unit)? = null
                        if (selectedSection == DodSection.Overview || selectedSection == DodSection.Incidents) {
                            val open: ((MobileDodAssignedIncident) -> Unit)? = if (ready != null) {
                                { selected ->
                                    if (current() && read === ready && snapshot.assignedTicket(
                                            selected, android.os.SystemClock.elapsedRealtime() - ready.observedAt,
                                        ) != null
                                    ) {
                                        linkedTicket = null
                                        inboxFilter = DodInboxFilter.Open
                                        inboxSearch = ""
                                        questionAfter = null
                                        preferredReceipt = null
                                        handoff = selected
                                        pages.removeState(DodSection.Inbox.name)
                                        sections.section = DodSection.Inbox
                                    }
                                }
                            } else null
                            val ask: ((MobileDodAssignedIncident) -> Unit)? = if (ready != null) {
                                { selected ->
                                    if (current() && read === ready && snapshot.currentAssignment(
                                            selected, android.os.SystemClock.elapsedRealtime() - ready.observedAt,
                                        )
                                    ) asking = selected
                                }
                            } else null
                            val rows: LazyListScope.() -> Unit = {
                                items(snapshot.assignments.orEmpty()) { assignment ->
                                    DodAssignedIncident(snapshot, assignment, answered.observedAt, open, ask)
                                }
                            }
                            if (selectedSection == DodSection.Overview) assigned = rows else rows()
                        } else if (selectedSection == DodSection.Inbox && notificationTicket != null && ready != null) {
                            items(snapshot.assignments.orEmpty().filter {
                                snapshot.assignedTicket(it, android.os.SystemClock.elapsedRealtime() - ready.observedAt) == notificationTicket
                            }) { assignment ->
                                DodAssignedIncident(snapshot, assignment, ready.observedAt, onOpen = null)
                            }
                        }
                        val page = DodPageContext(
                            snapshot, requestedAt,
                            nowUnix = snapshot.asOfUnix +
                                (android.os.SystemClock.elapsedRealtime() - requestedAt).coerceAtLeast(0L) / 1_000L,
                            fresh = ready != null, audit = audit,
                            openSection = { if (current()) sections.section = it },
                            openFinding = { id -> if (current()) openFindings(null, DodFindingFilter(search = id)) },
                        )
                        // Paging describes what was really read, not the page that is still loading.
                        when (selectedSection) {
                            DodSection.Overview -> {
                                val key = dodCheckpointScope(state)
                                val alertControls: (@Composable () -> Unit)? = if (key != null && scope != null) {
                                    { DodAlertControls(connection, scope, key) }
                                } else null
                                dodOverviewPage(page, reportedSensors, inboxCurrent, alertControls, notice, assigned)
                            }
                            DodSection.Sensors -> dodSensorsPage(page, (focus as? DodAlertDestination.Coverage)?.target) { id ->
                                if (current()) openFindings(id, findingFilter)
                            }
                            DodSection.Findings -> dodFindingsPage(
                                page, answered.value.feedSupported, asked.feed != null, asked.feed?.after, sensorFilter,
                                (focus as? DodAlertDestination.Finding)?.cursor, { sensorFilter = null },
                                filter = findingFilter,
                                onFilter = { findingFilter = it },
                                label = { context.getString(it) },
                            ) { replay, after ->
                                history = replay
                                findingAfter = after
                            }
                            DodSection.Incidents -> dodIncidentsPage(
                                page, incidents, dodIncidentsPending(asked, answered.value), inboxCurrent,
                                onOlder = { if (current()) incidentsBefore = it },
                                onNewest = {
                                    if (current()) {
                                        incidentsBefore = null
                                        heldIncidents = null
                                    }
                                },
                            ) { journalAfter = it }
                            DodSection.Decisions -> dodDecisionsPage(page, asked.verdictBefore, { verdictBefore = it },
                                (focus as? DodAlertDestination.Enforcement)?.row,
                                (focus as? DodAlertDestination.Dispatch)?.row) { journalAfter = it }
                            DodSection.Inbox -> dodInboxPage(
                                page, answered.value.pagingSupported,
                                answered.value.answerSupported && shownActor != null, shownAnswer,
                                confirmationError, lookup?.requestId, receiptNotice,
                                ready != null && !loading && !checkingAnswer && !authorization.busy && scope != null &&
                                    snapshot.healthStale == false && snapshot.source == "system" && inboxCurrent,
                                asked.questionAfter, { questionAfter = it },
                                focused = linkedTicket?.takeIf { ready != null && dodQuestionStillOpen(ready, it) },
                                search = inboxSearch,
                                onSearch = { inboxSearch = it.take(160) },
                                filter = inboxFilter,
                                onFilter = { inboxFilter = it },
                                onCheck = { requestId -> preferredReceipt = requestId; refresh++ },
                                label = { context.getString(it) },
                                onAsk = if (ready == null) null else { request ->
                                    if (canAsk()) help = DodHelpTarget(request.ticket, request.listedTickets, request.listKey)
                                },
                                onAnswer = ::submit,
                            )
                        }
                    }
                    if (allowOverview) {
                        val wakeControls: (@Composable () -> Unit)? = if (snapshot == null && scope == null) {
                            { DodWakeControls(connection) }
                        } else null
                        dodOverviewServices(
                            serversEligible = PinnedOnionAnchor.of(state) != null && !state.workerProfile && state.profileReady,
                            serversOpen = overviewAccess != null, serversUnavailable = overviewUnavailable,
                            onServers = {
                                if (currentRoute() && overviewAccess == null) {
                                    overviewAccess = connection.dodOverviewAccess()
                                    overviewUnavailable = overviewAccess == null
                                }
                            },
                            assignmentEnabled = !state.local,
                            onAssignment = { if (currentRoute()) assignmentOpen = true },
                            wakeControls = wakeControls,
                        )
                    }
                }
            }
        }
    }
}

@Composable
internal fun DodScreenHeader(
    node: String?, canRefresh: Boolean, section: DodSection, pendingQuestions: UInt?,
    onRefresh: () -> Unit, onSelection: (DodSection) -> Unit,
) {
    val server = node ?: stringResource(R.string.dod_status_disconnected)
    val scale = LocalConfiguration.current.fontScale.coerceAtLeast(1f)
    BoxWithConstraints(Modifier.fillMaxWidth()) {
        // Keep all six destinations reachable without cutting off a neighbouring label at the edge.
        val compact = maxWidth < 840.dp * scale
        val withBadge = pendingQuestions != null && pendingQuestions > 0u
        val stackServer = maxWidth < (if (withBadge) 400.dp else 356.dp) * scale
        Column {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = pageInset),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (compact) Box(Modifier.weight(1.25f)) {
                    var expanded by remember { mutableStateOf(false) }
                    TextButton(onClick = { expanded = true }) {
                        Text(
                            stringResource(section.label), Modifier.weight(1f, fill = false),
                            style = MaterialTheme.typography.titleSmall,
                        )
                        Icon(Icons.Outlined.KeyboardArrowDown, null)
                        if (pendingQuestions != null && pendingQuestions > 0u) DodQuestionBadge(pendingQuestions)
                    }
                    DropdownMenu(expanded = expanded, onDismissRequest = { expanded = false }) {
                        for (tab in DodSection.entries) {
                            DropdownMenuItem(
                                text = { Text(stringResource(tab.label)) },
                                leadingIcon = if (section == tab) { { Icon(Icons.Outlined.Check, null) } } else null,
                                trailingIcon = if (tab == DodSection.Inbox && pendingQuestions != null && pendingQuestions > 0u) {
                                    { DodQuestionBadge(pendingQuestions) }
                                } else null,
                                modifier = Modifier.semantics { selected = section == tab },
                                onClick = { expanded = false; onSelection(tab) },
                            )
                        }
                    }
                }
                if (!stackServer) DodServerName(server, Modifier.weight(1f))
                IconButton(onClick = onRefresh, enabled = canRefresh) {
                    Icon(Icons.Outlined.Refresh, stringResource(R.string.unified_home_refresh))
                }
            }
            if (stackServer) DodServerName(server, Modifier.padding(horizontal = pageInset).padding(bottom = 6.dp))
            if (!compact) SecondaryTabRow(selectedTabIndex = section.ordinal, containerColor = Color.Transparent) {
                for (tab in DodSection.entries) Tab(
                    selected = section == tab, onClick = { onSelection(tab) },
                    text = {
                        Row(horizontalArrangement = Arrangement.spacedBy(4.dp), verticalAlignment = Alignment.CenterVertically) {
                            Text(stringResource(tab.label), Modifier.weight(1f, fill = false))
                            if (tab == DodSection.Inbox && pendingQuestions != null && pendingQuestions > 0u) {
                                DodQuestionBadge(pendingQuestions)
                            }
                        }
                    },
                )
            }
        }
    }
}

@Composable
private fun DodServerName(server: String, modifier: Modifier) {
    Text(
        server, modifier, style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis,
    )
}

/** The one place for messages about the source, the same on every tab. A dismissed warning
 * leaves its headline here, in its own colour. */
@Composable
private fun DodPageNotice(
    snapshot: MobileDodSnapshot, states: List<DodSourceState>, now: Long, sensors: DodReportedSensors?,
    dismissals: DodDismissals?, open: Boolean, notSaved: Boolean,
    onOpen: () -> Unit, onClose: () -> Unit, onDismiss: () -> Unit,
) {
    val past = snapshot.dispatcher?.gap?.takeIf { gap ->
        gap.closedUnix != null && states.any { it.kind == DodSourceKind.PastGap }
    }?.let { dodPastGapText(it) }
    val headlines = states.filter { it.kind != DodSourceKind.PastGap }
    val problems = headlines.filter { it.rank >= DodRankAttention }
    val visible = problems.any { dismissals?.hides(it, now) != true }
    val worst = headlines.firstOrNull()
    // Until the dismissed warnings are loaded only the line is shown, so nothing flashes.
    if (worst != null && (open || (dismissals != null && visible))) {
        // An older failure says nothing once there is nothing left to dismiss.
        val lines = dodNoticeLines(worst) +
            listOfNotNull(if (notSaved && visible) stringResource(R.string.dod_notice_not_saved) else null)
        DodNoticeCard(
            stringResource(worst.title), lines.joinToString("\n").ifEmpty { null }, worst.tone,
            actions = {
                if (visible) TextButton(onClick = onDismiss) { Text(stringResource(R.string.dod_notice_dismiss)) }
                else TextButton(onClick = onClose) { Text(stringResource(R.string.dod_notice_close)) }
            },
        )
        for (state in problems) if (state != worst) DodNoticeCard(
            stringResource(state.title), dodNoticeLines(state).joinToString("\n").ifEmpty { null }, state.tone,
        )
        DodCard {
            DodTechnicalDetails("dod-source") {
                DodSourceFacts(snapshot, sensors)
                past?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
            }
        }
    } else if (worst != null) {
        DodStatusLine(
            stringResource(worst.title), worst.tone,
            actionLabel = stringResource(R.string.dod_notice_show), onClick = onOpen,
        )
    }
}

/** Since when, why, what it means and what to do. What is not known is said or left out, never guessed. */
@Composable
private fun dodNoticeLines(state: DodSourceState): List<String> {
    val label = state.sinceLabel
    val since = when {
        state.sinceUnix != null && label != null -> stringResource(label, dodNoticeTime(state.sinceUnix))
        state.kind == DodSourceKind.LegacyOutdated -> stringResource(R.string.dod_notice_legacy_unknown)
        state.rank >= DodRankAttention -> stringResource(R.string.dod_notice_since_unknown)
        else -> null
    }
    val reason = if (state.kind == DodSourceKind.Stopped || state.kind == DodSourceKind.CatchingUp) {
        stringResource(dodReasonText(state.reason) ?: R.string.dod_look_reason_other)
    } else null
    return listOfNotNull(
        since, reason, state.meaning?.let { stringResource(it) }, state.advice?.let { stringResource(it) },
    )
}

/** An absolute time. The notice card is a live region, so an age would be read aloud again every minute. */
@Composable
internal fun dodNoticeTime(unix: Long): String {
    val locale = LocalConfiguration.current.locales[0]
    return dodValue(runCatching {
        DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.SHORT).withLocale(locale)
            .format(Instant.ofEpochSecond(unix).atZone(ZoneId.systemDefault()))
    }.getOrNull())
}

@Composable
internal fun dodPastGapText(gap: MobileDodDispatcherGap): String? {
    val closedUnix = gap.closedUnix ?: return null
    val closed = dodNoticeTime(closedUnix)
    val sentence = gap.atUnix?.let { stringResource(R.string.dod_notice_past_between, dodNoticeTime(it), closed) }
        ?: stringResource(R.string.dod_notice_past_until, closed)
    val lines = dodPastCount(R.plurals.dod_notice_past_lines, gap.skippedLines)
    val missing = dodPastCount(R.plurals.dod_notice_past_missing, gap.missingRows)
    return listOfNotNull(sentence, lines, missing).joinToString(" ")
}

/** Null for nothing to tell: zero, or a count the server does not know. */
@Composable
private fun dodPastCount(@PluralsRes label: Int, count: ULong?): String? {
    if (count == null || count == 0uL) return null
    val shown = count.coerceAtMost(Int.MAX_VALUE.toULong()).toInt()
    return pluralStringResource(label, shown, shown)
}

@Composable
private fun DodNotificationMuteNotice(muted: DodNotificationMute) {
    val message = when (muted) {
        DodNotificationMute.App -> stringResource(R.string.dod_notifications_app_muted)
        is DodNotificationMute.Channels -> pluralStringResource(R.plurals.dod_notifications_channels_muted, muted.count, muted.count)
    }
    DodCard {
        Text(message, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite }, color = MaterialTheme.colorScheme.error)
    }
}

private fun questionCurrent(read: DodReadResult.Ready?, expected: MobileDodTicket): Boolean {
    val ready = read ?: return false
    val snapshot = ready.value.snapshot
    val inbox = snapshot.inbox ?: return false
    if (!ready.value.answerSupported || inbox.answerScope == null || !inbox.sourceCurrent || snapshot.healthStale != false ||
        snapshot.source != "system") return false
    return dodQuestionStillOpen(ready, expected)
}

private fun dodQuestionStillOpen(ready: DodReadResult.Ready, expected: MobileDodTicket): Boolean {
    val snapshot = ready.value.snapshot
    val inbox = snapshot.inbox ?: return false
    val age = android.os.SystemClock.elapsedRealtime() - ready.observedAt
    if (!snapshot.currentHealth(age) || inbox.questionGap || !inbox.sourceCurrent ||
        inbox.ownerEpoch != expected.ownerEpoch) return false
    return inbox.questions.singleOrNull { it.ticket == expected }?.let {
        dodSampleRemaining(maxOf(snapshot.asOfUnix, inbox.asOfUnix), minOf(snapshot.asOfUnix, inbox.asOfUnix),
            age, plannedEnd = it.expiresUnix) > 0L
    } == true
}

@Composable
private fun DodUnavailable(state: WorkspaceState, read: DodReadResult?, loading: Boolean) {
    DodCard {
        val label = when {
            loading -> R.string.dod_status_loading
            !state.online -> R.string.dod_status_connect
            read is DodReadResult.Unsupported || state.dodLinkGeneration == null -> R.string.dod_status_unsupported
            else -> R.string.dod_status_unavailable
        }
        Text(stringResource(label), Modifier.semantics { heading() })
    }
}

@Composable
private fun DodSourceFacts(snapshot: MobileDodSnapshot, sensors: DodReportedSensors?) {
    val style = MaterialTheme.typography.bodyMedium
    Text(
        stringResource(if (snapshot.source == "system") R.string.dod_status_verified else R.string.dod_status_unverified),
        style = style,
    )
    Text(stringResource(R.string.dod_status_snapshot, dodTime(snapshot.asOfUnix)), style = style)
    snapshot.healthWrittenUnix?.let {
        Text(stringResource(R.string.dod_status_health_time, dodTime(it)), style = style)
    }
    snapshot.ownerStatus?.let {
        Text(stringResource(R.string.dod_status_dispatcher, dodStatus(it)), style = style)
    }
    if (sensors != null) {
        val label = if (sensors.truncated) R.string.dod_health_bound_partial else R.string.dod_health_bound
        Text(stringResource(label, sensors.bound, sensors.applicable), style = style)
    } else if (snapshot.health == "readable" && snapshot.healthStale == false) {
        Text(stringResource(R.string.dod_health_no_rows), style = style)
    }
    snapshot.inbox?.let {
        Text(stringResource(R.string.dod_status_questions, it.pendingTotal.toString(), it.queued.toString()), style = style)
    }
}

@Composable
internal fun DodRetainedFindings(snapshot: MobileDodSnapshot) {
    val total = snapshot.findingsRetainedTotal.takeIf {
        snapshot.source == "system" && snapshot.findingsState == "readable"
    }
    DodHeading(
        if (total == null) stringResource(R.string.dod_total_unknown)
        else stringResource(R.string.dod_total_retained, total.toString()),
    )
    val counts = snapshot.retainedSeverity()
    if (counts == null) {
        Text(stringResource(R.string.dod_health_retained_severity_unknown))
    } else {
        Text(stringResource(R.string.dod_health_severity_high, counts.critical.toString(), counts.high.toString()))
        Text(stringResource(
            R.string.dod_health_severity_rest, counts.medium.toString(), counts.low.toString(), counts.info.toString(),
        ))
        Text(stringResource(R.string.dod_health_severity_other, counts.other.toString()))
    }
}

@Composable
internal fun DodRecentFindings(snapshot: MobileDodSnapshot) {
    DodRetainedFindings(snapshot)
    val page = dodFindingSummary(
        snapshot.source, snapshot.findingsState, snapshot.findingsComplete, snapshot.verifiedEmpty,
        snapshot.findings.map { it.severity },
    )
    when (page.scope) {
        DodFindingPageScope.Unavailable -> Text(stringResource(R.string.dod_health_findings_unavailable))
        DodFindingPageScope.VerifiedEmpty -> Text(stringResource(R.string.dod_health_findings_empty))
        DodFindingPageScope.Recent, DodFindingPageScope.Partial -> {
            val label = if (page.scope == DodFindingPageScope.Partial) {
                R.string.dod_health_findings_partial
            } else {
                R.string.dod_health_findings_page
            }
            DodHeading(stringResource(label, page.size))
            if (page.size > 0) {
                Text(stringResource(
                    R.string.dod_health_severity_high, page["critical"].toString(), page["high"].toString(),
                ))
                Text(stringResource(
                    R.string.dod_health_severity_rest, page["medium"].toString(),
                    page["low"].toString(), page["info"].toString(),
                ))
                if (page["other"] > 0) {
                    Text(stringResource(R.string.dod_health_severity_other, page["other"].toString()))
                }
            }
        }
    }
}

@Composable
internal fun dodValue(value: Any?): String = value?.toString() ?: stringResource(R.string.dod_status_unknown)

/** [summary] replaces the count of technical log rows. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun DodJournalPaging(
    inbox: MobileDodInbox, onPage: (MobileDodJournalCursor?) -> Unit, summary: String? = null,
) {
    val journal = inbox.journal ?: return
    val start = journal.headSequence - journal.retainedTotal.toULong()
    Text(
        summary ?: stringResource(
            R.string.dod_status_routing_events, journal.rows.size, journal.retainedTotal.toString(),
        ),
    )
    if (journal.gap) Text(stringResource(R.string.dod_health_journal_gap))
    FlowRow {
        TextButton(onClick = { onPage(null) }) { Text(stringResource(R.string.dod_status_recent)) }
        TextButton(enabled = journal.retainedTotal > 0u,
            onClick = { onPage(MobileDodJournalCursor(inbox.ownerEpoch, start)) }) { Text(stringResource(R.string.dod_status_oldest)) }
        if (journal.more) TextButton(
            onClick = { onPage(MobileDodJournalCursor(inbox.ownerEpoch, journal.nextSequence)) },
        ) { Text(stringResource(R.string.dod_status_next)) }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun <T> DodInboxSearch(
    search: String, onSearch: (String) -> Unit, options: List<T>, selected: T, onSelect: (T) -> Unit, label: (T) -> Int,
) {
    val searchLabel = stringResource(R.string.dod_inbox_search_page)
    TextField(
        value = search, onValueChange = onSearch,
        modifier = Modifier.fillMaxWidth().dodHoldsSwipe().semantics { contentDescription = searchLabel },
        placeholder = { Text(searchLabel, maxLines = 1, overflow = TextOverflow.Ellipsis) },
        leadingIcon = { Icon(Icons.Outlined.Search, null) },
        trailingIcon = if (search.isEmpty()) null else ({
            IconButton(onClick = { onSearch("") }) {
                Icon(Icons.Outlined.Close, stringResource(R.string.dod_inbox_clear_search))
            }
        }),
        singleLine = true, shape = RoundedCornerShape(14.dp),
        colors = TextFieldDefaults.colors(
            focusedIndicatorColor = Color.Transparent, unfocusedIndicatorColor = Color.Transparent,
            focusedContainerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
            unfocusedContainerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        ),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    HarwActions(Modifier.selectableGroup()) {
        options.forEach { option ->
            FilterChip(
                selected = selected == option, onClick = { onSelect(option) },
                label = { Text(stringResource(label(option))) }, border = null,
                colors = androidx.compose.material3.FilterChipDefaults.filterChipColors(
                    containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
                ),
            )
        }
    }
}

@Composable
internal fun DodHeading(text: String) {
    Text(text, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleMedium)
}

@Composable
internal fun DodFindingAction(label: Int, findingId: String) {
    val text = stringResource(label)
    val description = stringResource(R.string.dod_status_action_finding, text, findingId)
    Text(text, Modifier.clearAndSetSemantics { contentDescription = description })
}

@Composable
internal fun DodCard(stateDescription: String? = null, content: @Composable () -> Unit) {
    Surface(
        Modifier.fillMaxWidth().padding(horizontal = pageInset).then(
            if (stateDescription == null) Modifier else Modifier.semantics { this.stateDescription = stateDescription }
        ),
        shape = RoundedCornerShape(16.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(cardInset), verticalArrangement = Arrangement.spacedBy(8.dp)) { content() }
    }
}

internal data class DodDefenseAuditView(
    val state: MobileDodDefenseAuditState,
    val history: MobileDodDefenseAudit? = null,
    val expiresInMillis: Long = 0L,
)

// The 30-second window in MobileDodSnapshot starts at publication. Count
// elapsed time on the phone without comparing the two devices' wall clocks.
internal fun dodDefenseAuditView(
    state: MobileDodDefenseAuditState,
    audit: MobileDodDefenseAudit?,
    asOfUnix: Long,
    elapsedMillis: Long,
): DodDefenseAuditView {
    if (state != MobileDodDefenseAuditState.VERIFIED) return DodDefenseAuditView(state)
    if (audit == null || audit.writtenUnix !in 0L..asOfUnix || elapsedMillis < 0L) {
        return DodDefenseAuditView(MobileDodDefenseAuditState.INVALID)
    }
    val ageSeconds = asOfUnix - audit.writtenUnix
    if (ageSeconds > 30L || elapsedMillis > (30L - ageSeconds) * 1_000L) {
        return DodDefenseAuditView(MobileDodDefenseAuditState.STALE)
    }
    // The Rust projection accepts a sample exactly at the boundary.
    return DodDefenseAuditView(state, audit, (30L - ageSeconds) * 1_000L - elapsedMillis + 1L)
}

@Composable
private fun rememberDefenseAudit(snapshot: MobileDodSnapshot, requestedAt: Long): DodDefenseAuditView {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    fun current() = dodDefenseAuditView(
        snapshot.defenseAuditState, snapshot.defenseAudit, snapshot.asOfUnix,
        android.os.SystemClock.elapsedRealtime() - requestedAt,
    )
    var view by remember(snapshot, requestedAt) { mutableStateOf(current()) }
    LaunchedEffect(snapshot, requestedAt, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            // A busy read keeps the last snapshot. Recheck on resume and
            // expire it even when the next successful read never arrives.
            val fresh = current()
            view = fresh
            if (fresh.expiresInMillis > 0L) {
                try {
                    delay(fresh.expiresInMillis)
                } finally {
                    // On pause, hide rows until resume has rechecked their age.
                    view = DodDefenseAuditView(MobileDodDefenseAuditState.STALE)
                }
            }
        }
    }
    return view
}

internal val MobileDodDefenseAction.label: Int get() = when (this) {
    MobileDodDefenseAction.FREEZE -> R.string.dod_defense_freeze
    MobileDodDefenseAction.THAW -> R.string.dod_defense_thaw
    MobileDodDefenseAction.ISOLATE_NETWORK -> R.string.dod_defense_isolate
    MobileDodDefenseAction.LIFT_ISOLATION -> R.string.dod_defense_lift
    MobileDodDefenseAction.KILL_PROCESS_TREE -> R.string.dod_defense_kill
}

internal val MobileDodDefenseOutcome.label: Int get() = when (this) {
    MobileDodDefenseOutcome.DENIED -> R.string.dod_defense_denied
    MobileDodDefenseOutcome.OBSERVED_FROZEN -> R.string.dod_defense_observed_frozen
    MobileDodDefenseOutcome.OBSERVED_THAWED -> R.string.dod_defense_observed_thawed
    MobileDodDefenseOutcome.RECORDED_EXECUTION -> R.string.dod_defense_recorded_execution
    MobileDodDefenseOutcome.RECORDED_FAILURE -> R.string.dod_defense_recorded_failure
    MobileDodDefenseOutcome.NO_EFFECT -> R.string.dod_defense_no_effect
    MobileDodDefenseOutcome.UNRESOLVED -> R.string.dod_defense_unresolved
    MobileDodDefenseOutcome.RETIRED_UNRESOLVED -> R.string.dod_defense_retired_unresolved
    MobileDodDefenseOutcome.OBSERVED_ISOLATED -> R.string.dod_defense_observed_isolated
    MobileDodDefenseOutcome.OBSERVED_ISOLATION_LIFTED -> R.string.dod_defense_observed_isolation_lifted
    MobileDodDefenseOutcome.OBSERVED_PROCESSES_GONE -> R.string.dod_defense_observed_processes_gone
}

internal fun dodInstant(unix: Long?): String? =
    unix?.let { runCatching { java.time.Instant.ofEpochSecond(it).toString() }.getOrNull() }

@Composable
internal fun dodTime(unix: Long?): String = dodValue(dodInstant(unix))

internal fun dodAnswerLabel(answer: MobileDodAnswer): Int = when (answer) {
    MobileDodAnswer.ALLOW_CURRENT -> R.string.dod_answer_allow
    MobileDodAnswer.TREAT_AS_LOW -> R.string.dod_answer_low
    MobileDodAnswer.TREAT_NORMALLY -> R.string.dod_answer_normal
}

internal fun dodAnswerConfirmationTitle(answer: MobileDodAnswer): Int = when (answer) {
    MobileDodAnswer.ALLOW_CURRENT, MobileDodAnswer.TREAT_AS_LOW -> R.string.dod_answer_confirm_skip
    MobileDodAnswer.TREAT_NORMALLY -> R.string.dod_answer_confirm_normal
}

internal fun receiptDescription(receipt: MobileDodAnswerReceipt): Int = when (receipt.disposition) {
    MobileDodDisposition.SKIPPED_CURRENT_TRIAGE -> R.string.dod_status_receipt_skipped
    MobileDodDisposition.TRIAGE_QUEUED -> R.string.dod_status_receipt_queued
    MobileDodDisposition.TRIAGE_NOT_QUEUED -> R.string.dod_status_receipt_not_queued
}

// Display only. Keep the original protocol values for matching, paging and authorization.
// Future values from the server stay visible even when the app has no translation yet.
@Composable
internal fun dodStatus(value: String?): String =
    dodStatusLabel(value)?.let { stringResource(it) } ?: dodValue(value)

internal fun dodStatusLabel(value: String?): Int? = when (value) {
    "unknown" -> R.string.dod_status_unknown
    "enabled" -> R.string.dod_status_enabled
    "disabled" -> R.string.dod_status_disabled
    "readable" -> R.string.dod_status_readable
    "unreadable" -> R.string.dod_status_unreadable
    "missing" -> R.string.dod_status_missing
    "bound" -> R.string.dod_status_bound
    "retrying" -> R.string.dod_status_retrying
    "degraded" -> R.string.dod_status_degraded
    "not_present" -> R.string.dod_status_not_present
    "available" -> R.string.dod_status_available
    "fresh" -> R.string.dod_status_fresh
    "not detected" -> R.string.dod_status_not_detected
    "unsupported" -> R.string.dod_status_not_supported
    "stale" -> R.string.dod_status_stale
    "fully enforced" -> R.string.dod_status_enforced
    "partially enforced" -> R.string.dod_status_partial_enforcement
    "not enforced" -> R.string.dod_status_not_enforced
    "setup failed" -> R.string.dod_status_setup_failed
    "direct observation" -> R.string.dod_status_observed
    "correlated observation" -> R.string.dod_status_correlated
    "inference" -> R.string.dod_status_inferred
    "critical" -> R.string.dod_status_critical
    "high" -> R.string.dod_status_high
    "medium" -> R.string.dod_status_medium
    "low" -> R.string.dod_status_low
    "info" -> R.string.dod_status_info
    "notice" -> R.string.dod_status_notice
    "queued" -> R.string.dod_status_queued
    "question-opened" -> R.string.dod_status_question_opened
    "question-withdrawn" -> R.string.dod_status_question_withdrawn
    "dropped" -> R.string.dod_status_dropped
    "starved" -> R.string.dod_status_starved
    "grouped" -> R.string.dod_status_grouped
    "merged" -> R.string.dod_status_merged
    "answer-saved" -> R.string.dod_status_saved
    "unattributed" -> R.string.dod_status_unattributed
    "source-gap" -> R.string.dod_status_source_gap
    "withdrawn" -> R.string.dod_status_withdrawn
    "failed" -> R.string.dod_status_failed
    "verdict" -> R.string.dod_status_verdict
    "benign" -> R.string.dod_status_benign
    "suspicious" -> R.string.dod_status_suspicious
    "confirmed" -> R.string.dod_status_confirmed
    "monitor" -> R.string.dod_status_monitor
    "escalate" -> R.string.dod_status_escalate
    "contain" -> R.string.dod_status_contain
    "dispatcher owner unavailable" -> R.string.dod_status_owner_missing
    "observation source or durable owner unavailable" -> R.string.dod_status_source_missing
    "explicit triage route available" -> R.string.dod_status_triage_route
    "notify only: triage model is not configured" -> R.string.dod_status_notify_model
    "notify only: configured watch mode" -> R.string.dod_status_notify_mode
    "notify only: configured watch mode (no new answerable questions)" -> R.string.dod_status_notify_no_questions
    "notify only: trusted Sentinel triage egress unavailable" -> R.string.dod_status_notify_egress
    else -> null
}
