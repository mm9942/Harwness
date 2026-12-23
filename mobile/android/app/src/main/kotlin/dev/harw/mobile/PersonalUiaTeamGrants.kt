package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileContribution as Contribution
import uniffi.harw_mobile_ffi.MobileContributionKind as Kind
import uniffi.harw_mobile_ffi.MobileGrantPreview as GrantPreview
import uniffi.harw_mobile_ffi.MobileSharedResult as SharedResult
import uniffi.harw_mobile_ffi.MobileTeam as Team
import uniffi.harw_mobile_ffi.MobileTeamGoal as Goal
import uniffi.harw_mobile_ffi.MobileTeamSharedItem as SharedItem
import uniffi.harw_mobile_ffi.MobileTeamsCommand as Command
import uniffi.harw_mobile_ffi.MobileWishState as WishState
import uniffi.harw_mobile_ffi.MobileWorkGrantDraft as GrantDraft
import uniffi.harw_mobile_ffi.MobileWorkWish as Wish

internal const val GRANT_RESULTS = 7
internal const val GRANT_TOKENS = 1_000_000uL
internal const val GRANT_SECONDS = 3_600u
private const val GRANT_BRIEF_BYTES = 4_096
private const val GRANT_LIFETIME = 86_400u

private val grantStep = Regex("[A-Za-z0-9._-]{1,96}")

internal fun teamWishStateLabel(state: WishState): Int = when (state) {
    WishState.OPEN -> R.string.uia_teams_wish_state_open
    WishState.ACCEPTED -> R.string.uia_teams_wish_state_accepted
    WishState.DECLINED -> R.string.uia_teams_wish_state_declined
    WishState.ENDED -> R.string.uia_teams_wish_state_ended
}

/** [own] is the assistant that could use the grant. [results] are the finished rows of one shown page.
 * The host checks everything again. */
internal fun teamGrantValid(draft: GrantDraft, row: Team, own: String, results: Map<UInt, Contribution>): Boolean {
    val chosen = draft.results.map { results[it] ?: return false }
    val step = draft.step
    return draft.recipient != own && row.content.members.any { it.instance == draft.recipient } &&
        draft.kind != Kind.VERIFY_ARTIFACT && validOwnerText(draft.brief, GRANT_BRIEF_BYTES, multiline = true) &&
        (step == null || (row.content.goal is Goal.Plan && grantStep.matches(step))) &&
        chosen.size <= GRANT_RESULTS && draft.results.distinct().size == chosen.size &&
        // Nobody reviews its own result.
        chosen.all { it.finished && it.team == row.id && (draft.kind != Kind.REVIEW || it.recipient != draft.recipient) } &&
        draft.maxTokens in 1uL..GRANT_TOKENS && draft.wallSecs in 1u..GRANT_SECONDS && draft.lifetimeSecs != 0u
}

/** One grant for one use by [own]. Without [index] it belongs to the shown contributions of [row], and only
 * there [results] can be shared. */
internal class GrantEntries(
    val index: UInt?, val row: Team, val own: String, val results: Map<UInt, Contribution>,
) : TeamsForm {
    val recipients = row.content.members.map { it.instance }.filter { it != own }
    val planned = row.content.goal is Goal.Plan
    var recipient by mutableStateOf(recipients.singleOrNull().orEmpty())
    var kind by mutableStateOf(Kind.ANALYSIS)
    var brief by mutableStateOf("")
    var step by mutableStateOf("")
    var tokens by mutableStateOf("")
    var seconds by mutableStateOf("")
    /** Null lasts as long as the team. */
    var lifetime by mutableStateOf<UInt?>(GRANT_LIFETIME)
    private var chosen by mutableStateOf(emptySet<UInt>())

    /** Nobody reviews its own result. */
    fun offered(): Map<UInt, Contribution> = results.filterValues { kind != Kind.REVIEW || it.recipient != recipient }

    fun picked(): List<UInt> = offered().keys.filter { it in chosen }.sorted()

    fun turn(position: UInt) {
        chosen = if (position in chosen) chosen - position else picked().toSet() + position
    }

    /** Null while an entry is unfinished. */
    fun command(): Command? {
        val draft = GrantDraft(
            recipient = recipient, kind = kind, brief = brief.trim(), step = step.trim().ifEmpty { null },
            results = picked(), maxTokens = tokens.trim().toULongOrNull() ?: return null,
            wallSecs = seconds.trim().toUIntOrNull() ?: return null, lifetimeSecs = lifetime,
        )
        return if (teamGrantValid(draft, row, own, results)) Command.PreviewGrant(index, draft) else null
    }
}

