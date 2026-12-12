package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileTurnContext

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
        }
        context?.round?.let { round ->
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
        }
        context?.compaction?.let { compaction ->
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
