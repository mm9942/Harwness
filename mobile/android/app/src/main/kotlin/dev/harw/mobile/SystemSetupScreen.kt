package dev.harw.mobile

import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.os.SystemClock
import android.provider.Settings
import android.widget.Toast
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.isTraversalGroup
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.text.DateFormat
import java.util.Date
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileDeviceSetup
import uniffi.harw_mobile_ffi.MobileDeviceSetupCard
import uniffi.harw_mobile_ffi.MobileDeviceSetupCheck
import uniffi.harw_mobile_ffi.MobileDeviceSetupReason
import uniffi.harw_mobile_ffi.MobileDeviceSetupState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupSteps
import uniffi.harw_mobile_ffi.ProviderStore
import uniffi.harw_mobile_ffi.ProviderValidation
import uniffi.harw_mobile_ffi.ValidationOutcome
import uniffi.harw_mobile_ffi.deviceSetupStatus

/** One read of the native checks. A failed read says nothing about the setup. */
internal sealed interface DeviceSetupReading {
    data object Loading : DeviceSetupReading
    data object Failed : DeviceSetupReading
    class Read(val setup: MobileDeviceSetup) : DeviceSetupReading
}

/** Key storage, the UIA of this device and its model were all checked and work. */
internal val DeviceSetupReading.requiredReady: Boolean
    get() = this is DeviceSetupReading.Read && MobileDeviceSetupCheck.entries.all { id ->
        setup.cards.any { it.id == id && it.state == MobileDeviceSetupState.READY }
    }

/** Local checks only. The text of a failure can name a path, so it is dropped. */
internal suspend fun readDeviceSetup(context: Context): DeviceSetupReading = withContext(Dispatchers.IO) {
    try {
        // The native check of an on-device model needs the current model folder.
        uniffi.harw_mobile_ffi.configureLocalModelsDir(
            context.filesDir.path, ModelStore(context.applicationContext).modelsDir().path,
        )
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: LinkageError) {
    } catch (_: Exception) {
        // The check below then uses the last known folder.
    }
    try {
        DeviceSetupReading.Read(deviceSetupStatus(context.filesDir.path, AndroidPlatformKeystore(context)))
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: LinkageError) {
        DeviceSetupReading.Failed
    } catch (_: Exception) {
        DeviceSetupReading.Failed
    }
}

/** Reads again whenever the app comes back to the front and for each new [revision]. */
@Composable
internal fun rememberDeviceSetup(revision: Int = 0): DeviceSetupReading {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val reading by produceState<DeviceSetupReading>(DeviceSetupReading.Loading, context, lifecycle, revision) {
        value = DeviceSetupReading.Loading
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) { value = readDeviceSetup(context) }
    }
    return reading
}

/** One setup question for the next opened personal chat. It only fills an empty field and is never sent by itself. */
internal class AssistantSetupQuestion {
    // Main thread and memory only. Never saved.
    private var question: Pair<Boolean, String>? = null

    fun offer(text: String, local: Boolean) {
        question = local to text
    }

    fun clear() {
        question = null
    }

    /** Once, and only for the side it was offered to. */
    fun take(local: Boolean): String? {
        val offered = question?.takeIf { it.first == local } ?: return null
        question = null
        return offered.second
    }
}

internal val LocalAssistantSetupQuestion = staticCompositionLocalOf<AssistantSetupQuestion?> { null }

/** The setup steps one assistant shared last. They never outlive their grant or their connection. */
internal class SharedSetupSteps {
    private class Offer(
        val source: PersonalUiaSource,
        val steps: MobilePersonalUiaSetupSteps,
        val requestedAt: Long,
        val validForMillis: ULong,
    )

    // Main thread and memory only. Never saved.
    private var latest by mutableStateOf<Offer?>(null)

    fun offer(source: PersonalUiaSource, steps: MobilePersonalUiaSetupSteps, requestedAt: Long, validForMillis: ULong) {
        latest = Offer(source, steps, requestedAt, validForMillis)
    }

    fun clear() {
        latest = null
    }

    fun visible(source: PersonalUiaSource?, now: Long): MobilePersonalUiaSetupSteps? =
        latest?.takeIf { it.source == source && remaining(now) > 0L }?.steps