@Composable
internal fun SharedItemText(item: SharedItem) {
    val bytes = item.bytes
    Text(if (bytes == null) stringResource(R.string.uia_teams_shared_unknown, item.digest)
        else stringResource(R.string.uia_teams_shared_item, item.digest, bytes.toString()))
}

/** Everything that the host would write, with all that is shared and who receives it. A proposal has the
 * untrusted text of its assistant and shares only a fixed note. */
@Composable
internal fun GrantPreviewFacts(
    grant: GrantPreview, shared: List<SharedItem>, results: List<SharedResult>, own: String, proposed: Boolean,
) {
    val step = grant.step
    Text(stringResource(R.string.uia_teams_parties_line, personText(grant.issuer, own), personText(grant.recipient, own)))
    Text(stringResource(teamKindLabel(grant.kind)))
    if (step != null) StepFacts(step) else Text(stringResource(R.string.uia_teams_no_step))
    Text(
        stringResource(if (proposed) R.string.uia_teams_wish_text else R.string.uia_teams_field_brief),
        style = MaterialTheme.typography.titleSmall,
    )
    Text(grant.brief)
    WorkLimits(grant.maxTokens, grant.wallSecs, grant.expiresAt)
    HorizontalDivider()
    Text(stringResource(R.string.uia_teams_shares))
    shared.forEachIndexed { index, item ->
        val result = results.firstOrNull { it.digest == item.digest }?.contribution
        if (index == 0) {
            Text(stringResource(if (proposed) R.string.uia_teams_wish_shared_note else R.string.uia_teams_grant_shared_text))
        } else if (result != null) {
            Text(stringResource(
                R.string.uia_teams_grant_shared_result, personText(result.recipient, own), stringResource(teamKindLabel(result.kind)),
            ))
        }
        SharedItemText(item)
    }
    Text(stringResource(R.string.uia_teams_grant_model, grant.provider, grant.model))
}

@Composable
private fun WorkLimits(tokens: ULong, seconds: UInt, until: String) {
    Text(stringResource(R.string.uia_teams_limits_line, tokens.toString(), seconds.toString()))
    Text(stringResource(R.string.uia_teams_expires_line, personalUiaTimestamp(until)))
}

/** The text of another assistant is shown as it is and never interpreted. */
@Composable
internal fun WishFacts(row: Wish, own: String) {
    val brief = row.brief
    Text(stringResource(teamWishStateLabel(row.state)))
    Text(stringResource(R.string.uia_teams_ask_parties, personText(row.issuer, own), personText(row.recipient, own)))
    Text(stringResource(R.string.uia_teams_team_id_line, row.team))
    Text(stringResource(R.string.uia_teams_ask_name, row.permission))
    Text(stringResource(R.string.uia_teams_ask_purpose, stringResource(teamKindLabel(row.kind))))
    Text(stringResource(R.string.uia_teams_wish_asked, personalUiaTimestamp(row.askedAt)))
    WorkLimits(row.maxTokens, row.wallSecs, row.expiresAt)
    if (brief != null) {
        Text(stringResource(R.string.uia_teams_wish_text), style = MaterialTheme.typography.titleSmall)
        Text(brief)
    }
}

@Composable
internal fun WishRow(index: UInt, row: Wish, writable: Boolean, actions: TeamsActions) {
    HorizontalDivider()
    WishFacts(row, actions.own)
    if (row.answerable) FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Action(R.string.uia_teams_wish_accept, actions.change) { actions.step(Command.PreviewAccept(index)) }
        Action(R.string.uia_teams_wish_decline, actions.change) { actions.step(Command.PreviewDecline(index)) }
    } else if (writable && row.state == WishState.OPEN && row.issuer != actions.own) {
        Text(stringResource(R.string.uia_teams_wish_foreign, row.issuer))
    }
}
