package dev.harw.mobile

import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileLearningScope
import uniffi.harw_mobile_ffi.MobileLearningValue
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

internal fun scopeLabel(scope: MobileLearningScope) = when (scope) {
    MobileLearningScope.INSTANCE -> R.string.owner_scope_all
    MobileLearningScope.CONVERSE -> R.string.owner_scope_converse
    MobileLearningScope.EXPLAIN -> R.string.owner_scope_explain
    MobileLearningScope.EXPLORE_IDEA -> R.string.owner_scope_explore
    MobileLearningScope.DRAFT -> R.string.owner_scope_draft
    MobileLearningScope.PLAN -> R.string.owner_scope_plan
}

internal fun learningLabel(value: MobileLearningValue) = when (value) {
    MobileLearningValue.CONCISE -> R.string.owner_value_concise
    MobileLearningValue.DETAILED -> R.string.owner_value_detailed
    MobileLearningValue.CONVERSATIONAL -> R.string.owner_value_conversational
    MobileLearningValue.FORMAL -> R.string.owner_value_formal
    MobileLearningValue.MUSIC -> R.string.owner_value_music
    MobileLearningValue.SCIENCE -> R.string.owner_value_science
    MobileLearningValue.LITERATURE -> R.string.owner_value_literature
    MobileLearningValue.ART -> R.string.owner_value_art
}

@Composable
internal fun LearningProposals(result: Outcome.Proposals, actions: OwnerActions) {
    val revision = stringResource(R.string.owner_persona, result.personaRevision.toString())
    Text(revision)
    if (result.rows.isEmpty()) Text(stringResource(R.string.owner_learning_empty))
    result.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        val field = stringResource(if (row.style) R.string.owner_style else R.string.owner_interests)
        val type = stringResource(if (row.correction) R.string.owner_correction else R.string.owner_proposed)
        val scope = stringResource(scopeLabel(row.scope))
        val prior = row.prior?.let { stringResource(learningLabel(it)) } ?: stringResource(R.string.owner_unset)
        val value = stringResource(learningLabel(row.value))
        val summary = "$type · $field\n$scope\n$prior → $value"
        Text(summary)
        listOf(true, false).forEach { accept ->
            val decision = stringResource(if (accept) R.string.owner_approve else R.string.owner_reject)
            OutlinedButton(enabled = actions.canChange, onClick = {
                actions.review(Command.Decide(index.toUInt(), accept), "$decision\n$revision\n$summary")
            }) { Text(decision) }
        }
    }
}

@Composable
internal fun LearningDecision(result: Outcome.Learned) {
    val message = when {
        !result.accepted -> R.string.owner_rejected
        result.changed -> R.string.owner_accepted
        else -> R.string.owner_unchanged
    }
    Text(stringResource(message))
    Text(stringResource(R.string.owner_persona, result.personaRevision.toString()))
}
