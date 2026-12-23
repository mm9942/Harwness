package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileAskingDraft as AskDraft
import uniffi.harw_mobile_ffi.MobileAskingMode as AskMode
import uniffi.harw_mobile_ffi.MobileAskingPermission as Ask
import uniffi.harw_mobile_ffi.MobileAskingState as AskState
import uniffi.harw_mobile_ffi.MobileBlockedReason as BlockedReason
import uniffi.harw_mobile_ffi.MobileCheckOutcome as CheckOutcome
import uniffi.harw_mobile_ffi.MobileComparison as Comparison
import uniffi.harw_mobile_ffi.MobileContribution as Contribution
import uniffi.harw_mobile_ffi.MobileContributionDraft as RequestDraft
import uniffi.harw_mobile_ffi.MobileContributionKind as Kind
import uniffi.harw_mobile_ffi.MobileContributionOutput as Output
import uniffi.harw_mobile_ffi.MobileContributionReceipt as Receipt
import uniffi.harw_mobile_ffi.MobileContributionSpec as Spec
import uniffi.harw_mobile_ffi.MobileContributionState as WorkState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileTaskDraft as TaskDraft
import uniffi.harw_mobile_ffi.MobileTaskShare as TaskShare
import uniffi.harw_mobile_ffi.MobileTeam as Team
import uniffi.harw_mobile_ffi.MobileTeamContent as Content
import uniffi.harw_mobile_ffi.MobileTeamDraft as TeamDraft
import uniffi.harw_mobile_ffi.MobileTeamEvidence as Evidence
import uniffi.harw_mobile_ffi.MobileTeamGoal as Goal
import uniffi.harw_mobile_ffi.MobileTeamGrant as Grant
import uniffi.harw_mobile_ffi.MobileTeamMember as Member
import uniffi.harw_mobile_ffi.MobileTeamProposal as Proposal
import uniffi.harw_mobile_ffi.MobileTeamRole as TeamRole
import uniffi.harw_mobile_ffi.MobileTeamStep as PlanStep
import uniffi.harw_mobile_ffi.MobileTeamsChange as Change
import uniffi.harw_mobile_ffi.MobileTeamsCommand as Command
import uniffi.harw_mobile_ffi.MobileTeamsPage as Response
import uniffi.harw_mobile_ffi.MobileTeamsResult as Outcome
import uniffi.harw_mobile_ffi.MobileTeamsReview as Token
import uniffi.harw_mobile_ffi.MobileTeamsSection as Section

private const val TEAM_MEMBERS = 8
private const val TEAM_LINES = 8
private const val TASK_RECIPIENTS = 8
private const val TEAM_GOAL_BYTES = 1_024
private const val TEAM_BRIEF_BYTES = 4_096
private const val TEAM_CRITERION_BYTES = 256
private const val TEAM_ID_LENGTH = 96
private const val TEAMS_RECENT_MILLIS = 90_000L
private const val ASK_REQUESTS = 100u
private const val ASK_TOKENS = 1_000_000uL
private const val HOUR = 3_600u
private const val DAY = 86_400u

private val teamName = Regex("[A-Za-z0-9._-]{1,96}")
private val teamDigest = Regex("[A-Fa-f0-9]{64}")
private val teamSpans = listOf(DAY, 7u * DAY, 30u * DAY, 90u * DAY, 365u * DAY)
private val requestSpans = listOf(HOUR, 6u * HOUR, DAY, 7u * DAY, 30u * DAY)

/** After these only another section tells what became of the change. */
private val teamsUnsettled = setOf(
    R.string.uia_teams_grant_unconfirmed, R.string.uia_teams_grant_unsettled, R.string.uia_teams_wish_unconfirmed,
)

internal fun teamRoleLabel(role: TeamRole): Int = when (role) {
    TeamRole.CONTRIBUTOR -> R.string.uia_teams_role_contributor
    TeamRole.REVIEWER -> R.string.uia_teams_role_reviewer
}

internal fun teamKindLabel(kind: Kind): Int = when (kind) {
    Kind.VERIFY_ARTIFACT -> R.string.uia_teams_kind_verify
    Kind.ANALYSIS -> R.string.uia_teams_kind_analysis
    Kind.REVIEW -> R.string.uia_teams_kind_review
}

internal fun teamStateLabel(state: WorkState): Int = when (state) {
    WorkState.BLOCKED -> R.string.uia_teams_state_blocked
    WorkState.ADMITTED -> R.string.uia_teams_state_admitted
    WorkState.RUNNING -> R.string.uia_teams_state_running
    WorkState.OUTCOME_UNKNOWN -> R.string.uia_teams_state_unknown
    WorkState.COMPLETED -> R.string.uia_teams_state_completed
    WorkState.FAILED -> R.string.uia_teams_state_failed
    WorkState.CANCELLED -> R.string.uia_teams_state_cancelled
    WorkState.CANCELLED_BEFORE_START -> R.string.uia_teams_state_cancelled_early
}

internal fun teamBlockedLabel(reason: BlockedReason): Int = when (reason) {
    BlockedReason.DEPENDENCY_OPEN -> R.string.uia_teams_blocked_dependency
    BlockedReason.GRANT_MISSING -> R.string.uia_teams_blocked_grant_missing
    BlockedReason.GRANT_EXPIRED -> R.string.uia_teams_blocked_grant_expired
    BlockedReason.GRANT_REVOKED -> R.string.uia_teams_blocked_grant_revoked
    BlockedReason.BUDGET_EXHAUSTED -> R.string.uia_teams_blocked_budget
    BlockedReason.DEADLINE_PASSED -> R.string.uia_teams_blocked_deadline
    BlockedReason.PLAN_CHANGED -> R.string.uia_teams_blocked_plan
    BlockedReason.MEMBER_UNAVAILABLE -> R.string.uia_teams_blocked_member
    BlockedReason.WORK_PAUSED -> R.string.uia_teams_blocked_paused
    BlockedReason.AWAITING_APPROVAL -> R.string.uia_teams_blocked_approval
}

internal fun teamCheckLabel(outcome: CheckOutcome): Int = when (outcome) {
    CheckOutcome.MET -> R.string.uia_teams_check_met
    CheckOutcome.NOT_MET -> R.string.uia_teams_check_not_met
    CheckOutcome.UNRESOLVED -> R.string.uia_teams_check_unresolved
}

internal fun teamAskStateLabel(state: AskState): Int = when (state) {
    AskState.ALLOWED -> R.string.uia_teams_ask_state_allowed
    AskState.USED_UP -> R.string.uia_teams_ask_state_used_up
    AskState.EXPIRED -> R.string.uia_teams_ask_state_expired
    AskState.WITHDRAWN -> R.string.uia_teams_ask_state_withdrawn
}

private fun teamAskModeLabel(mode: AskMode): Int = when (mode) {
    AskMode.STANDING -> R.string.uia_teams_ask_mode_standing
    AskMode.ONE_TASK -> R.string.uia_teams_ask_mode_one
    AskMode.ASK_FIRST -> R.string.uia_teams_ask_mode_first
}

/** A daily permission counts over any 24 hours. */
internal fun teamAskUsedLabel(daily: Boolean): Int =
    if (daily) R.string.uia_teams_ask_used_daily else R.string.uia_teams_ask_used

/** A daily permission needs no grant for a request. */
internal fun teamAskUsesLabel(daily: Boolean): Int =
    if (daily) R.string.uia_teams_ask_uses_daily else R.string.uia_teams_ask_uses

/** Null means that nobody compared it, which is not the same as unchanged. */
internal fun teamDriftLabel(stale: Boolean?): Int = when (stale) {
    null -> R.string.uia_teams_stale_unknown
    true -> R.string.uia_teams_stale
    false -> R.string.uia_teams_fresh
}

/** One entry per line. Null for too many or repeated entries. */
internal fun teamLines(text: String): List<String>? {
    val rows = text.lines().map { it.trim() }.filter { it.isNotEmpty() }
    return rows.takeIf { it.size <= TEAM_LINES && it.distinct().size == it.size }
}

/** The host checks everything again. This only keeps unfinished entries on the phone. */
internal fun teamDraftValid(draft: TeamDraft): Boolean {
    val people = draft.members.map { it.instance }
    val goal = when (val goal = draft.goal) {
        is Goal.Text -> validOwnerText(goal.text, TEAM_GOAL_BYTES, multiline = true)
        is Goal.Plan -> goal.project.isNotBlank() && goal.plan.isNotBlank()
    }
    return validOwnerText(draft.name, 320, multiline = false) && draft.name.codePointCount(0, draft.name.length) <= 80 &&
        people.size in 1..TEAM_MEMBERS && people.distinct().size == people.size && draft.coordinator in people &&
        goal && draft.maxTokens > 0uL && draft.wallSecs > 0u && draft.lifetimeSecs != 0u
}

internal fun teamRequestValid(draft: RequestDraft, grant: Grant): Boolean =
    teamTextsValid(draft.brief, draft.criteria) && draft.artifacts.all { teamDigest.matches(it) } &&
        teamLimitsValid(draft.maxTokens, draft.wallSecs, grant) && draft.lifetimeSecs != 0u

/** One task needs two to eight different assistants, each within its own grant. */
internal fun teamTaskValid(draft: TaskDraft, rows: Map<UInt, Grant>): Boolean {
    val grants = draft.shares.map { rows[it.index] ?: return false }
    return teamTextsValid(draft.brief, draft.criteria) && draft.artifacts.isNotEmpty() &&
        draft.shares.size in 2..TASK_RECIPIENTS && grants.map { it.recipient }.distinct().size == grants.size &&
        draft.shares.zip(grants).all { (share, grant) -> teamLimitsValid(share.maxTokens, share.wallSecs, grant) } &&
        draft.lifetimeSecs != 0u
}

