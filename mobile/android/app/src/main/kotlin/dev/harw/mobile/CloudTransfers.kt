package dev.harw.mobile

import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Build
import com.google.gson.JsonParser
import java.io.File
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.awaitClose
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.callbackFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.conflate
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.supervisorScope
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileCancelEnd
import uniffi.harw_mobile_ffi.MobileCommandException
import uniffi.harw_mobile_ffi.MobileCommandSource
import uniffi.harw_mobile_ffi.MobileCopy
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileDownload
import uniffi.harw_mobile_ffi.MobileFileSource
import uniffi.harw_mobile_ffi.MobileTransfer
import uniffi.harw_mobile_ffi.MobileTransferException
import uniffi.harw_mobile_ffi.MobileTransferFailure
import uniffi.harw_mobile_ffi.MobileTransferFile
import uniffi.harw_mobile_ffi.MobileTransferHost
import uniffi.harw_mobile_ffi.MobileTransferRun
import uniffi.harw_mobile_ffi.MobileTransferState
import uniffi.harw_mobile_ffi.MobileTransfers
import uniffi.harw_mobile_ffi.MobileUpload
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.TransferFileException
import uniffi.harw_mobile_ffi.TransferListener
import uniffi.harw_mobile_ffi.parseServerProfile

/** The slot of the native core. Must equal `SLOT` in transfers.rs. */
internal const val CloudTransferKeySlot = "cloud-files-keys"
private const val TransferPrefs = "harw_cloud_transfers"
private const val PrefTransferWifiOnly = "wifi_only"
/** Only hashes: the preferences never name a file or folder. */
private const val PrefKeptPlaces = "kept_places"
private const val RetryMillis = 250L
private const val RetryLimit = 20
private const val PatienceMillis = 20 * 60_000L

/** Why the transfers do not go on by themselves right now. */
internal enum class CloudTransferWait { Network, Wifi, Unlock, Background, Hosts, Storage }

internal data class CloudTransferStatus(
    /** False: the list is not known, which is not the same as empty. */
    val loaded: Boolean = false,
    val transfers: List<MobileTransfer> = emptyList(),
    val running: Boolean = false,
    val wait: CloudTransferWait? = null,
    val keyLost: Int = 0,
    val mayExist: Int = 0,
)

/** [unverified]: node IDs whose saved Onion rotation could not be mounted. They must not be dialed. */
internal data class CloudHostSet(val hosts: List<MobileTransferHost>, val unverified: Set<String>)

/** What the transfers need from the connection that owns the core. */
internal interface CloudTransferPort {
    /** Waits until no setup action is running. Never call it while holding the lock of the transfers. */
    suspend fun settled()

    /** Null without an enrolment, during a setup action, and while the setup is removed. */
    suspend fun core(): MobileCore?

    /** Always the complete set. Throws if a pin or profile cannot be read. */
    suspend fun hosts(core: MobileCore): CloudHostSet
}

// ---- pure helpers (JVM-testable) ----

/** Work that goes on by itself as soon as it can. */
internal fun MobileTransfer.isActive(): Boolean = when (state) {
    MobileTransferState.Queued, MobileTransferState.Running, MobileTransferState.WaitingNetwork,
    MobileTransferState.WaitingUnlock, MobileTransferState.Checking, MobileTransferState.Saving -> true
    else -> false
}

internal fun CloudTransferStatus.active(): List<MobileTransfer> = transfers.filter { it.isActive() }

/** Whether the job can still read or write the places that the person chose. */
private fun MobileTransfer.needsPlaces(): Boolean = when (val now = state) {
    MobileTransferState.Done -> false
    is MobileTransferState.Failed -> now.canResume
    else -> true
}

internal data class CloudNetwork(val connected: Boolean, val metered: Boolean)

internal fun cloudNetworkAllowed(wifiOnly: Boolean, connected: Boolean, metered: Boolean): Boolean =
    connected && isMeteredAllowed(wifiOnly, metered)

/** The pin document of [CloudFilePins]: owner to profile documents. Anything unreadable throws. */
internal fun savedFilePins(
    json: String?, parse: (String) -> ServerProfile = ::parseServerProfile,
): Map<String, List<ServerProfile>> {
    if (json == null) return emptyMap()
    return JsonParser.parseString(json).asJsonObject.entrySet().associate { entry ->
        entry.key to entry.value.asJsonArray.map { document ->
            require(document.isJsonPrimitive && document.asJsonPrimitive.isString)
            parse(document.asString)
        }
    }
}

