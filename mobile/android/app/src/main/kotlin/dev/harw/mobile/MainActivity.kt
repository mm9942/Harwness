package dev.harw.mobile

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Dns
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.core.content.ContextCompat
import androidx.core.view.WindowCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import androidx.lifecycle.withResumed
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.ApprovalDecision
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileCloudLibraryScope
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.SessionCursor

private const val JsonMimeType = "application/json"

private fun serverProfileImportMimeTypes() = arrayOf(JsonMimeType, "text/plain", "application/octet-stream")

private typealias GatewayLibraryTarget = CloudLibraryTarget<ServerProfile, MobileCloudLibraryScope>
private typealias GatewayLibraryVisit = CloudLibraryVisit<ServerProfile, MobileCloudLibraryScope>

internal open class MainActivity : HarwLocaleActivity() {
    private val window by viewModels<HarwWindowModel>()
    private val projectMemory by viewModels<ProjectMemoryModel>()
    private val terminalPresentation = Any()
    private val terminalService get() = (application as HarwApplication).terminalService
    private var terminalVolumeHandler: ((Int) -> Boolean)? = null
    private val handledVolumeKeys = mutableSetOf<Int>()

    override fun dispatchKeyEvent(event: android.view.KeyEvent): Boolean {
        val key = event.keyCode
        if (key == android.view.KeyEvent.KEYCODE_VOLUME_UP || key == android.view.KeyEvent.KEYCODE_VOLUME_DOWN) {
            if (event.action == android.view.KeyEvent.ACTION_UP && handledVolumeKeys.remove(key)) return true
            if (event.action == android.view.KeyEvent.ACTION_DOWN) {
                if (key in handledVolumeKeys) return true
                if (event.repeatCount == 0 && lifecycle.currentState == Lifecycle.State.RESUMED &&
                    window.remoteTerminal != null && terminalVolumeHandler?.invoke(key) == true) {
                    handledVolumeKeys.add(key)
                    return true
                }
            }
        }
        return super.dispatchKeyEvent(event)
    }
    private val commandTemplates by lazy { getSharedPreferences("operator_command_templates", MODE_PRIVATE) }
    private val cloud get() = (application as HarwApplication).connection
    private val onDevice get() = (application as HarwApplication).localConnection

    /** Welche Liste gezeigt wird; beide Verbindungen laufen unabhaengig davon weiter. */
    private var viewLocal by mutableStateOf(false)
    private var viewChosen by mutableStateOf(false)
    private var restoringWindow by mutableStateOf(false)
    private var restoringOwner: String? = null
    private val connection get() = when (window.alertTarget?.scope?.backend) {
        SessionHomeBackend.Local -> onDevice
        SessionHomeBackend.Cloud -> cloud
        null -> if (viewLocal && window.cloudOnlyProfile == null) onDevice else cloud
    }
    private val approvalAuthorization = ApprovalAuthorization(this)
    private val dodAuthorization = ApprovalAuthorization(this)
    private val stepUpAuthorization = StepUpAuthorization(this)
    private var themePref by mutableStateOf("system")
    private var updateRefresh by mutableStateOf(0L)
    private var openUpdateAfterUnlock by mutableStateOf(false)
    private var assistantDev by mutableStateOf<LocalUiaDevSession?>(null)
    private var legacyLocalWorkHandoff by mutableStateOf<(() -> Unit)?>(null)
    private var startupPin by mutableStateOf<LocalUiaProfile?>(null)
    private var startupAuth by mutableStateOf<LocalUiaDevSession?>(null)
    private var startupAuthenticated by mutableStateOf(false)
    private var deferredLink: Intent? = null
    private var personalAlert by mutableStateOf<PersonalUiaAlertVisit?>(null)
    private val startupPinListener = SharedPreferences.OnSharedPreferenceChangeListener { _, _ ->
        window.endTemporaryChat()
        window.retireRemoteTerminal()
        window.retireOperatorCommands()
        closeExternalSurfaces()
        startupAuthenticated = false
        refreshStartupPin()
    }
    private var assistantStartsInLibrary by mutableStateOf(false)
    // Cloud routes are not restored, and never share the local vault owner.
    private var cloudAssistant by mutableStateOf<CloudAssistantTarget?>(null)

