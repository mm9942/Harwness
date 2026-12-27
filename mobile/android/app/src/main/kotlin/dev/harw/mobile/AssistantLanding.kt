package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute

// Mirrors PHONE_UIA_ID in mobile/rust/src/home.rs. This UIA is active without any choice by the user.
private const val BuiltInPhoneUia = "harwness.agent.phone-uia@1"

private const val PREF_ASSISTANT_START = "assistant_start"

/** Plain is a tap on the app icon. Links and notifications name their own destination. */
internal enum class AssistantStartIntent { Plain, Explicit }

/** A display preference, not an authorization. The page itself verifies the assistant. */
internal enum class AssistantStartPreference(val stored: String) { Server("server"), Phone("phone"), Home("home") }

internal enum class AssistantLandingSource { Loading, Failed, Unpaired, Paired, Revoked }

/** Preset is the built-in UIA of the phone, which nobody has chosen. */
internal enum class AssistantSelection { NotSet, Preset, Chosen, Unavailable }

internal enum class AssistantLandingTarget { Wait, Home, ServerChat, PhoneChat, Choose }

/** How the open assistant page was started. */
internal enum class AssistantStartVisit { None, Server, Phone, Choose }

internal fun WorkspaceState.assistantLandingSource(): AssistantLandingSource = when {
    setupPending -> AssistantLandingSource.Loading
    phase == ConnectionPhase.REVOKED -> AssistantLandingSource.Revoked
    !canSetUp || forgetting || (profile == null && setupError != null) -> AssistantLandingSource.Failed
    profile == null -> AssistantLandingSource.Unpaired
    else -> AssistantLandingSource.Paired
}

/** A null [preference] was never set. Then the phone starts only while no server is known. */
internal fun assistantStartSide(
    preference: AssistantStartPreference?,
    source: AssistantLandingSource,
): AssistantStartPreference = preference
    ?: if (source == AssistantLandingSource.Paired || source == AssistantLandingSource.Revoked) {
        AssistantStartPreference.Server
    } else AssistantStartPreference.Phone

/** [selection] belongs to the side of [assistantStartSide]. Neither side ever leads to the other. */
internal fun landingTarget(
    startIntent: AssistantStartIntent,
    restoredWindow: Boolean,
    selection: AssistantSelection,
    source: AssistantLandingSource,
    preference: AssistantStartPreference?,
): AssistantLandingTarget {
    if (startIntent == AssistantStartIntent.Explicit || restoredWindow || preference == AssistantStartPreference.Home) {
        return AssistantLandingTarget.Home
    }
    if (source == AssistantLandingSource.Loading) return AssistantLandingTarget.Wait
    // The setup screen shows the error.
    if (source == AssistantLandingSource.Failed) return AssistantLandingTarget.Home
    if (assistantStartSide(preference, source) == AssistantStartPreference.Server) {
        return if (source == AssistantLandingSource.Paired && selection == AssistantSelection.Chosen) {
            AssistantLandingTarget.ServerChat
        } else AssistantLandingTarget.Choose
    }
    val wanted = preference == AssistantStartPreference.Phone
    return when (selection) {
        AssistantSelection.Chosen -> AssistantLandingTarget.PhoneChat
        AssistantSelection.Preset -> if (wanted) AssistantLandingTarget.PhoneChat else AssistantLandingTarget.Home
        AssistantSelection.NotSet -> if (wanted) AssistantLandingTarget.Choose else AssistantLandingTarget.Home
        AssistantSelection.Unavailable -> AssistantLandingTarget.Choose
    }
}

/** Reads the fixed choice of the settings for one side. An unreadable setting is not an unset one. */
internal suspend fun readAssistantSelection(
    context: Context,
    side: AssistantStartPreference,
    scope: String?,
): AssistantSelection = try {
    when (side) {
        AssistantStartPreference.Server -> {
            val chosen = scope != null &&
                withContext(Dispatchers.IO) { DeviceAssistantSettings(context).hasCloudChoice(scope) }
            if (chosen) AssistantSelection.Chosen else AssistantSelection.NotSet
        }
        AssistantStartPreference.Phone -> if (!BuildConfig.LOCAL_UIA) AssistantSelection.NotSet
            else when (val setting = readLocalUiaSetting(context)) {
                LocalUiaSetting.NotSet -> AssistantSelection.NotSet
                LocalUiaSetting.Missing -> AssistantSelection.Unavailable
                is LocalUiaSetting.Chosen ->
                    if (setting.choice.id == BuiltInPhoneUia) AssistantSelection.Preset else AssistantSelection.Chosen
            }
        AssistantStartPreference.Home -> AssistantSelection.NotSet
    }
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (_: Exception) {
    AssistantSelection.Unavailable
}

internal fun readAssistantStartPreference(context: Context): AssistantStartPreference? = try {
    val stored = context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).all[PREF_ASSISTANT_START] as? String
    AssistantStartPreference.entries.firstOrNull { it.stored == stored }
} catch (_: RuntimeException) {
    null
}

