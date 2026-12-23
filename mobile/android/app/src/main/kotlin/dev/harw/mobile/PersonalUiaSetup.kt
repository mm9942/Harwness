package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobileDeviceSetupState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetup
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupExpiry
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupExtendedHealth
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupHealth
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupHealthCheck
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupHealthReason
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupHealthRow
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupHealthState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupOperation
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupPlanState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupProposal
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupStep
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupStepAction
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupStepId
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupStepReason
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupStepState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupSteps
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupTopology

@Composable
internal fun personalUiaTimestamp(value: String): String {
    val formatter = DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.LONG)
        .withLocale(LocalConfiguration.current.locales[0]).withZone(ZoneId.systemDefault())
    return runCatching { formatter.format(Instant.parse(value)) }.getOrDefault(value)
}

internal fun MobilePersonalUiaSetupHealth.observations() = listOf(
    R.string.uia_setup_config to localConfigurationValid,
    R.string.uia_setup_auth to authFilePrivate,
    R.string.uia_setup_storage to localStorageReady,
    R.string.uia_setup_model to configuredModelAvailable,
    R.string.uia_setup_assistant to configuredUiaInstalled,
)

internal fun MobilePersonalUiaSetupProposal.effects(): List<Pair<Int, Boolean>> = when (val kind = operation) {
    null -> listOf(
        R.string.uia_setup_proposal_replaces to replacesSelection,
        R.string.uia_setup_proposal_context to personalContextOnNextStart,
    )
    is MobilePersonalUiaSetupOperation.SelectModel -> listOf(
        R.string.uia_setup_offer_replaces to replacesSelection,
        R.string.uia_setup_offer_remote to kind.remoteProcessor,
    )
    is MobilePersonalUiaSetupOperation.CheckProvider -> listOf(
        R.string.uia_setup_offer_remote to kind.remoteProcessor,
        R.string.uia_setup_offer_credential to kind.sendsCredential,
    )
    is MobilePersonalUiaSetupOperation.CheckGateway,
    is MobilePersonalUiaSetupOperation.RepairStep,
    is MobilePersonalUiaSetupOperation.Unsupported -> emptyList()
}

@Composable
private fun ProfileSelectionProposal(value: MobilePersonalUiaSetupProposal) {
    Text(stringResource(R.string.uia_setup_proposal_title), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.personal_uia_settings_revision, value.configRevision.toString()))
    value.effects().forEach { (label, enabled) ->
        Text(stringResource(if (enabled) R.string.uia_setup_yes else R.string.uia_setup_no, stringResource(label)))
    }
    Text(stringResource(R.string.uia_setup_proposal_operator), style = MaterialTheme.typography.bodySmall)
    // Keep the command template and the two display values separate.
    Text(stringResource(R.string.uia_setup_proposal_plan), fontFamily = FontFamily.Monospace)
    Text(stringResource(R.string.uia_setup_proposal_definition, value.definitionId), fontFamily = FontFamily.Monospace)
    Text(stringResource(R.string.uia_setup_proposal_reference, value.reviewKey), fontFamily = FontFamily.Monospace)
}

/** A model switch, a check or a repair for the operator of that computer.
 * Nothing here confirms or runs it. */