/** [own] is the assistant that would ask another member of [row]. */
internal fun teamAskValid(draft: AskDraft, row: Team, own: String): Boolean =
    draft.recipient != own && row.content.members.any { it.instance == draft.recipient } &&
        draft.kind != Kind.VERIFY_ARTIFACT && when (draft.mode) {
            AskMode.STANDING, AskMode.ASK_FIRST -> draft.maxRequests in 2u..ASK_REQUESTS
            AskMode.ONE_TASK -> draft.maxRequests == 1u
        } && draft.maxTokens in 1uL..ASK_TOKENS && draft.lifetimeSecs != 0u

/** Why [own] cannot be allowed to ask here. Null if it can, or if the page already names the reason. */
internal fun teamAskBlockedLabel(row: Team, own: String): Int? = when {
    row.askable || !row.editable -> null
    row.content.members.none { it.instance == own } -> R.string.uia_teams_ask_not_member
    row.content.members.size < 2 -> R.string.uia_teams_ask_alone
    else -> R.string.uia_teams_ask_deadline
}

private fun teamTextsValid(brief: String, criteria: List<String>): Boolean =
    validOwnerText(brief, TEAM_BRIEF_BYTES, multiline = true) &&
        criteria.all { validOwnerText(it, TEAM_CRITERION_BYTES, multiline = false) }

private fun teamLimitsValid(asked: ULong, wall: UInt, grant: Grant): Boolean {
    val tokens = grant.maxTokens
    val seconds = grant.wallSecs
    return asked > 0uL && (tokens == null || asked <= tokens) && wall > 0u && (seconds == null || wall.toULong() <= seconds)
}

/** Positions of the grants that allow the same task for at least two assistants. A grant that does not
 * name its content belongs to no group, because nobody could compare it here. */
internal fun teamTasks(rows: List<Grant>): List<List<UInt>> = rows.withIndex()
    .filter { it.value.requestable && it.value.artifacts.isNotEmpty() }
    .groupBy { Triple(it.value.team, it.value.kind, it.value.artifacts.toSet()) }
    .values
    .filter { group -> group.map { it.value.recipient }.distinct().size > 1 }
    .map { group -> group.map { it.index.toUInt() } }

/** Forms that a server from before them refuses. */
private fun Command.newer(): Boolean = when (this) {
    is Command.PreviewGrant, Command.Wishes -> true
    is Command.PreviewAllow -> draft.mode == AskMode.ASK_FIRST
    else -> false
}

internal sealed interface TeamsForm

/** Entries for a new team or for the shown row at [index]. */
private class TeamEntries(val index: UInt?, val row: Team?, own: String) : TeamsForm {
    private val stored = row?.content
    private val plan = stored?.goal as? Goal.Plan
    var id by mutableStateOf("")
    var name by mutableStateOf(stored?.name.orEmpty())
    var members by mutableStateOf(stored?.members ?: listOf(Member(own, TeamRole.CONTRIBUTOR)))
    var coordinator by mutableStateOf(stored?.coordinator ?: own)
    var typed by mutableStateOf("")
    var planned by mutableStateOf(plan != null)
    var goal by mutableStateOf((stored?.goal as? Goal.Text)?.text.orEmpty())
    var project by mutableStateOf(plan?.project.orEmpty())
    var planId by mutableStateOf(plan?.plan.orEmpty())
    var planRevision by mutableStateOf(plan?.revision?.toString().orEmpty())
    var tokens by mutableStateOf(stored?.maxTokens?.toString().orEmpty())
    var seconds by mutableStateOf(stored?.wallSecs?.toString().orEmpty())
    /** Null keeps the stored deadline. */
    var lifetime by mutableStateOf(if (stored == null) 30u * DAY else null)

    fun add(person: String) {
        if (members.size < TEAM_MEMBERS && members.none { it.instance == person }) {
            members = members + Member(person, TeamRole.CONTRIBUTOR)
        }
    }

    /** Null while an entry is unfinished. */
    fun command(): Command? {
        val draft = TeamDraft(
            name = name.trim(), members = members, coordinator = coordinator,
            goal = if (planned) {
                Goal.Plan(project.trim(), planId.trim(), planRevision.trim().toULongOrNull() ?: return null)
            } else {
                Goal.Text(goal.trim())
            },
            maxTokens = tokens.trim().toULongOrNull() ?: return null,
            wallSecs = seconds.trim().toUIntOrNull() ?: return null,
            lifetimeSecs = lifetime,
        )
        if (!teamDraftValid(draft)) return null
        if (index != null) return Command.PreviewUpdate(index, draft)
        val chosen = id.trim()
        if (lifetime == null || (chosen.isNotEmpty() && !teamName.matches(chosen))) return null
        return Command.PreviewCreate(chosen.ifEmpty { null }, draft)
    }
}

private class RequestEntries(val index: UInt, val grant: Grant, text: String = "") : TeamsForm {
    var brief by mutableStateOf(text)
    var criteria by mutableStateOf("")
    var dependencies by mutableStateOf("")
    var artifacts by mutableStateOf("")
    var tokens by mutableStateOf(grant.maxTokens?.toString().orEmpty())
    var seconds by mutableStateOf(grant.wallSecs?.toString().orEmpty())
    /** Null lasts as long as the grant. */
    var lifetime by mutableStateOf<UInt?>(DAY)

    fun command(): Command? {
        // The content that a grant names is sent exactly like that.
        val shared = grant.artifacts.ifEmpty { teamLines(artifacts) ?: return null }
        val draft = RequestDraft(
            brief = brief.trim(), criteria = teamLines(criteria) ?: return null,
            dependencies = teamLines(dependencies) ?: return null, artifacts = shared,
            maxTokens = tokens.trim().toULongOrNull() ?: return null,
            wallSecs = seconds.trim().toUIntOrNull() ?: return null,
            lifetimeSecs = lifetime,
        )
        return if (teamRequestValid(draft, grant)) Command.PreviewRequest(index, draft) else null
    }
}

private class TaskPart(val index: UInt, val grant: Grant) {
    var chosen by mutableStateOf(false)
    var tokens by mutableStateOf(grant.maxTokens?.toString().orEmpty())
    var seconds by mutableStateOf(grant.wallSecs?.toString().orEmpty())
}

/** One task for several assistants. Every one of them has its own grant and limits. */
private class TaskEntries(val parts: List<TaskPart>) : TeamsForm {
    val artifacts = parts.firstOrNull()?.grant?.artifacts.orEmpty()
    var brief by mutableStateOf("")
    var criteria by mutableStateOf("")
    var dependencies by mutableStateOf("")
    /** Null lasts as long as each grant. */
    var lifetime by mutableStateOf<UInt?>(DAY)

    /** One assistant has only one part, so another grant for it is given up. */
    fun turn(part: TaskPart) {
        val chosen = !part.chosen
        parts.forEach { if (it.grant.recipient == part.grant.recipient) it.chosen = false }
        part.chosen = chosen
    }

    fun command(): Command? {
        val shares = parts.filter { it.chosen }.map { part ->
            TaskShare(
                index = part.index, maxTokens = part.tokens.trim().toULongOrNull() ?: return null,
                wallSecs = part.seconds.trim().toUIntOrNull() ?: return null,
            )
        }
        val draft = TaskDraft(
            shares = shares, brief = brief.trim(), criteria = teamLines(criteria) ?: return null,
            dependencies = teamLines(dependencies) ?: return null, artifacts = artifacts, lifetimeSecs = lifetime,
        )
        return if (teamTaskValid(draft, parts.associate { it.index to it.grant })) Command.PreviewAssign(draft) else null
    }
}

/** One permission for [own] to ask another member of the shown team. */
private class AskEntries(val index: UInt, val row: Team, val own: String) : TeamsForm {
    val recipients = row.content.members.map { it.instance }.filter { it != own }
    var recipient by mutableStateOf(recipients.singleOrNull().orEmpty())
    var kind by mutableStateOf(Kind.ANALYSIS)
    var mode by mutableStateOf(AskMode.STANDING)
    var requests by mutableStateOf("")
    var tokens by mutableStateOf("")
    /** Null stands until it is withdrawn. */
    var lifetime by mutableStateOf<UInt?>(null)

    fun command(): Command? {
        val draft = AskDraft(
            recipient = recipient, kind = kind, mode = mode,
            maxRequests = when (mode) {
                AskMode.STANDING, AskMode.ASK_FIRST -> requests.trim().toUIntOrNull() ?: return null
                AskMode.ONE_TASK -> 1u
            },
            maxTokens = tokens.trim().toULongOrNull() ?: return null, lifetimeSecs = lifetime,
        )
        return if (teamAskValid(draft, row, own)) Command.PreviewAllow(index, draft) else null
    }
}

private class CoordinatorEntries(val index: UInt, val row: Team) : TeamsForm

private class TeamsPreview(val result: Outcome.Review, val token: Token, private val validFor: ULong, private val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, validFor, SystemClock.elapsedRealtime())
}

/** Everything here ends with the dialog. A dropped token is always closed. */
private class TeamsWindow {
    /** Last rows or the last answer. A form names its row by position in it. */
    var shown by mutableStateOf<Outcome?>(null)
    /** Permission for the next step on the rows of [shown]. */
    var token by mutableStateOf<Token?>(null)
    /** False once [shown] may differ from the host. Its rows are compared again anyway. */
    var recent by mutableStateOf(false)
    var form by mutableStateOf<TeamsForm?>(null)
    var preview by mutableStateOf<TeamsPreview?>(null)
    var notice by mutableStateOf<Int?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var discard by mutableStateOf(false)
    /** [token] can only ask again about the new grant whose answer got lost. */
    var unanswered by mutableStateOf(false)
    var own by mutableStateOf("")
    /** Assistants seen on any page of this dialog. */
    var people by mutableStateOf(emptySet<String>())

    fun replaceToken(next: Token?) {
        val old = token
        token = next
        old?.close()
    }

