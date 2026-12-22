package dev.harw.mobile

import android.app.Application
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

internal class HarwApplication : Application() {
    private val cloud by lazy(LazyThreadSafetyMode.SYNCHRONIZED) { lazy { HarwConnection(applicationContext) } }
    val connection get() = cloud.value
    val existingConnection get() = if (cloud.isInitialized()) cloud.value else null
    val localConnection by lazy { HarwConnection(applicationContext, localBackend = true) }
    private val currentTerminalService = MutableStateFlow<RemoteTerminalServiceOwner?>(null)
    val terminalService = currentTerminalService.asStateFlow()

    fun exposeTerminalService(owner: RemoteTerminalServiceOwner) {
        currentTerminalService.value = owner
    }

    fun removeTerminalService(owner: RemoteTerminalServiceOwner) {
        currentTerminalService.compareAndSet(owner, null)
    }

    val localAutostart by lazy { LocalAutostart(applicationContext, localConnection) }

    override fun onCreate() {
        super.onCreate()
        CloudFileHandoff.initialize(this)
        // Der Codex-Provider liest $HOME/.codex/auth.json (siehe CodexDirect.kt).
        ensureCodexHome(this)
        applyLocalImageConcurrency(readLocalImageConcurrency(this))
        // Lokal startet von selbst, sobald ein Modell oder eine Netzwerk-Route nutzbar ist.
        localAutostart.start()
        AppUpdates.restoreChannel(this)
        AppUpdates.schedule(this)
        subscribeUpdatePush()
    }
}