    private var cloudLibrary by mutableStateOf(CloudLibraryNavigation<ServerProfile, MobileCloudLibraryScope, Uri>())
    private val cloudLibraryPicker = registerForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        val target = cloudLibrary.visit?.target?.takeIf(::currentCloudLibraryTarget)
        cloudLibrary = cloudLibrary.pickResult(uri?.takeIf { it.scheme == "content" }, target)
    }

    private fun currentCloudLibraryTarget(target: GatewayLibraryTarget): Boolean {
        val current = cloud.state.value
        return !viewLocal && current.online && !current.stopping &&
            current.profile == target.profile && current.generation == target.generation
    }

    private fun pickCloudLibraryPhoto(visit: GatewayLibraryVisit, revision: ULong) {
        if (cloudLibrary.visible !== visit || !currentCloudLibraryTarget(visit.target)) return
        val before = cloudLibrary
        val next = before.beginPick(revision)
        if (next === before) return
        cloudLibrary = next
        try {
            cloudLibraryPicker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
        } catch (_: Exception) {
            cloudLibrary = cloudLibrary.pickResult(null, visit.target.takeIf(::currentCloudLibraryTarget))
            Toast.makeText(this, R.string.chat_attachment_gallery_open_failed, Toast.LENGTH_SHORT).show()
        }
    }

    // Single transient request. It deliberately is not stored in saved state.
    private var libraryPick: LibraryPhotoRequest? = null
    // The room the photo was picked in, null for the anonymous one. Set anew by every pick.
    private var libraryPickUia: LocalPersonalUiaChoice? = null
    private var libraryPhoto by mutableStateOf<PendingLibraryPhoto?>(null)
    private val libraryPicker = registerForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        val request = libraryPick.also { libraryPick = null }
        if (request != null && uri?.scheme == "content") {
            libraryPhoto = PendingLibraryPhoto(request, uri)
        } else {
            libraryPickUia = null
        }
    }

    private val statusHubFilePicker = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        window.statusHubFile.finish(cloud.state.value, uri?.takeIf { it.scheme == "content" })
    }

    // A full-screen document picker may stop the Activity and lock the workspace.
    // Accept only the destination here. The unlocked UI exports the original receipt.
    private val workFilePicker = registerForActivityResult(ActivityResultContracts.CreateDocument(JsonMimeType)) { uri ->
        window.workExport.finish(uri?.takeIf { it.scheme == "content" }) { it.current(cloud) }
    }

    private val jobFilePicker = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        window.jobImport.finish(uri?.takeIf { it.scheme == "content" }) { it.currentJob(cloud) }
    }

    // Preserve registration order for Activity result keys from existing installs.
    private val workspaceTargetPicker = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        window.workspacePick.finish(cloud.state.value, WorkspaceDocument.Target, uri)
    }
    private val workspacePinPicker = registerForActivityResult(ActivityResultContracts.CreateDocument("text/plain")) { uri ->
        window.workspacePick.finish(cloud.state.value, WorkspaceDocument.PublicPin, uri)
    }
    // Keep this registration after the previously shipped launchers. Only the
    // original unlocked conversation can request a local document preview.
    private val personalDocumentPicker = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        window.personalDocument.finish(uri, cloud, packageName)
    }

    private fun pickPrivateLibraryPhoto(
        owner: LocalUiaDevSession, vault: VaultPinScope, revision: ULong,
    ) {
        if (assistantDev !== owner || libraryPick != null || libraryPhoto != null || !viewLocal) return
        libraryPick = LibraryPhotoRequest(owner.profile, vault, revision)
        libraryPickUia = owner.uia
        // Revoke all native authority before leaving for Android's system UI.
        closeAssistantDev()
        try {
            libraryPicker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
        } catch (_: Exception) {
            libraryPick = null
            libraryPickUia = null
            Toast.makeText(this, R.string.chat_attachment_gallery_open_failed, Toast.LENGTH_SHORT).show()
        }
    }

    private fun retireAssistantPresentation(): LocalUiaDevSession? {
        val retired = assistantDev
        legacyLocalWorkHandoff = null
        assistantDev = null
        assistantStartsInLibrary = false
        return retired
    }

    private fun closeAssistantDev() {
        retireAssistantPresentation()?.close()
    }

    private fun hideAssistantDevForActivity() {
        retireAssistantPresentation()?.hideForActivity()
    }

    private fun restoreTab(request: LocalUiaOpenRequest) {
        if (viewLocal) {
            viewLocal = request.previousLocal
            viewChosen = request.previousChosen
        }
    }

    private fun cancelLocalUiaOpen() {
        window.localUiaOpening.cancel()?.let(::restoreTab)
    }

    private fun stopLocalUiaOpen(request: LocalUiaOpenRequest, problem: LocalUiaOpenProblem) {
        val state = onDevice.state.value
        val detail = if (problem == LocalUiaOpenProblem.HostFailed) state.detail ?: state.setupError else null
        if (window.localUiaOpening.stop(request, problem, detail)) restoreTab(request)
    }

    /** Prepares the phone for one tap on a UIA. Its room opens once the host and its profile are known. */
    private fun openLocalUia(choice: LocalPersonalUiaChoice, profile: String?, epoch: Long? = null) {
        if (assistantDev != null) return
        val request = window.localUiaOpening.begin(
            choice, BuildConfig.LOCAL_UIA, viewLocal, viewChosen, profile, epoch,
        ) ?: return
        preparePrivateWindow()
        // A cloud session ID must never reach the local connection.
        if (!viewLocal) window.select(null)
        viewChosen = true
        viewLocal = true
        if (!startLocalChatHost()) stopLocalUiaOpen(request, LocalUiaOpenProblem.HostFailed)
    }

    private fun enterLocalUia(request: LocalUiaOpenRequest, profile: LocalUiaProfile) {
        if (assistantDev != null) {
            // Another room is already in front. Drop the tap and leave that room alone.
            window.localUiaOpening.take(request)
            return
        }
        preparePrivateWindow()
        val session = LocalUiaVaultReset.open(application as HarwApplication, profile, uia = request.choice)
        if (session == null) {
            stopLocalUiaOpen(request, LocalUiaOpenProblem.VaultBusy)
            return
        }
        if (!window.localUiaOpening.take(request)) {
            session.close()
            return
        }
        if (!request.previousLocal) window.selectProject(null)
        libraryPhoto = null
        assistantStartsInLibrary = false
        assistantDev = session
    }

    override fun onResume() {
        super.onResume()
        cloudLibrary = cloudLibrary.resume()
    }

    override fun onStart() {
        super.onStart()
        getSharedPreferences(PinPrefs, MODE_PRIVATE).registerOnSharedPreferenceChangeListener(startupPinListener)
        if (!startupAuthenticated) refreshStartupPin()
        cloud.recheckReaders()
        onDevice.recheckReaders()
    }

    private fun refreshStartupPin() {
        val desired = readAppPinProfile(this)
        startupPin = desired
        if (startupAuth?.profile == desired) return
        startupAuth?.close()
        startupAuth = desired?.let { LocalUiaVaultReset.open(application as HarwApplication, it, VaultAccess.AppStart) }
    }

    private fun canPrepareRemoteTerminal() =
        !isFinishing && lifecycle.currentState == Lifecycle.State.RESUMED &&
            (startupPin == null || startupAuthenticated)

    override fun onPause() {
        handledVolumeKeys.clear()
        cloud.endpointAccess.suspendAll()
        cloud.clearPersonalUiaNames()
        window.pauseRemoteTerminal(terminalPresentation)
        window.retireOperatorCommands()
        window.discardPreparedCloudFiles()
        cloudLibrary = cloudLibrary.pause()
        cloudAssistant = null
        if (assistantDev?.retainOnlyLockedBiometricPrompt() != true) {
            if (assistantDev != null) libraryPhoto = null
            hideAssistantDevForActivity()
        }
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        window.setTerminalWindowFocus(terminalPresentation, hasFocus && canPrepareRemoteTerminal())
    }

    override fun onStop() {
        getSharedPreferences(PinPrefs, MODE_PRIVATE).unregisterOnSharedPreferenceChangeListener(startupPinListener)
        if (assistantDev != null) libraryPhoto = null
        hideAssistantDevForActivity()
        startupAuth?.close()
        startupAuth = null
        startupAuthenticated = false
        startupPin = readAppPinProfile(this)
        // A rotation keeps the pending tap in the window model.
        if (!isChangingConfigurations) {
            window.localUiaOpening.reminder = null
            cancelLocalUiaOpen()
            // The PIN lock now covers the window; a temporary chat does not wait behind it.
            if (startupPin != null) window.endTemporaryChat()
        }
        super.onStop()
    }
    private var openedProtectedContent = false

    private fun applyProtectedWindowPreference() {
        val flag = android.view.WindowManager.LayoutParams.FLAG_SECURE
        if (openedProtectedContent && readScreenshotProtection(this)) getWindow().addFlags(flag)
        else getWindow().clearFlags(flag)
    }

    private fun preparePrivateWindow() {
        openedProtectedContent = true
        applyProtectedWindowPreference()
    }

    private val themeListener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
        if (key == PREF_THEME) themePref = readThemePref(this)
        if (key == PREF_SCREENSHOT_PROTECTION) applyProtectedWindowPreference()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        // Read before the intent is replaced below. The app's own notifications have another action.
        val plainStart = intent?.action == Intent.ACTION_MAIN && intent.data == null &&
            !intent.hasExtra(HarwConnectionService.ExtraOpenSession)
        val notification = intent?.takeIf {
            it.action == OpenDodAction || it.action == OpenPersonalUiaAction ||
                it.action == HarwConnectionService.OpenSessionAlertAction ||
                // Android delivers the first intent of a restored task again. A reminder opens only once.
                (it.action == OpenLocalUiaReminderAction && savedInstanceState == null &&
                    (it.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) == 0)
        }
        // Exported launchers cannot seed SavedStateHandle with a session,
        // terminal window, owner, project or restored approval.
        val privateWindow = this is SessionWindowActivity && notification == null
        if (notification != null) setIntent(Intent(Intent.ACTION_MAIN))
        else if (!privateWindow) {
            val update = intent?.requestsUpdate() == true
            // A restored or reopened task must not open the transfer list a second time.
            val staleTransfers = intent?.action == OpenCloudTransfersAction && (savedInstanceState != null ||
                (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0)
            setIntent(Intent(if (staleTransfers) Intent.ACTION_MAIN else intent?.action).apply {
                data = this@MainActivity.intent?.data
                if (update) putExtra(ExtraOpenUpdate, true)
            })
        }
        super.onCreate(savedInstanceState)
        DeviceMemoryNative.install(applicationContext)
        if (savedInstanceState == null && this !is SessionWindowActivity && this !is DodWakeActivity) {
            window.assistantStart = if (plainStart) AssistantStartIntent.Plain else AssistantStartIntent.Explicit
        }
        if (window.remoteTerminal != null || window.temporaryChat != null || this is DodWakeActivity) preparePrivateWindow()
        viewLocal = savedInstanceState?.getBoolean(SelectedLocalBackendKey)
            ?: (privateWindow && intent.getBooleanExtra(SelectedLocalBackendKey, false))
        viewChosen = savedInstanceState?.getBoolean("home.backend.chosen") ?: privateWindow
        restoringWindow = notification == null && (window.sessionId != null || window.projectKey != null)
        restoringOwner = if (savedInstanceState != null) savedInstanceState.getString(WindowOwnerKey)
            else if (privateWindow) intent.getStringExtra(WindowOwnerKey) else null
        refreshStartupPin()
        approvalAuthorization.restoreCredentialState(savedInstanceState?.getBoolean(AwaitingCredentialKey) == true)
        lifecycleScope.launch {
            // The app-owned local host can come online without a Cloud login.
            // Adopt it while an Activity is visibly interactive, before it can
            // become background work. Closing this collector never stops it.
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                combine(cloud.state, onDevice.state) { c, l -> c.hasConnection || l.hasConnection }
                    .distinctUntilChanged()
                    .collect { active ->
                        if (active && !isFinishing && lifecycle.currentState == Lifecycle.State.RESUMED) {
                            try {
                                HarwConnectionService.holdFrom(this@MainActivity)
                            } catch (error: Exception) {
                                // Never turn denied Android foreground status
                                // into a synthetic disconnect or a duplicate send.
                                (if (onDevice.state.value.hasConnection) onDevice else cloud).reportServiceError(error)
                            }
                        }
                    }
            }
        }
        lifecycleScope.launch {
            cloud.state
                .map { state ->
                    val reset = state.sessionResetEpoch.takeIf { it > 0L }
                    Triple(reset, state.setupPending, state.sessionSourceKey() to state.workerProfile)
                }
                .distinctUntilChanged()
                .collect { (epoch, setupPending, source) ->
                    val keepLocalSession = connection === onDevice
                    if (epoch != null && window.observeSessionReset(epoch, keepLocalSession)) {
                        if (!keepLocalSession) approvalAuthorization.cancel()
                        intent.removeExtra(InitialSessionKey)
                        intent.removeExtra(WindowProfileKey)
                        intent.removeExtra(HarwConnectionService.ExtraOpenSession)
                        intent.data = null
                    }
                    if (!setupPending) window.useProfile(
                        source.first, requirePrior = source.second, keepLocalSession = keepLocalSession,
                    )
                }
        }
        lifecycleScope.launch {
            cloud.state.map { it.profileCatalog to (it.phase == ConnectionPhase.REVOKED) }
                .distinctUntilChanged()
                .collect { (catalog, revoked) -> window.monitorMemory.retain(catalog, revoked) }
        }
        lifecycleScope.launch {
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                combine(snapshotFlow { startupPin == null || startupAuthenticated }, cloud.state, terminalService) { unlocked, state, service ->
                    Triple(unlocked, PinnedOnionAnchor.of(state), service)
                }.distinctUntilChanged().collect { (unlocked, anchor, service) ->
                    if (!unlocked || anchor == null) {
                        window.pauseRemoteTerminal(terminalPresentation)
                        window.retireOperatorCommands()
                    } else cloud.pinnedOnionAccess()?.let {
                        if (service != null && canPrepareRemoteTerminal()) {
                            val prepared = window.prepareRemoteTerminal(service, it, terminalPresentation, hasWindowFocus())
                            if (prepared?.isPresented == true) preparePrivateWindow()
                        }
                        window.prepareOperatorCommands(it, ::canPrepareRemoteTerminal, commandTemplates)
                    }
                }
            }
        }
        val incoming = notification ?: intent
        if (startupPin != null) deferredLink = incoming
        else if (savedInstanceState == null || notification != null) handleLink(incoming)
        enableEdgeToEdge()
        themePref = readThemePref(this)
        getSharedPreferences(UI_PREFS, MODE_PRIVATE).registerOnSharedPreferenceChangeListener(themeListener)
        setContent {
            val dark = themeDarkOverride(themePref) ?: isSystemInDarkTheme()
            SideEffect {
                val activityWindow = getWindow()
                WindowCompat.getInsetsController(activityWindow, activityWindow.decorView).apply {
                    isAppearanceLightStatusBars = !dark
                    isAppearanceLightNavigationBars = !dark
                }
            }
            HarwTheme(dark = dark) {
                Surface(Modifier.fillMaxSize()) {
                    val gate = startupAuth
                    if (startupPin != null && !startupAuthenticated) {
                        Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                            if (gate != null) VaultAuthenticationScreen(
                                gate, this@MainActivity, stringResource(R.string.pin_app_locked), ::finish,
                            ) {
                                if (startupAuth === gate && readAppPinProfile(this@MainActivity) == gate.profile &&
                                    lifecycle.currentState == Lifecycle.State.RESUMED
                                ) {
                                    startupAuthenticated = true
                                    gate.close()
                                    startupAuth = null
                                    val pending = deferredLink
                                    deferredLink = null
                                    handleLink(pending)
                                }
                            } else {
                                Column {
                                    HarwHeader(title = stringResource(R.string.pin_app_locked), onBack = ::finish) {}
                                    TextButton(onClick = ::refreshStartupPin) { Text(stringResource(R.string.pin_try_again)) }
                                }
                            }
                        }
                    } else if (this@MainActivity is DodWakeActivity) {
                        // Keep the normal app PIN gate. Never mount Workspace's
                        // automatic connection effect on a wake notification tap.
                        DodWakeDestination(cloud, dodAuthorization, this@MainActivity.wakeLink, ::finish)
                    } else {
                        // Only reached once the app lock is open.
                        SeriesReadDialog(this@MainActivity)
                        LaunchedEffect(window.transfersWanted) {
                            if (window.transfersWanted) openWantedCloudTransfers()
                        }
                        Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                            EndpointDisclosureBar(cloud.endpointAccess)
                            EndpointLocalSession(cloud.endpointAccess, onDevice)
                            Box(Modifier.weight(1f).fillMaxSize()) {
                            val commands = window.operatorCommands
                            val terminal = window.remoteTerminal?.takeIf { it.isPresentedBy(terminalPresentation) }
                            val temporaryChat = window.temporaryChat?.takeIf { it.shown }
                            // Files opened from the terminal lies on top; the terminal and its tabs stay.
                            val filesOnTop = window.terminalStack.filesAbove &&
                                window.cloudFiles?.ownerCurrent?.invoke() == true
                            // A retained terminal can only be hidden by its rebound presenter.
                            if (openUpdateAfterUnlock && (window.remoteTerminal == null || terminal != null)) {
                                LaunchedEffect(terminal) { showUpdateRequest() }
                            }
                            if (terminal != null && !filesOnTop) {
                                RemoteTerminalScreen(
                                    terminal,
                                    terminalPresentation,
                                    volumeAction = { readTerminalVolumeAction(this@MainActivity, it) },
                                    onVolumeHandler = { terminalVolumeHandler = it },
                                    onBack = { window.terminalBack(terminalPresentation) },
                                    onOpenFiles = { sourceId, directory ->
                                        if (!viewLocal && canPrepareRemoteTerminal()) {
                                            val owner = cloudFilesOwner(cloud.state.value)
                                            if (owner()) window.openFilesAt(
                                                application as HarwApplication, cloud, owner, sourceId, directory,
                                            )
                                        }
                                    },
                                )
                            } else if (temporaryChat != null) {
                                CompositionLocalProvider(LocalDeviceMemoryProtection provides ::preparePrivateWindow) {
                                    TemporaryChatScreen(
                                        temporaryChat,
                                        onClose = window::endTemporaryChat,
                                        onStartLocalHost = ::startLocalChatHost,
                                    )
                                }
                            } else if (commands == null) {
                                CompositionLocalProvider(
                                    LocalDeviceMemoryProtection provides ::preparePrivateWindow,
                                    LocalAssistantSetupQuestion provides window.setupQuestion,
                                    LocalSharedSetupSteps provides window.sharedSetupSteps,
                                ) {
                                    Workspace()
                                }
                                DodDestinationOverlay()
                            } else {
                                OperatorCommandsScreen(commands, window::closeOperatorCommands) { text ->
                                    val state = cloud.state.value
                                    if (window.operatorCommands === commands && !viewLocal &&
                                        state.online && state.profile?.serverNodeId == commands.chatNode &&
                                        window.openOperatorCommandDraft(ChatFileOwner.of(state), text)
                                    ) {
                                        window.closeOperatorCommands()
                                    }
                                }
                            }
                            }
                        }
                        if (assistantDev == null && cloudAssistant == null && cloudLibrary.visit == null && window.cloudFiles == null &&
                            window.operatorCommands == null && window.remoteTerminal == null && window.temporaryChat?.shown != true
                        ) UpdateHost(updateRefresh)
                    }
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (intent.action != Intent.ACTION_MAIN) window.assistantStart = null
        if (intent.action == OpenDodAction || intent.action == OpenPersonalUiaAction ||
            intent.action == OpenLocalUiaReminderAction || intent.action == OpenCloudTransfersAction ||
            intent.action == HarwConnectionService.OpenSessionAlertAction
        ) {
            if (startupPin != null && !startupAuthenticated) deferredLink = intent
            else handleLink(intent)
            return
        }
        setIntent(intent)
        if (startupPin != null && !startupAuthenticated) {
            deferredLink = intent
            return
        }
        if (intent.requestsUpdate() || intent.action == HarwConnectionService.OpenSessionAlertAction ||
            (intent.data == null && intent.hasExtra(HarwConnectionService.ExtraOpenSession))
        ) {
            handleLink(intent)
            return
        }
        closeExternalSurfaces()
        handleLink(intent)
    }

    private fun Intent.requestsUpdate(): Boolean =
        action == null && data == null && !hasExtra(HarwConnectionService.ExtraOpenSession) &&
            getBooleanExtra(ExtraOpenUpdate, false)

    private fun showUpdateRequest() {
        closeExternalSurfaces()
        updateRefresh++
        openUpdateAfterUnlock = false
    }

    private fun closeExternalSurfaces() {
        window.localUiaOpening.reminder = null
        cancelLocalUiaOpen()
        window.closeRemoteTerminal(terminalPresentation)
        window.closeOperatorCommands()
        window.hideTemporaryChat()
        window.closeCloudFiles()
        cloudLibrary = cloudLibrary.close()
        cloudAssistant = null
        libraryPick = null
        libraryPickUia = null
        libraryPhoto = null
        closeAssistantDev()
    }

    // Deep-Link und Benachrichtigungs-Extra sind unvertrauene Eingabe: nur geprueft navigieren.
    private fun handleLink(intent: Intent?) {
        if (intent == null) return
        personalAlert = null
        window.savedUiaAlert = null
        window.localUiaOpening.reminder = null
        cancelLocalUiaOpen()
        when (intent.action) {
            OpenPersonalUiaAction -> {
                val link = intent.dataString
                // A recreated window must not open it a second time.
                intent.action = null
                val visit = personalUiaAlertLinks.consume(link)
                if (visit == null || !visit.current(cloud)) {
                    // Posted by an earlier process or connection, or by the periodic check. The saved link names the assistant.
                    if (isPersonalUiaAlertLink(link)) window.savedUiaAlert = link
                    return
                }
                preparePrivateWindow()
                closeExternalSurfaces()
                window.dodRoute = null
                personalAlert = visit
            }
            OpenLocalUiaReminderAction -> handleReminderLink(intent)
            OpenCloudTransfersAction -> {
                intent.action = null
                window.transfersWanted = true
            }
            OpenDodAction -> handleDodLink(intent)
            HarwConnectionService.OpenSessionAlertAction -> handleSessionAlertLink(intent)
            else -> handleWorkspaceLink(intent)
        }
    }

    private fun cloudFilesOwner(state: WorkspaceState): () -> Boolean {
        val pinned = state.profile
        val generation = state.generation
        val device = state.deviceNodeId
        val epoch = state.sessionResetEpoch
        val authority = CloudFileHandoff.authorityEpoch
        val backend = cloud
        return {
            val now = backend.state.value
            pinned != null && device != null && !now.stopping && !now.forgetRequired && !now.setupPending &&
                now.phase != ConnectionPhase.REVOKED && now.profile == pinned && now.generation == generation &&
                now.deviceNodeId == device && now.sessionResetEpoch == epoch && CloudFileHandoff.authorityEpoch == authority
        }
    }

    /** The tap on a transfer notification. If the list cannot be opened, nothing happens. */
    private suspend fun openWantedCloudTransfers() {
        val connected = withTimeoutOrNull(60_000) { cloud.state.first { PinnedOnionAnchor.of(it) != null } } != null
        if (connected) lifecycle.withResumed {
            val owner = cloudFilesOwner(cloud.state.value)
            if (canPrepareRemoteTerminal() && owner()) {
                viewLocal = false
                viewChosen = true
                window.dodRoute = null
                window.closeOperatorCommands()
                window.hideTemporaryChat()
                cloudLibrary = cloudLibrary.close()
                cloudAssistant = null
                preparePrivateWindow()
                window.openFilesAt(application as HarwApplication, cloud, owner, null, null)
            }
        }
        window.transfersWanted = false
    }

    /** Untrusted, and consumed here. Workspace checks the UIA, the profile and the vault before a room opens. */
    private fun handleReminderLink(intent: Intent) {
        val visit = LocalUiaReminderLinks.read(intent)
        intent.action = null
        intent.data = null
        intent.replaceExtras(Bundle())
        if (visit == null) return
        preparePrivateWindow()
        closeExternalSurfaces()
        window.dodRoute = null
        window.select(null)
        window.selectProject(null)
        window.localUiaOpening.reminder = visit
    }

    private fun handleSessionAlertLink(intent: Intent) {
        val visit = sessionAlertLinks.consume(intent.dataString) ?: return
        val target = visit.target
        val local = target.id.scope.backend == SessionHomeBackend.Local
        val state = (if (local) onDevice else cloud).state.value
        if (visit.current(sessionAlertDirectory(state)) && window.selectAlertSession(target.id)) {
            viewLocal = local
            window.dodRoute = null
            closeExternalSurfaces()
        }
    }

    private fun handleWorkspaceLink(intent: Intent) {
        if (intent.requestsUpdate()) {
            intent.removeExtra(ExtraOpenUpdate)
            if (window.remoteTerminal == null) showUpdateRequest() else openUpdateAfterUnlock = true
            return
        }
        val uri = intent.data
        if (uri != null && uri.scheme == "harw" && uri.host == "profile") {
            // Rückweg der Admin-Einrichtung: unvertraute Eingabe, geprüft in installAdminProfile.
            val req = try { uri.getQueryParameter("req") } catch (_: Exception) { null }
            val data = try { uri.getQueryParameter("data") } catch (_: Exception) { null }
            intent.data = null
            cloud.installAdminProfile(req, data) { startConnection() }
            return
        }
        val link = linkFromIntent(intent)
        intent.removeExtra(HarwConnectionService.ExtraOpenSession)
        if (link == null) return
        intent.data = null
        val source = connection.state.value
        val other = if (connection === cloud) onDevice.state.value else cloud.state.value
        if (!link.visibleOn(source, other)) return
        viewChosen = true
        viewLocal = source.local
        window.dodRoute = null
        window.hideTemporaryChat()
        window.openLink(link)
        window.linkOpened = true
    }

    private fun handleDodLink(intent: Intent) {
        val route = dodAlertLinks.consume(intent.dataString) ?: return
        if (route.scope == null || !route.current(dodAlertScope(cloud.state.value))) return
        preparePrivateWindow()
        window.hideTemporaryChat()
        window.dodRoute = route
    }

    @Composable
    private fun DodDestinationOverlay() {
        val route = window.dodRoute?.takeIf { it.scope != null } ?: return
        val state by cloud.state.collectAsState()
        val active = dodAlertScope(state)
        if (!route.current(active)) {
            LaunchedEffect(route) { if (window.dodRoute == route) window.dodRoute = null }
            return
        }
        // Outside the dialog, which has its own saved state.
        val sections = rememberDodSectionState(route)
        DisposableEffect(route.visit) { onDispose { dodAuthorization.cancel() } }
        fun close() { if (window.dodRoute == route) window.dodRoute = null }
        Dialog(
            onDismissRequest = ::close,
            properties = DialogProperties(usePlatformDefaultWidth = false, dismissOnClickOutside = false),
        ) {
            Surface(Modifier.fillMaxSize()) {
                Column(
                    Modifier.fillMaxSize().dodSwipe(route.visit) { sections.swipe(it) }
                        .windowInsetsPadding(WindowInsets.safeDrawing),
                ) {
                    HarwHeader(title = stringResource(R.string.workspace_security_center), onBack = ::close) { ConnectionBadge(state) }
                    DodScreen(cloud, state, dodAuthorization, route, sections, Modifier.weight(1f), startLocal = ::startLocalChatHost) {
                        window.dodRoute == route && route.current(dodAlertScope(cloud.state.value)) &&
                            !isFinishing && lifecycle.currentState == Lifecycle.State.RESUMED
                    }
                }
            }
        }
    }

    override fun onDestroy() {
        window.pauseRemoteTerminal(terminalPresentation)
        if (isFinishing) window.retireRemoteTerminal()
        window.retireOperatorCommands()
        window.discardPreparedCloudFiles()
        cloudLibrary = CloudLibraryNavigation()
        cloudAssistant = null
        libraryPick = null
        libraryPickUia = null
        libraryPhoto = null
        closeAssistantDev()
        startupAuth?.close()
        startupAuth = null
        deferredLink = null
        personalAlert = null
        approvalAuthorization.cancel()
        dodAuthorization.cancel()
        stepUpAuthorization.cancel()
        getSharedPreferences(UI_PREFS, MODE_PRIVATE).unregisterOnSharedPreferenceChangeListener(themeListener)
        super.onDestroy()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putBoolean(SelectedLocalBackendKey, viewLocal)
        outState.putString(WindowOwnerKey, if (restoringWindow) restoringOwner else connection.state.value.windowOwnerKey())
        outState.putBoolean("home.backend.chosen", viewChosen)
        outState.putBoolean(AwaitingCredentialKey, approvalAuthorization.awaitingCredential)
        super.onSaveInstanceState(outState)
    }

    @Composable
    private fun Workspace() {
        val cloudState by cloud.state.collectAsState()
        if (assistantDev != null) SideEffect { cloud.endpointAccess.stopAll() }
        else if (viewLocal) SideEffect { cloud.endpointAccess.enterLocalView() }
        val personalSelections by cloud.personalUiaSelections.collectAsState()
        var homeMenuExpanded by rememberSaveable { mutableStateOf(false) }
        val localState by onDevice.state.collectAsState()
        // Capture the concrete backend for this composition and its disposal callbacks.
        val connection = this.connection
        // Read the selected backend's actual state immediately. A flow switch
        // can otherwise expose the previous backend until the first collection.
        val state = if (connection === onDevice) localState else cloudState
        if (restoringWindow) {
            LaunchedEffect(state.setupPending, state.windowOwnerKey(), window.alertTarget) {
                if (!state.setupPending) {
                    if (window.alertTarget == null && !windowCanRestore(restoringOwner, state)) {
                        window.select(null)
                        window.selectProject(null)
                    }
                    restoringWindow = false
                    restoringOwner = null
                }
            }
            return
        }
        // A newly selected server can publish before this Activity's collector
        // discards the old bare session IDs. Never mount that interim window.
        val sourceCurrent = window.sourceEpochIsCurrent(cloudState.sessionResetEpoch)
        val selectedSourceCurrent = state.local || sourceCurrent
        val newChatSourceCurrent = window.newChat?.local == true || sourceCurrent
        val sessionId = window.sessionId.takeIf { selectedSourceCurrent }
        val projectKey = window.projectKey.takeIf { selectedSourceCurrent }
        val alertTarget = window.alertTarget.takeIf { selectedSourceCurrent }
        if (alertTarget != null) {
            val source = if (alertTarget.scope.backend == SessionHomeBackend.Local) localState else cloudState
            if (sessionAlertDirectory(source)?.authorizes(alertTarget) != true) {
                // Never show or attach to a matching bare ID in the other directory.
                LaunchedEffect(alertTarget, source.generation) {
                    if (window.alertTarget == alertTarget) window.select(null)
                }
                return
            }
        }
        var settingsRouteName by rememberSaveable { mutableStateOf<String?>(null) }
        val settingsRoute = settingsRouteName?.let { runCatching { SettingsRoute.valueOf(it) }.getOrNull() }
        // Local or Cloud holds for the whole visit, also after a tap has switched the tab.
        var personalUiaLocal by rememberSaveable { mutableStateOf(false) }
        var startVisit by rememberSaveable { mutableStateOf(AssistantStartVisit.None) }
        // True while the user is choosing the assistant for the start.
        var assistantSetup by rememberSaveable { mutableStateOf(false) }
        // True while a page is open that System setup led to. Back then returns there.
        var fromSystemSetup by rememberSaveable { mutableStateOf(false) }
        // The page of what runs now. It never stays below another page.
        var monitorOpen by rememberSaveable { mutableStateOf(false) }
        fun openSettings(route: SettingsRoute?) {
            monitorOpen = false
            if (route != SettingsRoute.PersonalUia) {
                cancelLocalUiaOpen()
                startVisit = AssistantStartVisit.None
            }
            if (route != SettingsRoute.Connection && route != SettingsRoute.AssistantCloud &&
                route != SettingsRoute.AssistantLocal && route != SettingsRoute.Uias
            ) assistantSetup = false
            if (route == null || route == SettingsRoute.Hub || route == SettingsRoute.SystemSetup ||
                route == SettingsRoute.PersonalUia
            ) fromSystemSetup = false
            // An unused question must not reach a chat that is opened later.
            window.setupQuestion.clear()
            window.assistantStart = null
            settingsRouteName = route?.name
        }
        fun openPersonalUia(from: PersonalUiaEntryPoint) {
            cancelLocalUiaOpen()
            startVisit = AssistantStartVisit.None
            personalUiaLocal = personalUiaOpensLocal(from, viewLocal, cloud.state.value.profile != null)
            // A reminder names its own UIA. The configured one must not open first.
            window.localUiaOpening.autoOpen = personalUiaLocal && from != PersonalUiaEntryPoint.Reminder
            openSettings(SettingsRoute.PersonalUia)
        }
        fun openOverviewSession(id: String, visit: OverviewVisit) {
            val current = if (visit.local) onDevice else cloud
            if (isFinishing || lifecycle.currentState != Lifecycle.State.RESUMED ||
                (settingsRouteName !in listOf(SettingsRoute.Jobs.name, SettingsRoute.Agents.name) &&
                    !(monitorOpen && settingsRouteName == null)) ||
                current.state.value.overviewVisit() != visit
            ) return
            // A cloud-only window and a local row may have the same session ID.
            window.select(null)
            window.selectProject(null)
            window.dodRoute = null
            viewChosen = true
            viewLocal = visit.local
            openSettings(null)
            window.select(id)
        }
        val alert = personalAlert
        LaunchedEffect(alert) {
            if (alert != null && personalAlert === alert) {
                if (alert.current(cloud) && (startupPin == null || startupAuthenticated)) {
                    openPersonalUia(PersonalUiaEntryPoint.Alert)
                } else personalAlert = null
            }
        }
        val savedAlert = window.savedUiaAlert
        LaunchedEffect(savedAlert) {
            if (savedAlert == null) return@LaunchedEffect
            lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
            val open = cloud.openSavedPersonalUiaAlert(savedAlert)
            if (window.savedUiaAlert != savedAlert) return@LaunchedEffect
            window.savedUiaAlert = null
            if (!open || (startupPin != null && !startupAuthenticated)) return@LaunchedEffect
            preparePrivateWindow()
            closeExternalSurfaces()
            window.dodRoute = null
            // An unfinished message keeps its page.
            if (cloud.personalUiaReceipts.value.isEmpty()) window.uiaAlertVisits++
            openPersonalUia(PersonalUiaEntryPoint.Alert)
        }
        // A file result may arrive behind the startup PIN. Return to the same
        // profile after unlocking. Opening a document never confirms its pin.
        LaunchedEffect(window.workspacePick.selected) {
            val file = window.workspacePick.selected ?: return@LaunchedEffect
            if (!viewLocal && file.owner == cloud.state.value.endpointAnchor()) openSettings(SettingsRoute.Hub)
            else window.workspacePick.clear()
        }
        LaunchedEffect(window.statusHubFile.item) {
            if (window.statusHubFile.item != null) {
                if (window.statusHubFile.source === cloud.state.value) openSettings(SettingsRoute.Connection)
                else window.statusHubFile.clear()
            }
        }
        val export = window.workExport.request
        LaunchedEffect(export, export?.document, personalSelections.selectedSlot, cloudState.generation) {
            if (export != null && export.document != null && window.workExport.request === export) {
                if (export.current(cloud)) openPersonalUia(PersonalUiaEntryPoint.WorkExport)
                else window.workExport.clear(export)
            }
        }
        val jobFile = window.jobImport.request
        LaunchedEffect(jobFile, jobFile?.document, personalSelections.selected, cloudState.generation) {
            if (jobFile != null && jobFile.document != null && window.jobImport.request === jobFile) {
                if (jobFile.currentJob(cloud)) openPersonalUia(PersonalUiaEntryPoint.JobImport)
                else window.jobImport.clear(jobFile)
            }
        }
        val localDocument = window.personalDocument.ticket
        LaunchedEffect(localDocument, localDocument?.uri) {
            if (localDocument != null && window.personalDocument.ticket === localDocument &&
                localDocument.uri != null && localDocument.current(cloud)
            ) {
                openPersonalUia(PersonalUiaEntryPoint.Document)
            }
        }
        LaunchedEffect(localDocument, personalSelections.selected, cloudState.generation) {
            if (localDocument != null && window.personalDocument.ticket === localDocument) {
                if (localDocument.current(cloud)) kotlinx.coroutines.delay(localDocument.remaining())
                window.personalDocument.clear(localDocument)
            }
        }
        var devProfile by remember { mutableStateOf<LocalUiaProfile?>(null) }
        val app = application as HarwApplication
        val cloudProfile = cloudState.profile
        val cloudGeneration = cloudState.generation
        val cloudEligible = !viewLocal && cloudState.online && !cloudState.stopping &&
            cloudProfile != null && cloudGeneration != null
        val fileAuthorityEpoch = CloudFileHandoff.authorityEpoch
        val fileOwner = remember(cloudProfile, cloudGeneration, cloudState.deviceNodeId, cloudState.sessionResetEpoch, fileAuthorityEpoch) {
            cloudFilesOwner(cloudState)
        }
        val fileBrowser = window.cloudFiles
        val filesOnline = cloudState.online && cloudState.activeRoute == ConnectionRoute.ONION
        LaunchedEffect(fileOwner, filesOnline, fileBrowser) {
            if (filesOnline && fileBrowser == null) lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                if (canPrepareRemoteTerminal()) window.prepareCloudFiles(app, cloud, fileOwner)
                awaitCancellation()
            }
        }
        if (fileBrowser != null && !viewLocal && fileBrowser.ownerCurrent()) {
            SideEffect { preparePrivateWindow() }
            val folderTerminal = remember(fileBrowser) {
                CloudFolderTerminal(
                    probe = { cloudTerminalBlock(cloud.pinnedOnionAccess(), it) },
                    open = { sourceId, directory ->
                        if (!viewLocal && canPrepareRemoteTerminal() && fileBrowser.ownerCurrent()) {
                            val access = cloud.pinnedOnionAccess()
                            val service = terminalService.value
                            if (access != null && service != null) {
                                preparePrivateWindow()
                                window.openTerminalIn(
                                    service, access, terminalPresentation, hasWindowFocus(), sourceId, directory,
                                )
                            }
                        }
                    },
                )
            }
            CloudFilesScreen(fileBrowser, approvalAuthorization, folderTerminal, onBack = window::leaveCloudFiles)
            return
        }
        LaunchedEffect(fileBrowser, viewLocal) {
            if (fileBrowser != null && (viewLocal || !fileBrowser.ownerCurrent())) window.closeCloudFiles()
        }
        fun openCloudFiles() {
            if (viewLocal || !fileOwner()) return
            preparePrivateWindow()
            window.openCloudFiles(app, cloud, fileOwner)
        }
        fun openOperatorCommands() {
            if (viewLocal || !canPrepareRemoteTerminal() || window.newChat != null) return
            val access = cloud.pinnedOnionAccess() ?: return
            preparePrivateWindow()
            window.openOperatorCommands(access, ::canPrepareRemoteTerminal, commandTemplates)
        }
        fun openRemoteTerminal() {
            if (viewLocal || !canPrepareRemoteTerminal() || window.newChat != null) return
            val access = cloud.pinnedOnionAccess() ?: return
            val service = terminalService.value ?: return
            preparePrivateWindow()
            window.openRemoteTerminal(service, access, terminalPresentation, hasWindowFocus())
        }
        var availableCloudAssistant by remember(cloudEligible, cloudProfile, cloudGeneration) {
            mutableStateOf<CloudAssistantTarget?>(null)
        }
        LaunchedEffect(cloudEligible, cloudProfile, cloudGeneration) {
            if (!cloudEligible || cloudProfile == null || cloudGeneration == null) return@LaunchedEffect
            while (true) {
                // Only checks the local negotiated grant, not server status or contents.
                availableCloudAssistant = try {
                    val previous = availableCloudAssistant
                    if (previous != null && cloud.cloudAssistantTargetCurrent(previous)) previous
                    else cloud.cloudAssistantTarget(cloudProfile, cloudGeneration)
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    null
                }
                delay(1_000)
            }
        }
        var availableCloudLibrary by remember(cloudEligible, cloudProfile, cloudGeneration) {
            mutableStateOf<GatewayLibraryTarget?>(null)
        }
        LaunchedEffect(cloudEligible, cloudProfile, cloudGeneration) {
            if (!cloudEligible || cloudProfile == null || cloudGeneration == null) return@LaunchedEffect
            while (true) {
                // This probes only the negotiated native capability, never Library contents.
                availableCloudLibrary = try {
                    cloud.cloudLibraryScope()?.let { GatewayLibraryTarget(cloudProfile, cloudGeneration, it) }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    null
                }
                delay(1_000)
            }
        }
        LaunchedEffect(availableCloudLibrary, cloudLibrary.visit) {
            cloudLibrary = cloudLibrary.retain(availableCloudLibrary)
        }
        if (cloudLibrary.visit != null && !cloudLibrary.resumed) {
            // Clear the protected composition while Android owns the picker.
            // Do not activate Home auto-navigation behind the external UI.
            Box(Modifier.fillMaxSize())
            return
        }
        val openLibrary = cloudLibrary.visible
        if (openLibrary != null && openLibrary.target == availableCloudLibrary) {
            val target = openLibrary.target
            CloudLibraryScreen(
                connection = cloud,
                device = onDevice,
                scope = target.scope,
                stillOpen = {
                    cloudLibrary.visible === openLibrary && currentCloudLibraryTarget(target) &&
                        !isFinishing && lifecycle.currentState == androidx.lifecycle.Lifecycle.State.RESUMED
                },
                server = serverProfileLabel(target.profile.label),
                photo = cloudLibrary.photo,
                pickerBusy = cloudLibrary.request != null,
                onPick = { revision -> pickCloudLibraryPhoto(openLibrary, revision) },
                onConsumePhoto = { picked ->
                    if (!currentCloudLibraryTarget(target)) false else {
                        val before = cloudLibrary
                        val after = before.consume(openLibrary, picked)
                        if (after === before) false else {
                            cloudLibrary = after
                            true
                        }
                    }
                },
                onBack = { cloudLibrary = cloudLibrary.close() },
            )
            return
        }
        val openCloudAssistant = cloudAssistant
        LaunchedEffect(openCloudAssistant, availableCloudAssistant) {
            if (openCloudAssistant != null && openCloudAssistant !== availableCloudAssistant &&
                cloudAssistant === openCloudAssistant
            ) cloudAssistant = null
        }
        if (openCloudAssistant != null && openCloudAssistant === availableCloudAssistant) {
            CloudAssistantScreen(
                openCloudAssistant, cloud, cloudState,
                onOpenSession = open@{ id ->
                    val current = cloud.state.value
                    val profile = current.sessionSourceKey() ?: return@open false
                    val valid = cloudAssistant === openCloudAssistant && !viewLocal && !isFinishing &&
                        lifecycle.currentState == androidx.lifecycle.Lifecycle.State.RESUMED &&
                        current.profile == openCloudAssistant.profile && current.online &&
                        current.generation == openCloudAssistant.generation &&
                        current.sessionSummariesGeneration == openCloudAssistant.generation &&
                        current.sessions.asSequence().take(CloudAssistantSummaryLimit).any { it.sessionId == id }
                    if (valid && SessionIdPattern.matches(id) && window.selectCloudSession(id, profile)) {
                        cloudAssistant = null
                        true
                    } else false
                },
                onBack = { cloudAssistant = null },
            )
            return
        }
        val cloudOnly = window.cloudOnlyProfile.takeIf { sourceCurrent }
        val cloudOnlyMatches = cloudOnly == null || cloudState.sessionSourceKey() == cloudOnly
        if (!cloudOnlyMatches) {
            LaunchedEffect(cloudOnly, cloudProfile, cloudState.setupPending) {
                if (!cloudState.setupPending) window.select(null)
            }
            HarwHeader(title = stringResource(R.string.l10n_connection_cloud_session), onBack = { window.select(null) }) { }
            return
        }
        val needsLocalProfile = viewLocal || settingsRoute == SettingsRoute.PinBiometrics
        LaunchedEffect(viewLocal, needsLocalProfile, localState.online, localState.generation) {
            devProfile = null
            if (!viewLocal || !localState.online) closeAssistantDev()
            if (!localState.online) PrivateAssistantAttemptAdmission.cancelOnProfileChange(null)
            if (!BuildConfig.LOCAL_UIA || !needsLocalProfile || !localState.online) return@LaunchedEffect
            while (true) {
                val native = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                    LocalUiaDevCapability.current(app)
                }
                PrivateAssistantAttemptAdmission.cancelOnProfileChange(native)
                val opened = assistantDev
                if (opened != null && native != opened.profile) {
                    libraryPhoto = null
                    closeAssistantDev()
                }
                devProfile = native
                kotlinx.coroutines.delay(750)
            }
        }
        val localUiaOpening = window.localUiaOpening
        val localUiaRequest = localUiaOpening.pending
        LaunchedEffect(
            localUiaRequest, localState.online, localState.hasConnection, localState.stopping,
            localState.canSetUp, localState.phase, devProfile,
        ) {
            val request = localUiaRequest ?: return@LaunchedEffect
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                while (true) {
                    val profile = devProfile.takeIf { viewLocal }
                    val host = onDevice.state.value.localUiaOpenHost(profile?.key)
                    when (val step = localUiaOpening.next(request, host, SystemClock.elapsedRealtime())) {
                        is LocalUiaOpenStep.Wait -> if (step.ms == null) awaitCancellation() else delay(step.ms)
                        is LocalUiaOpenStep.Stop -> {
                            // A reminder from another profile leads to the normal start screen.
                            if (request.epoch != null && step.problem == LocalUiaOpenProblem.ProfileChanged) openSettings(null)
                            else stopLocalUiaOpen(request, step.problem)
                        }
                        LocalUiaOpenStep.Open -> {
                            val epoch = if (request.epoch == null || profile == null) request.epoch
                                else withContext(Dispatchers.IO) { LocalUiaVaultReset.epoch(app, profile.key) }
                            // The host can change during that read. Then the next round decides.
                            if (profile != null && localUiaOpening.pending === request && devProfile == profile && viewLocal) {
                                if (epoch == request.epoch) enterLocalUia(request, profile) else openSettings(null)
                            }
                        }
                    }
                }
            }
        }
        val pickedLibraryPhoto = libraryPhoto
        LaunchedEffect(pickedLibraryPhoto, viewLocal, localState.online, localState.generation) {
            val picked = pickedLibraryPhoto ?: return@LaunchedEffect
            if (!viewLocal || !localState.online || !BuildConfig.LOCAL_UIA) {
                if (libraryPhoto === picked) libraryPhoto = null
                return@LaunchedEffect
            }
            val current = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                LocalUiaDevCapability.current(app)
            }
            if (libraryPhoto !== picked) return@LaunchedEffect
            if (current != picked.request.profile) {
                libraryPhoto = null
                return@LaunchedEffect
            }
            if (assistantDev == null) {
                preparePrivateWindow()
                assistantStartsInLibrary = true
                assistantDev = LocalUiaVaultReset.open(app, picked.request.profile, uia = libraryPickUia)
                libraryPickUia = null
            }
        }
        assistantDev?.let { assistant ->
            val handoff = PrivateLibraryGallery(
                pending = pickedLibraryPhoto?.takeIf { it.request.profile == assistant.profile },
                request = { vault, revision -> pickPrivateLibraryPhoto(assistant, vault, revision) },
                consume = { expected ->
                    if (assistantDev !== assistant || libraryPhoto !== expected || !viewLocal) false else {
                        libraryPhoto = null
                        true
                    }
                },
            )
            CompositionLocalProvider(LocalPrivateLibraryGallery provides handoff) {
                LocalUiaDevScreen(
                    assistant,
                    onBack = {
                        libraryPhoto = null
                        closeAssistantDev()
                        // The app started in this room, so Back leads to the normal home.
                        if (startVisit == AssistantStartVisit.Phone) openSettings(null)
                    },
                    startInLibrary = assistantStartsInLibrary,
                    workHostState = localState,
                    workConnection = onDevice,
                    cloudWorkHostState = cloudState,
                    cloudWorkConnection = cloud,
                    ownerStillCurrent = {
                        assistantDev === assistant && viewLocal && !isFinishing &&
                            lifecycle.currentState == androidx.lifecycle.Lifecycle.State.RESUMED
                    },
                    authorizingWorkApproval = approvalAuthorization.busy,
                    onRespondWork = { link, id, generation, response, stillOpen ->
                        authenticateLocalUiaWorkResponse(assistant, link, id, generation, response, stillOpen)
                    },
                    roomExtras = { extras, tools -> LocalUiaBookPanel(extras, tools) },
                )
            }
            legacyLocalWorkHandoff?.let { handoff ->
                AlertDialog(
                    onDismissRequest = {
                        if (legacyLocalWorkHandoff === handoff) legacyLocalWorkHandoff = null
                    },
                    title = { Text(stringResource(R.string.chat_local_uia_handoff_open)) },
                    text = { Text(stringResource(R.string.chat_local_uia_legacy_handoff)) },
                    confirmButton = {
                        TextButton(onClick = {
                            if (legacyLocalWorkHandoff === handoff) {
                                legacyLocalWorkHandoff = null
                                handoff()
                            }
                        }) { Text(stringResource(R.string.chat_local_uia_handoff_open)) }
                    },
                    dismissButton = {
                        TextButton(onClick = {
                            if (legacyLocalWorkHandoff === handoff) legacyLocalWorkHandoff = null
                        }) { Text(stringResource(R.string.common_cancel)) }
                    },
                )
            }
            return
        }
        val canOpenAssistant = showLocalUiaDev(BuildConfig.LOCAL_UIA, viewLocal && localState.online, devProfile)
        fun openLocalPrivate(library: Boolean) {
            val profile = devProfile ?: return
            if (!canOpenAssistant || !viewLocal || !localState.online) return
            // Protect the task snapshot after navigating back too, unless
            // the user explicitly opted out in the display settings.
            preparePrivateWindow()
            assistantStartsInLibrary = library
            assistantDev = LocalUiaVaultReset.open(app, profile)
        }
        fun openCloudPrivate() {
            val target = availableCloudAssistant ?: return
            val current = cloud.state.value
            if (viewLocal || assistantDev != null || !current.online || current.stopping ||
                current.profile != target.profile || current.generation != target.generation
            ) return
            preparePrivateWindow()
            cloudAssistant = target
        }
        fun openCloudLibrary() {
            val target = availableCloudLibrary ?: return
            if (!currentCloudLibraryTarget(target) || assistantDev != null || cloudAssistant != null) return
            val before = cloudLibrary
            val opened = before.open(target)
            if (opened === before) return
            preparePrivateWindow()
            cloudLibrary = opened
        }
        val homeUiaLocal = personalUiaOpensLocal(PersonalUiaEntryPoint.Home, viewLocal, cloudState.profile != null)
        var localUiaName by remember { mutableStateOf<String?>(null) }
        // The settings pages can change the choice, so read it again when they close.
        LaunchedEffect(homeUiaLocal, settingsRouteName == null) {
            if (homeUiaLocal && settingsRouteName == null) {
                localUiaName = (readLocalAssistant(app) as? LocalAssistantChoice.Ready)?.name
            }
        }
        val unnamedUia = stringResource(R.string.personal_uia_unnamed_local_definition)
        val shortcuts = if (sessionId == null) {
            homeShortcuts(
                state.online, state.canCreate, state.creating,
                privateLibrary = canOpenAssistant,
                localAssistant = canOpenAssistant,
                canPrepareLocalChat = localState.canStartLocalChatHost(),
                selectedPersonalUiaName = if (homeUiaLocal) localUiaName?.ifBlank { unnamedUia }
                    else personalSelections.selected?.nameFor(personalUiaSource(cloudState)),
                selectedPersonalUiaBadge = if (homeUiaLocal) null
                    else visiblePersonalUiaBadge(personalSelections.selected?.inbox),
                selectedPersonalUiaMode = if (homeUiaLocal) AssistantMode.PrivateLocal else AssistantMode.Persistent,
                viewingLocal = viewLocal,
                cloudLibrary = availableCloudLibrary != null, cloudFiles = fileOwner(),
                operatorCommands = PinnedOnionAnchor.of(cloudState) != null,
                remoteTerminal = PinnedOnionAnchor.of(cloudState) != null,
            )
        } else emptyList()
        // Automatisch verbinden: beim Start, nach Fehlern (mit Pause) und wenn ein Profil neu hinzukommt.
        LaunchedEffect(cloudState.profileVisit(), cloudState.phase, cloudState.stopping, cloudState.hasConnection) {
            val eligible = cloudState.profileReady && !cloudState.hasConnection && !cloudState.stopping &&
                cloudState.phase in setOf(ConnectionPhase.DISCONNECTED, ConnectionPhase.FAILED) &&
                readAutoConnect(this@MainActivity) && !readManualDisconnect(this@MainActivity)
            if (eligible) lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                if (cloudState.phase == ConnectionPhase.FAILED) kotlinx.coroutines.delay(20_000)
                val current = cloud.state.value
                if (!isFinishing && current.profileVisit() == cloudState.profileVisit() && current.profileReady &&
                    !current.hasConnection && !current.stopping &&
                    current.phase in setOf(ConnectionPhase.DISCONNECTED, ConnectionPhase.FAILED) &&
                    readAutoConnect(this@MainActivity) && !readManualDisconnect(this@MainActivity)
                ) startConnection()
            }
        }
        var connectingFromSetup by rememberSaveable { mutableStateOf(false) }
        var connectingLocalFromSetup by rememberSaveable { mutableStateOf(false) }
        var firstRunDone by remember { mutableStateOf(readFirstRunDone(this@MainActivity)) }
        fun finishFirstRun() {
            firstRunDone = true
            markFirstRunDone(this@MainActivity)
        }
        // Only a shown first start is returned to. The local host can come online meanwhile and open Home.
        var firstRunShown by rememberSaveable { mutableStateOf(false) }
        fun firstRunOpen() = firstRunShown && !firstRunDone && cloud.state.value.profile == null
        fun leaveSystemSetup() = openSettings(if (firstRunOpen()) null else SettingsRoute.Hub)
        fun leaveSetupTarget() = openSettings(when {
            fromSystemSetup -> SettingsRoute.SystemSetup
            firstRunOpen() -> null
            else -> SettingsRoute.Hub
        })
        // A late connection result must not close the newly opened page.
        fun openPersonalUiaPage(from: PersonalUiaEntryPoint) {
            connectingFromSetup = false
            connectingLocalFromSetup = false
            openPersonalUia(from)
        }
        fun openAssistant(local: Boolean, visit: AssistantStartVisit = AssistantStartVisit.None) {
            connectingFromSetup = false
            connectingLocalFromSetup = false
            cancelLocalUiaOpen()
            personalUiaLocal = local
            window.localUiaOpening.autoOpen = local && visit != AssistantStartVisit.Choose
            startVisit = visit
            openSettings(SettingsRoute.PersonalUia)
        }
        fun setUpWithAssistant(local: Boolean) {
            openAssistant(local)
            // Opening a page drops the previous question, so the new one comes last.
            window.setupQuestion.offer(getString(R.string.system_setup_question), local)
        }
        fun leaveAssistantSettings(local: Boolean) {
            if (assistantSetup) openAssistant(local) else leaveSetupTarget()
        }
        val start = window.assistantStart
        val landingSource = cloudState.assistantLandingSource()
        val landingScope = cloudState.cloudUiaScope()
        LaunchedEffect(start, landingSource, landingScope) {
            if (start == null) return@LaunchedEffect
            // Something else is open already, or the first run comes first.
            fun taken() = settingsRouteName != null || monitorOpen || viewChosen || window.sessionId != null ||
                window.projectKey != null || window.alertTarget != null || window.newChat != null ||
                window.dodRoute != null || window.cloudFiles != null || window.operatorCommands != null ||
                window.remoteTerminal != null || personalAlert != null || window.savedUiaAlert != null ||
                localUiaOpening.reminder != null ||
                localUiaOpening.pending != null || assistantDev != null || cloudAssistant != null ||
                cloudLibrary.visit != null || (landingSource == AssistantLandingSource.Unpaired && !firstRunDone)
            lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
            val preference = readAssistantStartPreference(app)
            val selection = readAssistantSelection(app, assistantStartSide(preference, landingSource), landingScope)
            lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
            val live = cloud.state.value
            // The effect runs again for a changed source.
            if (window.assistantStart != start || live.assistantLandingSource() != landingSource ||
                live.cloudUiaScope() != landingScope
            ) return@LaunchedEffect
            val target = landingTarget(start, taken(), selection, landingSource, preference)
            if (target == AssistantLandingTarget.Wait) return@LaunchedEffect
            window.assistantStart = null
            when (target) {
                AssistantLandingTarget.ServerChat -> {
                    viewLocal = false
                    openAssistant(local = false, AssistantStartVisit.Server)
                }
                AssistantLandingTarget.PhoneChat -> openAssistant(local = true, AssistantStartVisit.Phone)
                AssistantLandingTarget.Choose -> openAssistant(local = false, AssistantStartVisit.Choose)
                AssistantLandingTarget.Home, AssistantLandingTarget.Wait -> Unit
            }
        }
        val reminder = localUiaOpening.reminder
        LaunchedEffect(reminder) { if (reminder != null) openSettings(null) }
        val phoneUias = localState.localPersonalUiaSource()
        LaunchedEffect(reminder, phoneUias) {
            // On a cold start the phone is not ready yet. The effect runs again when it is.
            if (reminder == null || phoneUias == null) return@LaunchedEffect
            lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
            val listed = onDevice.localPersonalUias()
            val epoch = withContext(Dispatchers.IO) { LocalUiaVaultReset.epoch(app, reminder.profile) }
            if (listed == null && onDevice.state.value.localPersonalUiaSource() != phoneUias) return@LaunchedEffect
            lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
            if (!localUiaOpening.takeReminder(reminder)) return@LaunchedEffect
            val choice = if (BuildConfig.LOCAL_UIA) localUiaReminderChoice(reminder, listed, epoch) else null
            // An outdated reminder leaves the normal start screen.
            if (choice != null) {
                openPersonalUiaPage(PersonalUiaEntryPoint.Reminder)
                openLocalUia(choice, reminder.profile, reminder.epoch)
            }
        }
        var notificationDenied by rememberSaveable { mutableStateOf(false) }
        val projectVisit = state.overviewVisit()
        fun currentProject() = !isFinishing && lifecycle.currentState == Lifecycle.State.RESUMED &&
            projectVisit != null && this@MainActivity.connection === connection &&
            connection.state.value.overviewVisit() == projectVisit && settingsRouteName == null && !monitorOpen &&
            window.dodRoute == null && window.projectKey == projectKey && window.sessionId == sessionId &&
            window.newChat == null
        var newProjectOpen by remember(connection, projectVisit) { mutableStateOf(false) }
        val profilePicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) {
            if (it != null) cloud.importProfile(it)
        }
        var rolloverReview by remember { mutableStateOf<ReviewedOnionRollover?>(null) }
        var rolloverRecovery by remember { mutableStateOf<OnionRolloverRecoveryTarget?>(null) }
        val rolloverPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
            if (uri != null) cloud.reviewOnionRollover(uri) { rolloverReview = it }
        }
        val recoveryPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
            val target = rolloverRecovery
            rolloverRecovery = null
            if (uri != null && target != null) cloud.recoverOnionRollover(target, uri)
        }
        rolloverReview?.let { reviewed ->
            OnionRolloverReviewDialog(reviewed.review, onDismiss = { rolloverReview = null }) {
                rolloverReview = null
                cloud.installOnionRollover(reviewed)
            }
        }
        val enrollmentPicker = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument(JsonMimeType)) {
            if (it != null) cloud.exportEnrollment(it)
        }
        val selectedProfileKey = cloudState.sessionSourceKey()
        var scannerOpen by rememberSaveable { mutableStateOf(false) }
        var enrollmentQr by remember { mutableStateOf<android.graphics.Bitmap?>(null) }
        val cameraPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            if (granted) scannerOpen = true else cloud.reportCameraUnavailable()
        }
        LaunchedEffect(cloudState.deviceNodeId) {
            if (cloudState.deviceNodeId == null) enrollmentQr = null
        }
        enrollmentQr?.let { EnrollmentQrDialog(it, onClose = { enrollmentQr = null }) }
        if (scannerOpen) {
            SideEffect { preparePrivateWindow() }
            QrScanDialog(
                onDismiss = { scannerOpen = false },
                onImport = {
                    scannerOpen = false
                    cloud.importScannedProfile(it)
                },
            )
        }
        var permissionVisit by remember { mutableStateOf<SessionProfileVisit?>(null) }
        val notificationPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
            notificationDenied = !it
            val visit = permissionVisit
            permissionVisit = null
            if (visit != null && visit == cloud.state.value.profileVisit() && !readManualDisconnect(this@MainActivity)) {
                startConnection()
            } else connectingFromSetup = false
        }

        val localOnlyHome = localOnlyHomeAvailable(firstRunDone, localState, cloudState)
        val canShowCloudHome = CloudDirectoryCache.supported() && cloudDirectoryScope(state) != null
        val showSetup = settingsRoute == SettingsRoute.Connection || (
            !localOnlyHome && !canShowCloudHome && sessionId == null && state.sessions.isEmpty() && !state.sessionsLoaded && !state.online &&
                state.phase != ConnectionPhase.RECONNECTING && !(state.local && cloudState.sessionsLoaded)
            )
        // Ohne Cloud-Profil beginnt die Ansicht bei Lokal; die Zuordnung einer geoeffneten Session folgt ihrem Besitzer.
        LaunchedEffect(cloudState.setupPending, cloudState.profile == null) {
            if (!cloudState.setupPending && cloudState.profile == null && !viewChosen) viewLocal = true
            // A paired phone never sees the first start again, even after its profile is removed.
            if (!cloudState.setupPending && cloudState.profile != null && !firstRunDone) finishFirstRun()
        }
        LaunchedEffect(alertTarget) {
            if (alertTarget != null && alert == null) {
                viewChosen = true
                viewLocal = alertTarget.scope.backend == SessionHomeBackend.Local
                openSettings(null)
            }
        }
        LaunchedEffect(window.linkOpened) {
            if (window.linkOpened) {
                window.linkOpened = false
                openSettings(null)
            }
        }
        // Never infer a session's backend from whichever directory loaded first.
        LaunchedEffect(alertTarget, cloudOnly) {
            if (alertTarget == null && cloudOnly != null) {
                viewChosen = true
                viewLocal = false
            }
        }
        val assistantSource = personalUiaSource(cloudState) != null
        LaunchedEffect(cloudState.online, connectingFromSetup, assistantSetup, assistantSource) {
            if (!cloudState.online) return@LaunchedEffect
            // The source check keeps Connection open over the direct route, which lists no assistants.
            if (assistantSetup && settingsRouteName == SettingsRoute.Connection.name &&
                (connectingFromSetup || assistantSource)
            ) {
                connectingFromSetup = false
                openSettings(SettingsRoute.AssistantCloud)
            } else if (connectingFromSetup) {
                openSettings(null)
                connectingFromSetup = false
            }
        }
        LaunchedEffect(localState.online, localState.phase, localState.setupError, connectingLocalFromSetup) {
            if (connectingLocalFromSetup) {
                if (localState.online) {
                    viewChosen = true
                    viewLocal = true
                    window.select(null)
                    window.selectProject(null)
                    openSettings(null)
                    connectingLocalFromSetup = false
                } else if (localState.phase == ConnectionPhase.FAILED || localState.setupError != null) {
                    connectingLocalFromSetup = false
                }
            }
        }
        val observerEpoch = state.sessionResetEpoch
        DisposableEffect(sessionId, selectedProfileKey, connection, observerEpoch) {
            if (sessionId != null) connection.retainSession(sessionId, observerEpoch)
            onDispose { if (sessionId != null) connection.releaseSession(sessionId, observerEpoch) }
        }
        BackHandler(backStep(settingsRoute != null, sessionId, projectKey) != BackStep.Exit) {
            when (backStep(settingsRoute != null, sessionId, projectKey)) {
                BackStep.CloseSettings -> when {
                    assistantSetup && settingsRoute == SettingsRoute.AssistantLocal -> leaveAssistantSettings(local = true)
                    assistantSetup && settingsRoute == SettingsRoute.AssistantCloud -> leaveAssistantSettings(local = false)
                    settingsRoute == SettingsRoute.SystemSetup -> leaveSystemSetup()
                    settingsRoute != null && settingsParent(settingsRoute) == SettingsRoute.Hub -> leaveSetupTarget()
                    else -> openSettings(settingsRoute?.let(::settingsParent))
                }
                BackStep.CloseSession -> window.select(null)
                BackStep.CloseProject -> {
                    window.selectProject(null)
                    connection.closeProject()
                }
                BackStep.Exit -> Unit
            }
        }
        BackHandler(newChatSourceCurrent && window.newChat != null && settingsRoute == null) {
            if (!(if (window.newChat?.local == true) localState else cloudState).creating) window.closeNewChat()
        }
        BackHandler(enabled = monitorOpen && settingsRoute == null) { monitorOpen = false }
        DeviceApprovalHost()
        HostLineApprovalHost()
        DeviceMemoryApprovalHost(window.deviceMemory)
        // Verwalten ist eine Server-Funktion: Hub, Modelle und Befehle sprechen immer mit der Cloud,
        // auch wenn gerade die Lokal-Ansicht offen ist (der On-Device-Host kennt keine Verwaltung).
        val manageRoute = settingsRoute == SettingsRoute.Hub || settingsRoute == SettingsRoute.Models ||
            settingsRoute == SettingsRoute.Providers || settingsRoute == SettingsRoute.Commands ||
            settingsRoute == SettingsRoute.Knowledge
        val manageConnection = if (manageRoute) cloud else connection
        val manageState = if (manageRoute) cloudState else state
        // Step-up-Host: immer ueber allen Zweigen, auch im Hub. Nichts davon ueberlebt Prozesstod.
        manageState.manage.stepUp?.let { stepUp ->
            DisposableEffect(manageConnection, stepUp) {
                onDispose { stepUpAuthorization.cancel() }
            }
            StepUpDialog(
                stepUp = stepUp,
                receivedAt = manageState.manage.stepUpReceivedAt,
                authorizing = stepUpAuthorization.busy || manageState.manage.running == STEPUP_CONFIRM_RUNNING,
                error = manageState.manage.stepUpError,
                onConfirm = {
                    stepUpAuthorization.confirm(stepUp) { error ->
                        when (error) {
                            null -> manageConnection.confirmStepUp(stepUp)
                            STEPUP_CANCELED_TEXT -> Unit
                            else -> manageConnection.noteStepUpError(stepUp, error)
                        }
                    }
                },
                onCancel = { reason ->
                    stepUpAuthorization.cancel()
                    manageConnection.cancelStepUp(stepUp, reason)
                },
            )
        }
        val closedStepUpError = manageState.manage.stepUpError
        if (manageState.manage.stepUp == null && closedStepUpError != null) {
            AlertDialog(
                onDismissRequest = { manageConnection.clearStepUpError() },
                title = { Text(stringResource(R.string.live_change_confirm)) },
                text = { Text(closedStepUpError) },
                confirmButton = { TextButton(onClick = { manageConnection.clearStepUpError() }) { Text(stringResource(android.R.string.ok)) } },
            )
        }
        when {
            monitorOpen && settingsRoute == null -> MonitorScreen(
                cloudState = cloudState,
                cloud = cloud,
                localState = localState,
                local = onDevice,
                activeLocal = viewLocal,
                memory = window.monitorMemory,
                unlocked = { !isFinishing && monitorOpen && (startupPin == null || startupAuthenticated) },
                onStartLocal = { startLocalChatHost() },
                onOpenSession = ::openOverviewSession,
                onProtect = ::preparePrivateWindow,
                onBack = { monitorOpen = false },
            )
            settingsRoute == SettingsRoute.PersonalUia && (startVisit == AssistantStartVisit.Choose ||
                (startVisit == AssistantStartVisit.Server && !assistantSource)) -> {
                fun setUp(preference: AssistantStartPreference, route: SettingsRoute) {
                    writeAssistantStartPreference(this, preference)
                    assistantSetup = true
                    openSettings(route)
                }
                AssistantLandingScreen(
                    status = assistantLandingStatus(
                        startVisit, cloudState, readAutoConnect(this) && !readManualDisconnect(this),
                    ),
                    accessEnded = remember(cloudState.phase, cloudState.deviceNodeId) {
                        knownAccessEnd(this, cloudState)
                    },
                    onSessions = { openSettings(null) },
                    // Leads to the Local tab with its private chats. It opens no room by itself.
                    onPrivateChats = if (BuildConfig.LOCAL_UIA) ({
                        openSettings(null)
                        window.select(null)
                        window.selectProject(null)
                        viewChosen = true
                        viewLocal = true
                        connectingLocalFromSetup = startLocalChatHost()
                        homeMenuExpanded = true
                    }) else null,
                    onConnection = {
                        // With a source already there, the setup would skip Connection and show the list again.
                        if (!assistantSource && (startVisit == AssistantStartVisit.Choose ||
                                landingSource == AssistantLandingSource.Revoked)
                        ) assistantSetup = true
                        openSettings(SettingsRoute.Connection)
                    },
                    onChooseServer = if (landingSource == AssistantLandingSource.Paired) ({
                        setUp(AssistantStartPreference.Server, SettingsRoute.AssistantCloud)
                    }) else null,
                    onChoosePhone = if (BuildConfig.LOCAL_UIA) ({
                        setUp(AssistantStartPreference.Phone, SettingsRoute.AssistantLocal)
                    }) else null,
                    onStartHome = {
                        writeAssistantStartPreference(this, AssistantStartPreference.Home)
                        openSettings(null)
                    },
                    onBack = { openSettings(null) },
                )
            }
            settingsRoute == SettingsRoute.PersonalUia -> {
                // Shown once, the page stays when the connection drops. It holds open receipts and next messages.
                LaunchedEffect(Unit) { if (startVisit == AssistantStartVisit.Server) startVisit = AssistantStartVisit.None }
                SideEffect { preparePrivateWindow() }
                val phone = localState.localPersonalUiaSource()
                var review by remember(phone) { mutableStateOf<LocalUiaDraftReview?>(null) }
                fun currentPicker() = !isFinishing && lifecycle.currentState == Lifecycle.State.RESUMED &&
                    settingsRouteName == SettingsRoute.PersonalUia.name && (startupPin == null || startupAuthenticated) &&
                    phone != null && phone == onDevice.state.value.localPersonalUiaSource()

                key(window.uiaAlertVisits) {
                    CompositionLocalProvider(LocalWatchListConnection provides cloud) {
                        PersonalUiaScreen(
                            connection = cloud,
                            alert = alert,
                            consumeAlert = { if (personalAlert === it) personalAlert = null },
                            openLocal = personalUiaLocal,
                            localConnection = onDevice,
                            localOpening = localUiaOpening,
                            source = personalUiaSource(cloudState),
                            onProtectHistory = ::preparePrivateWindow,
                            workExport = window.workExport,
                            chooseWorkFile = { workFilePicker.launch("harw-owner-work-reference.json") },
                            jobImport = window.jobImport,
                            chooseJobFile = { jobFilePicker.launch(serverProfileImportMimeTypes()) },
                            documentPicker = window.personalDocument,
                            chooseDocument = { personalDocumentPicker.launch(it) },
                            workUnlocked = {
                                !isFinishing && settingsRouteName == SettingsRoute.PersonalUia.name &&
                                    (startupPin == null || startupAuthenticated)
                            },
                            viewingLocal = viewLocal,
                            privateChatAvailable = if (viewLocal) canOpenAssistant else availableCloudAssistant != null,
                            onOpenPrivate = if (viewLocal) ({ openLocalPrivate(false) }) else ::openCloudPrivate,
                            onOpenLocalUia = { if (currentPicker() && review == null) openLocalUia(it, devProfile?.key) },
                            onNewLocalUiaWork = selected@{ uiaId ->
                                if (!currentPicker() || review != null) return@selected
                                review = window.localUiaDraftReview(uiaId)
                                if (review == null && window.openLocalUiaDraft(uiaId)) openSettings(null)
                            },
                            onCancelLocalUia = ::cancelLocalUiaOpen,
                            onOpenSettings = {
                                openSettings(if (personalUiaLocal) SettingsRoute.AssistantLocal else SettingsRoute.AssistantCloud)
                            },
                            onOpenSession = open@{ id ->
                                val current = cloud.state.value
                                val profile = current.sessionSourceKey() ?: return@open false
                                val valid = !personalUiaLocal && !isFinishing && lifecycle.currentState == Lifecycle.State.RESUMED &&
                                    settingsRouteName == SettingsRoute.PersonalUia.name && (startupPin == null || startupAuthenticated) &&
                                    window.newChat == null && personalUiaSource(current) != null &&
                                    current.sessionSummariesGeneration == current.generation &&
                                    current.sessions.any { it.sessionId == id }
                                if (!valid || !SessionIdPattern.matches(id) || !window.selectCloudSession(id, profile)) return@open false
                                window.dodRoute = null
                                viewChosen = true
                                viewLocal = false
                                openSettings(null)
                                true
                            },
                            onBack = { openSettings(null) },
                            onOpenMonitor = { openSettings(null); monitorOpen = true },
                        )
                    }
                }
                review?.let { request ->
                    AlertDialog(
                        onDismissRequest = { review = null },
                        title = { Text(stringResource(R.string.personal_uia_draft_title)) },
                        text = { Text(stringResource(R.string.personal_uia_draft_detail)) },
                        confirmButton = {
                            TextButton(onClick = {
                                if (review !== request || !currentPicker()) return@TextButton
                                review = null
                                if (window.openLocalUiaDraft(request.uiaId, request)) openSettings(null)
                            }) { Text(stringResource(R.string.personal_uia_draft_review)) }
                        },
                        dismissButton = {
                            TextButton(onClick = { review = null }) { Text(stringResource(R.string.directory_cancel)) }
                        },
                    )
                }
            }
            settingsRoute == SettingsRoute.Hub -> {
                SettingsHub(
                    state = manageState,
                    connection = manageConnection,
                    onBack = { openSettings(null) },
                    onOpen = ::openSettings,
                    diagnosticsConnection = connection,
                    diagnosticsLocal = viewLocal,
                    protectDiagnostics = ::preparePrivateWindow,
                    endpointAuthorization = approvalAuthorization,
                    endpointConnection = cloud,
                    endpointDevice = onDevice,
                    workspacePick = window.workspacePick,
                    chooseWorkspaceFile = { document ->
                        when (document) {
                            WorkspaceDocument.Target -> workspaceTargetPicker.launch(arrayOf("*/*"))
                            WorkspaceDocument.PublicPin -> workspacePinPicker.launch("harw-workspace-agent-public.toml")
                        }
                    },
                    localDisconnected = localState.phase in setOf(ConnectionPhase.DISCONNECTED, ConnectionPhase.FAILED)
                        && !localState.stopping,
                    disconnectLocal = {
                        (application as HarwApplication).localAutostart.suppress()
                        onDevice.disconnect()
                    },
                    onOpenEndpointSession = { id ->
                        // A cloud-only window and a local row may have the same session ID.
                        window.select(null)
                        window.selectProject(null)
                        window.dodRoute = null
                        viewChosen = true
                        viewLocal = false
                        openSettings(null)
                        window.select(id)
                    },
                    onOpenEndpointWork = { openSettings(SettingsRoute.Jobs) },
                )
            }
            settingsRoute == SettingsRoute.Terminal -> {
                TerminalSettingsScreen(onBack = { openSettings(SettingsRoute.Hub) })
            }
            settingsRoute == SettingsRoute.Vpn -> {
                VpnSettingsScreen(cloudState, window.vpnAuthorization, onBack = { openSettings(SettingsRoute.Hub) })
            }
            settingsRoute == SettingsRoute.Fleet -> {
                FleetHubScreen(
                    this, app,
                    onBack = { openSettings(SettingsRoute.Hub) },
                    onSessionSourceSelected = selected@{ visit ->
                        if (isFinishing || lifecycle.currentState != Lifecycle.State.RESUMED ||
                            settingsRouteName != SettingsRoute.Fleet.name || cloud.state.value.profileVisit() != visit
                        ) return@selected
                        viewChosen = true
                        viewLocal = false
                        window.select(null)
                        window.selectProject(null)
                        openSettings(SettingsRoute.Connection)
                        connectingFromSetup = true
                        writeManualDisconnect(this, false)
                        try {
                            HarwConnectionService.startSelectedFrom(this, visit)
                        } catch (error: Exception) {
                            connectingFromSetup = false
                            cloud.reportServiceError(error)
                        }
                    },
                )
            }
            settingsRoute == SettingsRoute.PinBiometrics -> {
                PinBiometricsSettings(app, this, devProfile,
                    onBack = ::leaveSetupTarget,
                    onSetupVault = {
                        devProfile?.let { profile ->
                            preparePrivateWindow()
                            viewLocal = true
                            assistantDev = LocalUiaVaultReset.open(app, profile)
                        }
                    },
                )
            }
            settingsRoute == SettingsRoute.Models -> {
                val providerStore = remember {
                    uniffi.harw_mobile_ffi.ProviderStore(filesDir.path, AndroidPlatformKeystore(applicationContext))
                }
                ModelsAndProviders(
                    initialTab = ModelsTab.Cloud,
                    cloudState = manageState,
                    cloudConnection = manageConnection,
                    cloudSessionId = if (manageConnection === connection) sessionId else null,
                    providerStore = providerStore,
                    onBack = { openSettings(SettingsRoute.Hub) },
                    onOpenConnection = { openSettings(SettingsRoute.Connection) },
                    onOpenLocalModels = { openSettings(SettingsRoute.LocalModels) },
                )
            }
            settingsRoute == SettingsRoute.Providers -> {
                val providerStore = remember {
                    uniffi.harw_mobile_ffi.ProviderStore(filesDir.path, AndroidPlatformKeystore(applicationContext))
                }
                ModelsAndProviders(
                    initialTab = ModelsTab.Local,
                    cloudState = manageState,
                    cloudConnection = manageConnection,
                    cloudSessionId = if (manageConnection === connection) sessionId else null,
                    providerStore = providerStore,
                    onBack = ::leaveSetupTarget,
                    onOpenConnection = { openSettings(SettingsRoute.Connection) },
                    onOpenLocalModels = { openSettings(SettingsRoute.LocalModels) },
                )
            }
            settingsRoute == SettingsRoute.Uias -> {
                val uiaStore = remember { uniffi.harw_mobile_ffi.UiaStore(filesDir.path) }
                UiaScreen(uiaStore, onBack = { openSettings(SettingsRoute.AssistantLocal) })
            }
            settingsRoute == SettingsRoute.AssistantLocal -> {
                LocalAssistantSettingsScreen(
                    onBack = { leaveAssistantSettings(local = true) },
                    onManageUias = { openSettings(SettingsRoute.Uias) },
                    onOpenProviders = { openSettings(SettingsRoute.Providers) },
                    onOpenLocalModels = { openSettings(SettingsRoute.LocalModels) },
                )
            }
            settingsRoute == SettingsRoute.AssistantCloud -> {
                CloudUiaSettingsScreen(
                    connection = cloud,
                    onBack = { leaveAssistantSettings(local = false) },
                    onOpenConnection = { openSettings(SettingsRoute.Connection) },
                    onProtect = ::preparePrivateWindow,
                )
            }
            settingsRoute == SettingsRoute.Agents -> {
                AgentsOverviewScreen(
                    cloudState = cloudState,
                    cloud = cloud,
                    localState = localState,
                    local = onDevice,
                    initialTarget = if (cloudState.profile == null) OverviewTarget.Local else OverviewTarget.Cloud,
                    onBack = { openSettings(SettingsRoute.Hub) },
                    onOpenSession = ::openOverviewSession,
                    onOpenUias = { openSettings(SettingsRoute.AssistantLocal) },
                )
            }
            settingsRoute == SettingsRoute.Jobs -> {
                JobsOverviewScreen(
                    cloudState = cloudState,
                    cloud = cloud,
                    localState = localState,
                    local = onDevice,
                    initialTarget = if (cloudState.profile == null) OverviewTarget.Local else OverviewTarget.Cloud,
                    onBack = { openSettings(SettingsRoute.Hub) },
                    onOpenSession = ::openOverviewSession,
                )
            }
            settingsRoute == SettingsRoute.LocalModels -> {
                val modelManager = remember { ModelManager(ModelStore(applicationContext)) }
                ModelsScreen(modelManager, onBack = ::leaveSetupTarget)
            }
            settingsRoute == SettingsRoute.Files -> {
                FilesScreen(onBack = { openSettings(SettingsRoute.Hub) })
            }
            settingsRoute == SettingsRoute.Termux -> {
                TermuxScreen(onBack = { openSettings(SettingsRoute.Hub) })
            }
            settingsRoute == SettingsRoute.Knowledge -> {
                KnowledgeScreen(state = manageState, connection = manageConnection, onBack = { openSettings(SettingsRoute.Hub) })
            }
            settingsRoute == SettingsRoute.Commands -> {
                CommandsScreen(
                    state = manageState,
                    connection = manageConnection,
                    sessionId = null,
                    onBack = { openSettings(SettingsRoute.Hub) },
                    onOpenModels = { openSettings(SettingsRoute.Models) },
                )
            }
            settingsRoute == SettingsRoute.SystemSetup -> {
                SystemSetupScreen(
                    cloudState = cloudState,
                    cloudVerified = personalUiaSource(cloudState)?.let { source ->
                        personalSelections.entries.any { it.nameFor(source) != null }
                    } == true,
                    onBack = ::leaveSystemSetup,
                    onOpen = {
                        openSettings(it)
                        fromSystemSetup = true
                    },
                    onSetUpWithAssistant = ::setUpWithAssistant,
                )
            }
            newChatSourceCurrent && window.newChat != null && settingsRoute != SettingsRoute.Connection -> {
                val draft = window.newChat!!
                val target = if (draft.local) onDevice else cloud
                val targetState = if (draft.local) localState else cloudState
                LaunchedEffect(draft.local, targetState.online, targetState.generation) {
                    if (targetState.online) target.refreshProjects()
                }
                LaunchedEffect(draft.local, cloudState.online, cloudState.generation) {
                    if (!draft.local && cloudState.online) {
                        cloud.refreshManageSupport()
                        cloud.refreshCatalog(null)
                    }
                }
                val fileSlot = ChatFileSlot(ChatFileOwner.of(targetState), draft.draftId, newChat = true)
                fun currentDraft(): Boolean {
                    val live = target.state.value
                    return !live.creating && draft.targets(live.local) &&
                        window.newChat?.draftId == draft.draftId && ChatFileOwner.of(live) == fileSlot.owner
                }
                NewChatScreen(
                    window = window,
                    fileSlot = fileSlot,
                    draft = draft,
                    targetState = targetState,
                    cloudState = cloudState,
                    connection = target,
                    onBack = { if (currentDraft()) window.closeNewChat() },
                    onSwitch = { if (currentDraft()) window.newChatBackend(it) },
                    onProject = { if (currentDraft()) window.newChatProject(it) },
                    onModel = { if (currentDraft()) window.newChatModel(it) },
                    onUia = { if (currentDraft()) window.newChatUia(it) },
                    onEdit = { if (currentDraft()) window.newChatEdit(it) },
                    onAttach = { if (currentDraft()) window.newChatAttach(it) else DraftImageAdd.Refused },
                    onDetach = { if (currentDraft()) window.newChatDetach(it) },
                    onImageError = { if (currentDraft()) window.newChatError(it) },
                    onStartLocal = { startLocalChatHost() },
                    onTemporaryChat = ::openTemporaryChat,
                    onMemoryProfile = { if (currentDraft()) window.newChatMemoryProfile(it) },
                    onSend = {
                        val message = draft.text.trim()
                        val images = draft.images
                        val files = window.chatFiles[fileSlot]
                        val epoch = targetState.generation
                        if (currentDraft() && window.newChat == draft &&
                            (draft.operatorCommandOwner == null || draft.operatorCommandOwner == fileSlot.owner) &&
                            epoch != null && epoch == target.state.value.generation && files.readyFor(epoch) &&
                            (message.isNotBlank() || images.isNotEmpty() || files.isNotEmpty())) {
                            target.startChat(
                                projectKey = draft.projectKey,
                                model = draft.model,
                                uiaId = draft.uiaId,
                                memoryProfile = draft.memoryProfile,
                                opened = opened@{ id, assigned ->
                                    if (window.newChat != draft || window.chatFiles[fileSlot] != files) return@opened
                                    val sessionSlot = ChatFileSlot(fileSlot.owner, id)
                                    window.chatFiles.move(fileSlot, sessionSlot)
                                    window.deviceMemory.move(fileSlot, sessionSlot)
                                    viewChosen = true
                                    viewLocal = draft.local
                                    window.queueFirstMessage(
                                        sessionSlot, message, images.map { it.image },
                                        label = { getString(R.string.library_screen_image_number, it) },
                                    )
                                    window.finishNewChat(id, assigned)
                                },
                                notice = { Toast.makeText(this@MainActivity, it, Toast.LENGTH_LONG).show() },
                            )
                        }
                    },
                )
            }
            // A shown first start stays until it is finished, also when the local host comes online meanwhile.
            (showSetup || (firstRunShown && sessionId == null && projectKey == null)) &&
                settingsRoute == null && cloudState.profile == null && !firstRunDone -> {
                val setup = rememberDeviceSetup()
                val ready = setup.requiredReady
                LaunchedEffect(setup, cloudState.setupPending) {
                    if (cloudState.setupPending || setup == DeviceSetupReading.Loading) return@LaunchedEffect
                    if (ready) {
                        // An existing user goes on to Home. In the middle of the first start its last page stays.
                        markFirstRunDone(this@MainActivity)
                        if (!firstRunShown) firstRunDone = true
                    } else {
                        firstRunShown = true
                    }
                }
                if (cloudState.setupPending || (!firstRunShown && (ready || setup == DeviceSetupReading.Loading))) {
                    Surface(Modifier.fillMaxSize()) {}
                } else FirstRunScreen(
                    ready = ready,
                    onContinue = { openSettings(SettingsRoute.SystemSetup) },
                    onSetUpWithAssistant = if (BuildConfig.LOCAL_UIA && ready) ({
                        finishFirstRun()
                        setUpWithAssistant(true)
                    }) else null,
                    onConnect = { openSettings(SettingsRoute.Connection) },
                    onAssistant = { assistantSetup = true; openSettings(SettingsRoute.Connection) },
                    onProviders = { openSettings(SettingsRoute.Providers) },
                    onLocalModels = { openSettings(SettingsRoute.LocalModels) },
                    onSkip = { finishFirstRun() },
                )
            }
            showSetup -> {
                fun openPersonalUiaFromSetup() {
                    if (isFinishing || lifecycle.currentState != Lifecycle.State.RESUMED ||
                        (startupPin != null && !startupAuthenticated) || settingsRouteName != null ||
                        window.newChat != null || window.sessionId != null ||
                        !canBrowsePersonalUiasFromSetup(onDevice.state.value, cloud.state.value)
                    ) return
                    openPersonalUiaPage(PersonalUiaEntryPoint.Setup)
                }
                // Stored Onion addresses are visible even before the first connection.
                if (cloudState.profile?.onion != null) SideEffect { preparePrivateWindow() }
                ConnectionScreen(
                    state = cloudState,
                    localState = localState,
                    wakeControls = { DodWakeControls(cloud) },
                    notificationDenied = notificationDenied,
                    canGoBack = settingsRoute == SettingsRoute.Connection &&
                        (localOnlyHome || localState.online || cloudState.online || cloudState.sessions.isNotEmpty() ||
                            sessionId != null || fromSystemSetup || firstRunOpen()),
                    onBack = ::leaveSetupTarget,
                    onImport = {
                        profilePicker.launch(serverProfileImportMimeTypes())
                    },
                    statusHubActions = {
                        StatusHubLinkAction(cloud, cloudState, window.statusHubFile) {
                            statusHubFilePicker.launch(serverProfileImportMimeTypes())
                        }
                    },
                    onRolloverImport = {
                        rolloverPicker.launch(serverProfileImportMimeTypes())
                    },
                    onRolloverRecovery = {
                        cloud.prepareOnionRolloverRecovery { target ->
                            rolloverRecovery = target
                            recoveryPicker.launch(serverProfileImportMimeTypes())
                        }
                    },
                    onExport = { enrollmentPicker.launch("harw-device-enrollment.json") },
                    onShowEnrollmentQr = { cloud.showEnrollmentQr { enrollmentQr = it } },
                    scanning = scannerOpen,
                    adminUrlSuggestion = cloudState.profile?.adminUrl ?: cloud.lastAdminUrl().orEmpty(),
                    onAdminSetup = { url ->
                        cloud.startAdminEnrollment(url) { target ->
                            try {
                                startActivity(Intent(Intent.ACTION_VIEW, target).addCategory(Intent.CATEGORY_BROWSABLE))
                            } catch (_: Exception) {
                                Toast.makeText(this, R.string.live_browser_missing, Toast.LENGTH_LONG).show()
                            }
                        }
                    },
                    onScanProfile = {
                        if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                            scannerOpen = true
                        } else {
                            cameraPermission.launch(Manifest.permission.CAMERA)
                        }
                    },
                    onConnect = {
                        connectingFromSetup = true
                        writeManualDisconnect(this@MainActivity, false)
                        if (Build.VERSION.SDK_INT >= 33 && !notificationDenied &&
                            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
                        ) {
                            permissionVisit = cloud.state.value.profileVisit()
                            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
                        } else {
                            startConnection()
                        }
                    },
                    onConnectLocal = {
                        connectingFromSetup = false
                        connectingLocalFromSetup = startLocalChatHost()
                    },
                    onOpenPersonalUia = if (settingsRoute == null && canBrowsePersonalUiasFromSetup(localState, cloudState)) {
                        ::openPersonalUiaFromSetup
                    } else null,
                    onDisconnect = {
                        writeManualDisconnect(this@MainActivity, true)
                        (application as HarwApplication).localAutostart.suppress()
                        cloud.disconnect(); onDevice.disconnect()
                    },
                    onStopFailedCloud = { expected ->
                        if (cloud.stopFailedCloud(expected)) {
                            writeManualDisconnect(this@MainActivity, true)
                            connectingFromSetup = false
                        }
                    },
                    onSelectRoute = cloud::selectRoute,
                    onForgetSetup = cloud::forgetSetup,
                    onRetryCleanup = cloud::retryCleanup,
                    onCheckChatgpt = cloud::refreshChatgptAccount,
                    onChatgptSignIn = cloud::startChatgptSignIn,
                    onChatgptUnlink = cloud::unlinkChatgptAccount,
                    onChatgptCancel = cloud::cancelChatgptBrowser,
                    onDismissPlanNotice = cloud::dismissChatgptPlanNotice,
                    onManageChatgpt = ::openChatgptUsage,
                )
            }
            projectKey == null && sessionId == null -> {
                LaunchedEffect(state.online, state.generation) { if (state.online) connection.refreshProjects() }
                val dodTab = window.dodRoute?.takeIf { it.scope == null }
                val dodSections = dodTab?.let { rememberDodSectionState(it) }
                val homeState = rememberSaveableStateHolder()
                val homeDestination = when {
                    dodTab != null -> HomeDestination.Dod
                    state.local -> HomeDestination.Local
                    else -> HomeDestination.Cloud
                }
                val homeNavigationEnabled = !state.stopping || dodTab != null
                val selectHomeDestination: (HomeDestination) -> Unit = { destination ->
                    if (destination == HomeDestination.Dod) {
                        if (dodTab == null) window.dodRoute = DodRoute(null, inbox = false)
                    } else {
                        if (window.dodRoute == dodTab) window.dodRoute = null
                        viewChosen = true
                        viewLocal = destination == HomeDestination.Local
                    }
                }
                BackHandler(enabled = dodTab != null) {
                    if (window.dodRoute == dodTab) window.dodRoute = null
                }
                HomeShortcutLayout(
                    shortcuts = if (dodTab != null) emptyList() else shortcuts,
                    onPersonalUia = { openPersonalUiaPage(PersonalUiaEntryPoint.Home) },
                    onLocalAssistant = { openLocalPrivate(false) },
                    onLibrary = { openLocalPrivate(true) },
                    onCloudLibrary = ::openCloudLibrary,
                    onCloudFiles = ::openCloudFiles,
                    onOperatorCommands = ::openOperatorCommands,
                    onRemoteTerminal = ::openRemoteTerminal,
                    onTemporaryChat = ::openTemporaryChat,
                    onSettings = { openSettings(SettingsRoute.Hub) },
                    onNewSession = { window.openNewChat(viewLocal, null) },
                    menuExpanded = homeMenuExpanded,
                    onMenuExpandedChange = { homeMenuExpanded = it },
                ) { modifier ->
                    Column(modifier.dodSwipe(dodTab?.visit ?: homeDestination, homeNavigationEnabled) { offset ->
                        if (dodSections != null) dodSections.swipe(offset) { selectHomeDestination(HomeDestination.Cloud) }
                        else homeSwipeDestination(homeDestination, offset)?.let(selectHomeDestination)
                    }) {
                        val projectOwner = state.projectPreferenceScope()
                        val backendName = projectOwner ?: "unavailable"
                        val showInternal = rememberShowSystemSessions(this@MainActivity)
                        var internalOpen by rememberSaveable(backendName, state.sessionResetEpoch) { mutableStateOf(false) }
                        LaunchedEffect(showInternal) { if (!showInternal) internalOpen = false }
                        HarwWorkspaceHeader(
                            title = when {
                                dodTab != null -> stringResource(R.string.workspace_security_center)
                                showInternal && internalOpen -> stringResource(R.string.internal_directory_name)
                                else -> stringResource(R.string.unified_home_overview)
                            },
                        ) {
                            IconButton(onClick = {
                                // A late connection result must not close the page again.
                                connectingFromSetup = false
                                connectingLocalFromSetup = false
                                monitorOpen = true
                            }) { Icon(Icons.Outlined.Dns, contentDescription = stringResource(R.string.uia_monitor_open)) }
                            val badgeState = if (dodTab != null) cloudState else state
                            if (!badgeState.local) {
                                if (badgeState.online) ChatRouteBadge(badgeState)
                                else ConnectionBadge(badgeState)
                            }
                        }
                        val pendingDod by dodPendingQuestions.collectAsState()
                        HomeDestinationSwitch(
                            homeDestination, homeNavigationEnabled,
                            pendingDod?.takeIf { it.scope == dodAlertScope(cloudState) }?.count,
                            selectHomeDestination,
                        )
                        if (dodTab != null && dodSections != null) {
                            DisposableEffect(dodTab.visit) { onDispose { dodAuthorization.cancel() } }
                            DodScreen(cloud, cloudState, dodAuthorization, dodTab, dodSections, Modifier.weight(1f), startLocal = ::startLocalChatHost) {
                                window.dodRoute == dodTab && !isFinishing &&
                                    lifecycle.currentState == Lifecycle.State.RESUMED
                            }
                        } else homeState.SaveableStateProvider("$backendName:${state.sessionResetEpoch}") {
                            if (showInternal && internalOpen) {
                                SystemSessionsScreen(state, connection, onBack = { internalOpen = false }, modifier = Modifier.weight(1f))
                            } else {
                                var projectNames by remember(projectOwner) {
                                    mutableStateOf(projectOwner?.let { readProjectNames(this@MainActivity, it) }.orEmpty())
                                }
                                var suggestion by remember(projectVisit) { mutableStateOf<ProjectSuggestion?>(null) }
                                LaunchedEffect(connection, projectVisit, state.projects) {
                                    suggestion = null
                                    if (projectVisit != null && projectOwner != null) {
                                        val rows = connection.unassignedRows()
                                        if (connection.state.value.overviewVisit() == projectVisit) {
                                            suggestion = suggestProject(
                                                rows, readDismissedSuggestions(this@MainActivity, projectOwner),
                                            )
                                        }
                                    }
                                }
                                SessionHomeScreen(
                                    state = state,
                                    connection = connection,
                                    projectNames = projectNames,
                                    onOpen = window::select,
                                    projectLinks = HomeProjectLinks(
                                        open = window::selectProject,
                                        create = {
                                            if (currentProject()) {
                                                projectMemory.startCreate(connection, projectVisit) { if (currentProject()) newProjectOpen = true }
                                            }
                                        },
                                        newSession = create@{ key ->
                                            if (!currentProject()) return@create
                                            connection.createInProject(key) { id ->
                                                if (!currentProject()) return@createInProject
                                                if (connection === onDevice) applyProjectAgent(this@MainActivity, key, id)
                                                window.openLink(DeepLink(key, id))
                                            }
                                        },
                                        rename = { key, name ->
                                            if (projectOwner != null && this@MainActivity.connection === connection &&
                                                connection.state.value.projectPreferenceScope() == projectOwner
                                            ) projectNames = writeProjectName(this@MainActivity, projectOwner, key, name)
                                        },
                                        openInternal = if (showInternal) ({ internalOpen = true }) else null,
                                        suggestion = suggestion,
                                        acceptSuggestion = accept@{ selected ->
                                            if (!currentProject() || projectOwner == null || selected !== suggestion) return@accept
                                            val key = slugify(selected.name)
                                            connection.assignMany(selected.sessionIds, key)
                                            projectNames = writeProjectName(this@MainActivity, projectOwner, key, selected.name)
                                            suggestion = null
                                        },
                                        dismissSuggestion = dismiss@{ selected ->
                                            if (!currentProject() || projectOwner == null || selected !== suggestion) return@dismiss
                                            dismissSuggestion(this@MainActivity, projectOwner, selected.name)
                                            suggestion = null
                                        },
                                        memory = if (projectMemory.supported(projectVisit)) ({ key ->
                                            if (currentProject()) projectMemory.openProject(connection, projectVisit, key)
                                        }) else null,
                                    ),
                                    modifier = Modifier.weight(1f),
                                )
                            }
                        }
                    }
                }
            }
            else -> {
                val key = projectKey
                if (key != null) {
                    LaunchedEffect(key, state.online, state.generation) { if (state.online) connection.openProject(key) }
                }
                // E-10: eine globale Projektansicht; gehoert sie zu einem anderen Fenster, Rueckfall auf SessionDirectory.
                val view = if (key == null) null else state.projectView?.takeIf { it.projectKey == key }
                val actions = if (key == null) null else remember(connection, key, projectVisit, sessionId) {
                    connection.projectActions(projectVisit, key) { id -> if (currentProject()) window.openLink(DeepLink(key, id)) }
                }
                HomeShortcutLayout(
                    shortcuts = shortcuts,
                    onPersonalUia = { openPersonalUiaPage(PersonalUiaEntryPoint.Home) },
                    onLocalAssistant = { openLocalPrivate(false) },
                    onLibrary = { openLocalPrivate(true) },
                    onCloudLibrary = ::openCloudLibrary,
                    onCloudFiles = ::openCloudFiles,
                    onOperatorCommands = ::openOperatorCommands,
                    onRemoteTerminal = ::openRemoteTerminal,
                    onTemporaryChat = ::openTemporaryChat,
                    onSettings = { openSettings(SettingsRoute.Hub) },
                    onNewSession = { window.openNewChat(viewLocal, key?.takeIf { it.isNotEmpty() }) },
                    menuExpanded = homeMenuExpanded,
                    onMenuExpandedChange = { homeMenuExpanded = it },
                ) { modifier ->
                    WorkspaceScreen(
                        onSwitchBackend = { local ->
                            if (state.local != local) {
                                window.select(null)
                                window.selectProject(null)
                            }
                            viewChosen = true
                            viewLocal = local
                        },
                        state = state,
                        window = window,
                        connection = connection,
                        authorizingApproval = approvalAuthorization.busy,
                        onRespond = ::authenticateDecision,
                        onOpenSettings = { openSettings(SettingsRoute.Hub) },
                        onNewWindow = ::openWindow,
                        projectView = view,
                        projectActions = if (view != null) actions else null,
                        modifier = modifier,
                    )
                }
            }
        }
        ProjectMemoryHost(
            model = projectMemory,
            connection = connection,
            visit = projectVisit,
            onOpenChat = { key, id -> currentProject().also { if (it) window.openLink(DeepLink(key, id)) } },
            onOpenProject = { key -> if (currentProject()) window.selectProject(key) },
        )
        if (newProjectOpen) {
            NewProjectDialog(
                busy = state.creating,
                onDismiss = { newProjectOpen = false },
                onCreate = create@{ name, done ->
                    if (!newProjectOpen || !currentProject()) return@create done(getString(R.string.harw_route_profile_changed))
                    connection.createProject(
                        name,
                        result = done,
                        opened = { id, key ->
                            if (newProjectOpen && currentProject()) window.openLink(DeepLink(key, id))
                        },
                    )
                },
            )
        }
    }

    private fun openChatgptUsage() {
        try {
            startActivity(Intent(Intent.ACTION_VIEW, Uri.parse("https://chatgpt.com/settings/usage")))
        } catch (_: Exception) {
            Toast.makeText(this, R.string.live_usage_failed, Toast.LENGTH_SHORT).show()
        }
    }

    private fun authenticateLocalUiaWorkResponse(
        assistant: LocalUiaDevSession,
        link: LocalUiaWorkLink,
        sessionId: String,
        generation: Long,
        response: ChatApprovalResponse,
        stillOpen: () -> Boolean,
    ) {
        val owner = onDevice
        val resetEpoch = owner.state.value.sessionResetEpoch
        fun current() = sessionId == link.sessionId && generation == link.generation &&
            assistantDev === assistant && viewLocal && !isFinishing &&
            lifecycle.currentState == Lifecycle.State.RESUMED &&
            onDevice === owner && owner.state.value.sessionResetEpoch == resetEpoch &&
            owner.canUseLocalUiaWork(generation) && stillOpen()
        if (approvalAuthorization.busy || !current()) return
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            // The legacy credential Activity pauses this Activity and locks the assistant.
            offerLegacyLocalWorkHandoff(owner, sessionId, generation, ::current)
            return
        }
        val authorization = owner.pinChatApproval(sessionId, generation, response) ?: return
        approvalAuthorization.confirm(approvalDecisionLabel(response), onAbandoned = authorization::destroy) { error ->
            if (!current()) {
                authorization.destroy()
                return@confirm
            }
            if (error != null) {
                authorization.destroy()
                owner.approvalFailure(sessionId, generation, error)
            } else if (!owner.respondToChatApproval(sessionId, generation, response, authorization)) {
                authorization.destroy()
                owner.approvalFailure(sessionId, generation, getString(R.string.review_gone))
            }
        }
    }

    private fun offerLegacyLocalWorkHandoff(
        owner: HarwConnection,
        sessionId: String,
        generation: Long,
        current: () -> Boolean,
    ) {
        fun destination(): SessionHomeId? {
            if (!current() || window.newChat != null) return null
            val directory = sessionAlertDirectory(owner.state.value) ?: return null
            if (directory.scope.backend != SessionHomeBackend.Local || directory.generation != generation) return null
            return SessionHomeId(directory.scope, sessionId).takeIf(directory::authorizes)
        }
        fun unavailable() {
            if (current()) owner.approvalFailure(
                sessionId, generation, getString(R.string.chat_local_uia_handoff_unavailable),
            )
        }

        val offered = destination()
        if (offered == null) {
            unavailable()
            return
        }
        // Capture navigation only. The ordinary chat will review the request afresh.
        legacyLocalWorkHandoff = handoff@{
            if (approvalAuthorization.busy || destination() != offered || !window.selectAlertSession(offered)) {
                unavailable()
                return@handoff
            }
            viewChosen = true
            viewLocal = true
            libraryPhoto = null
            closeAssistantDev()
        }
    }

    private fun approvalDecisionLabel(response: ChatApprovalResponse): String =
        if (response.request.isQuestion) {
            getString(
                if (response.decision == ApprovalDecision.REJECTED) R.string.chat_question_skip
                else R.string.chat_question_send,
            )
        } else {
            getString(response.decision.reviewLabel())
        }

    private fun authenticateDecision(sessionId: String, generation: Long, response: ChatApprovalResponse) {
        if (approvalAuthorization.busy || window.sessionId != sessionId) return
        val owner = connection
        val visit = owner.state.value
        val authorization = owner.pinChatApproval(sessionId, generation, response) ?: return
        approvalAuthorization.confirm(approvalDecisionLabel(response), onAbandoned = authorization::destroy) { error ->
            val current = owner.state.value
            if (connection !== owner || window.sessionId != sessionId || isFinishing ||
                !lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED) || current.profile != visit.profile ||
                current.deviceNodeId != visit.deviceNodeId || current.sessionResetEpoch != visit.sessionResetEpoch
            ) {
                authorization.destroy()
                return@confirm
            }
            if (error != null) {
                authorization.destroy()
                owner.approvalFailure(sessionId, generation, error)
            } else if (!owner.respondToChatApproval(sessionId, generation, response, authorization)) {
                authorization.destroy()
                owner.approvalFailure(sessionId, generation, getString(R.string.review_gone))
            }
        }
    }

    /** Works without any connection. A temporary chat that is only hidden is shown again. */
    private fun openTemporaryChat() {
        if (isFinishing || (startupPin != null && !startupAuthenticated)) return
        preparePrivateWindow()
        window.assistantStart = null
        window.openTemporaryChat(applicationContext)
    }

    private fun startLocalChatHost(): Boolean {
        val current = onDevice.state.value
        if (current.online || current.hasConnection) return true
        if (!current.canStartLocalChatHost()) return false
        return try {
            HarwConnectionService.startLocalFrom(this)
            true
        } catch (error: Exception) {
            onDevice.reportServiceError(error)
            Toast.makeText(this, R.string.directory_local_offline, Toast.LENGTH_LONG).show()
            false
        }
    }

    private fun startConnection() {
        (application as HarwApplication).localAutostart.resume()
        try {
            HarwConnectionService.startFrom(this)
        } catch (error: Exception) {
            cloud.reportServiceError(error)
        }
    }

    private fun openWindow(sessionId: String) {
        val source = connection.state.value
        val owner = source.windowOwnerKey() ?: return
        if (!windowCanRestore(owner, source) || source.sessions.count { it.sessionId == sessionId } != 1) return
        startActivity(
            Intent(this, SessionWindowActivity::class.java)
                .putExtra(SelectedLocalBackendKey, source.local)
                .putExtra(WindowOwnerKey, owner)
                .putExtra(InitialSessionKey, sessionId)
                .putExtra(WindowProfileKey, cloud.state.value.sessionSourceKey())
                .putExtra(CloudOnlyProfileKey, window.cloudOnlyProfile)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_MULTIPLE_TASK or Intent.FLAG_ACTIVITY_LAUNCH_ADJACENT),
        )
    }
}