    fun closePreview() {
        val old = preview
        preview = null
        old?.token?.close()
    }

    /** Only the repeated preview of a new grant whose answer got lost has nothing behind it. Leaving it
     * settles nothing about that grant, so the way to the grants stays open. */
    fun leavePreview(text: Int?) {
        closePreview()
        notice = if (shown == null) R.string.uia_teams_grant_unconfirmed else text
    }

    fun holds(handle: Token) = token === handle || preview?.token === handle

    fun clear() {
        closePreview()
        replaceToken(null)
        shown = null
        recent = false
        form = null
        discard = false
        unanswered = false
    }
}

private fun Outcome.people(): Set<String> = when (this) {
    is Outcome.Teams -> rows.flatMap { row -> row.content.members.map { it.instance } }.toSet()
    is Outcome.Grants -> rows.flatMap { listOf(it.issuer, it.recipient) }.toSet()
    is Outcome.Contributions -> rows.flatMap { listOf(it.issuer, it.recipient) }.toSet()
    is Outcome.Proposals -> rows.map { it.recipient }.toSet()
    is Outcome.Requests -> rows.flatMap { listOf(it.issuer, it.recipient) }.toSet()
    is Outcome.Wishes -> rows.flatMap { listOf(it.issuer, it.recipient) }.toSet()
    is Outcome.GrantCreated -> setOf(grant.issuer, grant.recipient)
    is Outcome.Comparison -> comparison.rows.map { it.contribution.recipient }.toSet() + comparison.issuer
    else -> emptySet()
}

private val teamsDialog = DialogProperties(
    securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false,
)

/** Teams of the selected assistant with their grants and contributions. No saved state, automatic
 * retry or background refresh. Every change needs a preview from the host and is sent once. */
