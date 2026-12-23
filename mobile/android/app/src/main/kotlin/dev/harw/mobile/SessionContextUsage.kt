package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileTurnContext
import uniffi.harw_mobile_ffi.MobileRequestInspector
import uniffi.harw_mobile_ffi.MobileRequestMode
import uniffi.harw_mobile_ffi.MobileRequestRole

internal fun currentTurnContext(state: WorkspaceState, sessionId: String): MobileTurnContext? {
    val generation = state.generation ?: return null
    if (!state.online) return null
    val window = state.windows[sessionId] ?: return null
    if (window.generation != generation || window.answerReloadPending) return null
    val snapshot = window.snapshot ?: return null
    if (!snapshot.online || snapshot.sessionId != sessionId) return null
    return snapshot.turnContext?.takeIf { snapshot.runningTurnId == null || snapshot.runningTurnId == it.turnId }
}

internal fun contextCounter(value: ULong?, unknown: String): String = value?.toString() ?: unknown

@Composable
internal fun SessionContextUsage(context: MobileTurnContext?) {
    val unknown = stringResource(R.string.chat_context_unknown)
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(stringResource(R.string.chat_context_title), style = MaterialTheme.typography.titleSmall)
        if (context == null) {
            ContextLine(stringResource(R.string.chat_context_unavailable))
        } else {
            ContextSummary(context, unknown)
        }
    }
}

@Composable
private fun ContextSummary(context: MobileTurnContext, unknown: String) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        val percent = contextFillPercent(context)
        Text(
            percent?.let { stringResource(R.string.chat_budget_percent, it.toString()) }
                ?: stringResource(R.string.chat_budget_fill_unknown),
            style = MaterialTheme.typography.bodyMedium,
        )
        context.compaction?.let { compaction ->
            ContextLine(stringResource(
                R.string.chat_budget_last_compaction,
                contextCounter(compaction.tokensBefore, unknown),
                contextCounter(compaction.tokensAfter, unknown),
            ))
        }
        var details by remember { mutableStateOf(false) }
        TextButton(onClick = { details = !details }) {
            Text(stringResource(if (details) R.string.chat_budget_hide_details else R.string.chat_budget_details))
        }
        if (details) ContextDetails(context, unknown)
    }
}

/** Exact figures and the request breakdown, for people who want them. */
@Composable
private fun ContextDetails(context: MobileTurnContext, unknown: String) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        context.round?.let { round ->
            ContextLine(stringResource(
                R.string.chat_context_window,
                contextCounter(round.usedTokens, unknown),
                contextCounter(round.windowTokens, unknown),
                contextCounter(round.estimatedNextTokens, unknown),
                contextCounter(round.thresholdTokens, unknown),
                contextCounter(round.reserveTokens, unknown),
            ))
            val diagnostics = round.diagnostics
            if (diagnostics == null) {
                ContextLine(stringResource(R.string.chat_context_estimates_unavailable, round.historyItemsDropped.toString()))
            } else {
                ContextLine(stringResource(
                    R.string.chat_context_estimate,
                    diagnostics.estimatedPromptTokens.toString(),
                    diagnostics.estimatedPayloadBytes.toString(),
                ))
                ContextLine(stringResource(
                    R.string.chat_context_parts,
                    diagnostics.systemBytes.toString(),
                    diagnostics.instructionBytes.toString(),
                    diagnostics.dataBytes.toString(),
                    diagnostics.historyBytes.toString(),
                    diagnostics.mediaBytes.toString(),
                    diagnostics.toolSchemaBytes.toString(),
                    diagnostics.legacyContextBytes.toString(),
                ))
                ContextLine(stringResource(
                    R.string.chat_context_counts,
                    diagnostics.offeredTools.toString(),
                    diagnostics.includedFragments.toString(),
                    diagnostics.omittedFragments.toString(),
                    round.historyItemsDropped.toString(),
                ))
            }
            ContextLine(stringResource(
                R.string.chat_context_observed,
                contextCounter(diagnostics?.observedInputTokens, unknown),
                contextCounter(diagnostics?.cacheReadTokens, unknown),
                contextCounter(diagnostics?.cacheWriteTokens, unknown),
                contextCounter(diagnostics?.observedOutputTokens, unknown),
                contextCounter(diagnostics?.reasoningTokens, unknown),
            ))
            if (diagnostics?.cacheSeparate == true) {
                ContextLine(stringResource(R.string.chat_context_cache_separate))
            }
            if (diagnostics != null) {
                ContextLine(stringResource(R.string.usage_residual, diagnostics.residualTokens ?: unknown))
                diagnostics.inspector?.let { RequestInspectorView(it) }
                    ?: ContextLine(stringResource(R.string.usage_inspector_unavailable))
            }
        }
        context.compaction?.let { compaction ->
            ContextLine(stringResource(
                R.string.chat_context_compaction,
                compaction.itemsBefore.toString(),
                compaction.itemsAfter.toString(),
                contextCounter(compaction.tokensBefore, unknown),
                contextCounter(compaction.tokensAfter, unknown),
                compaction.elidedResults.toString(),
            ))
            if (compaction.summarized) ContextLine(stringResource(R.string.chat_context_compaction_summary))
        }
    }
}