internal class SessionWindowActivity : MainActivity()

internal data class SessionDraft(
    val text: String = "",
    val attempt: DraftAttempt? = null,
    val error: String? = null,
    val uncertain: Boolean = false,
    val sending: Boolean = false,
    val images: List<DraftImage> = emptyList(),
    val rewindBefore: String? = null,
)

internal class HarwWindowModel(private val savedState: SavedStateHandle) : ViewModel() {
    val vpnAuthorization = VpnAuthorization()
    val chatNotices = ChatNoticeLedger()
    val chatFiles = ChatFileDrafts(viewModelScope)
    val chatFileRequests = ChatFileRequests(viewModelScope)
    val deviceMemory = DeviceMemoryTurns()
    /** The last read of each server for the monitor page. Only in memory. */
    val monitorMemory = MonitorMemory()
    val workspacePick = WorkspaceDocumentPick()
    val statusHubFile = StatusHubFilePick<Uri>()
    val workExport = PersonalUiaDocumentPicker<PersonalUiaReceiptEntry, Uri>()
    val jobImport = PersonalUiaJobPicker()
    val personalDocument = PersonalDocumentPicker()
    val localUiaOpening = LocalUiaOpening()
    val setupQuestion = AssistantSetupQuestion()
    /** Setup steps an assistant shared last. Only in memory. */
    val sharedSetupSteps = SharedSetupSteps()
    /** The normal start that has not been decided yet. Never saved: a restored window does not land. */
    var assistantStart by mutableStateOf<AssistantStartIntent?>(null)
    /** An accepted link has set its target. Workspace then closes the page that would cover it. */
    var linkOpened by mutableStateOf(false)
    var dodRoute by mutableStateOf<DodRoute?>(null)
    var operatorCommands by mutableStateOf<OperatorCommandsVisit?>(null)
        private set
    /** Only in memory: never in saved state, a draft or a list. */
    var temporaryChat by mutableStateOf<TemporaryChatVisit?>(null)
        private set
    private var preparedTerminal by mutableStateOf<RemoteTerminalVisit?>(null)
    val remoteTerminal get() = preparedTerminal?.takeIf { it.isPresented }
    private val terminalWindowKey = savedState.get<String>("terminal.window") ?: UUID.randomUUID().toString().also {
        savedState["terminal.window"] = it
    }
    private var lastRemoteTerminal: RemoteTerminalVisit.ResumeTarget? = null