@Composable
internal fun PersonalUiaOwnerTeams(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, name: String, coordinator: String,
    current: () -> Boolean, idle: () -> Boolean, canChange: () -> Boolean,
    onProtect: () -> Unit, onRetire: (Int) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<TeamsWindow?>(null) }
    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.clear()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = active?.writing == true
                close()
                if (interrupted) onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    /** One exchange. It takes [token] and closes it after the call has returned. */
    fun exchange(window: TeamsWindow, command: Command, token: Token?, write: Boolean, answer: (Response, Long) -> Unit) {
        window.notice = null
        window.writing = write
        val failure = if (write) R.string.uia_teams_unconfirmed else R.string.uia_management_unavailable
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: Response? = null
            try {
                val reply = access.teams(entry, command, token)
                pending = reply
                ensureActive()
                if (active !== window) return@launch
                if (reply == null || !current()) {
                    window.clear()
                    window.notice = failure
                } else {
                    answer(reply, started)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) {
                    window.clear()
                    window.notice = failure
                }
            } finally {
                // Whatever the window did not take over ends here.
                listOfNotNull(pending?.review, pending?.back).forEach { if (!window.holds(it)) it.close() }
                token?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    /** Without a token this is a fresh read. Any other step uses the rows on the screen. */
    fun load(window: TeamsWindow, command: Command, fresh: Boolean) {
        if (active !== window || window.running != null || window.preview != null || !idle() || !current()) return
        val token = if (fresh) null else window.token ?: return
        if (fresh) window.clear() else window.token = null
        exchange(window, command, token, write = false) { reply, started ->
            val result = reply.result
            window.own = reply.instance ?: window.own
            if (reply.status == Status.READY) window.unanswered = false
            when (val status = reply.status) {
                Status.READY -> when (result) {
                    is Outcome.Review -> {
                        val review = reply.review
                        window.replaceToken(reply.back)
                        if (review == null) {
                            window.notice = R.string.uia_management_unavailable
                        } else {
                            window.preview = TeamsPreview(result, review, reply.validForMillis, started)
                        }
                    }
                    // Nothing changed. A form stays open on the same rows.
                    Outcome.Protected, Outcome.Invalid -> {
                        window.notice = when {
                            result == Outcome.Invalid -> R.string.uia_teams_invalid
                            command is Command.PreviewAllow -> R.string.uia_teams_ask_protected
                            command is Command.PreviewGrant || command is Command.PreviewAccept -> R.string.uia_teams_grant_protected
                            command == Command.Recheck -> R.string.uia_teams_grant_unsettled
                            else -> R.string.uia_teams_protected
                        }
                        window.replaceToken(reply.review)
                    }
                    null -> {
                        window.clear()
                        window.notice = R.string.uia_management_unavailable
                    }
                    else -> {
                        window.form = null
                        window.discard = false
                        window.shown = result
                        window.recent = true
                        window.people += result.people()
                        window.replaceToken(reply.review)
                    }
                }
                Status.REVOKED -> {
                    close()
                    onRetire(managementNotice(status, null))
                }
                Status.REFRESH_REQUIRED -> if (fresh) {
                    close()
                    onRetire(managementNotice(status, null))
                } else {
                    window.clear()
                    window.notice =
                        if (command == Command.Recheck) R.string.uia_teams_grant_unsettled else R.string.uia_teams_changed
                }
                // The entries stay if the host was only not reachable.
                else -> {
                    window.notice = when {
                        status == Status.UNSUPPORTED ->
                            if (command.newer()) R.string.uia_teams_feature_missing else R.string.uia_teams_not_offered
                        // Work without a comparable task is refused in the same way.
                        status == Status.UNAVAILABLE && command is Command.Compare -> R.string.uia_teams_compare_unavailable
                        else -> managementNotice(status, null)
                    }
                    if (reply.review == null) {
                        val text = if (command == Command.Recheck) R.string.uia_teams_grant_unsettled else window.notice
                        window.clear()
                        window.notice = text
                    } else {
                        window.replaceToken(reply.review)
                    }
                }
            }
        }
    }

    /** Sent once. Only a fresh read may follow, or a step on the assigned task or the new grant. After a lost
     * answer to a new grant the owner can ask for exactly the same preview again. */
    fun confirm(window: TeamsWindow, preview: TeamsPreview) {
        if (active !== window || window.running != null || window.preview !== preview || preview.remaining() == 0L ||
            !idle() || !current() || !canChange()) return
        window.preview = null
        window.clear()
        exchange(window, Command.Confirm, preview.token, write = true) { reply, _ ->
            val result = reply.result
            window.own = reply.instance ?: window.own
            when (reply.status) {
                Status.READY -> if (result == null) {
                    window.notice = R.string.uia_teams_unconfirmed
                } else if (result == Outcome.Protected && preview.result.grant != null) {
                    window.notice = R.string.uia_teams_grant_protected
                } else {
                    window.shown = result
                    window.recent = true
                    window.people += result.people()
                    if (result is Outcome.TaskAssigned || result is Outcome.GrantCreated) window.replaceToken(reply.review)
                }
                // These answers came before anything was sent.
                Status.REFRESH_REQUIRED -> window.notice = R.string.uia_teams_changed
                Status.UNSUPPORTED -> window.notice = R.string.uia_teams_not_offered
                else -> {
                    val review = reply.review
                    window.notice = when (preview.result.change) {
                        is Change.CreateGrant -> R.string.uia_teams_grant_unconfirmed
                        is Change.AcceptWish, is Change.DeclineWish -> R.string.uia_teams_wish_unconfirmed
                        else -> R.string.uia_teams_unconfirmed
                    }
                    if (review != null) {
                        window.replaceToken(review)
                        window.unanswered = true
                    }
                }
            }
        }
    }

    OutlinedButton(enabled = idle() && active == null, onClick = {
        if (idle() && current() && active == null) {
            onProtect()
            val window = TeamsWindow()
            active = window
            load(window, Command.Teams(archived = false), fresh = true)
        }
    }) { Text(stringResource(R.string.uia_teams_title)) }
    val window = active ?: return
    if (!current()) return
    val shown = window.shown
    val preview = window.preview
    val form = window.form
    var remaining by remember(preview) { mutableLongStateOf(preview?.remaining() ?: 0L) }
    LaunchedEffect(preview) {
        if (preview == null) return@LaunchedEffect
        while (window.preview === preview) {
            remaining = preview.remaining()
            if (remaining <= 0L) {
                window.leavePreview(R.string.uia_notes_expired)
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    LaunchedEffect(shown) {
        if (shown == null) return@LaunchedEffect
        delay(TEAMS_RECENT_MILLIS)
        if (window.shown === shown) window.recent = false
    }
    fun dismiss() {
        when {
            window.writing -> return
            window.running != null -> close()
            window.discard -> window.discard = false
            window.preview != null -> window.leavePreview(window.notice)
            window.form is CoordinatorEntries -> window.form = null
            window.form != null -> window.discard = true
            else -> close()
        }
    }
    val ready = idle() && current() && window.running == null
    val actions = TeamsActions(
        own = window.own,
        enabled = ready,
        // A row without its token cannot carry another step.
        rows = ready && window.token != null,
        change = ready && window.token != null && canChange(),
        open = { load(window, it, fresh = true) },
        step = { load(window, it, fresh = false) },
        edit = {
            window.notice = null
            window.form = it
        },
    )
    // Compose dialogs install their own saveable registry. No entry of this form is ever saved.
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        AlertDialog(
            properties = teamsDialog,
            onDismissRequest = ::dismiss,
            title = { Text(stringResource(R.string.uia_teams_title)) },
            text = {
                CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                    key(shown, form, preview) {
                        Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            Text(name, style = MaterialTheme.typography.titleMedium)
                            Text(stringResource(R.string.personal_uia_settings_coordinator, coordinator))
                            window.notice?.let { Text(stringResource(it)) }
                            if (window.notice == R.string.uia_teams_grant_protected) ShareTeams(entry, window.own)
                            when {
                                window.running != null -> Text(stringResource(
                                    if (window.writing) R.string.uia_notes_writing else R.string.uia_management_check,
                                ))
                                window.discard -> Text(stringResource(R.string.uia_notes_discard_prompt))
                                preview != null -> {
                                    if (!canChange()) Text(stringResource(R.string.uia_management_pending))
                                    ChangeSummary(preview.result, window.own)
                                }
                                form is TeamEntries -> TeamFields(form, window.own, window.people)
                                form is RequestEntries -> RequestFields(form, window.own)
                                form is TaskEntries -> TaskFields(form, window.own)
                                form is AskEntries -> AskFields(form)
                                form is GrantEntries -> GrantFields(form)
                                form is CoordinatorEntries -> CoordinatorChoices(form, actions)
                                shown != null -> {
                                    if (!window.recent) Text(stringResource(R.string.uia_teams_old))
                                    if (!canChange()) Text(stringResource(R.string.uia_management_pending))
                                    TeamsAnswer(shown, entry, actions)
                                }
                                window.unanswered || window.notice in teamsUnsettled -> {
                                    if (window.unanswered) Action(R.string.uia_teams_grant_recheck, actions.rows) {
                                        actions.step(Command.Recheck)
                                    }
                                    Sections(actions)
                                }
                                else -> Unit
                            }
                        }
                    }
                }
            },
            confirmButton = {
                when {
                    window.running != null -> Unit
                    window.discard -> Button(onClick = {
                        window.form = null
                        window.discard = false
                        window.notice = null
                    }) { Text(stringResource(R.string.uia_notes_discard)) }
                    preview != null -> Button(enabled = ready && canChange() && remaining > 0L, onClick = { confirm(window, preview) }) {
                        Text(stringResource(R.string.uia_notes_confirm))
                    }
                    form is TeamEntries -> {
                        val command = form.command()
                        Button(enabled = command != null && actions.change, onClick = { command?.let(actions.step) }) {
                            Text(stringResource(R.string.uia_teams_check))
                        }
                    }
                    form is RequestEntries -> {
                        val command = form.command()
                        Button(enabled = command != null && actions.change, onClick = { command?.let(actions.step) }) {
                            Text(stringResource(R.string.uia_teams_check))
                        }
                    }
                    form is TaskEntries -> {
                        val command = form.command()
                        Button(enabled = command != null && actions.change, onClick = { command?.let(actions.step) }) {
                            Text(stringResource(R.string.uia_teams_check))
                        }
                    }
                    form is AskEntries -> {
                        val command = form.command()
                        Button(enabled = command != null && actions.change, onClick = { command?.let(actions.step) }) {
                            Text(stringResource(R.string.uia_teams_check))
                        }
                    }
                    form is GrantEntries -> {
                        val command = form.command()
                        Button(enabled = command != null && actions.change, onClick = { command?.let(actions.step) }) {
                            Text(stringResource(R.string.uia_teams_check))
                        }
                    }
                    form != null -> Unit
                    else -> TextButton(enabled = ready, onClick = { actions.open(Command.Teams(archived = false)) }) {
                        Text(stringResource(R.string.uia_teams_reload))
                    }
                }
            },
            dismissButton = {
                val back = window.discard || preview != null || form != null
                TextButton(enabled = !window.writing, onClick = ::dismiss) {
                    Text(stringResource(if (back) R.string.common_back else R.string.review_close))
                }
            },
        )
    }
}

internal class TeamsActions(
    val own: String, val enabled: Boolean, val rows: Boolean, val change: Boolean,
    val open: (Command) -> Unit, val step: (Command) -> Unit, val edit: (TeamsForm) -> Unit,
)

@Composable
internal fun personText(person: String, own: String): String =
    if (person == own) stringResource(R.string.uia_teams_own, person) else person

@Composable
private fun amountText(value: ULong?): String = value?.toString() ?: stringResource(R.string.uia_teams_unknown)

@Composable
internal fun Action(label: Int, enabled: Boolean, onClick: () -> Unit) {
    TextButton(enabled = enabled, onClick = onClick) { Text(stringResource(label)) }
}

@Composable
private fun TeamsAnswer(result: Outcome, entry: PersonalUiaEntry, actions: TeamsActions) {
    when (result) {
        is Outcome.Teams -> {
            SectionHead(R.string.uia_teams_title, result.section, result.rows.isEmpty(), R.string.uia_teams_none)
            result.rows.forEachIndexed { index, row -> TeamRow(index.toUInt(), row, actions) }
            SectionFoot(result.section, entry, actions)
            if (result.section.writable) Action(R.string.uia_teams_create, actions.change) {
                actions.edit(TeamEntries(null, null, actions.own))
            }
            Sections(actions)
        }
        is Outcome.Grants -> {
            SectionHead(R.string.uia_teams_all_grants, result.section, result.rows.isEmpty(), R.string.uia_teams_no_grants)
            result.rows.forEachIndexed { index, row ->
                HorizontalDivider()
                GrantFacts(row, actions.own)
                if (row.requestable) Action(R.string.uia_teams_request, actions.change) {
                    actions.edit(RequestEntries(index.toUInt(), row))
                }
                if (row.revocable) Action(R.string.uia_teams_revoke, actions.change) {
                    actions.step(Command.PreviewRevoke(index.toUInt()))
                }
            }
            teamTasks(result.rows).forEach { group ->
                val parts = group.mapNotNull { index -> result.rows.getOrNull(index.toInt())?.let { TaskPart(index, it) } }
                HorizontalDivider()
                parts.map { it.grant }.distinctBy { it.recipient }.forEach { grant ->
                    Text(stringResource(R.string.uia_teams_value, personText(grant.recipient, actions.own), stringResource(teamKindLabel(grant.kind))))
                }
                Action(R.string.uia_teams_task, actions.change) { actions.edit(TaskEntries(parts)) }
            }
            SectionFoot(result.section, entry, actions)
            Sections(actions)
        }
        is Outcome.Contributions -> {
            SectionHead(R.string.uia_teams_all_contributions, result.section, result.rows.isEmpty(), R.string.uia_teams_no_contributions)
            result.rows.forEachIndexed { index, row ->
                HorizontalDivider()
                ContributionFacts(row, actions.own)
                Action(R.string.uia_teams_open_receipt, actions.rows) { actions.step(Command.Receipt(index.toUInt())) }
                if (row.kind != Kind.VERIFY_ARTIFACT) Action(R.string.uia_teams_compare, actions.rows) {
                    actions.step(Command.Compare(index.toUInt()))
                }
                if (row.cancellable) Action(R.string.uia_teams_cancel, actions.change) {
                    actions.step(Command.PreviewCancel(index.toUInt()))
                }
            }
            result.section.grantable?.let { team ->
                Action(R.string.uia_teams_grant_from_results, actions.change) {
                    val finished = result.rows.withIndex().filter { it.value.finished }
                    actions.edit(GrantEntries(null, team, actions.own, finished.associate { it.index.toUInt() to it.value }))
                }
            }
            SectionFoot(result.section, entry, actions)
            Sections(actions)
        }
        is Outcome.Proposals -> {
            SectionHead(R.string.uia_teams_all_proposals, result.section, result.rows.isEmpty(), R.string.uia_teams_no_proposals)
            Text(stringResource(R.string.uia_teams_proposals_hint))
            result.rows.forEachIndexed { index, row -> ProposalRow(index.toUInt(), row, actions) }
            SectionFoot(result.section, entry, actions)
            Sections(actions)
        }
        is Outcome.Evidence -> {
            SectionHead(R.string.uia_teams_all_evidence, result.section, result.rows.isEmpty(), R.string.uia_teams_no_evidence)
            Text(stringResource(R.string.uia_teams_evidence_hint))
            result.rows.forEachIndexed { index, row ->
                HorizontalDivider()
                EvidenceFacts(row)
                Action(R.string.uia_teams_open_receipt, actions.rows) { actions.step(Command.Receipt(index.toUInt())) }
                Action(R.string.uia_teams_compare, actions.rows) { actions.step(Command.Compare(index.toUInt())) }
            }
            SectionFoot(result.section, entry, actions)
            Sections(actions)
        }
        is Outcome.Requests -> {
            val section = result.section
            SectionHead(R.string.uia_teams_all_asks, section, result.rows.isEmpty(), R.string.uia_teams_no_asks)
            Text(stringResource(R.string.uia_teams_ask_hint))
            if (section.reduced) Text(stringResource(R.string.uia_teams_ask_reduced))
            result.rows.forEachIndexed { index, row ->
                HorizontalDivider()
                AskFacts(row, actions.own)
                if (row.withdrawable) Action(R.string.uia_teams_ask_withdraw, actions.change) {
                    actions.step(Command.PreviewWithdraw(index.toUInt()))
                } else if (section.writable && row.state != AskState.WITHDRAWN && row.issuer != actions.own) {
                    Text(stringResource(R.string.uia_teams_ask_foreign, row.issuer))
                }
            }
            SectionFoot(section, entry, actions)
            Sections(actions)
        }
        is Outcome.Wishes -> {
            val section = result.section
            SectionHead(R.string.uia_teams_all_wishes, section, result.rows.isEmpty(), R.string.uia_teams_no_wishes)
            Text(stringResource(R.string.uia_teams_wish_hint))
            result.rows.forEachIndexed { index, row -> WishRow(index.toUInt(), row, section.writable, actions) }
            SectionFoot(section, entry, actions)
            Sections(actions)
        }
        is Outcome.Receipt -> {
            ReceiptFacts(result.receipt, actions.own)
            if (result.receipt.contribution.kind != Kind.VERIFY_ARTIFACT) Action(R.string.uia_teams_compare, actions.rows) {
                actions.step(Command.Compare(0u))
            }
            if (result.receipt.contribution.cancellable) Action(R.string.uia_teams_cancel, actions.change) {
                actions.step(Command.PreviewCancel(0u))
            }
            Sections(actions)
        }
        is Outcome.Comparison -> {
            ComparisonFacts(result.comparison, entry, actions)
            Sections(actions)
        }
        is Outcome.TaskAssigned -> {
            if (result.rows.all { it.contribution != null }) SavedText(result.replay)
                else Text(stringResource(R.string.uia_teams_task_partial))
            result.rows.forEach { row ->
                val contribution = row.contribution
                HorizontalDivider()
                if (contribution != null) ContributionFacts(contribution, actions.own)
                    else Text(stringResource(R.string.uia_teams_task_none, personText(row.recipient, actions.own)))
            }
            // The position counts the accepted parts only, and one of them is enough.
            if (result.rows.any { it.contribution != null }) Action(R.string.uia_teams_compare, actions.rows) {
                actions.step(Command.Compare(0u))
            }
        }
        is Outcome.TeamSaved -> {
            SavedText(result.replay)
            TeamFacts(result.team, actions.own)
        }
        is Outcome.GrantRevoked -> {
            SavedText(result.replay)
            Text(stringResource(R.string.uia_teams_grant_revoked))
        }
        is Outcome.ContributionSaved -> {
            SavedText(result.replay)
            ContributionFacts(result.contribution, actions.own)
        }
        is Outcome.RequestsSaved -> {
            SavedText(result.replay)
            AskFacts(result.permission, actions.own)
            Action(R.string.uia_teams_all_asks, actions.enabled) { actions.open(Command.Requests) }
        }
        is Outcome.GrantCreated -> {
            val grant = result.grant
            SavedText(result.replay)
            GrantFacts(grant, actions.own)
            Text(stringResource(R.string.uia_teams_grant_starts_nothing))
            // The new grant is row 0 of this page.
            if (grant.requestable) Action(R.string.uia_teams_request, actions.change) {
                actions.edit(RequestEntries(0u, grant, result.brief))
            }
        }
        Outcome.GrantExists -> {
            Text(stringResource(R.string.uia_teams_grant_exists))
            Action(R.string.uia_teams_all_grants, actions.enabled) { actions.open(Command.Grants) }
        }
        is Outcome.WishDeclined -> {
            SavedText(result.replay)
            WishFacts(result.wish, actions.own)
            Text(stringResource(R.string.uia_teams_wish_declined_hint))
            Action(R.string.uia_teams_all_wishes, actions.enabled) { actions.open(Command.Wishes) }
        }
        is Outcome.StepsProposed -> Text(stringResource(R.string.uia_teams_steps_proposed, result.count.toString()))
        is Outcome.EvidenceLinked ->
            Text(stringResource(R.string.uia_teams_evidence_linked, result.count.toString(), result.planRevision.toString()))
        is Outcome.Conflict -> {
            val revision = result.currentRevision
            Text(if (revision == null) stringResource(R.string.uia_teams_gone)
                else stringResource(R.string.uia_teams_conflict, revision.toString()))
        }
        Outcome.Protected -> Text(stringResource(R.string.uia_teams_protected))
        Outcome.Invalid -> Text(stringResource(R.string.uia_teams_invalid))
        Outcome.NotReleased -> {
            Text(stringResource(R.string.uia_teams_not_shared))
            ShareTeams(entry, actions.own)
            Text(stringResource(R.string.uia_teams_share_modes))
        }
        // A preview has its own view with its own end.
        is Outcome.Review -> Unit
    }
}

@Composable
private fun SavedText(replay: Boolean) {
    Text(stringResource(if (replay) R.string.uia_teams_replay else R.string.uia_teams_saved))
}

/** Runs on the server only. It is shown and never executed here. */
@Composable
private fun ShareTeams(entry: PersonalUiaEntry, instance: String) {
    val device = entry.source?.deviceNodeId ?: return
    SelectionContainer {
        Text(stringResource(R.string.uia_teams_command, device, instance), style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun SectionHead(title: Int, section: Section, empty: Boolean, none: Int) {
    val team = section.team
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
    if (team != null) Text(stringResource(R.string.uia_teams_only_team, team))
    if (empty) Text(stringResource(none))
}

@Composable
private fun SectionFoot(section: Section, entry: PersonalUiaEntry, actions: TeamsActions) {
    HorizontalDivider()
    if (section.limited) Text(stringResource(R.string.uia_teams_limited))
    if (section.more) OutlinedButton(enabled = actions.rows, onClick = { actions.step(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
    if (!section.writable) {
        Text(stringResource(R.string.uia_teams_read_only))
        ShareTeams(entry, actions.own)
    }
}

@Composable
private fun Sections(actions: TeamsActions) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Action(R.string.uia_teams_active, actions.enabled) { actions.open(Command.Teams(archived = false)) }
        Action(R.string.uia_teams_show_archived, actions.enabled) { actions.open(Command.Teams(archived = true)) }
        Action(R.string.uia_teams_all_grants, actions.enabled) { actions.open(Command.Grants) }
        Action(R.string.uia_teams_all_contributions, actions.enabled) { actions.open(Command.Contributions) }
        Action(R.string.uia_teams_all_proposals, actions.enabled) { actions.open(Command.Proposals) }
        Action(R.string.uia_teams_all_evidence, actions.enabled) { actions.open(Command.Evidence) }
        Action(R.string.uia_teams_all_asks, actions.enabled) { actions.open(Command.Requests) }
        Action(R.string.uia_teams_all_wishes, actions.enabled) { actions.open(Command.Wishes) }
    }
}

@Composable
private fun TeamRow(index: UInt, row: Team, actions: TeamsActions) {
    HorizontalDivider()
    TeamFacts(row, actions.own)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Action(R.string.uia_teams_open_grants, actions.rows) { actions.step(Command.TeamGrants(index)) }
        Action(R.string.uia_teams_open_contributions, actions.rows) { actions.step(Command.TeamContributions(index)) }
        Action(R.string.uia_teams_open_proposals, actions.rows) { actions.step(Command.TeamProposals(index)) }
        Action(R.string.uia_teams_open_evidence, actions.rows) { actions.step(Command.TeamEvidence(index)) }
        if (row.editable) {
            Action(R.string.uia_teams_edit, actions.change) { actions.edit(TeamEntries(index, row, actions.own)) }
            if (row.content.members.size > 1) Action(R.string.uia_teams_reassign, actions.change) {
                actions.edit(CoordinatorEntries(index, row))
            }
            Action(R.string.uia_teams_archive, actions.change) { actions.step(Command.PreviewArchive(index)) }
        }
        if (row.plannable) {
            Action(R.string.uia_teams_propose, actions.change) { actions.step(Command.PreviewPropose(index)) }
            Action(R.string.uia_teams_link, actions.change) { actions.step(Command.PreviewLink(index)) }
        }
        if (row.askable) Action(R.string.uia_teams_ask_allow, actions.change) {
            actions.edit(AskEntries(index, row, actions.own))
        }
        if (row.askable) Action(R.string.uia_teams_grant_new, actions.change) {
            actions.edit(GrantEntries(index, row, actions.own, emptyMap()))
        }
    }
    teamAskBlockedLabel(row, actions.own)?.let { Text(stringResource(it)) }
}

@Composable
private fun TeamFacts(row: Team, own: String) {
    Text(stringResource(R.string.uia_teams_team_line, row.content.name, row.id, row.revision.toString()))
    if (row.archived) Text(stringResource(R.string.uia_teams_archived))
    ContentFacts(row.content, own)
    Text(stringResource(R.string.uia_teams_used_line, amountText(row.usedTokens), amountText(row.usedWallSecs)))
}

@Composable
private fun ContentFacts(content: Content, own: String) {
    content.members.forEach { member ->
        Text(stringResource(R.string.uia_teams_member_line, personText(member.instance, own), stringResource(teamRoleLabel(member.role))))
    }
    Text(stringResource(R.string.uia_teams_coordinator_line, personText(content.coordinator, own)))
    Text(when (val goal = content.goal) {
        is Goal.Text -> stringResource(R.string.uia_teams_goal_line, goal.text)
        is Goal.Plan -> stringResource(R.string.uia_teams_goal_plan_line, goal.plan, goal.project, goal.revision.toString())
    })
    LimitFacts(content.maxTokens, content.wallSecs, content.deadline)
}

@Composable
private fun LimitFacts(tokens: ULong, seconds: UInt, deadline: String) {
    Text(stringResource(R.string.uia_teams_limits_line, tokens.toString(), seconds.toString()))
    Text(stringResource(R.string.uia_teams_deadline_line, personalUiaTimestamp(deadline)))
}

@Composable
internal fun StepFacts(step: PlanStep) {
    Text(stringResource(R.string.uia_teams_step_line, step.step, step.plan, step.planRevision.toString(), step.project))
}

@Composable
private fun GrantFacts(row: Grant, own: String) {
    Text(stringResource(R.string.uia_teams_team_id_line, row.team))
    if (row.revoked) Text(stringResource(R.string.uia_teams_revoked))
    Text(stringResource(R.string.uia_teams_parties_line, personText(row.issuer, own), personText(row.recipient, own)))
    Text(stringResource(teamKindLabel(row.kind)))
    GrantStep(row)
    Text(stringResource(
        R.string.uia_teams_grant_limits, amountText(row.maxBytes), amountText(row.maxTokens), amountText(row.wallSecs),
    ))
    Text(stringResource(R.string.uia_teams_expires_line, personalUiaTimestamp(row.expiresAt)))
}

/** Work outside of any plan has only a technical step, which is never shown. */
@Composable
private fun GrantStep(row: Grant) {
    if (row.hasStep) StepFacts(row.step) else Text(stringResource(R.string.uia_teams_no_step))
}

@Composable
private fun AskFacts(row: Ask, own: String) {
    val used = row.used
    val first = row.mode == AskMode.ASK_FIRST
    Text(stringResource(R.string.uia_teams_ask_name, row.id))
    Text(stringResource(teamAskStateLabel(row.state)))
    if (first) Text(stringResource(teamAskModeLabel(row.mode)))
    AskTerms(
        issuer = row.issuer, recipient = row.recipient, team = row.team, kind = row.kind, mode = row.mode,
        maxRequests = row.maxRequests, maxTokens = row.maxTokens, expiresAt = row.expiresAt,
        open = row.state == AskState.ALLOWED || row.state == AskState.USED_UP, own = own, daily = row.daily,
    )
    Text(stringResource(
        if (first) R.string.uia_teams_ask_used_first else teamAskUsedLabel(row.daily),
        if (used == null) stringResource(R.string.uia_teams_unknown) else used.toString(),
    ))
}

/** The same facts in the list, the preview and the answer. */
@Composable
private fun AskTerms(
    issuer: String, recipient: String, team: String, kind: Kind, mode: AskMode, maxRequests: UInt, maxTokens: ULong,
    daily: Boolean, expiresAt: String?, open: Boolean, own: String,
) {
    Text(stringResource(R.string.uia_teams_ask_parties, personText(issuer, own), personText(recipient, own)))
    Text(stringResource(R.string.uia_teams_team_id_line, team))
    Text(stringResource(R.string.uia_teams_ask_purpose, stringResource(teamKindLabel(kind))))
    Text(when {
        mode == AskMode.ASK_FIRST ->
            stringResource(R.string.uia_teams_ask_limits_first, maxRequests.toString(), maxTokens.toString())
        daily -> stringResource(R.string.uia_teams_ask_limits_daily, maxRequests.toString(), maxTokens.toString())
        mode == AskMode.STANDING ->
            stringResource(R.string.uia_teams_ask_limits, maxRequests.toString(), maxTokens.toString())
        else -> stringResource(R.string.uia_teams_ask_limits_one, maxTokens.toString())
    })
    if (expiresAt != null) Text(stringResource(R.string.uia_teams_expires_line, personalUiaTimestamp(expiresAt)))
    if (open) Text(stringResource(if (expiresAt == null) R.string.uia_teams_ask_stands else R.string.uia_teams_ask_ends))
}

@Composable
private fun ContributionFacts(row: Contribution, own: String) {
    row.team?.let { Text(stringResource(R.string.uia_teams_team_id_line, it)) }
    Text(stringResource(R.string.uia_teams_parties_line, personText(row.issuer, own), personText(row.recipient, own)))
    Text(stringResource(teamKindLabel(row.kind)))
    Text(stringResource(teamStateLabel(row.state)))
    row.blocked?.let { Text(stringResource(teamBlockedLabel(it))) }
    row.step?.let { Text(stringResource(R.string.uia_teams_step_name_line, it)) }
    Text(stringResource(teamDriftLabel(row.stale)))
    val updated = row.updatedAt
    Text(stringResource(
        R.string.uia_teams_updated_line,
        if (updated == null) stringResource(R.string.uia_teams_unknown) else personalUiaTimestamp(updated),
    ))
}

@Composable
private fun SpecFacts(spec: Spec) {
    TaskFacts(spec.brief, spec.criteria, spec.dependencies)
    LimitFacts(spec.maxTokens, spec.wallSecs, spec.deadline)
}

@Composable
private fun TaskFacts(brief: String, criteria: List<String>, dependencies: List<String>) {
    Text(stringResource(R.string.uia_teams_field_brief), style = MaterialTheme.typography.titleSmall)
    Text(brief)
    if (criteria.isNotEmpty()) TextRows(R.string.uia_teams_field_criteria, criteria)
    if (dependencies.isNotEmpty()) TextRows(R.string.uia_teams_field_dependencies, dependencies)
}

@Composable
private fun TextRows(title: Int, rows: List<String>) {
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
    if (rows.isEmpty()) Text(stringResource(R.string.uia_teams_no_entries))
    rows.forEach { Text(it) }
}

@Composable
private fun ProposalRow(index: UInt, row: Proposal, actions: TeamsActions) {
    HorizontalDivider()
    val blocked = row.blocked
    Text(stringResource(R.string.uia_teams_team_id_line, row.team))
    Text(stringResource(R.string.uia_teams_recipient_line, personText(row.recipient, actions.own)))
    Text(stringResource(teamKindLabel(row.kind)))
    StepFacts(row.step)
    Text(stringResource(teamDriftLabel(row.stale)))
    if (row.used) Text(stringResource(R.string.uia_teams_proposal_used))
    else {
        if (blocked != null) Text(stringResource(teamBlockedLabel(blocked)))
        if (!row.granted) Text(stringResource(R.string.uia_teams_proposal_no_grant))
    }
    SpecFacts(row.spec)
    if (row.approvable) Action(R.string.uia_teams_approve, actions.change) { actions.step(Command.PreviewApprove(index)) }
}

@Composable
private fun EvidenceFacts(row: Evidence) {
    row.team?.let { Text(stringResource(R.string.uia_teams_team_id_line, it)) }
    StepFacts(row.step)
    Text(stringResource(when (row.linked) {
        null -> R.string.uia_teams_linked_unknown
        true -> R.string.uia_teams_linked
        false -> R.string.uia_teams_not_linked
    }))
    Text(stringResource(teamDriftLabel(row.stale)))
    Text(stringResource(R.string.uia_teams_result_line, row.result), style = MaterialTheme.typography.bodySmall)
}

/** Text of another assistant is shown as it is and never interpreted. */
@Composable
private fun ReceiptFacts(receipt: Receipt, own: String) {
    ContributionFacts(receipt.contribution, own)
    Text(stringResource(R.string.uia_teams_used_line, amountText(receipt.tokens), amountText(receipt.wallSecs)))
    val output = receipt.output
    if (output == null) {
        Text(stringResource(R.string.uia_teams_no_output))
        return
    }
    OutputFacts(output)
}

@Composable
private fun OutputFacts(output: Output) {
    HorizontalDivider()
    Text(stringResource(R.string.uia_teams_unverified), style = MaterialTheme.typography.titleSmall)
    TextRows(R.string.uia_teams_findings, output.findings)
    TextRows(R.string.uia_teams_limitations, output.limitations)
    TextRows(R.string.uia_teams_questions, output.openQuestions)
    Text(stringResource(R.string.uia_teams_checks), style = MaterialTheme.typography.titleSmall)
    if (output.checks.isEmpty()) Text(stringResource(R.string.uia_teams_no_entries))
    output.checks.forEach { check ->
        Text(stringResource(R.string.uia_teams_value, check.criterion, stringResource(teamCheckLabel(check.outcome))))
        check.note?.let { Text(it) }
    }
}

/** Every answer to one task next to each other. Differences stay open, and no answer is preferred. */
@Composable
private fun ComparisonFacts(found: Comparison, entry: PersonalUiaEntry, actions: TeamsActions) {
    val own = actions.own
    Text(stringResource(R.string.uia_teams_comparison), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_teams_compare_hint))
    if (found.rows.size == 1) Text(stringResource(R.string.uia_teams_compare_single))
    if (found.limited) Text(stringResource(R.string.uia_teams_compare_limited))
    found.team?.let { Text(stringResource(R.string.uia_teams_team_id_line, it)) }
    Text(stringResource(teamKindLabel(found.kind)))
    TaskFacts(found.brief, emptyList(), emptyList())
    found.criteria.forEachIndexed { index, criterion ->
        HorizontalDivider()
        Text(criterion, style = MaterialTheme.typography.titleSmall)
        if (index.toUInt() in found.disagreements) Text(stringResource(R.string.uia_teams_mark_disagreement))
        if (index.toUInt() in found.unresolved) Text(stringResource(R.string.uia_teams_mark_unresolved))
        found.rows.forEach { row ->
            val outcome = row.outcomes.getOrNull(index)
            Text(stringResource(
                R.string.uia_teams_value, personText(row.contribution.recipient, own),
                stringResource(if (outcome == null) R.string.uia_teams_mark_missing else teamCheckLabel(outcome)),
            ))
        }
    }
    found.rows.forEachIndexed { index, row ->
        val output = row.output
        HorizontalDivider()
        ContributionFacts(row.contribution, own)
        Text(stringResource(R.string.uia_teams_used_line, amountText(row.tokens), amountText(row.wallSecs)))
        if (output != null) OutputFacts(output)
            else Text(stringResource(if (row.omitted) R.string.uia_teams_compare_omitted else R.string.uia_teams_mark_missing))
        Action(R.string.uia_teams_open_receipt, actions.rows) { actions.step(Command.Receipt(index.toUInt())) }
    }
    val open = found.critiques.withIndex().filter { it.value.requestable }
    val results = found.rows.mapNotNull { it.serverId }
    if (open.isNotEmpty()) {
        HorizontalDivider()
        Text(stringResource(R.string.uia_teams_critique), style = MaterialTheme.typography.titleSmall)
        Text(stringResource(R.string.uia_teams_critique_hint))
        open.forEach { (index, grant) ->
            GrantFacts(grant, own)
            Action(R.string.uia_teams_request, actions.change) { actions.edit(RequestEntries(index.toUInt(), grant)) }
        }
    } else if (results.isNotEmpty()) {
        HorizontalDivider()
        Text(stringResource(R.string.uia_teams_critique), style = MaterialTheme.typography.titleSmall)
        Text(stringResource(R.string.uia_teams_critique_server))
        results.forEach { CritiqueCommand(entry, it) }
    }
}

/** Runs on the server only. It is shown and never executed here. */
@Composable
private fun CritiqueCommand(entry: PersonalUiaEntry, contribution: String) {
    val device = entry.source?.deviceNodeId ?: return
    SelectionContainer {
        Text(stringResource(R.string.uia_teams_critique_command, device, contribution), style = MaterialTheme.typography.bodySmall)
    }
}

/** Only what the host has reviewed, never the form. */
@Composable
private fun ChangeSummary(review: Outcome.Review, own: String) {
    when (val change = review.change) {
        is Change.Create -> {
            Text(stringResource(R.string.uia_teams_do_create, change.id))
            NamedContent(change.content, own)
        }
        is Change.Update -> {
            Text(stringResource(R.string.uia_teams_do_update, change.id, change.revision.toString()))
            NamedContent(change.content, own)
        }
        is Change.Reassign -> Text(stringResource(
            R.string.uia_teams_do_reassign, personText(change.coordinator, own), change.id, change.revision.toString(),
        ))
        is Change.Archive -> {
            Text(stringResource(R.string.uia_teams_do_archive, change.id, change.revision.toString()))
            Text(stringResource(R.string.uia_teams_archive_hint))
        }
        is Change.Propose -> {
            Text(stringResource(R.string.uia_teams_do_propose, change.planRevision.toString(), change.id))
            Text(stringResource(R.string.uia_teams_propose_hint))
        }
        is Change.Link -> {
            Text(stringResource(R.string.uia_teams_do_link, change.planRevision.toString(), change.id))
            Text(stringResource(R.string.uia_teams_link_hint))
        }
        is Change.Revoke -> {
            Text(stringResource(R.string.uia_teams_do_revoke, change.revision.toString()))
            GrantFacts(change.grant, own)
        }
        is Change.Cancel -> {
            Text(stringResource(R.string.uia_teams_do_cancel, change.revision.toString()))
            ContributionFacts(change.contribution, own)
            Text(stringResource(R.string.uia_teams_cancel_hint))
        }
        is Change.Request -> {
            Text(stringResource(
                R.string.uia_teams_do_request, personText(change.recipient, own), change.id, stringResource(teamKindLabel(change.kind)),
            ))
            Text(stringResource(R.string.uia_teams_request_grant, change.grantRevision.toString()))
            SpecFacts(change.spec)
            SharedFacts(review, R.string.uia_teams_shares)
        }
        is Change.Assign -> {
            Text(stringResource(
                R.string.uia_teams_do_task, change.recipients.size.toString(), change.id, stringResource(teamKindLabel(change.kind)),
            ))
            TaskFacts(change.brief, change.criteria, change.dependencies)
            change.recipients.forEach { to ->
                HorizontalDivider()
                Text(personText(to.recipient, own), style = MaterialTheme.typography.titleSmall)
                Text(stringResource(R.string.uia_teams_request_grant, to.grantRevision.toString()))
                LimitFacts(to.maxTokens, to.wallSecs, to.deadline)
            }
            HorizontalDivider()
            Text(stringResource(R.string.uia_teams_task_total, amountText(change.totalTokens), amountText(change.totalWallSecs)))
            SharedFacts(review, R.string.uia_teams_task_shares)
        }
        is Change.AllowRequests -> {
            Text(stringResource(R.string.uia_teams_do_ask_allow, change.team))
            Text(stringResource(R.string.uia_teams_ask_name, change.id))
            AskTerms(
                issuer = change.issuer, recipient = change.recipient, team = change.team, kind = change.kind,
                mode = change.mode, maxRequests = change.maxRequests, maxTokens = change.maxTokens,
                expiresAt = change.expiresAt, open = true, own = own, daily = change.daily,
            )
            Text(stringResource(
                if (change.mode == AskMode.ASK_FIRST) R.string.uia_teams_ask_uses_first else teamAskUsesLabel(change.daily),
            ))
        }
        is Change.WithdrawRequests -> {
            Text(stringResource(R.string.uia_teams_do_ask_withdraw, change.revision.toString()))
            AskFacts(change.permission, own)
            Text(stringResource(R.string.uia_teams_ask_withdraw_hint))
            if (change.permission.mode == AskMode.ASK_FIRST) Text(stringResource(R.string.uia_teams_ask_withdraw_first))
        }
        is Change.CreateGrant -> {
            review.grant?.let { grant ->
                Text(stringResource(R.string.uia_teams_do_grant, grant.team))
                GrantPreviewFacts(grant, review.shared, change.results, own, proposed = false)
            }
            Text(stringResource(R.string.uia_teams_grant_starts_nothing))
        }
        is Change.AcceptWish -> {
            Text(stringResource(R.string.uia_teams_do_accept, change.wish.team))
            review.grant?.let { GrantPreviewFacts(it, review.shared, emptyList(), own, proposed = true) }
            Text(stringResource(R.string.uia_teams_wish_starts))
        }
        is Change.DeclineWish -> {
            Text(stringResource(R.string.uia_teams_do_decline, change.wish.team))
            WishFacts(change.wish, own)
            Text(stringResource(R.string.uia_teams_wish_declined_hint))
        }
    }
    if (review.invalidated > 0u) Text(stringResource(R.string.uia_teams_invalidated, review.invalidated.toString()))
    Text(stringResource(R.string.uia_teams_review_until, personalUiaTimestamp(review.reviewUntil)))
}

@Composable
private fun SharedFacts(review: Outcome.Review, title: Int) {
    if (review.shared.isEmpty()) {
        Text(stringResource(R.string.uia_teams_shares_nothing))
        return
    }
    Text(stringResource(title))
    review.shared.forEach { SharedItemText(it) }
}

@Composable
private fun NamedContent(content: Content, own: String) {
    Text(content.name, style = MaterialTheme.typography.titleSmall)
    ContentFacts(content, own)
}

@Composable
private fun Entry(
    value: String, title: Int, limit: Int, valid: Boolean = true, lines: Int = 1,
    keyboard: KeyboardType = KeyboardType.Unspecified, change: (String) -> Unit,
) {
    OutlinedTextField(
        value = value, onValueChange = { if (it.length <= limit) change(it) },
        label = { Text(stringResource(title)) }, modifier = Modifier.fillMaxWidth(),
        singleLine = lines == 1, minLines = lines, isError = value.isNotEmpty() && !valid,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, keyboardType = keyboard),
    )
}

@Composable
private fun LimitFields(tokens: String, seconds: String, onTokens: (String) -> Unit, onSeconds: (String) -> Unit) {
    Entry(tokens, R.string.uia_teams_field_tokens, 20, valid = (tokens.trim().toULongOrNull() ?: 0uL) > 0uL,
        keyboard = KeyboardType.Number, change = onTokens)
    Entry(seconds, R.string.uia_teams_field_time, 10, valid = (seconds.trim().toUIntOrNull() ?: 0u) > 0u,
        keyboard = KeyboardType.Number, change = onSeconds)
}

/** The end is counted from the check of the host, never by the clock of this phone. */
@Composable
private fun LifetimeChoice(spans: List<UInt>, none: Int?, chosen: UInt?, onChoose: (UInt?) -> Unit) {
    Text(stringResource(R.string.uia_teams_deadline_title), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        if (none != null) FilterChip(selected = chosen == null, onClick = { onChoose(null) }, label = { Text(stringResource(none)) })
        spans.forEach { span ->
            FilterChip(selected = chosen == span, onClick = { onChoose(span) }, label = {
                Text(if (span % DAY == 0u) stringResource(R.string.uia_teams_days, (span / DAY).toString())
                    else stringResource(R.string.uia_teams_hours, (span / HOUR).toString()))
            })
        }
    }
}

@Composable
private fun TeamFields(form: TeamEntries, own: String, people: Set<String>) {
    val row = form.row
    if (row == null) {
        Text(stringResource(R.string.uia_teams_form_new))
        val id = form.id.trim()
        Entry(form.id, R.string.uia_teams_field_id, TEAM_ID_LENGTH, valid = teamName.matches(id)) { form.id = it }
        Text(stringResource(R.string.uia_teams_hint_id), style = MaterialTheme.typography.bodySmall)
    } else {
        Text(stringResource(R.string.uia_teams_form_edit, row.id, row.revision.toString()))
    }
    Entry(form.name, R.string.uia_teams_field_name, 160) { form.name = it }

    Text(stringResource(R.string.uia_teams_members), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_teams_no_right), style = MaterialTheme.typography.bodySmall)
    form.members.forEach { member ->
        val leads = member.instance == form.coordinator
        Text(personText(member.instance, own))
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            TeamRole.entries.forEach { role ->
                FilterChip(selected = member.role == role, onClick = {
                    form.members = form.members.map { if (it.instance == member.instance) Member(it.instance, role) else it }
                }, label = { Text(stringResource(teamRoleLabel(role))) })
            }
            // Moving the coordination of a stored team is a separate change.
            FilterChip(selected = leads, enabled = row == null || leads, onClick = { form.coordinator = member.instance },
                label = { Text(stringResource(R.string.uia_teams_coordinates)) })
            if (!leads) Action(R.string.uia_teams_remove_member, true) {
                form.members = form.members.filter { it.instance != member.instance }
            }
        }
    }
    if (form.members.size < TEAM_MEMBERS) {
        Text(stringResource(R.string.uia_teams_add_member))
        val inTeam = form.members.map { it.instance }.toSet()
        ((people + own) - inTeam - "").sorted().forEach { person ->
            TextButton(onClick = { form.add(person) }) { Text(personText(person, own)) }
        }
        val typed = form.typed.trim()
        Entry(form.typed, R.string.uia_teams_field_member, 128) { form.typed = it }
        Action(R.string.uia_teams_add_typed, typed.isNotEmpty() && typed !in inTeam) {
            form.add(typed)
            form.typed = ""
        }
    }

    Text(stringResource(R.string.uia_teams_field_goal), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        FilterChip(selected = !form.planned, onClick = { form.planned = false }, label = { Text(stringResource(R.string.uia_teams_goal_text)) })
        FilterChip(selected = form.planned, onClick = { form.planned = true }, label = { Text(stringResource(R.string.uia_teams_goal_plan)) })
    }
    if (form.planned) {
        Entry(form.project, R.string.uia_teams_field_project, 128) { form.project = it }
        Entry(form.planId, R.string.uia_teams_field_plan, 256) { form.planId = it }
        Entry(form.planRevision, R.string.uia_teams_field_plan_revision, 20,
            valid = form.planRevision.trim().toULongOrNull() != null, keyboard = KeyboardType.Number) { form.planRevision = it }
    } else {
        Entry(form.goal, R.string.uia_teams_field_goal, TEAM_GOAL_BYTES,
            valid = validOwnerText(form.goal, TEAM_GOAL_BYTES, multiline = true), lines = 3) { form.goal = it }
    }
    LimitFields(form.tokens, form.seconds, { form.tokens = it }, { form.seconds = it })
    LifetimeChoice(teamSpans, if (row == null) null else R.string.uia_teams_keep_deadline, form.lifetime) { form.lifetime = it }
    if (form.command() == null) Text(stringResource(R.string.uia_teams_incomplete))
}