    fun remaining(now: Long): Long =
        latest?.let { remainingPersonalUiaGrant(it.requestedAt, it.validForMillis, now) } ?: 0L
}

internal val LocalSharedSetupSteps = staticCompositionLocalOf<SharedSetupSteps?> { null }

/** What the page says about something that is not checked natively, and where it can be changed. */
internal data class SetupNotice(val state: MobileDeviceSetupState, val text: Int, val target: SettingsRoute)

/** The stored choice for one server profile. */
internal enum class CloudUiaChoiceRead { Stored, NotSet, Unreadable }

internal fun connectionSetupNotice(cloud: WorkspaceState): SetupNotice {
    val (state, text) = when {
        cloud.setupPending -> MobileDeviceSetupState.UNKNOWN to R.string.settings_hub_access_loading
        cloud.phase == ConnectionPhase.REVOKED ->
            MobileDeviceSetupState.ACTION_NEEDED to R.string.settings_hub_access_revoked
        cloud.profile == null && (cloud.setupError != null || !cloud.canSetUp) ->
            MobileDeviceSetupState.UNKNOWN to R.string.system_setup_unreadable
        cloud.profile == null -> MobileDeviceSetupState.OPTIONAL to R.string.settings_hub_access_no_profile
        cloud.online -> MobileDeviceSetupState.READY to R.string.settings_hub_phase_connected
        cloud.phase == ConnectionPhase.CONNECTING || cloud.phase == ConnectionPhase.RECONNECTING ->
            MobileDeviceSetupState.UNKNOWN to R.string.settings_hub_access_connecting
        cloud.phase == ConnectionPhase.FAILED ->
            MobileDeviceSetupState.ACTION_NEEDED to R.string.settings_hub_phase_failed
        else -> MobileDeviceSetupState.OPTIONAL to R.string.system_setup_connection_stored
    }
    return SetupNotice(state, text, SettingsRoute.Connection)
}

/** [verified] is an access confirmed on this very connection. A stored [choice] is none; null = not read yet. */
internal fun cloudUiaSetupNotice(
    cloud: WorkspaceState,
    verified: Boolean,
    choice: CloudUiaChoiceRead?,
): SetupNotice {
    fun connection(state: MobileDeviceSetupState, text: Int) = SetupNotice(state, text, SettingsRoute.Connection)
    fun assistant(state: MobileDeviceSetupState, text: Int) = SetupNotice(state, text, SettingsRoute.AssistantCloud)
    return when {
        cloud.setupPending -> connection(MobileDeviceSetupState.UNKNOWN, R.string.settings_hub_access_loading)
        cloud.profile == null && (cloud.setupError != null || !cloud.canSetUp) ->
            connection(MobileDeviceSetupState.UNKNOWN, R.string.system_setup_unreadable)
        cloud.profile == null -> connection(MobileDeviceSetupState.OPTIONAL, R.string.settings_hub_access_no_profile)
        !cloud.online -> connection(MobileDeviceSetupState.UNKNOWN, R.string.system_setup_cloud_offline)
        cloud.activeRoute != ConnectionRoute.ONION ->
            connection(MobileDeviceSetupState.OPTIONAL, R.string.personal_uia_requires_onion)
        verified -> assistant(MobileDeviceSetupState.READY, R.string.system_setup_cloud_verified)
        choice == null -> assistant(MobileDeviceSetupState.UNKNOWN, R.string.system_setup_checking)
        choice == CloudUiaChoiceRead.Unreadable ->
            assistant(MobileDeviceSetupState.UNKNOWN, R.string.assistant_open_failed)
        choice == CloudUiaChoiceRead.Stored ->
            assistant(MobileDeviceSetupState.UNKNOWN, R.string.system_setup_cloud_unverified)
        else -> assistant(MobileDeviceSetupState.OPTIONAL, R.string.assistant_settings_cloud_unset)
    }
}