@Composable
private fun PreparedSetupProposal(
    value: MobilePersonalUiaSetupProposal,
    operation: MobilePersonalUiaSetupOperation,
) {
    val command = value.command
    val title = when (operation) {
        is MobilePersonalUiaSetupOperation.SelectModel -> stringResource(R.string.uia_setup_offer_model)
        is MobilePersonalUiaSetupOperation.CheckProvider -> stringResource(R.string.uia_setup_offer_provider)
        is MobilePersonalUiaSetupOperation.CheckGateway -> stringResource(R.string.uia_setup_offer_gateway)
        is MobilePersonalUiaSetupOperation.RepairStep ->
            stringResource(R.string.uia_setup_offer_repair, stringResource(stepTitle(operation.step)))
        is MobilePersonalUiaSetupOperation.Unsupported -> null
    }
    if (command == null || title == null) {
        Text(stringResource(R.string.uia_setup_offer_unsupported))
        return
    }
    val effect = when (operation) {
        is MobilePersonalUiaSetupOperation.SelectModel -> R.string.uia_setup_offer_model_effect
        is MobilePersonalUiaSetupOperation.CheckProvider,
        is MobilePersonalUiaSetupOperation.CheckGateway -> R.string.uia_setup_offer_check_effect
        is MobilePersonalUiaSetupOperation.RepairStep -> stepDetail(operation.step)
        is MobilePersonalUiaSetupOperation.Unsupported -> R.string.uia_setup_offer_unsupported
    }
    val target = when (operation) {
        is MobilePersonalUiaSetupOperation.SelectModel -> operation.provider to operation.model
        is MobilePersonalUiaSetupOperation.CheckProvider -> operation.provider to operation.model
        is MobilePersonalUiaSetupOperation.CheckGateway,
        is MobilePersonalUiaSetupOperation.RepairStep,
        is MobilePersonalUiaSetupOperation.Unsupported -> null
    }
    Text(title, style = MaterialTheme.typography.titleSmall)
    value.effects().forEach { (label, enabled) ->
        Text(stringResource(if (enabled) R.string.uia_setup_yes else R.string.uia_setup_no, stringResource(label)))
    }
    Text(stringResource(effect))
    value.expiresAt?.let { Text(stringResource(R.string.uia_setup_offer_until, personalUiaTimestamp(it))) }
    Text(stringResource(R.string.uia_setup_offer_operator), style = MaterialTheme.typography.bodySmall)
    // Keep the fixed command and the display values separate.
    SelectionContainer {
        Column {
            Text(command, fontFamily = FontFamily.Monospace)
            target?.let { (provider, model) ->
                Text(
                    stringResource(R.string.uia_setup_offer_provider_value, provider),
                    fontFamily = FontFamily.Monospace,
                )
                Text(stringResource(R.string.uia_setup_offer_model_value, model), fontFamily = FontFamily.Monospace)
            }
            Text(
                stringResource(R.string.uia_setup_proposal_reference, value.reviewKey),
                fontFamily = FontFamily.Monospace,
            )
        }
    }
}

private fun stepTitle(value: MobilePersonalUiaSetupStepId): Int = when (value) {
    MobilePersonalUiaSetupStepId.PROTECT_HOME -> R.string.uia_setup_step_title_protect_home
    MobilePersonalUiaSetupStepId.BOOTSTRAP -> R.string.uia_setup_step_title_bootstrap
    MobilePersonalUiaSetupStepId.SELECT_MODEL -> R.string.uia_setup_step_title_select_model
    MobilePersonalUiaSetupStepId.SELECT_UIA -> R.string.uia_setup_step_title_select_uia
    MobilePersonalUiaSetupStepId.CHECK_PROVIDER -> R.string.uia_setup_step_title_check_provider
    MobilePersonalUiaSetupStepId.CHECK_GATEWAY -> R.string.uia_setup_step_title_check_gateway
    MobilePersonalUiaSetupStepId.CHECK_DEVICE -> R.string.uia_setup_step_title_check_device
    MobilePersonalUiaSetupStepId.HANDOFF -> R.string.uia_setup_step_title_handoff
    MobilePersonalUiaSetupStepId.GATEWAY_SERVICE -> R.string.uia_setup_step_title_gateway_service
    MobilePersonalUiaSetupStepId.ONION_IDENTITY -> R.string.uia_setup_step_title_onion_identity
    MobilePersonalUiaSetupStepId.ENROLL_DEVICE -> R.string.uia_setup_step_title_enroll_device
    MobilePersonalUiaSetupStepId.DEVICE_MEMBERSHIP -> R.string.uia_setup_step_title_device_membership
    MobilePersonalUiaSetupStepId.PROVISION_ASSISTANT -> R.string.uia_setup_step_title_provision_assistant
    MobilePersonalUiaSetupStepId.MEMORY_SPACE -> R.string.uia_setup_step_title_memory_space
    MobilePersonalUiaSetupStepId.TRUST_PROJECT -> R.string.uia_setup_step_title_trust_project
    MobilePersonalUiaSetupStepId.TOOLS_MCP -> R.string.uia_setup_step_title_tools_mcp
    MobilePersonalUiaSetupStepId.WEB_ACCESS -> R.string.uia_setup_step_title_web_access
}