@Composable
private fun TaskTexts(
    brief: String, criteria: String, dependencies: String,
    onBrief: (String) -> Unit, onCriteria: (String) -> Unit, onDependencies: (String) -> Unit,
) {
    Entry(brief, R.string.uia_teams_field_brief, TEAM_BRIEF_BYTES,
        valid = validOwnerText(brief, TEAM_BRIEF_BYTES, multiline = true), lines = 4, change = onBrief)
    Text(stringResource(R.string.uia_teams_hint_brief), style = MaterialTheme.typography.bodySmall)
    Entry(criteria, R.string.uia_teams_field_criteria, 4_096, valid = teamLines(criteria) != null, lines = 3, change = onCriteria)
    Text(stringResource(R.string.uia_teams_hint_criteria), style = MaterialTheme.typography.bodySmall)
    Entry(dependencies, R.string.uia_teams_field_dependencies, 4_096,
        valid = teamLines(dependencies) != null, lines = 2, change = onDependencies)
    Text(stringResource(R.string.uia_teams_hint_dependencies), style = MaterialTheme.typography.bodySmall)
}

/** The approved content cannot be changed here. */
@Composable
private fun ListedArtifacts(artifacts: List<String>) {
    TextRows(R.string.uia_teams_field_artifacts, artifacts)
    Text(stringResource(R.string.uia_teams_artifacts_listed), style = MaterialTheme.typography.bodySmall)
}