/** The pages on which the reported state of the model can be changed. */
internal fun modelSetupTargets(reason: MobileDeviceSetupReason): List<SettingsRoute> = when (reason) {
    MobileDeviceSetupReason.ASSISTANT_MODEL_MISSING -> listOf(SettingsRoute.AssistantLocal)
    MobileDeviceSetupReason.MODEL_FILE_MISSING, MobileDeviceSetupReason.MODEL_ON_DEVICE ->
        listOf(SettingsRoute.LocalModels)
    MobileDeviceSetupReason.MODEL_NOT_CHOSEN -> listOf(SettingsRoute.Providers, SettingsRoute.LocalModels)
    else -> listOf(SettingsRoute.Providers)
}

private fun reasonText(reason: MobileDeviceSetupReason): Int = when (reason) {
    MobileDeviceSetupReason.STORAGE_USABLE -> R.string.system_setup_storage_usable
    MobileDeviceSetupReason.STORAGE_FAILED -> R.string.system_setup_storage_failed
    MobileDeviceSetupReason.ASSISTANT_CHOSEN -> R.string.system_setup_assistant_chosen
    MobileDeviceSetupReason.ASSISTANT_NOT_CHOSEN -> R.string.system_setup_assistant_not_chosen
    MobileDeviceSetupReason.ASSISTANT_UNAVAILABLE -> R.string.system_setup_assistant_unavailable
    MobileDeviceSetupReason.MODEL_ON_DEVICE -> R.string.system_setup_model_on_device
    MobileDeviceSetupReason.PROVIDER_KEY_STORED -> R.string.system_setup_provider_key_stored
    MobileDeviceSetupReason.PROVIDER_WITHOUT_KEY -> R.string.system_setup_provider_without_key
    MobileDeviceSetupReason.MODEL_NOT_CHOSEN -> R.string.system_setup_model_not_chosen
    MobileDeviceSetupReason.MODEL_FILE_MISSING -> R.string.system_setup_model_file_missing
    MobileDeviceSetupReason.ENGINE_MISSING -> R.string.system_setup_engine_missing
    MobileDeviceSetupReason.ROUTE_MISSING -> R.string.system_setup_route_missing
    MobileDeviceSetupReason.KEY_MISSING -> R.string.system_setup_key_missing
    MobileDeviceSetupReason.ASSISTANT_MODEL_MISSING -> R.string.system_setup_assistant_model_missing
    MobileDeviceSetupReason.UNREADABLE -> R.string.system_setup_unreadable
}

private fun pageTitle(route: SettingsRoute): Int = when (route) {
    SettingsRoute.Connection -> R.string.settings_hub_connection
    SettingsRoute.Providers -> R.string.settings_hub_device_providers
    SettingsRoute.LocalModels -> R.string.settings_hub_local_models
    SettingsRoute.AssistantLocal -> R.string.assistant_settings_local_title
    SettingsRoute.AssistantCloud -> R.string.assistant_settings_cloud_title
    SettingsRoute.PinBiometrics -> R.string.pin_biometrics_title
    else -> R.string.settings_hub_title
}

/** The settings of the app itself. [scope] is the server profile [choice] belongs to. */
private class AppSetupRead(
    val scope: String?,
    val choice: CloudUiaChoiceRead?,
    val notifications: MobileDeviceSetupState,
    val pin: MobileDeviceSetupState,
    val observedAtMs: Long,
)

private fun settingState(read: () -> Boolean?): MobileDeviceSetupState = try {
    when (read()) {
        true -> MobileDeviceSetupState.READY
        false -> MobileDeviceSetupState.OPTIONAL
        null -> MobileDeviceSetupState.UNKNOWN
    }
} catch (_: Exception) {
    MobileDeviceSetupState.UNKNOWN
}

private suspend fun readAppSetup(context: Context, scope: String?): AppSetupRead = withContext(Dispatchers.IO) {
    AppSetupRead(
        scope,
        scope?.let {
            try {
                if (DeviceAssistantSettings(context).hasCloudChoice(it)) CloudUiaChoiceRead.Stored
                else CloudUiaChoiceRead.NotSet
            } catch (_: Exception) {
                CloudUiaChoiceRead.Unreadable
            }
        },
        settingState { context.getSystemService(NotificationManager::class.java)?.areNotificationsEnabled() },
        settingState { readAppPinProfile(context) != null },
        System.currentTimeMillis(),
    )
}

/** [result] is null when the test itself failed. */
private class ProviderCheckResult(val route: String, val result: ProviderValidation?)