/** Why the step exists and what its reviewed plan changes. */
private fun stepDetail(value: MobilePersonalUiaSetupStepId): Int = when (value) {
    MobilePersonalUiaSetupStepId.PROTECT_HOME -> R.string.uia_setup_step_detail_protect_home
    MobilePersonalUiaSetupStepId.BOOTSTRAP -> R.string.uia_setup_step_detail_bootstrap
    MobilePersonalUiaSetupStepId.SELECT_MODEL -> R.string.uia_setup_step_detail_select_model
    MobilePersonalUiaSetupStepId.SELECT_UIA -> R.string.uia_setup_step_detail_select_uia
    MobilePersonalUiaSetupStepId.CHECK_PROVIDER -> R.string.uia_setup_step_detail_check_provider
    MobilePersonalUiaSetupStepId.CHECK_GATEWAY -> R.string.uia_setup_step_detail_check_gateway
    MobilePersonalUiaSetupStepId.CHECK_DEVICE -> R.string.uia_setup_step_detail_check_device
    MobilePersonalUiaSetupStepId.HANDOFF -> R.string.uia_setup_step_detail_handoff
    MobilePersonalUiaSetupStepId.GATEWAY_SERVICE -> R.string.uia_setup_step_detail_gateway_service
    MobilePersonalUiaSetupStepId.ONION_IDENTITY -> R.string.uia_setup_step_detail_onion_identity
    MobilePersonalUiaSetupStepId.ENROLL_DEVICE -> R.string.uia_setup_step_detail_enroll_device
    MobilePersonalUiaSetupStepId.DEVICE_MEMBERSHIP -> R.string.uia_setup_step_detail_device_membership
    MobilePersonalUiaSetupStepId.PROVISION_ASSISTANT -> R.string.uia_setup_step_detail_provision_assistant
    MobilePersonalUiaSetupStepId.MEMORY_SPACE -> R.string.uia_setup_step_detail_memory_space
    MobilePersonalUiaSetupStepId.TRUST_PROJECT -> R.string.uia_setup_step_detail_trust_project
    MobilePersonalUiaSetupStepId.TOOLS_MCP -> R.string.uia_setup_step_detail_tools_mcp
    MobilePersonalUiaSetupStepId.WEB_ACCESS -> R.string.uia_setup_step_detail_web_access
}

private fun stepStateText(value: MobilePersonalUiaSetupStepState): Int = when (value) {
    MobilePersonalUiaSetupStepState.DRAFT -> R.string.uia_setup_step_state_draft
    MobilePersonalUiaSetupStepState.PREFLIGHT -> R.string.uia_setup_step_state_preflight
    MobilePersonalUiaSetupStepState.AWAITING_INPUT -> R.string.uia_setup_step_state_awaiting_input
    MobilePersonalUiaSetupStepState.AWAITING_APPROVAL -> R.string.uia_setup_step_state_awaiting_approval
    MobilePersonalUiaSetupStepState.READY -> R.string.uia_setup_step_state_ready
    MobilePersonalUiaSetupStepState.RUNNING -> R.string.uia_setup_step_state_running
    MobilePersonalUiaSetupStepState.VERIFYING -> R.string.uia_setup_step_state_verifying
    MobilePersonalUiaSetupStepState.VERIFIED -> R.string.uia_setup_step_state_verified
    MobilePersonalUiaSetupStepState.BLOCKED -> R.string.uia_setup_step_state_blocked
    MobilePersonalUiaSetupStepState.FAILED -> R.string.uia_setup_step_state_failed
    MobilePersonalUiaSetupStepState.UNCERTAIN -> R.string.uia_setup_step_state_uncertain
    MobilePersonalUiaSetupStepState.SKIPPED -> R.string.uia_setup_step_state_skipped
    MobilePersonalUiaSetupStepState.UNSUPPORTED -> R.string.uia_setup_step_state_unsupported
}