@Composable
private fun TaskFields(form: TaskEntries, own: String) {
    Text(stringResource(R.string.uia_teams_task), style = MaterialTheme.typography.titleSmall)
    TaskTexts(form.brief, form.criteria, form.dependencies, { form.brief = it }, { form.criteria = it }, { form.dependencies = it })
    ListedArtifacts(form.artifacts)
    LifetimeChoice(requestSpans, R.string.uia_teams_until_grant, form.lifetime) { form.lifetime = it }
    Text(stringResource(R.string.uia_teams_task_pick))
    form.parts.forEach { part ->
        HorizontalDivider()
        FilterChip(selected = part.chosen, onClick = { form.turn(part) }, label = { Text(personText(part.grant.recipient, own)) })
        GrantStep(part.grant)
        Text(stringResource(
            R.string.uia_teams_grant_limits, amountText(part.grant.maxBytes), amountText(part.grant.maxTokens),
            amountText(part.grant.wallSecs),
        ))
        Text(stringResource(R.string.uia_teams_expires_line, personalUiaTimestamp(part.grant.expiresAt)))
        if (part.chosen) LimitFields(part.tokens, part.seconds, { part.tokens = it }, { part.seconds = it })
    }
    if (form.command() == null) Text(stringResource(R.string.uia_teams_incomplete))
}