// The native call cannot be cancelled. A second one waits, also after the page was opened again.
private val providerChecks = Mutex()

private suspend fun checkProvider(context: Context, route: String): ProviderCheckResult = providerChecks.withLock {
    withContext(Dispatchers.IO) {
        val result = try {
            ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)).use { it.validateRoute(route) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: LinkageError) {
            null
        } catch (_: Exception) {
            null
        }
        ProviderCheckResult(route, result)
    }
}

/** Never the native detail: it is not written for this page. */
@Composable
private fun providerCheckText(result: ProviderValidation): String = when (result.outcome) {
    ValidationOutcome.VALID -> pluralStringResource(
        R.plurals.provider_screen_key_works, result.modelCount.toInt(), result.modelCount.toInt(),
    )
    ValidationOutcome.DISCOVERY_UNSUPPORTED -> stringResource(R.string.provider_screen_discovery_unsupported)
    ValidationOutcome.REJECTED ->
        stringResource(R.string.provider_screen_rejected, result.httpStatus?.toString() ?: "?")
    ValidationOutcome.UNREACHABLE -> stringResource(R.string.provider_screen_unreachable)
    ValidationOutcome.FAILED -> stringResource(R.string.provider_screen_failed, result.httpStatus?.toString() ?: "?")
    ValidationOutcome.INVALID_ROUTE -> stringResource(R.string.provider_screen_invalid_route)
    ValidationOutcome.NOT_CHECKED -> stringResource(R.string.provider_screen_not_checked)
}