private fun stepReasonText(value: MobilePersonalUiaSetupStepReason): Int = when (value) {
    MobilePersonalUiaSetupStepReason.DEPENDENCY_OPEN -> R.string.uia_setup_step_reason_dependency_open
    MobilePersonalUiaSetupStepReason.DEPENDENCY_SKIPPED -> R.string.uia_setup_step_reason_dependency_skipped
    MobilePersonalUiaSetupStepReason.DEPENDENCY_UNSUPPORTED -> R.string.uia_setup_step_reason_dependency_unsupported
    MobilePersonalUiaSetupStepReason.PLATFORM_UNSUPPORTED -> R.string.uia_setup_step_reason_platform_unsupported
    MobilePersonalUiaSetupStepReason.INPUT_REQUIRED -> R.string.uia_setup_step_reason_input_required
    MobilePersonalUiaSetupStepReason.LOCAL_CHECK_PENDING -> R.string.uia_setup_step_reason_local_check_pending
    MobilePersonalUiaSetupStepReason.LOCAL_CHECK_FAILED -> R.string.uia_setup_step_reason_local_check_failed
    MobilePersonalUiaSetupStepReason.ALREADY_SATISFIED -> R.string.uia_setup_step_reason_already_satisfied
    MobilePersonalUiaSetupStepReason.RECEIPT_ONLY -> R.string.uia_setup_step_reason_receipt_only
    MobilePersonalUiaSetupStepReason.DRIFT -> R.string.uia_setup_step_reason_drift
    MobilePersonalUiaSetupStepReason.PROBE_NEGATIVE -> R.string.uia_setup_step_reason_probe_negative
    MobilePersonalUiaSetupStepReason.EFFECT_OBSERVED -> R.string.uia_setup_step_reason_effect_observed
    MobilePersonalUiaSetupStepReason.OUTCOME_UNKNOWN -> R.string.uia_setup_step_reason_outcome_unknown
    MobilePersonalUiaSetupStepReason.RECEIPT_UNAVAILABLE -> R.string.uia_setup_step_reason_receipt_unavailable
}

private fun stepActionText(value: MobilePersonalUiaSetupStepAction): Int = when (value) {
    MobilePersonalUiaSetupStepAction.NOTHING -> R.string.uia_setup_step_action_nothing
    MobilePersonalUiaSetupStepAction.WAIT -> R.string.uia_setup_step_action_wait
    MobilePersonalUiaSetupStepAction.OPERATOR -> R.string.uia_setup_step_action_operator
    MobilePersonalUiaSetupStepAction.RECONCILE -> R.string.uia_setup_step_action_reconcile
    MobilePersonalUiaSetupStepAction.REPAIR -> R.string.uia_setup_step_action_repair
}

private fun planStateText(value: MobilePersonalUiaSetupPlanState): Int = when (value) {
    MobilePersonalUiaSetupPlanState.NOT_STARTED -> R.string.uia_setup_steps_plan_not_started
    MobilePersonalUiaSetupPlanState.ACTIVE -> R.string.uia_setup_steps_plan_active
    MobilePersonalUiaSetupPlanState.COMPLETE -> R.string.uia_setup_steps_plan_complete
    MobilePersonalUiaSetupPlanState.CANCELLED -> R.string.uia_setup_steps_plan_cancelled
    MobilePersonalUiaSetupPlanState.STALE -> R.string.uia_setup_steps_plan_stale
    MobilePersonalUiaSetupPlanState.UNKNOWN -> R.string.uia_setup_steps_plan_unknown
}

private fun topologyText(value: MobilePersonalUiaSetupTopology): Int = when (value) {
    MobilePersonalUiaSetupTopology.THIS_COMPUTER -> R.string.uia_setup_steps_topology_computer
    MobilePersonalUiaSetupTopology.THIS_COMPUTER_WITH_GATEWAY -> R.string.uia_setup_steps_topology_gateway
    MobilePersonalUiaSetupTopology.PERSONAL_ASSISTANT -> R.string.uia_setup_steps_topology_assistant
    MobilePersonalUiaSetupTopology.PERSONAL_ASSISTANT_WITH_DEVICES -> R.string.uia_setup_steps_topology_devices
}