@Composable
private fun RequestFields(form: RequestEntries, own: String) {
    GrantFacts(form.grant, own)
    HorizontalDivider()
    TaskTexts(form.brief, form.criteria, form.dependencies, { form.brief = it }, { form.criteria = it }, { form.dependencies = it })
    if (form.grant.artifacts.isNotEmpty()) ListedArtifacts(form.grant.artifacts) else {
        Entry(form.artifacts, R.string.uia_teams_field_artifacts, 4_096,
            valid = teamLines(form.artifacts)?.all { teamDigest.matches(it) } == true, lines = 3) { form.artifacts = it }
        Text(stringResource(R.string.uia_teams_hint_artifacts), style = MaterialTheme.typography.bodySmall)
    }
    LimitFields(form.tokens, form.seconds, { form.tokens = it }, { form.seconds = it })
    LifetimeChoice(requestSpans, R.string.uia_teams_until_grant, form.lifetime) { form.lifetime = it }
    if (form.command() == null) Text(stringResource(R.string.uia_teams_incomplete))
}

@Composable
private fun AskFields(form: AskEntries) {
    Text(stringResource(R.string.uia_teams_form_ask, form.row.id))
    Text(stringResource(R.string.uia_teams_ask_pick), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        form.recipients.forEach { person ->
            FilterChip(selected = form.recipient == person, onClick = { form.recipient = person }, label = { Text(person) })
        }
    }
    Text(stringResource(R.string.uia_teams_ask_pick_kind), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        listOf(Kind.ANALYSIS, Kind.REVIEW).forEach { kind ->
            FilterChip(selected = form.kind == kind, onClick = { form.kind = kind }, label = { Text(stringResource(teamKindLabel(kind))) })
        }
    }
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        AskMode.entries.forEach { mode ->
            FilterChip(selected = form.mode == mode, onClick = { form.mode = mode }, label = { Text(stringResource(teamAskModeLabel(mode))) })
        }
    }
    if (form.mode == AskMode.ASK_FIRST) Text(stringResource(R.string.uia_teams_ask_first_hint))
    if (form.mode != AskMode.ONE_TASK) Entry(form.requests, R.string.uia_teams_ask_field_requests, 3,
        valid = (form.requests.trim().toUIntOrNull() ?: 0u) in 2u..ASK_REQUESTS, keyboard = KeyboardType.Number) { form.requests = it }
    Entry(form.tokens, R.string.uia_teams_ask_field_tokens, 7,
        valid = (form.tokens.trim().toULongOrNull() ?: 0uL) in 1uL..ASK_TOKENS, keyboard = KeyboardType.Number) { form.tokens = it }
    LifetimeChoice(teamSpans, R.string.uia_teams_ask_until_withdrawn, form.lifetime) { form.lifetime = it }
    Text(stringResource(if (form.lifetime == null) R.string.uia_teams_ask_stands else R.string.uia_teams_ask_ends))
    if (form.command() == null) Text(stringResource(R.string.uia_teams_incomplete))
}