    fun openTemporaryChat(app: Context) {
        temporaryChat?.let {
            it.shown = true
            return
        }
        temporaryChat = TemporaryChatVisit(app, viewModelScope).also { it.prepare() }
    }

    fun hideTemporaryChat() {
        temporaryChat?.shown = false
    }

    fun endTemporaryChat() {
        val previous = temporaryChat ?: return
        temporaryChat = null
        previous.end()
    }

    fun prepareRemoteTerminal(
        service: RemoteTerminalServiceOwner,
        access: PinnedOnionAccess,
        presentation: Any,
        focused: Boolean,
    ): RemoteTerminalVisit? {
        val visit = service.prepare(terminalWindowKey, access) ?: return null
        if (preparedTerminal !== visit) {
            retireRemoteTerminal()
            preparedTerminal = visit
        }
        visit.resumePresentation(presentation, focused)
        return visit
    }

    fun openRemoteTerminal(service: RemoteTerminalServiceOwner, access: PinnedOnionAccess, presentation: Any, focused: Boolean) {
        val visit = prepareRemoteTerminal(service, access, presentation, focused) ?: return
        if (!visit.isPresented && visit.present(lastRemoteTerminal)) lastRemoteTerminal = null
    }

    fun closeRemoteTerminal(presentation: Any) {
        val previous = remoteTerminal?.takeIf { it.isPresentedBy(presentation) } ?: return
        lastRemoteTerminal = previous.resumeTarget() ?: lastRemoteTerminal
        previous.hide()
    }