/** Only a verified and unchanged step is ready. An open effect stays unknown, also for an optional step. */
internal fun setupStepBadge(step: MobilePersonalUiaSetupStep): MobileDeviceSetupState {
    val drift = step.reason == MobilePersonalUiaSetupStepReason.DRIFT
    val open = if (step.required) MobileDeviceSetupState.ACTION_NEEDED else MobileDeviceSetupState.OPTIONAL
    return when (step.state) {
        MobilePersonalUiaSetupStepState.RUNNING, MobilePersonalUiaSetupStepState.VERIFYING,
        MobilePersonalUiaSetupStepState.UNCERTAIN -> MobileDeviceSetupState.UNKNOWN
        MobilePersonalUiaSetupStepState.FAILED -> MobileDeviceSetupState.ACTION_NEEDED
        MobilePersonalUiaSetupStepState.VERIFIED ->
            if (drift) MobileDeviceSetupState.ACTION_NEEDED else MobileDeviceSetupState.READY
        MobilePersonalUiaSetupStepState.SKIPPED, MobilePersonalUiaSetupStepState.UNSUPPORTED ->
            if (drift) MobileDeviceSetupState.ACTION_NEEDED else MobileDeviceSetupState.OPTIONAL
        MobilePersonalUiaSetupStepState.DRAFT, MobilePersonalUiaSetupStepState.PREFLIGHT -> when {
            drift -> MobileDeviceSetupState.ACTION_NEEDED
            step.required -> MobileDeviceSetupState.UNKNOWN
            else -> MobileDeviceSetupState.OPTIONAL
        }
        MobilePersonalUiaSetupStepState.AWAITING_INPUT, MobilePersonalUiaSetupStepState.AWAITING_APPROVAL,
        MobilePersonalUiaSetupStepState.READY, MobilePersonalUiaSetupStepState.BLOCKED ->
            if (drift) MobileDeviceSetupState.ACTION_NEEDED else open
    }
}

/** A changed step is open again, never ready or verified. */
internal fun setupStepStateText(step: MobilePersonalUiaSetupStep): Int =
    if (step.reason == MobilePersonalUiaSetupStepReason.DRIFT && (
            step.state == MobilePersonalUiaSetupStepState.READY ||
                step.state == MobilePersonalUiaSetupStepState.VERIFIED
            )
    ) R.string.uia_setup_step_state_reopened else stepStateText(step.state)

/** The connection page of this phone belongs to these steps. */
private fun MobilePersonalUiaSetupStepId.concernsConnection() =
    this == MobilePersonalUiaSetupStepId.ENROLL_DEVICE || this == MobilePersonalUiaSetupStepId.DEVICE_MEMBERSHIP ||
        this == MobilePersonalUiaSetupStepId.CHECK_DEVICE

@Composable
private fun SetupStepCard(
    step: MobilePersonalUiaSetupStep,
    onRecheck: ((MobilePersonalUiaSetupStepId) -> Unit)?,
    onOpen: ((SettingsRoute) -> Unit)?,
) {
    val need = stringResource(
        if (step.required) R.string.uia_setup_step_required else R.string.uia_setup_step_optional,
    )
    val detail = buildList {
        add(need + " · " + stringResource(setupStepStateText(step)))
        step.reason?.let { add(stringResource(stepReasonText(it))) }
        add(stringResource(stepDetail(step.id)))
        add(stringResource(stepActionText(step.action)))
        step.observedAt?.let { add(stringResource(R.string.uia_setup_step_receipt, personalUiaTimestamp(it))) }
        if (!step.recheckable) add(stringResource(R.string.uia_setup_step_local_only))
    }.joinToString("\n")
    SetupCard(stringResource(stepTitle(step.id)), setupStepBadge(step), detail) {
        // Text for the operator of that computer. Nothing here runs it.
        step.command?.let { command ->
            SelectionContainer {
                Text(command, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
            }
        }
        if (onOpen != null && step.id.concernsConnection() &&
            step.action != MobilePersonalUiaSetupStepAction.NOTHING
        ) {
            OutlinedButton(onClick = { onOpen(SettingsRoute.Connection) }, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.system_setup_open, stringResource(R.string.settings_hub_connection)))
            }
        }
        if (onRecheck != null && step.recheckable) {
            OutlinedButton(onClick = { onRecheck(step.id) }, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.system_setup_retry))
            }
        }
    }
}