/**
 * Every host that this device knows: a host missing here loses its transfers. The native core
 * refuses the whole set if a node ID has two identities, so the first entry of a node wins.
 * The anchor only selects the route of the Harw VPN, which exists for the active profile alone.
 */
internal fun cloudHostSet(
    active: ServerProfile?, saved: List<ServerProfile>, pins: Map<String, List<ServerProfile>>,
    activeOwner: String?, device: String,
): List<MobileTransferHost> {
    val anchor = active?.takeIf { it.onion != null }
    val ordered = listOfNotNull(active) + activeOwner?.let { pins[it] }.orEmpty() + saved +
        pins.filterKeys { it != activeOwner }.values.flatten()
    return ordered.filter { it.onion != null && it.serverNodeId != device }
        .distinctBy { it.serverNodeId }
        .map { MobileTransferHost(anchor = anchor ?: it, target = it) }
}

private inline fun ifPossible(work: () -> Unit) {
    try {
        work()
    } catch (_: MobileTransferException.NotPossible) {
        // It ended or changed since the list was read.
    } catch (_: MobileTransferException.Unknown) {
    }
}

private inline fun bestEffort(work: () -> Unit) {
    try {
        work()
    } catch (error: Exception) {
        if (error is CancellationException) throw error
    }
}

/**
 * The downloads, uploads and copies of this device, independent of any screen. Public calls and
 * state belong to Main; native, keystore and provider calls run on IO. The run belongs to this
 * object; a job or service only holds it, so that Android keeps the process alive.
 */
internal class CloudTransfers(context: Context, private val scope: CoroutineScope, private val port: CloudTransferPort) {
    /** Dropping the core would end its runtime, so it is held as long as its transfers. */
    private class Session(val core: MobileCore, val transfers: MobileTransfers) {
        /** Only after the complete set of hosts was handed over. */
        var ready = false
        var set: CloudHostSet? = null
        val unverified: Set<String> get() = set?.unverified.orEmpty()
    }

    private val app = context.applicationContext
    private val prefs = app.getSharedPreferences(TransferPrefs, Context.MODE_PRIVATE)
    private val connectivity = app.getSystemService(ConnectivityManager::class.java)
    private val directory = File(app.noBackupFilesDir, "cloud-files")
    private val documents = AndroidCloudDocuments(app)
    /** Above zero while transfers are being deleted. Read by the sinks on other threads. */
    private val removals = AtomicInteger()
    private val files = CloudTransferFiles(documents) { removals.get() > 0 }

    /** Guards opening, closing and the hosts of [session]. */
    private val lock = Mutex()
    private var session: Session? = null

    private val changes = Channel<Unit>(Channel.CONFLATED)
    private val listener = object : TransferListener {
        // Closing waits for this call, so it must never wait for anything itself.
        override fun transfersChanged() {
            changes.trySend(Unit)
        }
    }

    private val holders = mutableSetOf<Any>()
    private var run: Job? = null
    private var nativeRun: Job? = null
    /** Someone wanted a run while one was active. */
    private var asked = false
    /** Permissions that were kept for a transfer that is not stored yet. */
    private val awaited = mutableSetOf<String>()
    /** Not yet shown in a notification. */
    private var newKeyLost = 0
    private var newMayExist = 0

    private val mutableStatus = MutableStateFlow(CloudTransferStatus())
    val status: StateFlow<CloudTransferStatus> = mutableStatus.asStateFlow()
    private val mutableWifiOnly = MutableStateFlow(prefs.getBoolean(PrefTransferWifiOnly, false))
    val wifiOnly: StateFlow<Boolean> = mutableWifiOnly.asStateFlow()
    private val mutableWorking = MutableStateFlow(false)
    /** Whether a run is active. Set before [hold] returns. */
    val working: StateFlow<Boolean> = mutableWorking.asStateFlow()

    init {
        scope.launch {
            for (signal in changes) session?.let { readList(it) }
        }
    }

    // ---- for the screens ----

    fun setWifiOnly(value: Boolean) {
        if (value == wifiOnly.value) return
        prefs.edit().putBoolean(PrefTransferWifiOnly, value).apply()
        mutableWifiOnly.value = value
        // The scheduled job still has the network condition of the old choice.
        if (status.value.active().isNotEmpty()) startRunner()
    }