    fun pauseRemoteTerminal(presentation: Any) = preparedTerminal?.pausePresentation(presentation)

    fun setTerminalWindowFocus(presentation: Any, focused: Boolean) =
        preparedTerminal?.setWindowFocus(presentation, focused)

    /** Which of Files and the terminal is on top. Only in memory. */
    var terminalStack by mutableStateOf(CloudTerminalStack())
        private set
    /** A tap on the transfer notification that has not been served yet. */
    var transfersWanted by mutableStateOf(false)

    /** The link of a tapped assistant notice that has not been served yet. Only in memory. */
    var savedUiaAlert by mutableStateOf<String?>(null)

    /** Raised for every served one, so that the assistant page starts a new visit. */
    var uiaAlertVisits by mutableStateOf(0)

    fun openTerminalIn(
        service: RemoteTerminalServiceOwner, access: PinnedOnionAccess, presentation: Any, focused: Boolean,
        sourceId: String, directory: String,
    ) {
        // A newly prepared visit resets the stack, so the current one is taken before.
        val before = terminalStack
        openRemoteTerminal(service, access, presentation, focused)
        val visit = remoteTerminal?.takeIf { it.isPresentedBy(presentation) } ?: return
        terminalStack = before.openTerminal()
        if (!visit.openIn(sourceId, directory)) visit.requestNew()
    }