internal fun writeAssistantStartPreference(context: Context, value: AssistantStartPreference) {
    try {
        context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).edit()
            .putString(PREF_ASSISTANT_START, value.stored).apply()
    } catch (_: RuntimeException) {
    }
}

internal enum class AssistantLandingStatus(val text: Int) {
    Connecting(R.string.uia_landing_connecting),
    Offline(R.string.uia_landing_offline),
    NeedsOnion(R.string.personal_uia_requires_onion),
    Withdrawn(R.string.uia_landing_withdrawn),
    Choose(R.string.uia_landing_choose),
}

internal fun assistantLandingStatus(
    visit: AssistantStartVisit,
    state: WorkspaceState,
    autoConnect: Boolean,
): AssistantLandingStatus = when {
    state.phase == ConnectionPhase.REVOKED -> AssistantLandingStatus.Withdrawn
    visit == AssistantStartVisit.Choose -> AssistantLandingStatus.Choose
    state.online -> if (state.activeRoute == ConnectionRoute.ONION) AssistantLandingStatus.Connecting
        else AssistantLandingStatus.NeedsOnion
    state.setupPending || (!state.stopping &&
        (state.phase == ConnectionPhase.CONNECTING || state.phase == ConnectionPhase.RECONNECTING)) ->
        AssistantLandingStatus.Connecting
    // The automatic connection is about to start.
    autoConnect && state.phase == ConnectionPhase.DISCONNECTED && !state.stopping && state.profileReady &&
        state.setupError == null -> AssistantLandingStatus.Connecting
    else -> AssistantLandingStatus.Offline
}

/** The frame of the chat until its source is verified. It names no assistant and no mode. */
@Composable
internal fun AssistantLandingScreen(
    status: AssistantLandingStatus,
    onSessions: () -> Unit,
    onPrivateChats: (() -> Unit)?,
    onConnection: () -> Unit,
    onChooseServer: (() -> Unit)?,
    onChoosePhone: (() -> Unit)?,
    onStartHome: () -> Unit,
    onBack: () -> Unit,
    accessEnded: Long? = null,
) {
    Column(Modifier.fillMaxSize()) {
        HarwHeader(stringResource(R.string.personal_uia_title), onBack) {}
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                // A role that only ended was not withdrawn.
                if (status == AssistantLandingStatus.Withdrawn && accessEnded != null) {
                    stringResource(R.string.device_access_ended, accessTime(accessEnded))
                } else {
                    stringResource(status.text)
                },
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                style = MaterialTheme.typography.bodyMedium,
            )
            if (status == AssistantLandingStatus.Withdrawn || status == AssistantLandingStatus.Choose) {
                if (onChooseServer != null) {
                    Button(onClick = onChooseServer) { Text(stringResource(R.string.uia_landing_choose_server)) }
                }
                OutlinedButton(onClick = onConnection) { Text(stringResource(R.string.uia_landing_connection)) }
                if (onChoosePhone != null) {
                    OutlinedButton(onClick = onChoosePhone) { Text(stringResource(R.string.uia_landing_choose_phone)) }
                }
                OutlinedButton(onClick = onSessions) { Text(stringResource(R.string.uia_landing_sessions)) }
                TextButton(onClick = onStartHome) { Text(stringResource(R.string.uia_landing_start_home)) }
            } else {
                OutlinedButton(onClick = onSessions) { Text(stringResource(R.string.uia_landing_sessions)) }
                if (onPrivateChats != null) {
                    OutlinedButton(onClick = onPrivateChats) { Text(stringResource(R.string.uia_landing_private)) }
                }
                if (status != AssistantLandingStatus.Connecting) {
                    OutlinedButton(onClick = onConnection) { Text(stringResource(R.string.uia_landing_connection)) }
                }
            }
        }
    }
}