    /**
     * Browsing over the sealed channel. [target] must be exactly the saved host, because only its
     * keys and learned values belong to it. Close the source; that does not touch the transfers.
     */
    suspend fun source(anchor: ServerProfile, target: ServerProfile): MobileFileSource {
        port.settled()
        return lock.withLock {
            val open = open() ?: throw MobileTransferException.Closed()
            if (!open.knows(target)) refreshHosts(open)
            if (!open.knows(target)) throw CloudFileException(CloudFileIssue.IdentityChanged)
            var made: MobileFileSource? = null
            try {
                withContext(Dispatchers.IO) { made = open.transfers.cloudFileSource(anchor, target) }
                checkNotNull(made)
            } catch (cancelled: CancellationException) {
                made?.close()
                throw cancelled
            }
        }
    }

    /** Commands that take the sealed route where [target] offers it. The result does not keep the transfers open. */
    suspend fun commands(
        core: MobileCore, anchor: ServerProfile, target: ServerProfile, privateDirectory: String,
    ): MobileCommandSource {
        port.settled()
        return lock.withLock {
            val open = open() ?: throw MobileTransferException.Closed()
            if (open.core !== core) throw MobileCommandException.SourceChanged()
            if (!open.knows(target)) refreshHosts(open)
            if (!open.knows(target)) throw MobileCommandException.ForeignSource()
            var made: MobileCommandSource? = null
            try {
                withContext(Dispatchers.IO) {
                    made = core.operatorCommandSourceWithFiles(anchor, target, privateDirectory, open.transfers)
                }
                checkNotNull(made)
            } catch (cancelled: CancellationException) {
                made?.close()
                throw cancelled
            }
        }
    }

    suspend fun download(download: MobileDownload): String =
        enqueue(listOf(download.host)) { it.enqueueDownload(download) }

    suspend fun upload(upload: MobileUpload): String =
        enqueue(listOf(upload.host)) { it.enqueueUpload(upload) }

    suspend fun copy(copy: MobileCopy): String =
        enqueue(listOf(copy.from, copy.to)) { it.enqueueCopy(copy) }

    suspend fun pause(id: String) = owned {
        val open = opened()
        native(open) { it.pause(id) }
        readList(open)
    }

    suspend fun resume(id: String) = owned {
        val open = refreshed()
        native(open) { it.resume(id) }
        readList(open)
        kick()
    }

    /** Also removes a finished transfer from the list. */
    suspend fun cancel(id: String): MobileCancelEnd = owned {
        val open = opened()
        val end = removing { native(open) { it.cancel(id) } }
        readList(open)
        releaseUnused()
        end
    }

    suspend fun pauseAll() = owned {
        val open = opened()
        for (job in status.value.active()) ifPossible { native(open) { it.pause(job.id) } }
        readList(open)
    }

    /** Continues what is paused. What failed is only tried again one by one with [resume]. */
    suspend fun continueAll() = owned {
        val open = refreshed()
        for (job in status.value.transfers.filter { it.state == MobileTransferState.Paused }) {
            ifPossible { native(open) { it.resume(job.id) } }
        }
        readList(open)
        kick()
    }

    suspend fun cancelAll(ids: List<String>) = owned {
        val open = opened()
        var uncertain = 0
        for (id in ids) ifPossible {
            if (removing { native(open) { it.cancel(id) } } == MobileCancelEnd.MAY_EXIST) uncertain++
        }
        newMayExist += uncertain
        mutableStatus.update { it.copy(mayExist = it.mayExist + uncertain) }
        readList(open)
        if (!working.value) announce(emptySet())
        releaseUnused()
    }

    /** Removes what is done, and what failed for good. */
    suspend fun clearFinished() = owned {
        val open = opened()
        for (job in status.value.transfers.filterNot { it.needsPlaces() }) {
            ifPossible { removing { native(open) { it.cancel(job.id) } } }
        }
        readList(open)
        releaseUnused()
    }

    fun clearNotices() {
        mutableStatus.update { it.copy(keyLost = 0, mayExist = 0) }
    }

    /** Null: there is no such transfer. */
    suspend fun files(id: String): List<MobileTransferFile>? = native(opened()) { it.files(id) }

