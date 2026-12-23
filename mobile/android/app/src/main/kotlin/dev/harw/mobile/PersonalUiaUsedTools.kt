package dev.harw.mobile

import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileUsedTool
import uniffi.harw_mobile_ffi.MobileUsedToolKind
import uniffi.harw_mobile_ffi.MobileUsedToolOutcome

/** The sources of the tools of one reply. It never shows an argument or a result. */
@Composable
internal fun personalUiaUsedTools(used: List<MobileUsedTool>): String {
    val names = used.map { row ->
        val name = stringResource(
            when (row.tool) {
                MobileUsedToolKind.PEER -> R.string.uia_used_tools_peer
                MobileUsedToolKind.INVESTIGATION -> R.string.uia_used_tools_investigation
                MobileUsedToolKind.STATUS -> R.string.uia_used_tools_status
                MobileUsedToolKind.SESSIONS -> R.string.uia_used_tools_sessions
                MobileUsedToolKind.WEB -> R.string.uia_used_tools_web
                MobileUsedToolKind.WORK -> R.string.uia_used_tools_work
                MobileUsedToolKind.PROPOSALS -> R.string.uia_used_tools_proposals
            },
        )
        when (row.outcome) {
            MobileUsedToolOutcome.DONE -> name
            MobileUsedToolOutcome.REFUSED -> stringResource(R.string.uia_used_tools_refused, name)
            MobileUsedToolOutcome.UNKNOWN -> stringResource(R.string.uia_used_tools_unknown, name)
        }
    }
    return stringResource(R.string.uia_used_tools_line, names.joinToString(", "))
}