    fun terminalBack(presentation: Any) {
        val next = terminalStack.terminalBack()
        if (next != null && cloudFiles != null) terminalStack = next
        else {
            terminalStack = CloudTerminalStack()
            closeRemoteTerminal(presentation)
        }
    }

    /** Files on the host [sourceId], or without one the list of transfers. The terminal is not closed. */
    fun openFilesAt(
        app: HarwApplication, cloud: HarwConnection, ownerCurrent: () -> Boolean, sourceId: String?, directory: String?,
    ) {
        val shown = cloudFiles
        openCloudFiles(app, cloud, ownerCurrent)
        val browser = cloudFiles ?: return
        // After opening, which can close an older visit. Without a terminal there is nothing to lie above.
        terminalStack = if (remoteTerminal != null) terminalStack.openFiles() else CloudTerminalStack()
        if (sourceId != null) browser.openHost(sourceId, directory, keep = shown === browser)
        else browser.openTransfers()
    }

    fun leaveCloudFiles() {
        if (terminalStack.filesAbove && cloudFiles?.restoreHeld() == true) terminalStack = CloudTerminalStack()
        else closeCloudFiles()
    }

    fun retireRemoteTerminal() {
        terminalStack = CloudTerminalStack()
        val previous = preparedTerminal
        lastRemoteTerminal = previous?.resumeTarget() ?: lastRemoteTerminal
        preparedTerminal = null
        previous?.close()
    }