    /** A new place for the file at position [file] of [files], after its old one was gone. */
    suspend fun changePlace(id: String, file: Int, place: String) = owned {
        val open = opened()
        native(open) { it.changePlace(id, file.toUInt(), place) }
        awaited.clear()
        readList(open)
        kick()
    }

    /** Moves all files whose place is gone below [tree]. Call [keep] for it before. */
    suspend fun changeFolder(id: String, tree: Uri) = owned {
        val open = opened()
        val list = native(open) { it.files(id) } ?: throw MobileTransferException.Unknown()
        val gone = list.indices.filter { index ->
            (list[index].state as? MobileTransferState.Failed)?.reason == MobileTransferFailure.PLACE_GONE
        }
        val places = cloudFolderPlaces(tree.toString(), list.map { it.name })
        if (gone.isEmpty() || gone.any { places[it] == null }) throw MobileTransferException.NotPossible()
        for (index in gone) {
            val place = places[index] ?: continue
            native(open) { it.changePlace(id, index.toUInt(), place) }
        }
        awaited.clear()
        readList(open)
        kick()
    }

    /**
     * Keeps the access to a chosen file or folder over a restart. False: the provider does not
     * allow that. It is given back when no transfer can need it any more.
     */
    fun keep(uri: Uri, write: Boolean): Boolean {
        val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or
            if (write) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0
        val id = rootIdFor(uri.toString())
        try {
            val known = app.contentResolver.persistedUriPermissions.any { it.uri == uri }
            app.contentResolver.takePersistableUriPermission(uri, flags)
            // What another part of the app persisted is not ours to give back.
            if (!known) prefs.edit().putStringSet(PrefKeptPlaces, keptPlaces() + id).apply()
        } catch (_: SecurityException) {
            return false
        }
        awaited += id
        return true
    }

    /** The place of one chosen document. */
    suspend fun document(uri: Uri): String = withContext(Dispatchers.IO) {
        val document = documents.find(uri.toString()) ?: throw TransferFileException.Gone()
        CloudPlace.Document(uri.toString(), fresh = document.size == 0L).encode()
    }

    // ---- for the connection ----

    /** Continues stored transfers when the app comes to the front. */
    fun restore() {
        if (session != null) {
            if (status.value.active().isEmpty()) return
            // The device may have been unlocked meanwhile.
            networkAvailable()
            kick()
            return
        }
        background {
            if (!withContext(Dispatchers.IO) { hasStored() }) return@background
            port.settled()
            if (lock.withLock { open() } != null) kick()
        }
    }

    /**
     * Saved profiles or pins may have changed. This also forgets a host: a node that no pin names
     * any more loses its transfers, one that another owner still pins keeps them.
     */
    fun hostsChanged() = background {
        port.settled()
        lock.withLock {
            val present = session
            if (present != null) refreshHosts(present)
            else if (withContext(Dispatchers.IO) { directory.exists() }) open()
        }
        kick()
    }

    /** Only a nudge for a run that waits. Nothing is started from the background. */
    fun networkAvailable() {
        val open = session ?: return
        scope.launch(Dispatchers.IO) { bestEffort { open.transfers.networkAvailable() } }
    }

    /** The setup is about to be removed. [erase] follows. */
    fun stop() {
        cancelRun()
        session?.let { open -> scope.launch(Dispatchers.IO) { bestEffort { open.transfers.shutDown() } } }
        CloudTransferRunner.cancel(app)
        mutableStatus.value = CloudTransferStatus()
    }

    /** Lets go of the core. Everything stored stays, and an active run waits for the next core. */
    suspend fun release() = lock.withLock {
        session?.let { close(it) }
        Unit
    }