/** The setup plan of the assistant's computer. Every change stays with the operator there. */
@Composable
internal fun SetupStepCards(
    steps: MobilePersonalUiaSetupSteps,
    onRecheck: ((MobilePersonalUiaSetupStepId) -> Unit)? = null,
    onOpen: ((SettingsRoute) -> Unit)? = null,
) {
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text(
            stringResource(R.string.uia_setup_steps_title),
            Modifier.semantics { heading() },
            style = MaterialTheme.typography.titleMedium,
        )
        val state = stringResource(planStateText(steps.state))
        val topology = steps.topology?.let { stringResource(topologyText(it)) }
        Text(if (topology == null) state else "$topology · $state")
        // Like the command of a step, only text for the operator.
        steps.command?.let { command ->
            SelectionContainer {
                Text(command, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
            }
        }
        val done = steps.requiredDone
        val total = steps.requiredTotal
        // Nothing planned or known is not the same as zero.
        if (done != null && total != null) {
            Text(stringResource(R.string.uia_setup_steps_counts, done.toInt(), total.toInt()))
        }
        Text(
            stringResource(R.string.uia_setup_steps_observed, personalUiaTimestamp(steps.observedAt)),
            style = MaterialTheme.typography.bodySmall,
        )
        if (steps.steps.isNotEmpty()) {
            Text(stringResource(R.string.uia_setup_steps_boundary), style = MaterialTheme.typography.bodySmall)
        }
        steps.steps.forEach { SetupStepCard(it, onRecheck, onOpen) }
    }
}