@Composable
private fun ContextLine(text: String) {
    Text(text, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
}

internal fun MobileRequestMode.contextMode() = when (this) {
    MobileRequestMode.CHAT -> R.string.usage_mode_chat
    MobileRequestMode.PLAN -> R.string.usage_mode_plan
    MobileRequestMode.EXPLORE -> R.string.usage_mode_explore
    MobileRequestMode.WORK -> R.string.usage_mode_work
    MobileRequestMode.SHELL -> R.string.usage_mode_shell
}

internal fun MobileRequestRole.contextRole() = when (this) {
    MobileRequestRole.USER -> R.string.usage_role_user
    MobileRequestRole.ASSISTANT -> R.string.usage_role_assistant
    MobileRequestRole.SYSTEM -> R.string.usage_role_system
    MobileRequestRole.TOOL -> R.string.usage_role_tool
    MobileRequestRole.AGENT -> R.string.usage_role_agent
}

@Composable
private fun RequestInspectorView(inspector: MobileRequestInspector) {
    val unknown = stringResource(R.string.chat_context_unknown)
    ContextLine(stringResource(R.string.usage_round, inspector.round.toString(),
        stringResource(inspector.mode.contextMode()), stringResource(inspector.role.contextRole())))
    ContextLine(stringResource(
        R.string.usage_estimated_tokens, inspector.systemTokens.toString(),
        inspector.instructionTokens.toString(), inspector.dataTokens.toString(),
        inspector.historyTokens.toString(), inspector.mediaTokens.toString(), inspector.toolSchemaTokens.toString(),
    ))
    val ceiling = inspector.ceiling
    if (ceiling != null) {
        ContextLine(stringResource(R.string.usage_ceiling, ceiling.spent.toString(),
            ceiling.limit.toString(), ceiling.granted.toString()))
    } else {
        ContextLine(stringResource(R.string.usage_ceiling_unknown))
    }
    ContextLine(stringResource(
        R.string.usage_omitted, inspector.overBudget.toString(), inspector.belowCeiling.toString(),
        inspector.excludedByProgram.toString(), inspector.superseded.toString(), inspector.other.toString(),
    ))
    ContextLine(stringResource(if (inspector.preflightCompaction) R.string.usage_preflight_yes
        else R.string.usage_preflight_no))
    ContextLine(stringResource(R.string.usage_skill_count, inspector.skillCount.toString()))
    var details by remember(inspector) { mutableStateOf(false) }
    TextButton(onClick = { details = !details }) {
        Text(stringResource(if (details) R.string.usage_hide else R.string.usage_show))
    }
    if (details) {
        ContextLine(stringResource(R.string.usage_identifiers, inspector.modelId ?: unknown, inspector.revision ?: unknown))
        ContextLine(stringResource(R.string.usage_tools, inspector.toolIds.size.toString()))
        inspector.toolIds.forEach { ContextLine(it) }
        ContextLine(stringResource(R.string.usage_skills, inspector.skillIds.size.toString()))
        inspector.skillIds.forEach { ContextLine(it) }
    }
}