    /** Deletes all transfers with their keys, also if they cannot be opened. */
    suspend fun erase() {
        cancelRun()
        lock.withLock {
            session?.let { open ->
                session = null
                withContext(Dispatchers.IO) {
                    bestEffort { open.transfers.setListener(null) }
                    // What fails here is deleted below as a whole.
                    bestEffort { removing { open.transfers.reset() } }
                    open.transfers.close()
                }
            }
            var failure: Exception? = null
            suspend fun step(work: suspend () -> Unit) {
                try {
                    work()
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    if (failure == null) failure = error
                }
            }
            step { withContext(Dispatchers.IO) { AndroidPlatformKeystore(app).delete(CloudTransferKeySlot) } }
            step {
                withContext(Dispatchers.IO) {
                    directory.deleteRecursively()
                    check(!directory.exists()) { "Android could not remove the saved transfers." }
                }
            }
            step { releaseKept(keptPlaces()) }
            step {
                withContext(Dispatchers.IO) {
                    check(prefs.edit().clear().commit()) { "Android could not remove the transfer settings." }
                }
            }
            awaited.clear()
            newKeyLost = 0
            newMayExist = 0
            mutableWifiOnly.value = false
            mutableStatus.value = CloudTransferStatus()
            failure?.let { throw it }
        }
    }

    /** Ends an [erase] that the end of the app interrupted. Only for a device without an identity. */
    suspend fun eraseLeftovers() {
        val left = withContext(Dispatchers.IO) {
            directory.exists() || keptPlaces().isNotEmpty() || AndroidPlatformKeystore(app).contains(CloudTransferKeySlot)
        }
        if (left) erase()
    }

    // ---- for the job and the service ----

    /** Keeps the run alive until [letGo], and starts it if there is none. */
    fun hold(holder: Any) {
        holders += holder
        if (!working.value) startRun()
    }

    fun letGo(holder: Any) {
        if (holders.remove(holder) && holders.isEmpty()) cancelRun()
    }

    /** Whether stopping now leaves work behind. An unknown list counts as work. */
    fun workLeft(): Boolean = status.value.let { !it.loaded || it.active().isNotEmpty() }

    /** Whether the system should start the job again by itself. */
    fun retryLater(): Boolean = status.value.active().isNotEmpty() && when (status.value.wait) {
        CloudTransferWait.Network, CloudTransferWait.Wifi, CloudTransferWait.Unlock -> true
        else -> false
    }

    // ---- session ----

    /** The caller holds [lock]. Null: there is no core that could be used now. */
    private suspend fun open(): Session? {
        session?.let { return it }
        val opened = try {
            val core = port.core() ?: return null
            Session(core, openStore(core))
        } catch (error: Exception) {
            if (error is CancellationException || error is MobileTransferException) throw error
            throw MobileTransferException.Storage()
        }
        session = opened
        refreshHosts(opened)
        readList(opened)
        return opened
    }

    private suspend fun openStore(core: MobileCore): MobileTransfers {
        var made: MobileTransfers? = null
        try {
            withContext(Dispatchers.IO) {
                var attempts = 0
                while (made == null) {
                    try {
                        made = core.cloudTransfers(directory.path, AndroidPlatformKeystore(app), files)
                    } catch (busy: MobileTransferException.InUse) {
                        // The object of the previous core lets go a moment after it was closed.
                        if (++attempts >= RetryLimit) throw busy
                        delay(RetryMillis)
                    }
                }
                made?.setListener(listener)
            }
            return checkNotNull(made)
        } catch (error: Exception) {
            withContext(NonCancellable + Dispatchers.IO) { made?.close() }
            throw error
        }
    }

    /** The caller holds [lock]. */
    private suspend fun close(open: Session) {
        session = null
        mutableStatus.update { it.copy(loaded = false, transfers = emptyList()) }
        withContext(NonCancellable + Dispatchers.IO) {
            bestEffort { open.transfers.setListener(null) }
            bestEffort { open.transfers.shutDown() }
            open.transfers.close()
        }
    }

    private suspend fun opened(): Session {
        port.settled()
        return lock.withLock { open() } ?: throw MobileTransferException.Closed()
    }

    private suspend fun refreshed(): Session {
        val open = opened()
        lock.withLock { if (session === open) refreshHosts(open) }
        if (!open.ready) throw MobileTransferException.HostsMissing()
        return open
    }

    /** The caller holds [lock]. Hands over the complete set of hosts, or nothing at all. */
    private suspend fun refreshHosts(open: Session) {
        val set = try {
            port.hosts(open.core)
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            // Any smaller set would delete the transfers of the hosts that are missing from it.
            hostsUnknown(open)
            return
        }
        if (open.ready && open.set == set) return
        val accepted = try {
            removing { withContext(Dispatchers.IO) { open.transfers.setHosts(set.hosts) } }
            true
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            // Every other failure comes after the hosts were taken over; the next run repeats the rest.
            error is MobileTransferException && error !is MobileTransferException.Invalid &&
                error !is MobileTransferException.Closed
        }
        if (!accepted) {
            hostsUnknown(open)
            return
        }
        val newlyUnverified = set.unverified - open.unverified
        open.set = set
        open.ready = true
        mutableStatus.update { if (it.wait == CloudTransferWait.Hosts) it.copy(wait = null) else it }
        // The next pass looks whether one of them is needed.
        if (newlyUnverified.isNotEmpty()) nativeRun?.cancel()
        readList(open)
    }