/** How the operator lets the model see the check results. Whether that was done is not known here. */
@Composable
internal fun SetupApprovalNote(command: String) {
    Text(stringResource(R.string.uia_setup_ask_approval), style = MaterialTheme.typography.bodySmall)
    SelectionContainer {
        Text(command, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
    }
}

internal fun MobilePersonalUiaSetupExtendedHealth.findings() = rows.filter {
    it.state == MobilePersonalUiaSetupHealthState.WARN || it.state == MobilePersonalUiaSetupHealthState.FAIL
}

private fun healthCheckText(value: MobilePersonalUiaSetupHealthCheck): Int = when (value) {
    MobilePersonalUiaSetupHealthCheck.GATEWAY_SERVICE -> R.string.uia_setup_health_check_gateway_service
    MobilePersonalUiaSetupHealthCheck.LOCAL_LISTENER -> R.string.uia_setup_health_check_local_listener
    MobilePersonalUiaSetupHealthCheck.UPDATE -> R.string.uia_setup_health_check_update
    MobilePersonalUiaSetupHealthCheck.ACCESS_EXPIRY -> R.string.uia_setup_health_check_access_expiry
    MobilePersonalUiaSetupHealthCheck.ONION_IDENTITY -> R.string.uia_setup_health_check_onion_identity
    MobilePersonalUiaSetupHealthCheck.CONFIGURATION -> R.string.uia_setup_health_check_configuration
    MobilePersonalUiaSetupHealthCheck.SETUP_STEPS -> R.string.uia_setup_health_check_setup_steps
}

private fun healthStateText(value: MobilePersonalUiaSetupHealthState): Int = when (value) {
    MobilePersonalUiaSetupHealthState.PASS -> R.string.uia_setup_health_state_pass
    MobilePersonalUiaSetupHealthState.WARN -> R.string.uia_setup_health_state_warn
    MobilePersonalUiaSetupHealthState.FAIL -> R.string.uia_setup_health_state_fail
    MobilePersonalUiaSetupHealthState.UNKNOWN -> R.string.uia_setup_health_state_unknown
    MobilePersonalUiaSetupHealthState.ABSENT -> R.string.uia_setup_health_state_absent
}

private fun healthReasonText(value: MobilePersonalUiaSetupHealthReason): Int = when (value) {
    MobilePersonalUiaSetupHealthReason.RUNNING -> R.string.uia_setup_health_reason_running
    MobilePersonalUiaSetupHealthReason.STOPPED -> R.string.uia_setup_health_reason_stopped
    MobilePersonalUiaSetupHealthReason.NOT_INSTALLED -> R.string.uia_setup_health_reason_not_installed
    MobilePersonalUiaSetupHealthReason.FOREIGN_SERVICE -> R.string.uia_setup_health_reason_foreign_service
    MobilePersonalUiaSetupHealthReason.LISTENING -> R.string.uia_setup_health_reason_listening
    MobilePersonalUiaSetupHealthReason.NOT_LISTENING -> R.string.uia_setup_health_reason_not_listening
    MobilePersonalUiaSetupHealthReason.NOT_CONFIGURED -> R.string.uia_setup_health_reason_not_configured
    MobilePersonalUiaSetupHealthReason.UP_TO_DATE -> R.string.uia_setup_health_reason_up_to_date
    MobilePersonalUiaSetupHealthReason.UPDATE_AVAILABLE -> R.string.uia_setup_health_reason_update_available
    MobilePersonalUiaSetupHealthReason.UPDATE_DISMISSED -> R.string.uia_setup_health_reason_update_dismissed
    MobilePersonalUiaSetupHealthReason.NOT_CHECKED -> R.string.uia_setup_health_reason_not_checked
    MobilePersonalUiaSetupHealthReason.STALE -> R.string.uia_setup_health_reason_stale
    MobilePersonalUiaSetupHealthReason.OTHER_CHANNEL -> R.string.uia_setup_health_reason_other_channel
    MobilePersonalUiaSetupHealthReason.CHECK_FAILED -> R.string.uia_setup_health_reason_check_failed
    MobilePersonalUiaSetupHealthReason.NO_EXPIRY -> R.string.uia_setup_health_reason_no_expiry
    MobilePersonalUiaSetupHealthReason.NOT_SOON -> R.string.uia_setup_health_reason_not_soon
    MobilePersonalUiaSetupHealthReason.EXPIRES_SOON -> R.string.uia_setup_health_reason_expires_soon
    MobilePersonalUiaSetupHealthReason.READY -> R.string.uia_setup_health_reason_ready
    MobilePersonalUiaSetupHealthReason.MANAGED -> R.string.uia_setup_health_reason_managed
    MobilePersonalUiaSetupHealthReason.INCOMPLETE -> R.string.uia_setup_health_reason_incomplete
    MobilePersonalUiaSetupHealthReason.UNCHANGED -> R.string.uia_setup_health_reason_unchanged
    MobilePersonalUiaSetupHealthReason.DRIFTED -> R.string.uia_setup_health_reason_drifted
    MobilePersonalUiaSetupHealthReason.NO_PLAN -> R.string.uia_setup_health_reason_no_plan
    MobilePersonalUiaSetupHealthReason.SETTLED -> R.string.uia_setup_health_reason_settled
    MobilePersonalUiaSetupHealthReason.STEP_RUNNING -> R.string.uia_setup_health_reason_step_running
    MobilePersonalUiaSetupHealthReason.STEP_FAILED -> R.string.uia_setup_health_reason_step_failed
    MobilePersonalUiaSetupHealthReason.STEP_UNCERTAIN -> R.string.uia_setup_health_reason_step_uncertain
    MobilePersonalUiaSetupHealthReason.UNREADABLE -> R.string.uia_setup_health_reason_unreadable
}

private fun healthExpiryText(value: MobilePersonalUiaSetupExpiry): Int = when (value) {
    MobilePersonalUiaSetupExpiry.DAYS30 -> R.string.uia_setup_health_expiry_days30
    MobilePersonalUiaSetupExpiry.DAYS7 -> R.string.uia_setup_health_expiry_days7
    MobilePersonalUiaSetupExpiry.DAY1 -> R.string.uia_setup_health_expiry_day1
}

@Composable
private fun healthLine(row: MobilePersonalUiaSetupHealthRow): String = stringResource(
    R.string.uia_setup_health_row,
    stringResource(healthCheckText(row.check)),
    stringResource(healthStateText(row.state)),
)

/** Only the warnings and failures. Nothing here never means that all is well. */
@Composable
private fun SetupHealthFindings(value: MobilePersonalUiaSetupExtendedHealth) {
    val findings = value.findings()
    if (findings.isEmpty()) return
    Text(stringResource(R.string.uia_setup_health_findings), color = MaterialTheme.colorScheme.error)
    findings.forEach { Text(healthLine(it), color = MaterialTheme.colorScheme.error) }
}

/** Every further check of one observation. A command is only text for the
 * operator of that computer. */
@Composable
private fun SetupExtendedHealth(value: MobilePersonalUiaSetupExtendedHealth?) {
    if (value == null) {
        Text(stringResource(R.string.uia_setup_health_none))
        return
    }
    Text(
        stringResource(R.string.uia_setup_health_title),
        Modifier.semantics { heading() },
        style = MaterialTheme.typography.titleSmall,
    )
    val findings = value.findings()
    value.rows.forEach { row ->
        Text(
            healthLine(row),
            color = if (row in findings) MaterialTheme.colorScheme.error else Color.Unspecified,
        )
        Text(stringResource(healthReasonText(row.reason)), style = MaterialTheme.typography.bodySmall)
        val expiry = value.expiresWithin
        if (row.check == MobilePersonalUiaSetupHealthCheck.ACCESS_EXPIRY && expiry != null) {
            Text(stringResource(healthExpiryText(expiry)), style = MaterialTheme.typography.bodySmall)
        }
        val latest = value.latestVersion
        if (row.check == MobilePersonalUiaSetupHealthCheck.UPDATE && latest != null) {
            Text(
                stringResource(R.string.uia_setup_health_latest, latest),
                style = MaterialTheme.typography.bodySmall,
            )
        }
        row.command?.let { command ->
            SelectionContainer {
                Text(command, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

/** Foreground single-use view. The enclosing dialog releases the whole
 * projection on pause or selection change. No continuous health assumption.
 * [onRecheck] starts one new read of the whole setup. With [source], the setup
 * page of this phone can show the same steps until the grant ends. [onAsk]
 * prepares a setup question in the open composer and returns false if it could not. */
@Composable
internal fun PersonalUiaSetup(
    value: MobilePersonalUiaSetup,
    requestedAt: Long,
    onRecheck: ((MobilePersonalUiaSetupStepId) -> Unit)? = null,
    onOpen: ((SettingsRoute) -> Unit)? = null,
    source: PersonalUiaSource? = null,
    onAsk: (() -> Boolean)? = null,
) {
    val expires = value.expiresAt ?: return
    val checked = value.checkedAt ?: return
    var expired by remember(value) { mutableStateOf(false) }
    fun remaining() = remainingPersonalUiaGrant(requestedAt, value.validForMillis, SystemClock.elapsedRealtime())
    LaunchedEffect(value, requestedAt) {
        delay(remaining())
        expired = true
    }
    val shared = LocalSharedSetupSteps.current
    LaunchedEffect(shared, value, requestedAt, source) {
        if (shared == null || source == null) return@LaunchedEffect
        val steps = value.steps
        if (steps == null) shared.clear() else shared.offer(source, steps, requestedAt, value.validForMillis)
    }
    if (expired || remaining() <= 0L) {
        Text(stringResource(R.string.uia_grant_expired))
        return
    }
    Text(stringResource(R.string.uia_setup_checked, personalUiaTimestamp(checked)))
    Text(stringResource(R.string.uia_permission_revision, value.grantRevision.toString()))
    Text(
        if (personalUiaGrantPermanent(expires)) stringResource(R.string.uia_grant_permanent)
        else stringResource(R.string.uia_grant_until, personalUiaTimestamp(expires)),
    )
    val handedOff = value.handedOffAt
    if (handedOff == null) {
        Text(stringResource(R.string.uia_setup_empty))
        return
    }
    Text(stringResource(R.string.uia_setup_handoff, personalUiaTimestamp(handedOff)))
    // Findings stay visible above the long list of steps.
    value.health?.extended?.let { SetupHealthFindings(it) }
    value.proposal?.let { proposal ->
        val operation = proposal.operation
        if (operation == null) ProfileSelectionProposal(proposal) else PreparedSetupProposal(proposal, operation)
    }
    // An older host or a device without this share adds nothing.
    value.steps?.let { SetupStepCards(it, onRecheck, onOpen) }
    value.steps?.questionApproval?.let { approval ->
        if (onAsk != null) {
            var blocked by remember(value) { mutableStateOf(false) }
            OutlinedButton(onClick = { blocked = !onAsk() }, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.uia_setup_ask))
            }
            if (blocked) {
                Text(
                    stringResource(R.string.uia_setup_ask_blocked),
                    style = MaterialTheme.typography.bodySmall,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                )
            }
        }
        SetupApprovalNote(approval)
    }
    val health = value.health
    if (health == null) {
        Text(stringResource(R.string.uia_setup_no_health))
        return
    }
    Text(stringResource(R.string.uia_setup_snapshot, personalUiaTimestamp(health.observedAt)),
        style = MaterialTheme.typography.titleSmall)
    health.observations().forEach { (label, available) ->
        Text(stringResource(if (available) R.string.uia_setup_yes else R.string.uia_setup_no, stringResource(label)))
    }
    SetupExtendedHealth(health.extended)
    Text(stringResource(R.string.uia_setup_boundary), style = MaterialTheme.typography.bodySmall)
}