private fun openSecuritySettings(context: Context) {
    try {
        context.startActivity(Intent(Settings.ACTION_SECURITY_SETTINGS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    } catch (_: Exception) {
        Toast.makeText(context, R.string.system_setup_open_failed, Toast.LENGTH_SHORT).show()
    }
}

/** One step of a setup: what is known about it, and the way to change it. */
@Composable
internal fun SetupCard(
    title: String,
    state: MobileDeviceSetupState,
    detail: String,
    action: @Composable () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val (label, color) = when (state) {
        MobileDeviceSetupState.READY -> R.string.system_setup_state_ready to colors.primary
        MobileDeviceSetupState.ACTION_NEEDED -> R.string.system_setup_state_action to colors.error
        MobileDeviceSetupState.OPTIONAL -> R.string.system_setup_state_optional to colors.onSurfaceVariant
        MobileDeviceSetupState.UNKNOWN -> R.string.system_setup_state_unknown to colors.onSurfaceVariant
    }
    Surface(
        Modifier.fillMaxWidth().semantics { isTraversalGroup = true },
        shape = RoundedCornerShape(22.dp),
        color = colors.surfaceContainerLowest,
        border = BorderStroke(1.dp, colors.outlineVariant),
    ) {
        Column(Modifier.padding(18.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(title, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleMedium)
            Text(stringResource(label), color = color, style = MaterialTheme.typography.labelLarge)
            Text(detail, style = MaterialTheme.typography.bodySmall)
            action()
        }
    }
}

/** Something that is not known has no time at which it was checked. */
@Composable
private fun checkedDetail(text: Int, state: MobileDeviceSetupState, observedAtMs: Long?): String {
    val detail = stringResource(text)
    if (observedAtMs == null || state == MobileDeviceSetupState.UNKNOWN) return detail
    val time = remember(observedAtMs) { DateFormat.getTimeInstance(DateFormat.SHORT).format(Date(observedAtMs)) }
    return detail + "\n" + stringResource(R.string.system_setup_checked_at, time)
}

@Composable
private fun OpenButton(page: String, onClick: () -> Unit) {
    OutlinedButton(onClick = onClick, modifier = Modifier.fillMaxWidth()) {
        Text(stringResource(R.string.system_setup_open, page), textAlign = TextAlign.Center)
    }
}

@Composable
private fun NoticeCard(notice: SetupNotice, title: Int, observedAtMs: Long, onOpen: (SettingsRoute) -> Unit) {
    SetupCard(stringResource(title), notice.state, checkedDetail(notice.text, notice.state, observedAtMs)) {
        OpenButton(stringResource(pageTitle(notice.target))) { onOpen(notice.target) }
    }
}

/** The steps [PersonalUiaSetup] received last. This page never asks the server for them. */
@Composable
private fun SharedSetupSection(source: PersonalUiaSource?, onOpen: (SettingsRoute) -> Unit) {
    val shared = LocalSharedSetupSteps.current ?: return
    val steps = shared.visible(source, SystemClock.elapsedRealtime())
    LaunchedEffect(shared, steps, source) {
        while (true) {
            val now = SystemClock.elapsedRealtime()
            if (shared.visible(source, now) == null) break
            delay(shared.remaining(now))
        }
        // Expired, or it belongs to another connection.
        shared.clear()
    }
    if (steps == null) return
    SetupStepCards(steps, onOpen = onOpen)
    Text(stringResource(R.string.uia_setup_steps_open_page), style = MaterialTheme.typography.bodySmall)
}

/** What works on this phone and what is missing. Opening it contacts neither a provider nor a model. */
@Composable
internal fun SystemSetupScreen(
    cloudState: WorkspaceState,
    cloudVerified: Boolean,
    onBack: () -> Unit,
    onOpen: (SettingsRoute) -> Unit,
    onSetUpWithAssistant: (local: Boolean) -> Unit,
) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var revision by remember { mutableIntStateOf(0) }
    val device = rememberDeviceSetup(revision)
    val scope = cloudState.cloudUiaScope()
    val app by produceState<AppSetupRead?>(null, context, lifecycle, scope, revision) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) { value = readAppSetup(context, scope) }
    }
    // The last read can still belong to another profile.
    val choice = app?.takeIf { it.scope == scope }?.choice
    var checkingProvider by remember { mutableStateOf(false) }
    var providerCheck by remember { mutableStateOf<ProviderCheckResult?>(null) }

    val connection = connectionSetupNotice(cloudState)
    val connectionAt = remember(
        cloudState.setupPending, cloudState.phase, cloudState.stopping, cloudState.profile, cloudState.setupError,
        cloudState.canSetUp, revision,
    ) { System.currentTimeMillis() }
    val assistant = cloudUiaSetupNotice(cloudState, cloudVerified, choice)
    val assistantAt = remember(connectionAt, cloudState.activeRoute, cloudVerified, app) { System.currentTimeMillis() }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.system_setup_title), onBack = onBack) {}
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.system_setup_intro), style = MaterialTheme.typography.bodyMedium)
            OutlinedButton(onClick = {
                providerCheck = null
                revision++
            }) { Text(stringResource(R.string.system_setup_retry)) }

            if (device == DeviceSetupReading.Loading) {
                Text(
                    stringResource(R.string.system_setup_checking),
                    Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                    style = MaterialTheme.typography.bodyMedium,
                )
            } else {
                val setup = (device as? DeviceSetupReading.Read)?.setup
                NativeCard(setup.card(MobileDeviceSetupCheck.KEY_STORAGE), R.string.system_setup_key_title) {
                    OpenButton(stringResource(R.string.system_setup_security_settings)) { openSecuritySettings(context) }
                }
                NativeCard(setup.card(MobileDeviceSetupCheck.ASSISTANT), R.string.assistant_settings_local_title) {
                    OpenButton(stringResource(pageTitle(SettingsRoute.AssistantLocal))) {
                        onOpen(SettingsRoute.AssistantLocal)
                    }
                }
                val model = setup.card(MobileDeviceSetupCheck.MODEL)
                NativeCard(model, R.string.system_setup_model_title) {
                    modelSetupTargets(model?.reason ?: MobileDeviceSetupReason.UNREADABLE).forEach { target ->
                        OpenButton(stringResource(pageTitle(target))) { onOpen(target) }
                    }
                    setup?.testRoute?.let { route ->
                        OutlinedButton(
                            enabled = !checkingProvider,
                            onClick = {
                                if (!checkingProvider) {
                                    checkingProvider = true
                                    providerCheck = null
                                    jobs.launch {
                                        try {
                                            providerCheck = checkProvider(context, route)
                                        } finally {
                                            checkingProvider = false
                                        }
                                    }
                                }
                            },
                            modifier = Modifier.fillMaxWidth(),
                        ) { Text(stringResource(R.string.system_setup_check_provider), textAlign = TextAlign.Center) }
                        val checked = providerCheck?.takeIf { it.route == route }
                        if (checkingProvider || checked != null) Text(
                            when {
                                checked == null -> stringResource(R.string.system_setup_checking)
                                checked.result == null -> stringResource(R.string.provider_screen_operation_failed)
                                else -> providerCheckText(checked.result)
                            },
                            Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }

            NoticeCard(connection, R.string.settings_hub_connection, connectionAt, onOpen)
            NoticeCard(assistant, R.string.assistant_settings_cloud_title, assistantAt, onOpen)

            val notifications = app?.notifications ?: MobileDeviceSetupState.UNKNOWN
            SetupCard(
                stringResource(R.string.settings_hub_notifications),
                notifications,
                checkedDetail(
                    settingText(app, notifications, R.string.system_setup_notifications_on, R.string.system_setup_notifications_off),
                    notifications, app?.observedAtMs,
                ),
            ) {
                OpenButton(stringResource(R.string.settings_hub_notifications)) { openNotificationSettings(context) }
            }
            if (BuildConfig.LOCAL_UIA) {
                val pin = app?.pin ?: MobileDeviceSetupState.UNKNOWN
                SetupCard(
                    stringResource(R.string.pin_biometrics_title),
                    pin,
                    checkedDetail(
                        settingText(app, pin, R.string.system_setup_pin_on, R.string.system_setup_pin_off),
                        pin, app?.observedAtMs,
                    ),
                ) {
                    OpenButton(stringResource(pageTitle(SettingsRoute.PinBiometrics))) {
                        onOpen(SettingsRoute.PinBiometrics)
                    }
                }
            }

            SharedSetupSection(personalUiaSource(cloudState), onOpen)

            val setup = (device as? DeviceSetupReading.Read)?.setup
            val local = BuildConfig.LOCAL_UIA &&
                setup.card(MobileDeviceSetupCheck.ASSISTANT)?.state == MobileDeviceSetupState.READY &&
                setup.card(MobileDeviceSetupCheck.MODEL)?.state == MobileDeviceSetupState.READY
            val server = personalUiaSource(cloudState) != null &&
                (cloudVerified || choice == CloudUiaChoiceRead.Stored)
            if (local || server) {
                Text(
                    stringResource(R.string.system_setup_uia_title),
                    Modifier.semantics { heading() },
                    style = MaterialTheme.typography.titleMedium,
                )
                Text(stringResource(R.string.system_setup_uia_detail), style = MaterialTheme.typography.bodySmall)
                // The place is named only where there is a choice between two.
                val both = local && server
                if (local) Button(onClick = { onSetUpWithAssistant(true) }, modifier = Modifier.fillMaxWidth()) {
                    Text(
                        stringResource(if (both) R.string.system_setup_uia_open_local else R.string.system_setup_uia_open),
                        textAlign = TextAlign.Center,
                    )
                }
                if (server) Button(onClick = { onSetUpWithAssistant(false) }, modifier = Modifier.fillMaxWidth()) {
                    Text(
                        stringResource(if (both) R.string.system_setup_uia_open_cloud else R.string.system_setup_uia_open),
                        textAlign = TextAlign.Center,
                    )
                }
            }
        }
    }
}

private fun MobileDeviceSetup?.card(id: MobileDeviceSetupCheck): MobileDeviceSetupCard? =
    this?.cards?.firstOrNull { it.id == id }

/** A missing [card] means that the native check gave no answer. */
@Composable
private fun NativeCard(card: MobileDeviceSetupCard?, title: Int, action: @Composable () -> Unit) {
    val state = card?.state ?: MobileDeviceSetupState.UNKNOWN
    val text = reasonText(card?.reason ?: MobileDeviceSetupReason.UNREADABLE)
    SetupCard(stringResource(title), state, checkedDetail(text, state, card?.observedAtMs), action)
}

private fun settingText(read: AppSetupRead?, state: MobileDeviceSetupState, on: Int, off: Int): Int = when {
    read == null -> R.string.system_setup_checking
    state == MobileDeviceSetupState.READY -> on
    state == MobileDeviceSetupState.OPTIONAL -> off
    else -> R.string.system_setup_unreadable
}