    private fun hostsUnknown(open: Session) {
        open.ready = false
        nativeRun?.cancel()
        mutableStatus.update { it.copy(wait = CloudTransferWait.Hosts) }
    }

    private fun Session.knows(target: ServerProfile): Boolean =
        ready && target.serverNodeId !in unverified && set?.hosts.orEmpty().any { host ->
            host.target.serverNodeId == target.serverNodeId && host.target.onion == target.onion &&
                host.target.serverPublicKeyHex.equals(target.serverPublicKeyHex, ignoreCase = true)
        }

    private suspend fun enqueue(hosts: List<String>, store: suspend (MobileTransfers) -> String): String = owned {
        val open = opened()
        lock.withLock {
            fun missing() = !open.ready || open.unverified.any { it in hosts } ||
                open.set?.hosts.orEmpty().map { it.target.serverNodeId }.let { known -> hosts.any { it !in known } }
            if (session === open && missing()) refreshHosts(open)
            if (!open.ready) throw MobileTransferException.HostsMissing()
            if (missing()) throw MobileTransferException.HostUnknown()
        }
        val id = native(open, store)
        awaited.clear()
        readList(open)
        kick()
        id
    }

    /** Finishes even if the caller goes away, so that what was stored is also shown and started. */
    private suspend fun <T> owned(work: suspend () -> T): T = scope.async { work() }.await()

    private fun background(work: suspend () -> Unit) {
        scope.launch {
            try {
                work()
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                val wait = if (error is MobileTransferException.Locked) CloudTransferWait.Unlock else CloudTransferWait.Storage
                mutableStatus.update { it.copy(wait = wait) }
            }
        }
    }

    private suspend fun <T> native(open: Session, call: suspend (MobileTransfers) -> T): T = withContext(Dispatchers.IO) {
        try {
            call(open.transfers)
        } catch (error: IllegalStateException) {
            if (error is CancellationException) throw error
            // It was closed for another core meanwhile.
            throw MobileTransferException.Closed()
        }
    }

    private suspend fun <T> removing(work: suspend () -> T): T {
        removals.incrementAndGet()
        try {
            return work()
        } finally {
            removals.decrementAndGet()
        }
    }

    private suspend fun readList(open: Session) {
        val list = try {
            native(open) { it.list() }
        } catch (_: MobileTransferException.Closed) {
            return
        }
        if (session !== open) return
        mutableStatus.update { old ->
            val waits = old.running || old.wait == CloudTransferWait.Hosts || list.any { it.isActive() }
            old.copy(loaded = true, transfers = list, wait = old.wait.takeIf { waits })
        }
    }

    /** Every job has a directory of its own. */
    private fun hasStored(): Boolean =
        File(directory, "transfers").listFiles()?.any { it.isDirectory } == true

    // ---- kept permissions ----

    private fun keptPlaces(): Set<String> = prefs.getStringSet(PrefKeptPlaces, emptySet()).orEmpty()

    private suspend fun releaseUnused() {
        val now = status.value
        if (!now.loaded || now.transfers.any { it.needsPlaces() }) return
        bestEffort { releaseKept(keptPlaces() - awaited) }
    }