    private var preparedCommands: OperatorCommandsVisit? = null

    fun prepareOperatorCommands(access: PinnedOnionAccess, foreground: () -> Boolean, saved: SharedPreferences) {
        if (!access.current() || !foreground()) return
        if (preparedCommands?.matches(access.anchor) == true) return
        retireOperatorCommands()
        preparedCommands = OperatorCommandsVisit(viewModelScope, access, foreground, saved, ::retireOperatorCommands)
    }

    fun openOperatorCommands(access: PinnedOnionAccess, foreground: () -> Boolean, saved: SharedPreferences) {
        if (!access.current() || !foreground()) return
        prepareOperatorCommands(access, foreground, saved)
        val visit = preparedCommands ?: return
        if (visit.present()) operatorCommands = visit
    }

    fun closeOperatorCommands() {
        val previous = operatorCommands
        operatorCommands = null
        previous?.hide()
    }

    fun retireOperatorCommands() {
        val previous = preparedCommands
        preparedCommands = null
        operatorCommands = null
        previous?.close()
    }

    // Configuration changes keep the authorized visit, including its native link and one
    // outstanding picker request. No remote labels, selectors or URI enter SavedStateHandle.
    var cloudFiles by mutableStateOf<CloudFileBrowser?>(null)
        private set
    private var preparedFiles: CloudFileBrowser? = null
    private var fileOwnerJob: kotlinx.coroutines.Job? = null

    fun prepareCloudFiles(app: HarwApplication, cloud: HarwConnection, ownerCurrent: () -> Boolean) {
        if (!ownerCurrent() || preparedFiles?.ownerCurrent?.invoke() == true) return
        closeCloudFiles()
        val browser = CloudFileBrowser(app, cloud.cloudFilesSources(), viewModelScope, ownerCurrent)
        preparedFiles = browser
        fileOwnerJob = viewModelScope.launch {
            cloud.state.collect {
                if (preparedFiles === browser && !ownerCurrent()) closeCloudFiles()
            }
        }
        browser.prepare()
    }

    fun openCloudFiles(app: HarwApplication, cloud: HarwConnection, ownerCurrent: () -> Boolean) {
        if (!ownerCurrent()) return
        prepareCloudFiles(app, cloud, ownerCurrent)
        cloudFiles = preparedFiles
    }

    fun discardPreparedCloudFiles() {
        if (cloudFiles == null) closeCloudFiles()
    }

    fun closeCloudFiles() {
        fileOwnerJob?.cancel()
        fileOwnerJob = null
        val previous = preparedFiles
        preparedFiles = null
        cloudFiles = null
        terminalStack = CloudTerminalStack()
        previous?.close()
    }
    private data class FirstMessage(
        val text: String, val images: List<DraftImage>,
    )
    override fun onCleared() {
        endTemporaryChat()
        personalDocument.ticket?.let(personalDocument::clear)
        retireOperatorCommands()
        closeCloudFiles()
        chatFileRequests.discardWhere { true }
        chatFiles.clearAll()
        super.onCleared()
    }
    var sessionId by mutableStateOf(
        if (savedState.contains(SelectedSessionKey)) savedState.get<String>(SelectedSessionKey)
        else savedState.get<String>(InitialSessionKey),
    )
        private set
    var cloudOnlyProfile by mutableStateOf(savedState.get<String>(CloudOnlyProfileKey))
        private set
    // Never restored from an Intent or SavedState after process death.
    var alertTarget by mutableStateOf<SessionHomeId?>(null)
        private set
    var projectKey by mutableStateOf(savedState.get<String>(SelectedProjectKey))
        private set
    private var drafts by mutableStateOf<Map<ChatFileSlot, SessionDraft>>(emptyMap())
    private var firstMessages by mutableStateOf<Map<ChatFileSlot, FirstMessage>>(emptyMap())
    /** Accepted messages with images, in memory only, until their answer or refusal is known. */
    val sentImages = SentImageMessages()

    /** Ungesendeter neuer Chat (Entwurf ohne Session); `null` = keiner offen. */
    var newChat by mutableStateOf<NewChatDraft?>(null)
        private set
    // One in-memory draft per backend. Switching tabs never transfers a
    // prompt, files or an explicit local selection to the other connection.
    private val parkedNewChats = mutableMapOf<Boolean, NewChatDraft>()

    private fun clearNewChatFiles(id: String) {
        chatFileRequests.discardWhere { it.newChat && it.id == id }
        chatFiles.clearNew(id)
        deviceMemory.clearNew(id)
    }

    fun openNewChat(local: Boolean, projectKey: String?) {
        if (newChat != null) return
        val draft = parkedNewChats.remove(local) ?: NewChatDraft(local = local)
        newChat = draft.copy(projectKey = projectKey)
    }

    fun localUiaDraftReview(uiaId: String): LocalUiaDraftReview? {
        val parked = parkedNewChats[true] ?: return null
        if (parked.uiaId == uiaId) return null
        if (parked.text.isEmpty() && parked.images.isEmpty() && parked.model == null &&
            !chatFiles.hasNew(parked.draftId)
        ) return null
        return LocalUiaDraftReview(uiaId, parked)
    }

    // A directory choice identifies a UIA, not permission to move another draft to it.
    fun openLocalUiaDraft(uiaId: String, review: LocalUiaDraftReview? = null): Boolean {
        if (uiaId.isBlank() || newChat != null || sessionId != null) return false
        val required = localUiaDraftReview(uiaId)
        if (review?.uiaId != required?.uiaId || review?.draft !== required?.draft) return false
        openNewChat(local = true, projectKey = null)
        newChatUia(uiaId)
        return true
    }

    fun openOperatorCommandDraft(owner: ChatFileOwner, text: String): Boolean {
        if (newChat != null || owner.local || owner.profile == null || owner.device == null) return false
        newChat = NewChatDraft(local = false, text = text, operatorCommandOwner = owner)
        return true
    }

    /** Verwirft den Entwurf; der getippte Text bleibt fuer den naechsten neuen Chat erhalten. */
    fun closeNewChat() {
        val draft = newChat ?: return
        clearNewChatFiles(draft.draftId)
        if (draft.operatorCommandOwner == null && draft.text.isNotEmpty()) {
            parkedNewChats[draft.local] = NewChatDraft(
                local = draft.local, text = draft.text, uiaId = draft.uiaId, model = draft.model,
                memoryProfile = draft.memoryProfile,
            )
        }
        newChat = null
    }

    /** Die Session ist angelegt: der Entwurf geht in der echten Unterhaltung auf. */
    fun finishNewChat(id: String, assigned: String?) {
        newChat?.let { clearNewChatFiles(it.draftId) }
        newChat = null
        // Unlike a partial deep link, a new chat has an exact project assignment.
        // Null must also clear any project from the previously visible backend.
        selectProject(assigned)
        select(id)
    }

    fun newChatBackend(local: Boolean) {
        val current = newChat ?: return
        if (current.operatorCommandOwner != null || current.local == local) return
        parkedNewChats[current.local] = current
        newChat = parkedNewChats.remove(local) ?: NewChatDraft(local = local)
    }

    fun newChatProject(key: String?) { newChat = newChat?.copy(projectKey = key) }

    fun newChatModel(model: String?) { newChat = newChat?.copy(model = model) }
    fun newChatMemoryProfile(profile: uniffi.harw_mobile_ffi.MobileLocalMemoryProfile) {
        newChat = newChat?.copy(memoryProfile = profile)
    }

    fun newChatUia(uiaId: String?) {
        val draft = newChat ?: return
        if (draft.local && (uiaId == null || uiaId.isNotBlank())) newChat = draft.copy(uiaId = uiaId)
    }

    fun newChatEdit(text: String) { newChat = newChat?.copy(text = text, error = null) }

    fun newChatError(message: String) { newChat = newChat?.copy(error = message) }

    fun newChatAttach(image: DraftImage): DraftImageAdd {
        val draft = newChat ?: return DraftImageAdd.Refused
        if (!fitsPromptImages(draft.images, image)) return DraftImageAdd.NoMemory
        newChat = draft.copy(images = draft.images + image, error = null)
        return DraftImageAdd.Added
    }

    fun newChatDetach(index: Int) {
        newChat = newChat?.let { d -> if (index in d.images.indices) d.copy(images = d.images.filterIndexed { i, _ -> i != index }) else d }
    }

    /** Erste Nachricht eines neuen Chats; die Unterhaltung sendet sie, sobald die Session bereit ist. */
    fun queueFirstMessage(
        slot: ChatFileSlot, text: String, images: List<uniffi.harw_mobile_ffi.PromptImage>,
        label: (Int) -> String = { it.toString() },
    ) {
        val selected = images.mapIndexed { i, img -> DraftImage(label(i + 1), img, img.dataB64.length * 3 / 4) }
        firstMessages = firstMessages + (slot to FirstMessage(text, selected))
    }

    fun firstMessage(slot: ChatFileSlot): String? = firstMessages[slot]?.text

    fun takeFirstMessage(slot: ChatFileSlot): String? {
        val message = firstMessages[slot] ?: return null
        firstMessages = firstMessages - slot
        drafts = drafts + (slot to SessionDraft(message.text, images = message.images))
        return message.text
    }
    private var sessionResetEpoch by mutableStateOf(0L)

    fun sourceEpochIsCurrent(epoch: Long): Boolean = sessionResetEpoch == epoch

    fun useProfile(key: String?, requirePrior: Boolean = false, keepLocalSession: Boolean = false) {
        val prior = savedState.get<String>(WindowProfileKey)
        if ((prior != null || requirePrior) && prior != key) {
            clearDraftsAfterProfileChange()
            if (!keepLocalSession) clearSessionSelection()
        }
        savedState[WindowProfileKey] = key
    }

    private fun clearDraftsAfterProfileChange() {
        newChat?.takeUnless { it.local }?.let {
            clearNewChatFiles(it.draftId)
            newChat = null
        }
        parkedNewChats.remove(false)
        firstMessages = firstMessages.filterKeys { it.owner.local }
        drafts = drafts.filterKeys { it.owner.local }
        sentImages.clearCloud()
        chatFileRequests.discardWhere { !it.owner.local }
        chatFiles.clearCloud()
        dodRoute = null
        transfersWanted = false
        savedUiaAlert = null
        closeCloudFiles()
        closeOperatorCommands()
        retireRemoteTerminal()
    }

    fun observeSessionReset(epoch: Long, keepLocalSession: Boolean = false): Boolean {
        if (epoch == sessionResetEpoch) return false
        sessionResetEpoch = epoch
        clearDraftsAfterProfileChange()
        savedState[WindowProfileKey] = null
        if (!keepLocalSession) clearSessionSelection()
        return true
    }

    private fun clearSessionSelection() {
        select(null)
        selectProject(null)
    }

    /** Legt Text und Bilder als unversendeten Entwurf einer (neuen) Session ab, z. B. nach einem Fork. */
    fun prefillDraft(
        slot: ChatFileSlot, text: String, images: List<uniffi.harw_mobile_ffi.PromptImage>,
        label: (Int) -> String = { it.toString() },
    ) {
        drafts = drafts + (slot to SessionDraft(
            text,
            images = images.mapIndexed { i, image -> DraftImage(label(i + 1), image, image.dataB64.length) },
        ))
    }

    fun select(id: String?) {
        chatFileRequests.discardWhere { !it.newChat && it.id != id }
        alertTarget = null
        if (id != sessionId || id == null) updateCloudOnlyProfile(null)
        sessionId = id
        savedState[SelectedSessionKey] = id
    }

    fun selectAlertSession(target: SessionHomeId): Boolean {
        if (hasRetainedComposerState(target.sessionId)) return false
        updateCloudOnlyProfile(null)
        selectProject(null)
        alertTarget = target
        sessionId = target.sessionId
        savedState[SelectedSessionKey] = null
        return true
    }

    fun selectCloudSession(id: String, profileKey: String): Boolean {
        if (hasRetainedComposerState(id)) return false
        useProfile(profileKey)
        selectProject(null)
        select(id)
        updateCloudOnlyProfile(profileKey)
        return true
    }

    private fun updateCloudOnlyProfile(profileKey: String?) {
        cloudOnlyProfile = profileKey
        savedState[CloudOnlyProfileKey] = profileKey
    }

    fun selectProject(key: String?) {
        projectKey = key
        savedState[SelectedProjectKey] = key
    }

    /** Oeffnet ein geprueftes Ziel: Projekt zuerst, dann die Session darin. */
    fun openLink(link: DeepLink) {
        if (link.projectKey != null) selectProject(link.projectKey)
        select(link.sessionId)
    }