@Composable
private fun GrantFields(form: GrantEntries) {
    Text(stringResource(R.string.uia_teams_form_grant, form.row.id))
    Text(stringResource(R.string.uia_teams_grant_starts_nothing))
    Text(stringResource(R.string.uia_teams_grant_pick), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        form.recipients.forEach { person ->
            FilterChip(selected = form.recipient == person, onClick = { form.recipient = person }, label = { Text(person) })
        }
    }
    Text(stringResource(R.string.uia_teams_ask_pick_kind), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        listOf(Kind.ANALYSIS, Kind.REVIEW).forEach { kind ->
            FilterChip(selected = form.kind == kind, onClick = { form.kind = kind }, label = { Text(stringResource(teamKindLabel(kind))) })
        }
    }
    Entry(form.brief, R.string.uia_teams_field_brief, TEAM_BRIEF_BYTES,
        valid = validOwnerText(form.brief, TEAM_BRIEF_BYTES, multiline = true), lines = 4) { form.brief = it }
    if (form.planned) Entry(form.step, R.string.uia_teams_grant_field_step, TEAM_ID_LENGTH,
        valid = teamName.matches(form.step.trim())) { form.step = it }
    Text(stringResource(R.string.uia_teams_grant_results), style = MaterialTheme.typography.titleSmall)
    if (form.index != null) Text(stringResource(R.string.uia_teams_grant_results_hint)) else {
        val offered = form.offered()
        val picked = form.picked()
        if (offered.isEmpty()) Text(stringResource(R.string.uia_teams_no_entries))
        offered.forEach { (position, row) ->
            val chosen = position in picked
            val updated = row.updatedAt
            FilterChip(selected = chosen, enabled = chosen || picked.size < GRANT_RESULTS, onClick = { form.turn(position) }, label = {
                Text(stringResource(R.string.uia_teams_grant_shared_result, personText(row.recipient, form.own), stringResource(teamKindLabel(row.kind))))
            })
            row.step?.let { Text(stringResource(R.string.uia_teams_step_name_line, it), style = MaterialTheme.typography.bodySmall) }
            if (updated != null) Text(stringResource(R.string.uia_teams_updated_line, personalUiaTimestamp(updated)),
                style = MaterialTheme.typography.bodySmall)
        }
    }
    LimitFields(form.tokens, form.seconds, { form.tokens = it }, { form.seconds = it })
    Text(stringResource(R.string.uia_teams_grant_bounds, GRANT_TOKENS.toString(), GRANT_SECONDS.toString()),
        style = MaterialTheme.typography.bodySmall)
    LifetimeChoice(requestSpans, R.string.uia_teams_grant_until_team, form.lifetime) { form.lifetime = it }
    if (form.command() == null) Text(stringResource(R.string.uia_teams_incomplete))
}

@Composable
private fun CoordinatorChoices(form: CoordinatorEntries, actions: TeamsActions) {
    val content = form.row.content
    Text(stringResource(R.string.uia_teams_pick_coordinator, form.row.id, personText(content.coordinator, actions.own)))
    content.members.filter { it.instance != content.coordinator }.forEach { member ->
        OutlinedButton(enabled = actions.change, onClick = {
            actions.step(Command.PreviewReassign(form.index, member.instance))
        }) { Text(personText(member.instance, actions.own)) }
    }
}