    private suspend fun releaseKept(due: Set<String>) {
        if (due.isEmpty()) return
        withContext(Dispatchers.IO) {
            val roots = SafStore(app).roots().map { it.id }
            for (grant in app.contentResolver.persistedUriPermissions) {
                val id = rootIdFor(grant.uri.toString())
                if (id !in due || id in roots) continue
                val flags = (if (grant.isReadPermission) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
                    (if (grant.isWritePermission) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
                try {
                    app.contentResolver.releasePersistableUriPermission(grant.uri, flags)
                } catch (_: SecurityException) {
                    // It is gone already.
                }
            }
        }
        prefs.edit().putStringSet(PrefKeptPlaces, keptPlaces() - due).apply()
    }

    // ---- run ----

    /** Starts what is active, unless a run works on it already. */
    private fun kick() {
        if (working.value) {
            // The run could be ending and miss what was just stored.
            asked = true
            return
        }
        if (status.value.active().isEmpty()) return
        if (holders.isNotEmpty()) startRun() else startRunner()
    }

    private fun startRunner() {
        val started = CloudTransferRunner.start(app, wifiOnly.value, status.value.active())
        if (working.value) return
        mutableStatus.update { it.copy(wait = if (started) networkWait(currentNetwork()) else CloudTransferWait.Background) }
        if (!started) announce(emptySet())
    }

    private fun startRun() {
        val previous = run
        val next = scope.launch(start = CoroutineStart.LAZY) {
            try {
                // A cancelled run may still be leaving the native call.
                previous?.join()
                work()
            } finally {
                if (run === coroutineContext[Job] && working.value) {
                    if (asked && holders.isNotEmpty() && status.value.active().isNotEmpty()) {
                        // Without a pause the job and the service stay.
                        startRun()
                    } else {
                        idle(status.value.wait)
                        if (asked) kick()
                    }
                }
            }
        }
        run = next
        asked = false
        mutableWorking.value = true
        mutableStatus.update { it.copy(running = true, wait = null) }
        CloudTransferNotices.finish(app, null)
        next.start()
    }

    private fun cancelRun() {
        if (!working.value) return
        run?.cancel()
        idle(if (status.value.active().isEmpty()) null else networkWait(currentNetwork()))
    }

    private fun idle(wait: CloudTransferWait?) {
        mutableStatus.update { it.copy(running = false, wait = wait) }
        mutableWorking.value = false
    }

    private suspend fun work() {
        val started = mutableSetOf<String>()
        val wait = try {
            carryOut(started)
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (error is MobileTransferException.Locked) CloudTransferWait.Unlock else CloudTransferWait.Storage
        }
        mutableStatus.update { it.copy(running = false, wait = wait) }
        announce(started)
        releaseUnused()
    }

    /** Null: nothing is left that could go on by itself. */
    private suspend fun carryOut(started: MutableSet<String>): CloudTransferWait? = coroutineScope {
        val network = MutableStateFlow(currentNetwork())
        val watch = launch { networks().collect { network.value = it } }
        val passes = async { passes(network, started) }
        // Without a usable network the scheduler waits better than an open process.
        val patience = launch {
            combine(network, wifiOnly, status) { now, only, list ->
                val active = list.active()
                !cloudNetworkAllowed(only, now.connected, now.metered) ||
                    (active.isNotEmpty() && active.all { it.state == MobileTransferState.WaitingNetwork })
            }.distinctUntilChanged().collectLatest { stuck ->
                if (stuck) {
                    delay(PatienceMillis)
                    passes.cancel()
                }
            }
        }
        try {
            passes.await()
        } catch (_: CancellationException) {
            ensureActive()
            networkWait(network.value) ?: CloudTransferWait.Network
        } finally {
            watch.cancel()
            patience.cancel()
        }
    }

    private suspend fun passes(network: StateFlow<CloudNetwork>, started: MutableSet<String>): CloudTransferWait? {
        val allowed = combine(network, wifiOnly) { now, only -> cloudNetworkAllowed(only, now.connected, now.metered) }
        var retries = 0
        while (true) {
            asked = false
            port.settled()
            val open = lock.withLock {
                open()?.also { if (!it.ready) refreshHosts(it) }
            } ?: return null
            readList(open)
            if (session !== open) continue
            val jobs = status.value.active()
            if (jobs.isEmpty()) return null
            if (!open.ready) return CloudTransferWait.Hosts
            val before = jobs.mapTo(mutableSetOf()) { it.id }
            started += before
            if (needsUnverified(open, jobs)) {
                lock.withLock { if (session === open) refreshHosts(open) }
                if (session !== open) continue
                if (!open.ready) return CloudTransferWait.Hosts
                // Dialing it anyway would silently take its old static route.
                if (needsUnverified(open, jobs)) return CloudTransferWait.Unlock
            }
            if (!allowed.first()) {
                mutableStatus.update { it.copy(wait = networkWait(network.value)) }
                allowed.first { it }
                mutableStatus.update { it.copy(wait = null) }
                continue
            }
            val end = try {
                runPending(open, allowed)
            } catch (error: MobileTransferException) {
                val again = error is MobileTransferException.AlreadyRunning || error is MobileTransferException.Closed ||
                    error is MobileTransferException.HostsMissing
                if (!again || ++retries > RetryLimit) throw error
                if (error is MobileTransferException.HostsMissing) open.ready = false
                if (error is MobileTransferException.Closed) lock.withLock { if (session === open) close(open) }
                delay(RetryMillis)
                continue
            } ?: continue // The network or a host changed.
            retries = 0
            newKeyLost += end.keyLost.toInt()
            newMayExist += end.mayExist.toInt()
            mutableStatus.update {
                it.copy(keyLost = it.keyLost + end.keyLost.toInt(), mayExist = it.mayExist + end.mayExist.toInt())
            }
            readList(open)
            if (session !== open) continue
            val left = status.value.active()
            if (left.isEmpty()) return null
            val locked = left.count { it.state == MobileTransferState.WaitingUnlock }
            if (locked == left.size) return CloudTransferWait.Unlock
            // Something was added or continued while the run was ending.
            if (left.mapTo(mutableSetOf()) { it.id } != before) continue
            return if (locked > 0) CloudTransferWait.Unlock else null
        }
    }

    /** A locked job does not tell its hosts, so it could need any of them. */
    private fun needsUnverified(open: Session, jobs: List<MobileTransfer>): Boolean =
        open.unverified.isNotEmpty() && jobs.any { job ->
            job.host == null || job.host in open.unverified || job.to in open.unverified
        }

    /** Null: it was stopped, because the network is not allowed any more or the hosts changed. */
    private suspend fun runPending(open: Session, allowed: Flow<Boolean>): MobileTransferRun? = supervisorScope {
        val call = async(Dispatchers.IO) { open.transfers.runPending() }
        nativeRun = call
        val guard = launch {
            allowed.first { !it }
            call.cancel()
        }
        try {
            call.await()
        } catch (_: CancellationException) {
            ensureActive()
            null
        } catch (_: IllegalStateException) {
            throw MobileTransferException.Closed()
        } finally {
            guard.cancel()
            if (nativeRun === call) nativeRun = null
        }
    }

    /** The notification that stays when nothing runs. [started]: the jobs of the run that ended. */
    private fun announce(started: Set<String>) {
        val shown = status.value.copy(keyLost = newKeyLost, mayExist = newMayExist)
        newKeyLost = 0
        newMayExist = 0
        CloudTransferNotices.finish(app, cloudTransferNotice(shown, started))
    }

    // ---- network ----

    private fun networkWait(network: CloudNetwork): CloudTransferWait? = when {
        !network.connected -> CloudTransferWait.Network
        !isMeteredAllowed(wifiOnly.value, network.metered) -> CloudTransferWait.Wifi
        else -> null
    }

    private fun currentNetwork(): CloudNetwork = try {
        connectivity?.getNetworkCapabilities(connectivity.activeNetwork)?.let(::cloudNetwork)
            ?: CloudNetwork(connected = false, metered = true)
    } catch (_: SecurityException) {
        CloudNetwork(connected = true, metered = true)
    }

    private fun cloudNetwork(capabilities: NetworkCapabilities): CloudNetwork {
        val free = capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) ||
            (Build.VERSION.SDK_INT >= 30 &&
                capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_TEMPORARILY_NOT_METERED))
        return CloudNetwork(connected = true, metered = !free)
    }

    private fun networks(): Flow<CloudNetwork> = callbackFlow {
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, networkCapabilities: NetworkCapabilities) {
                trySend(cloudNetwork(networkCapabilities))
            }

            override fun onLost(network: Network) {
                trySend(CloudNetwork(connected = false, metered = true))
            }
        }
        val registered = try {
            checkNotNull(connectivity).registerDefaultNetworkCallback(callback)
            true
        } catch (_: RuntimeException) {
            false
        }
        // Without a view of the network, never use up a metered one by accident.
        if (!registered) send(CloudNetwork(connected = true, metered = true))
        awaitClose {
            if (registered) {
                try {
                    connectivity?.unregisterNetworkCallback(callback)
                } catch (_: RuntimeException) {
                }
            }
        }
    }.conflate()
}