    private fun hasRetainedComposerState(id: String): Boolean =
        firstMessages.keys.any { it.id == id } || drafts.keys.any { it.id == id }

    fun hasUnsentDraft(id: String): Boolean = drafts.any { (slot, draft) ->
        slot.id == id && (draft.text.isNotEmpty() || draft.images.isNotEmpty() || draft.attempt != null || draft.sending)
    }

    fun draft(slot: ChatFileSlot): SessionDraft = drafts[slot] ?: SessionDraft()

    fun edit(slot: ChatFileSlot, text: String) {
        val previous = draft(slot)
        if (previous.uncertain || previous.sending) return
        drafts = drafts + (slot to SessionDraft(text, images = previous.images))
    }

    fun attachImage(slot: ChatFileSlot, image: DraftImage): DraftImageAdd {
        val previous = draft(slot)
        if (previous.uncertain || previous.sending) return DraftImageAdd.Refused
        if (!fitsPromptImages(previous.images, image)) return DraftImageAdd.NoMemory
        drafts = drafts + (slot to previous.copy(images = previous.images + image, error = null))
        return DraftImageAdd.Added
    }

    /** Puts a refused message back as an ordinary unsent draft. Sending it again is always the user's tap. */
    fun restoreSentImages(
        slot: ChatFileSlot, sent: SentImageMessage, error: String?, asked: Boolean,
        ledger: SentImageMessages = sentImages,
    ): Boolean {
        if (ledger[slot] !== sent || firstMessage(slot) != null) return false
        val restored = returnSentMessage(draft(slot), chatFiles[slot].isNotEmpty(), sent, error, asked) ?: return false
        drafts = drafts + (slot to restored)
        ledger.forget(slot)
        return true
    }

    private data class RewriteScope(
        val connection: HarwConnection, val owner: ChatFileOwner, val sessionId: String,
    )
    private data class PendingRewrite(val attempt: DraftAttempt, val variant: RewriteVersionCandidate)

    private val unresolvedRewrites = mutableStateMapOf<RewriteScope, PendingRewrite>()
    private val rewriting = mutableStateMapOf<RewriteScope, Unit>()

    private fun rewriteScope(connection: HarwConnection, id: String): RewriteScope {
        val current = connection.state.value
        return RewriteScope(connection, ChatFileOwner.of(current), id)
    }

    fun uncertainRewriteRequestId(connection: HarwConnection, id: String): String? =
        unresolvedRewrites[rewriteScope(connection, id)]?.attempt?.id

    fun restoreUncertainRewrite(
        connection: HarwConnection, id: String, saved: ChatVersions.Pending.Found,
    ) {
        val key = rewriteScope(connection, id)
        if (key !in rewriting && key !in unresolvedRewrites) {
            unresolvedRewrites[key] = PendingRewrite(saved.attempt, saved.candidate)
        }
    }

    /** Forget only the phone-side operation; no provider or host mutation. */
    fun forgetUncertainRewrite(connection: HarwConnection, id: String, requestId: String?): Boolean {
        val key = rewriteScope(connection, id)
        if (key in rewriting || unresolvedRewrites[key]?.attempt?.id != requestId) return false
        return unresolvedRewrites.remove(key) != null
    }

    /** Only the explicit Resolve action may look up this exact prior request. */
    fun resolveUncertainRewrite(
        connection: HarwConnection,
        id: String,
        generation: Long,
        onResult: (DraftResult, RewriteVersionCandidate) -> Unit,
    ): Boolean {
        val key = rewriteScope(connection, id)
        val pending = unresolvedRewrites[key] ?: return false
        return dispatchRewrite(key, generation, pending, onResult)
    }

    /** Never turn an unresolved rewrite into a different operation by advancing the fence. */
    fun regenerate(
        connection: HarwConnection,
        id: String,
        generation: Long,
        saved: ChatVersions.Pending.Found,
        onResult: (DraftResult, RewriteVersionCandidate) -> Unit,
    ): Boolean {
        val attempt = saved.attempt
        if (!isDurableRewriteItemId(attempt.rewindBefore.orEmpty()) ||
            (attempt.text.isNotEmpty() && attempt.text.isBlank())) return false
        val observedHead = connection.state.value.windows[id]?.snapshot?.head ?: return false
        if (!observedHead.hasSameRewriteBoundary(attempt.head)) return false
        val key = rewriteScope(connection, id)
        if (key in unresolvedRewrites || key in rewriting || unresolvedRewrites.size + rewriting.size >= 8) return false
        return dispatchRewrite(key, generation, PendingRewrite(attempt, saved.candidate), onResult)
    }

    private fun dispatchRewrite(
        key: RewriteScope,
        generation: Long,
        pending: PendingRewrite,
        onResult: (DraftResult, RewriteVersionCandidate) -> Unit,
    ): Boolean {
        val (connection, _, id) = key
        val resolving = unresolvedRewrites[key] === pending
        if (key in rewriting || !connection.exactRewindAvailable(id, generation, requireReceipt = resolving)) {
            return false
        }
        if (connection.state.value.local) DeviceMemoryNative.release(id)
        rewriting[key] = Unit
        val admitted = connection.submit(id, generation, pending.attempt) { result ->
            rewriting.remove(key)
            val cannotEstablishOriginal = resolving && result !is DraftResult.ExactAccepted
            if (cannotEstablishOriginal || (result is DraftResult.Rejected && result.ambiguous)) {
                // A stale/denied retry or old queue-only receipt may not settle
                // the original operation that lost its reply.
                unresolvedRewrites[key] = pending
            } else {
                unresolvedRewrites.remove(key)
            }
            onResult(result, pending.variant)
        }
        if (!admitted) rewriting.remove(key)
        return admitted
    }

    fun detachImage(slot: ChatFileSlot, index: Int) {
        val previous = draft(slot)
        if (previous.uncertain || previous.sending || index !in previous.images.indices) return
        drafts = drafts + (slot to previous.copy(images = previous.images.filterIndexed { i, _ -> i != index }))
    }

    fun failImage(slot: ChatFileSlot, message: String) {
        val previous = draft(slot)
        drafts = drafts + (slot to previous.copy(error = message))
    }

    fun discardUncertainDraft(slot: ChatFileSlot) {
        val draft = draft(slot)
        if (draft.uncertain && !draft.sending) {
            chatFiles.clear(slot)
            drafts = drafts - slot
            sentImages.forget(slot)
        }
    }

    fun submit(connection: HarwConnection, slot: ChatFileSlot, generation: Long, head: SessionCursor) {
        if (!slot.owner.local) {
            submitPrepared(connection, slot, generation, head)
            return
        }
        val original = draft(slot)
        if (original.sending || original.uncertain) return
        if (deviceMemory.picks(slot).isEmpty()) {
            // Memories armed for an earlier message must not meet this one.
            DeviceMemoryNative.release(slot.id)
            submitPrepared(connection, slot, generation, head)
            return
        }
        if (original.attempt != null) return
        if (original.rewindBefore != null || original.text.isBlank()) {
            deviceMemory.fail(slot, R.string.device_memory_needs_text)
            return
        }
        val files = chatFiles[slot]
        // Blocks the composer while the destination is checked and perhaps asked for.
        val marked = original.copy(sending = true, error = null)
        drafts = drafts + (slot to marked)
        viewModelScope.launch {
            var unchanged = false
            val prepared = try {
                deviceMemory.prepare(slot, slot.id, original.text)
            } finally {
                val latest = drafts[slot]
                unchanged = latest == marked && chatFiles[slot] == files
                if (latest == marked) {
                    drafts = drafts + (slot to original)
                } else if (latest != null && latest.sending && latest.attempt == null) {
                    drafts = drafts + (slot to latest.copy(sending = false))
                }
            }
            when (prepared) {
                // The head of the tap: a chat that moved on meanwhile refuses the message as stale.
                DeviceMemoryPrepared.Ready -> if (!unchanged || !submitPrepared(connection, slot, generation, head)) {
                    DeviceMemoryNative.release(slot.id)
                    deviceMemory.fail(slot, R.string.device_memory_not_sent)
                }
                DeviceMemoryPrepared.Cancelled -> Unit
                is DeviceMemoryPrepared.Failed -> deviceMemory.fail(slot, prepared.problem)
            }
        }
    }

    /** Called only by the manual send path after the exact remote Library lookup. */
    fun submitCloudLibraryImage(
        connection: HarwConnection,
        target: ScopedCloudChatLibraryTarget,
        currentScope: uniffi.harw_mobile_ffi.MobileCloudLibraryScope?,
        expectedDraft: SessionDraft,
        head: SessionCursor,
        jpeg: ByteArray,
    ): Boolean {
        val now = connection.state.value
        val view = now.windows[target.sessionId]
        val snapshot = view?.snapshot
        val slot = ChatFileSlot(ChatFileOwner.of(now), target.sessionId)
        if (!target.permits(
                now.profile, currentScope, now.generation, sessionId, now.local,
                now.online && !now.stopping && view?.generation == target.generation &&
                    snapshot?.online == true && snapshot.canSubmit && snapshot.head == head,
                // The caller has just checked the lifecycle on the main thread.
                foreground = true,
            ) || draft(slot) != expectedDraft ||
            expectedDraft.rewindBefore != null || expectedDraft.attempt != null ||
            firstMessage(slot) != null ||
            jpeg.size !in 4..180_000
        ) return false
        val encoded = android.util.Base64.encodeToString(jpeg, android.util.Base64.NO_WRAP)
        val image = uniffi.harw_mobile_ffi.PromptImage("image/jpeg", encoded)
        return submitPrepared(connection, slot, target.generation, head, image, target.scope)
    }

    /** Moves the draft behind the running reply. The connection sends it, also without this window. */
    fun queueFollowUp(connection: HarwConnection, slot: ChatFileSlot): FollowUpAdd {
        val current = draft(slot)
        if (current.sending || current.uncertain || current.attempt != null || current.rewindBefore != null ||
            chatFiles[slot].isNotEmpty() || firstMessage(slot) != null || sessionId != slot.id ||
            slot.owner != ChatFileOwner.of(connection.state.value)
        ) return FollowUpAdd.NotReady
        // The queue sends later and by itself, so it cannot take memories along.
        if (deviceMemory.picks(slot).isNotEmpty()) {
            deviceMemory.fail(slot, R.string.device_memory_wait_for_answer)
            return FollowUpAdd.NotReady
        }
        val added = connection.followUps.add(slot, current.text, current.images)
        if (added == FollowUpAdd.Added) drafts = drafts - slot
        return added
    }

    private fun submitPrepared(
        connection: HarwConnection, fileSlot: ChatFileSlot, generation: Long, head: SessionCursor,
        transientCloudImage: uniffi.harw_mobile_ffi.PromptImage? = null,
        cloudLibraryScope: uniffi.harw_mobile_ffi.MobileCloudLibraryScope? = null,
    ): Boolean {
        val id = fileSlot.id
        val now = connection.state.value
        if (fileSlot.newChat || sessionId != id || ChatFileOwner.of(now) != fileSlot.owner || generation != now.generation) return false
        val current = draft(fileSlot)
        val files = chatFiles[fileSlot]
        if (!files.readyFor(generation) || (current.text.isBlank() && current.images.isEmpty() &&
                transientCloudImage == null && files.isEmpty()) ||
            current.sending || current.uncertain
        ) return false
        val attempt = current.attempt ?: DraftAttempt(
            if (files.isEmpty()) current.text.ifBlank { "(Bild)" } else current.text,
            head,
            UUID.randomUUID().toString(),
            current.images.map { it.image } + listOfNotNull(transientCloudImage),
            current.rewindBefore,
        )
        // Keep only the receipt identity in the window model for an ephemeral
        // Library send, never the bytes that the transport currently owns.
        val tracked = if (transientCloudImage == null) attempt else attempt.copy(images = emptyList())
        val previousUserItem = now.windows[id]?.snapshot?.transcript
            ?.lastOrNull { it.kind == uniffi.harw_mobile_ffi.TranscriptKind.USER }?.id
        drafts = drafts + (fileSlot to current.copy(attempt = tracked, sending = true, error = null))
        val admitted = connection.submit(id, generation, attempt, cloudLibraryScope, files, fileSlot,
            fileProgress = { file, phase, detail -> chatFiles.progress(fileSlot, file, phase, detail) }) { result ->
            val latest = draft(fileSlot)
            if (latest.attempt?.id != attempt.id) return@submit
            drafts = when (result) {
                DraftResult.Accepted, is DraftResult.ExactAccepted -> {
                    if (attempt.images.isNotEmpty() && attempt.rewindBefore == null) {
                        // The draft's own images only, never the transient Cloud Library bytes.
                        val sent = SentImageMessage(
                            attempt.text, current.text, current.images, attempt.images.size,
                            attempt.id, attempt.head, previousUserItem,
                        )
                        sentImages.remember(fileSlot, sent)
                        connection.followUps.watchImages(fileSlot, sent)
                    }
                    chatFiles.clear(fileSlot)
                    deviceMemory.clear(fileSlot)
                    drafts - fileSlot
                }
                is DraftResult.Rejected -> {
                    // An unknown delivery may still answer with its memories and is never sent again.
                    if (result.ambiguous) deviceMemory.clear(fileSlot) else DeviceMemoryNative.release(id)
                    for (file in chatFiles[fileSlot]) {
                        if (file.phase == ChatFilePhase.Uploaded || file.phase == ChatFilePhase.Uploading) {
                            chatFiles.progress(fileSlot, file.id, ChatFilePhase.Ready)
                        }
                    }
                    // The queue keeps an unknown delivery and leaves the composer free. It can hold
                    // neither files, nor Library bytes, nor a rewrite.
                    val moved = result.ambiguous && files.isEmpty() && transientCloudImage == null &&
                        attempt.rewindBefore == null && connection.followUps.uncertain(fileSlot, FollowUp(
                            attempt.id, attempt.text, current.images, FollowUpState.Uncertain, attempt.head, result.error,
                        ))
                    val uncertain = latest.uncertain || result.ambiguous
                    if (moved) drafts - fileSlot else drafts + (fileSlot to latest.copy(
                        error = result.error,
                        uncertain = uncertain,
                        // Do not keep the transient Cloud Library bytes in an
                        // ordinary draft or local thumbnail cache after a result.
                        attempt = attempt.takeIf { uncertain && transientCloudImage == null },
                        sending = false,
                    ))
                }
            }
        }
        if (!admitted) drafts = drafts + (fileSlot to current)
        return admitted
    }
}

private const val InitialSessionKey = "initial_session"
private const val SelectedSessionKey = "selected_session"
private const val SelectedProjectKey = "selected_project"
private const val WindowProfileKey = "window_profile"
private const val WindowOwnerKey = "window_owner_v2"
private const val CloudOnlyProfileKey = "selected_cloud_session_profile"
private const val SelectedLocalBackendKey = "selected_local_backend"
private const val AwaitingCredentialKey = "awaiting_approval_credential"

// ---- Routen Projekte -> Sessions -> Unterhaltung (Paket A6) ----

/** Was die Zurueck-Taste als Naechstes schliesst; Reihenfolge: Einstellungen, Unterhaltung, Projekt. */
internal enum class BackStep { CloseSettings, CloseSession, CloseProject, Exit }

internal fun backStep(showSettings: Boolean, sessionId: String?, projectKey: String?): BackStep = when {
    showSettings -> BackStep.CloseSettings
    sessionId != null -> BackStep.CloseSession
    projectKey != null -> BackStep.CloseProject
    else -> BackStep.Exit
}

/** Geprueftes Navigationsziel; mindestens eines der Felder ist gesetzt. */
internal data class DeepLink(val projectKey: String?, val sessionId: String?)

private val SessionIdPattern = Regex("^[A-Za-z0-9_-]{1,64}$")
private val ProjectKeyPattern = Regex("^[A-Za-z0-9._:-]{1,128}$")

/**
 * Prueft ein Ziel `harw://open?project=<key>&session=<id>` aus rohen Teilen.
 * Leeres `project` bedeutet "Ohne Projekt". Jede ungueltige Angabe verwirft das ganze Ziel.
 */
internal fun parseDeepLink(scheme: String?, host: String?, project: String?, session: String?): DeepLink? {
    if (scheme != "harw" || host != "open") return null
    val projectKey = when {
        project == null -> null
        project.isEmpty() -> NoProjectKey
        ProjectKeyPattern.matches(project) -> project
        else -> return null
    }
    val sessionId = when {
        session == null -> null
        SessionIdPattern.matches(session) -> session
        else -> return null
    }
    if (projectKey == null && sessionId == null) return null
    return DeepLink(projectKey, sessionId)
}

private val AlertProfilePattern = Regex("^[A-Za-z0-9_-]{1,64}$")

internal fun parseAlertTarget(
    sessionId: String?, source: String?, profileId: String?, alertKind: String?,
): SessionAlertTarget? {
    val id = sessionId?.takeIf(SessionIdPattern::matches) ?: return null
    val backend = SessionHomeBackend.entries.firstOrNull { it.name == source } ?: return null
    val profile = profileId?.takeIf(AlertProfilePattern::matches) ?: return null
    val kind = SessionAlertKind.entries.firstOrNull { it.name == alertKind } ?: return null
    return SessionAlertTarget(SessionHomeId(SessionHomeScope(backend, profile), id), kind)
}

/** Old workspace links have no owner. They can navigate only within an
 * already current directory, never choose a backend or a Worker route. */
internal fun DeepLink.visibleOn(source: WorkspaceState, other: WorkspaceState): Boolean {
    if (source.workerProfile || source.local == other.local || !source.online || !source.canSetUp) return false
    val current = sessionAlertDirectory(source) ?: return false
    if (sessionId != null && (!current.authorizes(SessionHomeId(current.scope, sessionId)) ||
        other.sessions.any { it.sessionId == sessionId })
    ) return false
    if (projectKey != null && (!source.projectsLoaded || source.projectSummariesGeneration != source.generation ||
        source.projects.count { it.projectKey == projectKey } != 1)
    ) return false
    return sessionId != null || projectKey != null
}

internal fun linkFromIntent(intent: Intent?): DeepLink? {
    if (intent == null) return null
    val uri = intent.data
    if (uri != null) {
        return try {
            if (intent.action != Intent.ACTION_VIEW || uri.encodedAuthority != "open" ||
                !uri.path.isNullOrEmpty() || uri.fragment != null ||
                !uri.queryParameterNames.all { it in setOf("project", "session") } ||
                uri.queryParameterNames.any { uri.getQueryParameters(it).size != 1 }
            ) return null
            parseDeepLink(uri.scheme, uri.host, uri.getQueryParameter("project"), uri.getQueryParameter("session"))
        } catch (_: Exception) {
            null
        }
    }
    // Old local notifications with only a bare ID cannot prove their owner.
    return null
}
